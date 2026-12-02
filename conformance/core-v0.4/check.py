"""Build Anix from the supplied application checkout, then run its Core RFC witnesses."""
import argparse
from dataclasses import replace
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

from rfc_coverage import check_body_witnesses, report_inventory, report_issue_results

SUITE = Path(__file__).resolve().parent
runner = runpy.run_path(str(SUITE.parents[1] / "scripts/check-rfc-assertions.py"))
index = runner["index"]
CLOSED_TABLES = {"1.3": "层级", "3.3": "字段", "4.1": "FD", "4.2": "环境变量", "5.3": "信号", "5.4": "退出码"}
MUSL_TARGETS = ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("application", type=Path, help="application checkout containing docs/RFC.md")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--cases", nargs="+", metavar="TEST", help="run the named RFC test methods in this suite")
    selection.add_argument("--inventory", action="store_true", help="show RFC line coverage and unresolved lines without a build")
    platform = parser.add_mutually_exclusive_group()
    platform.add_argument("--linux-syscalls", action="store_true", help="run the Linux strace witnesses")
    platform.add_argument("--musl-target", choices=MUSL_TARGETS, help="build and test a native musl release")
    args = parser.parse_args()
    if not args.inventory:
        if args.linux_syscalls and sys.platform != "linux":
            parser.error("--linux-syscalls requires a native Linux environment with strace")
        if args.musl_target and (sys.platform != "linux" or os.uname().machine != args.musl_target.split("-")[0]):
            parser.error("--musl-target requires a native Linux environment with the selected architecture")
    app = args.application.resolve()
    spec = app / index["RFC"]
    runtime = app / index["RUNTIME"]
    suite = SUITE
    if args.linux_syscalls:
        suite = SUITE / "linux"
    if args.musl_target:
        suite = SUITE / "linux-static"
    all_requirements = {}
    all_cases = {}
    for root, tables in [(SUITE, CLOSED_TABLES), (SUITE / "linux", {}), (SUITE / "linux-static", {})]:
        version, catalog = index["read_requirements"](
            root, checked_tables=tables, spec_path=spec, runtime_path=runtime,
            runtime_tables={"R2": "组件"} if root == SUITE else {})
        registered = index["read_cases"](root)
        linked, strict = index["reconcile"](registered, catalog)
        if linked != strict:
            raise ValueError(f"{root}: every Core conformance edge needs an executed assertion")
        scoped_keys = {}
        for case in registered.values():
            if not any(catalog[key].document == index["RFC"] for key in case.assertions):
                raise ValueError(f"{root}: {case.name} needs a Core RFC assertion")
            # Each runner discovers tests relative to its own suite. Issue reports link
            # all suites from one directory so the same filename cannot shadow another.
            scoped = replace(case, path=(root.relative_to(SUITE) / case.path).as_posix())
            all_cases[scoped.key] = scoped
            scoped_keys[case.key] = scoped.key
        for req in catalog.values():
            if not any(ref.startswith("!") for ref in req.refs):
                raise ValueError(f"§{req.id}: current Core catalog row has no assertion witness")
            if req.id in all_requirements:
                raise ValueError(f"§{req.id}: duplicate ID across platform catalogs")
            all_requirements[req.id] = req
        if root == suite:
            requirements, cases, edges = catalog, registered, linked
            suite_keys = scoped_keys
    if args.cases:
        requested = set(args.cases)
        cases = {key: case for key, case in cases.items() if case.name in requested}
        missing = requested - {case.name for case in cases.values()}
        if missing:
            parser.error("unknown RFC tests in the selected suite: " + ", ".join(sorted(missing)))
        selected_ids = {req_id for case in cases.values() for req_id in case.assertions}
        requirements = {key: req for key, req in requirements.items() if key in selected_ids}
        edges = sum(len(case.assertions) for case in cases.values())
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=app, text=True).strip()
    print(f"Testing {revision} · {version} · {len(cases)} cases · {edges} assertion-linked pairs", flush=True)
    for req in requirements.values():
        print(f"§{req.id} {req.document}:{req.line}  {req.behavior}", flush=True)
    if args.inventory:
        report_inventory(spec, all_requirements, sys.stdout)
        report_inventory(runtime, all_requirements, sys.stdout)
    for document in (spec, runtime):
        check_body_witnesses(document, all_requirements)
    if args.inventory:
        return
    report = None
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        repo = f'{os.environ["GITHUB_SERVER_URL"]}/{os.environ["GITHUB_REPOSITORY"]}'
        harness = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=SUITE, text=True).strip()
        suite_path = suite.relative_to(SUITE.parents[1]).as_posix()
        with open(summary, "a", encoding="utf-8") as out:
            print(f"### {version} · [{revision[:8]}]({repo}/commit/{revision})\n", file=out)
            print("<details><summary>RFC 条款、用例与断言位置</summary>\n", file=out)
            print("| RFC | Test | Assertions |\n| --- | --- | --- |", file=out)
            for case in cases.values():
                file = f"{repo}/blob/{harness}/{suite_path}/{case.path}"
                for requirement, lines in case.assertions.items():
                    req = requirements[requirement]
                    anchor = f"{repo}/blob/{revision}/{req.document.as_posix()}?plain=1#L{req.line}"
                    links = ", ".join(f"[L{n}]({file}#L{n})" for n in lines)
                    print(f"| [§{req.id}]({anchor}) | [{case.name}]({file}#L{case.line}) | {links} |", file=out)
            print(file=out)
            for document in (index["RFC"], index["RUNTIME"]):
                report_inventory(app / document, all_requirements, out, f"{repo}/blob/{revision}/{document.as_posix()}?plain=1")
            print("\n</details>", file=out)

        def report(verified, *, observations):
            with open(summary, "a", encoding="utf-8") as out:
                report_issue_results(out, all_requirements, all_cases, {suite_keys[k] for k in verified}, repo,
                                     f"{repo}/blob/{harness}/{SUITE.relative_to(SUITE.parents[1]).as_posix()}",
                                     selected={suite_keys[k] for k in cases},
                                     observations={suite_keys[k]: v for k, v in observations.items()})
    build = ["cargo", "build", "--locked", "--workspace", "--bins", "--message-format=json-render-diagnostics"]
    if args.musl_target:
        build.extend(("--release", "--target", args.musl_target))
        os.environ["ANIX_RFC_MUSL_TARGET"] = args.musl_target
    artifacts = subprocess.check_output(build, cwd=app, text=True)
    binaries = {msg["target"]["name"]: msg["executable"] for msg in map(json.loads, artifacts.splitlines())
                if msg.get("reason") == "compiler-artifact" and msg.get("executable")}
    os.environ["ANIX_RFC_APPLICATION"] = str(app)
    os.environ["ANIX_RFC_BUILD_DIR"] = str(Path(binaries["anix"]).parent)
    os.environ["ANIX_RFC_BINARY"] = binaries["anix"]
    os.environ["ANIX_RFC_PROVIDER"] = binaries["anix-provider"]
    os.environ["ANIX_RFC_ACLR"] = binaries["aclr"]
    runner["run_witnesses"](suite, cases, on_results=report)


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        sys.exit(str(error))

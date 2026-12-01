"""Build Anix from the supplied application checkout, then run its Core RFC witnesses."""
import argparse
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

from rfc_coverage import report_inventory

SUITE = Path(__file__).resolve().parent
runner = runpy.run_path(str(SUITE.parents[1] / "scripts/check-rfc-assertions.py"))
index = runner["index"]
CLOSED_TABLES = {"1.3": "层级", "3.3": "字段", "4.1": "FD", "4.2": "环境变量", "5.3": "信号", "5.4": "退出码"}
CORE_BULLETS = {
    "1.2": None, "1.4": None, "2": None, "3.1": "核心 CLI 选项（优先级最高）：",
    "3.2": None, "3.4": None, "4.3": None,
    "5.1": None, "5.2": None, "6.1": None, "6.2": None, "7.2": None, "8.1": None, "8.2": None, "8.4": None,
}
RUNTIME_BULLETS = dict.fromkeys(("R1", "R3", "R4", "R5", "R6", "R7", "R8"))
MUSL_TARGETS = ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("application", type=Path, help="application checkout containing docs/RFC.md")
    parser.add_argument("--inventory", action="store_true", help="show RFC line coverage and unresolved lines without a build")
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
    for root, tables in [(SUITE, CLOSED_TABLES), (SUITE / "linux", {}), (SUITE / "linux-static", {})]:
        version, catalog = index["read_requirements"](
            root, checked_tables=tables, spec_path=spec, runtime_path=runtime,
            runtime_tables={"R2": "组件"} if root == SUITE else {})
        registered = index["read_cases"](root)
        linked, strict = index["reconcile"](registered, catalog)
        if linked != strict:
            raise ValueError(f"{root}: every Core conformance edge needs an executed assertion")
        for case in registered.values():
            if not any(catalog[key].document == index["RFC"] for key in case.assertions):
                raise ValueError(f"{root}: {case.name} needs a Core RFC assertion")
        for req in catalog.values():
            if not any(ref.startswith("!") for ref in req.refs):
                raise ValueError(f"§{req.id}: current Core catalog row has no assertion witness")
            if req.id in all_requirements:
                raise ValueError(f"§{req.id}: duplicate ID across platform catalogs")
            all_requirements[req.id] = req
        if root == suite:
            requirements, cases, edges = catalog, registered, linked
    for path, document, prefix, groups in ((spec, index["RFC"], "", CORE_BULLETS),
                                           (runtime, index["RUNTIME"], "R", RUNTIME_BULLETS)):
        lines = path.read_bytes().decode("utf-8").split("\n")
        sections = index["document_sections"](lines, document, prefix)
        index["check_bullets"](lines, sections, all_requirements, groups, document)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=app, text=True).strip()
    print(f"Testing {revision} · {version} · {len(cases)} cases · {edges} assertion-linked pairs", flush=True)
    for req in requirements.values():
        print(f"§{req.id} {req.document}:{req.line}  {req.behavior}", flush=True)
    if args.inventory:
        report_inventory(spec, all_requirements, sys.stdout)
        report_inventory(runtime, all_requirements, sys.stdout)
        return
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        repo = f'{os.environ["GITHUB_SERVER_URL"]}/{os.environ["GITHUB_REPOSITORY"]}'
        harness = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=SUITE, text=True).strip()
        suite_path = suite.relative_to(SUITE.parents[1])
        with open(summary, "a", encoding="utf-8") as out:
            print(f"### {version} · [{revision[:8]}]({repo}/commit/{revision})\n", file=out)
            print("| RFC | Test | Assertions |\n| --- | --- | --- |", file=out)
            for case in cases.values():
                file = f"{repo}/blob/{harness}/{suite_path}/{case.path}"
                for requirement, lines in case.assertions.items():
                    req = requirements[requirement]
                    anchor = f"{repo}/blob/{revision}/{req.document}?plain=1#L{req.line}"
                    links = ", ".join(f"[L{n}]({file}#L{n})" for n in lines)
                    print(f"| [§{req.id}]({anchor}) | [{case.name}]({file}#L{case.line}) | {links} |", file=out)
            print(file=out)
            for document in (index["RFC"], index["RUNTIME"]):
                report_inventory(app / document, all_requirements, out, f"{repo}/blob/{revision}/{document}?plain=1")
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
    runner["run_witnesses"](suite, cases)


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        sys.exit(str(error))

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
CLOSED_TABLES = {"3.3": "字段", "4.1": "FD", "4.2": "环境变量", "5.3": "信号", "5.4": "退出码"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("application", type=Path, help="application checkout containing docs/RFC.md")
    parser.add_argument("--inventory", action="store_true", help="show RFC line coverage and unresolved lines without a build")
    args = parser.parse_args()
    app = args.application.resolve()
    spec = app / "docs/RFC.md"
    version, requirements = index["read_requirements"](SUITE, checked_tables=CLOSED_TABLES, spec_path=spec)
    cases = index["read_cases"](SUITE)
    edges, marked = index["reconcile"](cases, requirements)
    for req in requirements.values():
        if not any(ref.startswith("!") for ref in req.refs):
            raise ValueError(f"§{req.id}: current Core catalog row has no assertion witness")
    if edges != marked:
        raise ValueError("every Core conformance edge needs an executed assertion")
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=app, text=True).strip()
    print(f"Testing {revision} · {version} · {len(cases)} cases · {edges} assertion-linked pairs", flush=True)
    for req in requirements.values():
        print(f"§{req.id} docs/RFC.md:{req.line}  {req.behavior}", flush=True)
    if args.inventory:
        report_inventory(spec, requirements, sys.stdout)
        return
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        repo = f'{os.environ["GITHUB_SERVER_URL"]}/{os.environ["GITHUB_REPOSITORY"]}'
        harness = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=SUITE, text=True).strip()
        suite_path = SUITE.relative_to(SUITE.parents[1])
        with open(summary, "a", encoding="utf-8") as out:
            print(f"### {version} · [{revision[:8]}]({repo}/commit/{revision})\n", file=out)
            print("| RFC | Test | Assertions |\n| --- | --- | --- |", file=out)
            for case in cases.values():
                file = f"{repo}/blob/{harness}/{suite_path}/{case.path}"
                for requirement, lines in case.assertions.items():
                    req = requirements[requirement]
                    anchor = f"{repo}/blob/{revision}/docs/RFC.md?plain=1#L{req.line}"
                    links = ", ".join(f"[L{n}]({file}#L{n})" for n in lines)
                    print(f"| [§{req.id}]({anchor}) | [{case.name}]({file}#L{case.line}) | {links} |", file=out)
            print(file=out)
            report_inventory(spec, requirements, out, f"{repo}/blob/{revision}/docs/RFC.md?plain=1")
    artifacts = subprocess.check_output(["cargo", "build", "--locked", "-p", "anix-core", "-p", "anix-tools",
                                         "--bins", "--message-format=json-render-diagnostics"], cwd=app, text=True)
    binaries = {msg["target"]["name"]: msg["executable"] for msg in map(json.loads, artifacts.splitlines())
                if msg.get("reason") == "compiler-artifact" and msg.get("executable")}
    os.environ["ANIX_RFC_APPLICATION"] = str(app)
    os.environ["ANIX_RFC_BINARY"] = binaries["anix"]
    os.environ["ANIX_RFC_ACLR"] = binaries["aclr"]
    runner["run_witnesses"](SUITE, cases)


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        sys.exit(str(error))

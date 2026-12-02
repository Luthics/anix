"""Run assertion-linked RFC cases and require every marked comparison to execute."""
from pathlib import Path
import runpy
import sys
from types import CodeType
import unittest


index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))


def unpack(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from unpack(item)
        else:
            yield item


def code_objects(code):
    yield code
    for value in code.co_consts:
        if isinstance(value, CodeType):
            yield from code_objects(value)


def run_witnesses(root, cases, *, on_results=None):
    strict = {key: case for key, case in cases.items() if case.assertions}
    if not strict:
        raise ValueError("no assertion-linked RFC cases")
    suite = unittest.TestSuite()
    locations = {}
    selected = {}
    for path in sorted({case.path for case in strict.values()}):
        file = root / path
        tests = unittest.TestLoader().discover(str(file.parent), pattern=file.name)
        for test in unpack(tests):
            name = test.id().split(".")[-1]
            key = f"{path}::{name}"
            if key not in strict:
                continue
            method = getattr(test, name)
            if Path(method.__code__.co_filename).resolve() != file.resolve() or key in selected:
                raise ValueError(f"{key}: ambiguous runtime test identity")
            selected[key] = test.id()
            for code in code_objects(method.__code__):
                locations[id(code)] = (method.__code__, strict[key])
            suite.addTest(test)
    if selected.keys() != strict.keys():
        raise ValueError(f"strict tests absent from unittest discovery: {sorted(strict.keys() - selected.keys())}")

    visited = set()

    def trace(frame, event, arg):
        if event != "call" or id(frame.f_code) not in locations:
            return None
        method, case = locations[id(frame.f_code)]
        # Local helpers have separate Python frames. Credit their assertions
        # only when the test that owns the helper is on the current stack.
        caller = frame
        while caller is not None and caller.f_code is not method:
            caller = caller.f_back
        if caller is None:
            return None

        def visit(current, kind, _):
            if kind == "line":
                visited.add((case.key, current.f_lineno))
            return visit

        return visit

    passed = {}

    class WitnessResult(unittest.TextTestResult):
        def addSuccess(self, test):
            super().addSuccess(test)
            passed[test.id()] = getattr(test, "issue_observations", {})

    previous = sys.gettrace()
    try:
        sys.settrace(trace)
        result = unittest.TextTestRunner(verbosity=2, resultclass=WitnessResult).run(suite)
    finally:
        sys.settrace(previous)
    errors = []
    verified = {key for key, test_id in selected.items() if test_id in passed}
    for key, case in strict.items():
        for id_, lines in case.assertions.items():
            for line in lines:
                if (key, line) not in visited:
                    verified.discard(key)
                    errors.append(f"{case.path}:{line} §{id_} {case.name}: assertion did not execute")
    if on_results is not None:
        on_results(verified, observations={key: passed[selected[key]] for key in verified if passed[selected[key]]})
    if errors:
        raise ValueError("\n".join(errors))
    if not result.wasSuccessful() or result.skipped or result.expectedFailures:
        raise ValueError("an assertion-linked test failed, was skipped or had an expected failure")
    total = sum(len(set(n for lines in case.assertions.values() for n in lines)) for case in strict.values())
    print(f"Verified {total} executed assertion lines in {len(strict)} RFC tests")


if __name__ == "__main__":
    try:
        root = index["ROOT"]
        cases = index["read_cases"](root)
        _, requirements = index["read_requirements"](root)
        index["reconcile"](cases, requirements)
        run_witnesses(root, cases)
    except ValueError as error:
        sys.exit(str(error))

"""Negative controls for the CI index checker. These fixtures are not product tests."""
from contextlib import redirect_stderr
from functools import partial
from io import StringIO
from pathlib import Path
import runpy
import tempfile
from textwrap import dedent
from types import SimpleNamespace
import unittest


build_index = partial(runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))["build_index"],
                      checked_tables={"3.3": "字段"})


class IndexChecks(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.spec = self.root / "docs/RFC.md"
        self.source = self.root / "tests/test_example.py"
        self.catalog = self.root / "tests/rfc-requirements.tsv"
        self.spec.parent.mkdir()
        self.source.parent.mkdir()
        self.spec.write_text("**版本** v1.2.0\n### 3.3 Fields\n| 字段 | 行为 |\n| --- | --- |\n"
                             "| default | Default is reply. |\n| unknown | Invalid value rejects. |\n")
        self.catalog.write_text("3.3-01\tDefault is reply.\t默认回复\t!test_default\n"
                                "3.3-02\tInvalid value rejects.\t非法值\ttest_invalid\n")
        self.source.write_text(dedent("""\
            import unittest
            class Sample(unittest.TestCase):
                # RFC §3.3-01 — 默认返回 reply。
                def test_default(self):
                    observed = self.id().split(".")[-1]
                    # RFC-ASSERT §3.3-01
                    self.assertEqual(observed, "test_default")

                # RFC §3.3-02 — 拒绝非法值。
                def test_invalid(self):
                    self.assertTrue(True)
            """))

    def mutate(self, path, original, replacement, diagnostic):
        text = path.read_text()
        self.assertIn(original, text)
        path.write_text(text.replace(original, replacement, 1))
        try:
            with self.assertRaisesRegex(ValueError, diagnostic):
                build_index(self.root)
        finally:
            path.write_text(text)

    def test_links_reach_the_assertion_and_exact_rfc_line_from_both_indexes(self):
        docs, _ = build_index(self.root)
        for lines in docs.values():
            doc = "\n".join(lines)
            self.assertIn("docs/RFC.md?plain=1#L5)", doc)
            self.assertIn("[断言 L7](../tests/test_example.py#L7)", doc)

    def test_rejects_edges_missing_in_either_direction_even_if_indexes_are_regenerated(self):
        self.mutate(self.catalog, "!test_default", "test_invalid", "missing catalog reference: §3.3-01")
        self.mutate(self.source, "§3.3-02 —", "§3.3-01 —", "missing source annotation: §3.3-02")
        self.mutate(self.catalog, "test_invalid", "removed_test", "unknown or ambiguous test")
        self.mutate(self.source, "    # RFC §3.3-02", "    # §3.3-02", "missing a detailed RFC annotation")

    def test_a_new_table_row_cannot_disappear_from_both_indexes_or_be_covered_only_by_an_issue(self):
        self.mutate(self.spec, "| unknown |", "| future | New behavior. |\n| unknown |",
                    r"§3.3 future: table row needs executable test evidence")
        self.mutate(self.catalog, "!test_default", "#12 TODO", "table row needs executable test evidence")
        self.mutate(self.spec, "| unknown |", "| default |", "duplicate table key")

    def test_option_bullets_require_full_source_and_executable_backlinks(self):
        title = "核心 CLI 选项（优先级最高）："
        option = "* `--known` carries a value."
        start, _, remaining = self.spec.read_text().partition("\n")
        baseline = f"{start}\n### 3.1 CLI\n{title}\n\n{option}\n\n~~~text\n* synthetic example\n~~~\n\n{remaining}"
        self.spec.write_text(baseline)
        original = self.catalog.read_text()
        entry = f"3.1-01\t{option}\t验证命令行选项\t!test_default\n"
        self.catalog.write_text(original + entry)
        index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))
        read = partial(index["read_requirements"], self.root, checked_bullets={"3.1": title}, checked_tables={})
        _, rows = read()
        self.assertEqual(rows["3.1-01"].line, 5)
        self.spec.write_text(baseline.replace("~~~\n\n", "~~~\n\n* `--future` needs a witness.\n\n"))
        with self.assertRaisesRegex(ValueError, r"full-line executable witness: .*--future"):
            read()
        self.spec.write_text(baseline)
        self.catalog.write_text(original + entry.replace(option, "--known"))
        with self.assertRaisesRegex(ValueError, "list item needs a full-line executable witness"):
            read()
        self.catalog.write_text(original + entry.replace("!test_default", "#12 TODO"))
        with self.assertRaisesRegex(ValueError, "list item needs a full-line executable witness"):
            read()

    def test_control_frames_and_runtime_tools_use_independent_exact_witnesses(self):
        frame = "* Normative frame"
        tool = "* Reference tool"
        self.spec.write_text(self.spec.read_text() + f"### 6.2 Control\n{frame}\n")
        runtime = self.root / "docs/RUNTIME.md"
        runtime.write_text(f"## 5. Tools\n{tool}\n")
        original = self.catalog.read_text()
        self.catalog.write_text(original + f"6.2-01\t{frame}\t验证帧\t!test_default\n"
                                f"R5-01\t{tool}\t验证工具\t!test_default\n")
        index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))
        read = partial(index["read_requirements"], self.root, checked_tables={}, checked_bullets={"6.2": None},
                       runtime_path=runtime, runtime_bullets={"R5": None})
        read()
        runtime.write_text(runtime.read_text() + "\n* Additional tool\n")
        with self.assertRaisesRegex(ValueError, r"docs/RUNTIME.md:4 §R5:.*Additional tool"):
            read()
        runtime.write_text(f"## 5. Tools\n{tool}\n")
        self.spec.write_text(self.spec.read_text() + "\n* Additional frame\n")
        with self.assertRaisesRegex(ValueError, r"docs/RFC.md:\d+ §6.2:.*Additional frame"):
            read()

    def test_nested_maildir_bullets_accept_evidence_from_both_platforms(self):
        spec = ("**版本** v1.2.0\n### 4.3 Maildir\n#### 4.3.1 Publish\n1. Sync before publication.\n"
                "#### 4.3.2 Wait\n1. Wait in a private directory.\n"
                "   * Return the response bytes.\n")
        self.spec.write_text(spec)
        self.catalog.write_text("4.3-02\t1. Wait in a private directory.\t独立目录\t!test_wait\n"
                                "4.3-03\t* Return the response bytes.\t原样响应\t!test_wait\n")
        linux = self.root / "linux"
        (linux / "tests").mkdir(parents=True)
        (linux / "tests/rfc-requirements.tsv").write_text(
            "4.3-01\t1. Sync before publication.\t写入后同步\t!test_sync\n")
        index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))
        read = partial(index["read_requirements"], spec_path=self.spec, checked_tables={})
        _, portable = read(self.root)
        _, native = read(linux)

        def check(source, rows):
            lines = source.split("\n")
            sections = index["document_sections"](lines, index["RFC"])
            index["check_bullets"](lines, sections, rows, {"4.3": None}, index["RFC"])

        with self.assertRaisesRegex(ValueError, "Sync before publication"):
            check(spec, portable)
        merged = portable | native
        check(spec, merged)
        with self.assertRaisesRegex(ValueError, r"§4.3:.*New nested wait rule"):
            check(spec + "   * New nested wait rule.\n", merged)

    def test_current_body_gate_requires_new_prose_and_table_rows_even_in_new_sections(self):
        coverage = runpy.run_path(str(Path(__file__).resolve().parents[1] / "conformance/core-v0.4/rfc_coverage.py"))
        check = coverage["check_body_witnesses"]
        index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))
        baseline = ("**版本** v1.2.0\n### 3.2 Format\n示例：\n"
                    "```text\nexample, not a rule\n```\n"
                    "A script preserves the final field.\n")
        row = "3.2-01\tA script preserves the final field.\t保留字段\t!test_default\n"
        self.catalog.write_text(row)
        read = partial(index["read_requirements"], self.root, checked_tables={})
        self.spec.write_text(baseline)
        _, witnesses = read()
        check(self.spec, witnesses)
        for extra, diagnostic in (
            ("## 9. Added\nA new normative rule.\n", r"§9:.*A new normative rule"),
            ("## 9. Added\n| Field | Meaning |\n| --- | --- |\n| new | Requires evidence |\n",
             r"§9:.*Requires evidence"),
        ):
            self.spec.write_text(baseline + extra)
            with self.assertRaisesRegex(ValueError, diagnostic):
                check(self.spec, witnesses)
        self.spec.write_text(baseline.replace("示例：", "示例：另有强制要求。"))
        with self.assertRaisesRegex(ValueError, r"§3.2:.*另有强制要求"):
            check(self.spec, witnesses)
        self.spec.write_text(baseline)
        self.catalog.write_text(row.replace("the final field.", "the final"))
        _, witnesses = read()
        with self.assertRaisesRegex(ValueError, r"§3.2: needs a full-line executable witness"):
            check(self.spec, witnesses)

    def test_current_body_gate_rejects_a_fence_that_hides_the_rest_of_the_document(self):
        coverage = runpy.run_path(str(Path(__file__).resolve().parents[1] / "conformance/core-v0.4/rfc_coverage.py"))
        self.spec.write_text("### 3.2 Format\n```text\nfirst line\n")
        with self.assertRaisesRegex(ValueError, "unterminated fenced example"):
            coverage["check_body_witnesses"](self.spec, {})

    def test_rejects_missing_stale_duplicate_or_ambiguous_anchors(self):
        self.mutate(self.spec, "Default is reply.", "Default changed.", "0 matches")
        self.mutate(self.spec, "Default is reply.", "Default is reply.\nDefault is reply.", "2 matches")
        self.mutate(self.catalog, "3.3-02", "3.3-01", "duplicate ID")
        self.mutate(self.source, "# RFC §3.3-02 —", "# RFC §3.3-02 — 重复。\n    # RFC §3.3-02 —",
                    "duplicate annotation")

    def test_rejects_unowned_or_empty_assertion_witnesses(self):
        self.mutate(self.source, "# RFC-ASSERT §3.3-01", "# ordinary comment", "missing assertion witness")
        self.mutate(self.catalog, "!test_default", "test_default", "undeclared assertion witness")
        self.mutate(self.source, 'self.assertEqual(observed, "test_default")', "pass", "immediately precede an assertion")
        self.mutate(self.source, "self.assertEqual", "self.assertSomething", "immediately precede an assertion")
        self.mutate(self.source, "    # RFC §3.3-02", "    # RFC §3.3-02 — dangling\n\n    # RFC §3.3-02",
                    "orphan or malformed")
        self.mutate(self.source, "    # RFC §3.3-02", "    def helper(self):\n        # RFC-ASSERT §3.3-01\n"
                    "        self.assertTrue(True)\n    # RFC §3.3-02", "orphan or malformed")

    def test_literal_comparisons_cannot_gain_evidence_from_a_dynamic_failure_message(self):
        for expression in ('self.assertEqual("reply", "reply")', 'self.assertEqual(1, 1, observed)',
                           'self.assertTrue(True, msg=observed)', 'assert 2 + 2 == 4, observed'):
            with self.subTest(expression=expression):
                self.mutate(self.source, 'self.assertEqual(observed, "test_default")', expression,
                            "immediately precede an assertion")

    def test_inline_assertions_cannot_borrow_line_events_from_other_statements(self):
        for prefix in ("if False: ", "def verify(): ", "observed = 'test_default'; "):
            with self.subTest(prefix=prefix):
                assertion = 'self.assertEqual(observed, "test_default")'
                self.mutate(self.source, assertion, prefix + assertion, "assertion on its own line")

    def test_unreached_comparison_fails_even_when_the_test_itself_passes(self):
        # An early return leaves both static links intact and unittest reports OK.
        text = self.source.read_text().replace("        # RFC-ASSERT", "        return\n        # RFC-ASSERT")
        self.source.write_text(text)
        build_index(self.root)
        runner = runpy.run_path(str(Path(__file__).with_name("check-rfc-assertions.py")))
        cases = runner["index"]["read_cases"](self.root)
        with redirect_stderr(StringIO()), self.assertRaisesRegex(ValueError, "§3.3-01.*assertion did not execute"):
            runner["run_witnesses"](self.root, cases)

    def test_issue_report_requires_complete_passes_even_in_a_failing_suite(self):
        self.source.unlink()
        source = self.root / "tests/test_issue_evidence.py"
        source.write_text(dedent("""\
            import unittest
            class Outcomes(unittest.TestCase):
                # RFC §3.3-01 — 两个条款共享一个通过的用例。
                # RFC §3.3-02 — 第二个条款还关联另一个 issue。
                def test_green(self):
                    self.issue_observations = {17: "written | one\\n<two>"}
                    # RFC-ASSERT §3.3-01, §3.3-02
                    self.assertEqual(self.id().split(".")[-1], "test_green")

                # RFC §3.3-01 — 一个成功子测试不能掩盖另一个失败的子测试。
                def test_partial(self):
                    self.issue_observations = {17: "partial evidence"}
                    for value in (1, 2):
                        with self.subTest(value=value):
                            # RFC-ASSERT §3.3-01
                            self.assertEqual(value, 1)

                # RFC §3.3-01 — 执行过标记断言仍要识别被跳过的子测试。
                def test_skipped(self):
                    self.issue_observations = {17: "skipped evidence"}
                    # RFC-ASSERT §3.3-01
                    self.assertTrue(self.id())
                    with self.subTest(stage=2):
                        self.skipTest("fixture")

                # RFC §3.3-01 — unittest 返回成功但标记断言未执行。
                def test_missing(self):
                    self.issue_observations = {17: "missing witness"}
                    return
                    # RFC-ASSERT §3.3-01
                    self.assertTrue(self.id())
            """))
        self.catalog.write_text("3.3-01\tDefault is reply.\t默认回复\t!test_green !test_partial !test_skipped !test_missing #17\n"
                                "3.3-02\tInvalid value rejects.\t非法值\t!test_green #17 #42\n")
        runner = runpy.run_path(str(Path(__file__).with_name("check-rfc-assertions.py")))
        cases = runner["index"]["read_cases"](self.root)
        _, requirements = runner["index"]["read_requirements"](self.root, checked_tables={"3.3": "字段"})
        runner["index"]["reconcile"](cases, requirements)
        coverage = runpy.run_path(str(Path(__file__).resolve().parents[1] / "conformance/core-v0.4/rfc_coverage.py"))
        summary = StringIO()
        render = partial(coverage["report_issue_results"], summary, requirements, cases,
                         repo="https://example.test/r", source="https://example.test/r/blob/harness/suite")
        with redirect_stderr(StringIO()), self.assertRaisesRegex(ValueError, "assertion did not execute"):
            runner["run_witnesses"](self.root, cases, on_results=render)
        rows = [row.split("|") for row in summary.getvalue().splitlines() if row.startswith("| [#")]
        self.assertEqual([row[2].strip() for row in rows], ["1/4", "1/1"])
        self.assertTrue(all(row[3].count("[`test_green`]") == 1 for row in rows))
        self.assertIn("/issues/17)", rows[0][1])
        self.assertIn(f"/suite/tests/{source.name}#L", rows[0][3])
        self.assertTrue(all(f"[`test_{name}`]" in rows[0][4] for name in ("partial", "skipped", "missing")))
        self.assertEqual(rows[1][4].strip(), "—")
        self.assertEqual(rows[0][5].strip(), "written &#124; one &lt;two&gt;")
        self.assertEqual(rows[1][5].strip(), "—")
        with self.assertRaisesRegex(ValueError, "issue #99 has no matching RFC requirement link"):
            green = next(key for key, case in cases.items() if case.name == "test_green")
            render({green}, observations={green: {99: "unlinked"}})

    def test_filtered_issue_report_counts_unselected_platform_cases_and_links_their_actual_files(self):
        coverage = runpy.run_path(str(Path(__file__).resolve().parents[1] / "conformance/core-v0.4/rfc_coverage.py"))
        reqs = {"shared": SimpleNamespace(refs=["#17"]), "other": SimpleNamespace(refs=["#18"])}
        cases = {}
        for prefix, requirement in (("", "shared"), ("linux/", "shared"), ("linux-static/", "other")):
            path = prefix + "tests/test_example.py"
            cases[path + "::test_example"] = SimpleNamespace(
                path=path, name="test_example", line=12, assertions={requirement: [14]})
        selected = {"tests/test_example.py::test_example"}
        for passed, count in ((selected, "1/2"), (set(), "0/2")):
            with self.subTest(passed=passed):
                summary = StringIO()
                coverage["report_issue_results"](summary, reqs, cases, passed, "repo", "source", selected=selected)
                row, = [r.split("|") for r in summary.getvalue().splitlines() if r.startswith("| [#")]
                self.assertIn("/issues/17)", row[1])
                self.assertEqual(row[2].strip(), count)
                self.assertIn("source/tests/test_example.py#L12", row[3] if passed else row[4])
                self.assertEqual((row[4] if passed else row[3]).strip(), "—")
                self.assertIn("source/linux/tests/test_example.py#L12", row[6])
                self.assertNotIn("issues/18", summary.getvalue())

    def test_local_helper_links_only_count_when_the_owning_test_executes_them(self):
        template = self.source.read_text().replace(
            '        # RFC-ASSERT §3.3-01\n'
            '        self.assertEqual(observed, "test_default")',
            '        def verify():\n'
            '            # RFC-ASSERT §3.3-01\n'
            '            self.assertEqual(observed, "test_default")\n'
            '        {invoke}',
        ).replace(
            '        self.assertTrue(True)',
            '        saved = getattr(type(self), "saved", None)\n'
            '        if saved is not None:\n'
            '            saved()\n'
            '        # RFC-ASSERT §3.3-02\n'
            '        self.assertTrue(self.id().endswith("test_invalid"))',
        )
        self.catalog.write_text(self.catalog.read_text().replace("\ttest_invalid", "\t!test_invalid"))
        self.source.unlink()
        runner = runpy.run_path(str(Path(__file__).with_name("check-rfc-assertions.py")))
        for name, invoke in (("local", "verify()"), ("escaped", "type(self).saved = verify")):
            with self.subTest(invoke=invoke):
                # Discovery caches modules by name, so each variant needs its own file name.
                source = self.root / "tests" / f"test_helper_{name}.py"
                source.write_text(template.replace("{invoke}", invoke))
                try:
                    build_index(self.root)
                    cases = runner["index"]["read_cases"](self.root)
                    with redirect_stderr(StringIO()) as output:
                        if name == "local":
                            runner["run_witnesses"](self.root, cases)
                        else:
                            with self.assertRaisesRegex(ValueError, "§3.3-01.*assertion did not execute"):
                                runner["run_witnesses"](self.root, cases)
                    self.assertIn("OK", output.getvalue())
                finally:
                    source.unlink()

    def test_runtime_table_anchors_are_source_scoped_and_cannot_disappear(self):
        runtime = self.root / "docs/RUNTIME.md"
        baseline = "## 2. Packaging\n| 组件 | 路径 |\n| --- | --- |\n| shell | private |\n"
        runtime.write_text(baseline)
        with self.catalog.open("a") as rows:
            rows.write("R2-01\t| shell | private |\t核对参考执行器的安装位置\t!test_default\n")
        annotated = self.source.read_text().replace("    def test_default", "    # RFC §R2-01 — 核对参考执行器。\n    def test_default")
        self.source.write_text(annotated.replace("RFC-ASSERT §3.3-01", "RFC-ASSERT §3.3-01, §R2-01"))
        index = runpy.run_path(str(Path(__file__).with_name("rfc-test-index.py")))
        read = partial(index["read_requirements"], self.root, checked_tables={},
                       runtime_path=runtime, runtime_tables={"R2": "组件"})
        _, requirements = read()
        core, layer_two = requirements["3.3-01"], requirements["R2-01"]
        self.assertNotEqual(core.document, layer_two.document)
        self.assertIn("docs/RUNTIME.md?plain=1#L4", layer_two.link("Runtime"))
        self.assertEqual(index["reconcile"](index["read_cases"](self.root), requirements), (3, 2))
        runtime.write_text(baseline + "| new component | private |\n")
        with self.assertRaisesRegex(ValueError, r"docs/RUNTIME.md:5.*needs executable test evidence"):
            read()
        runtime.write_text(baseline.replace("| private |", "| public |"))
        with self.assertRaisesRegex(ValueError, r"§R2-01 docs/RUNTIME.md excerpt.*0 matches"):
            read()

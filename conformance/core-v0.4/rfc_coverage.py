"""Report RFC line coverage and test results for issues linked to those requirements."""
from html import escape
import re


def report_issue_results(out, requirements, cases, verified, repo, source, *, selected=None, observations=None):
    if selected is None:
        selected = set(cases)
    by_issue = {}
    for key, case in cases.items():
        for requirement in case.assertions:
            for ref in requirements[requirement].refs:
                if ref.startswith("#"):
                    by_issue.setdefault(int(ref[1:]), set()).add(key)
    notes = {}
    for key, observed in (observations or {}).items():
        for number, result in observed.items():
            if key not in by_issue.get(number, ()):
                raise ValueError(f"{key}: observation for issue #{number} has no matching RFC requirement link")
            if key in verified:
                notes[key, number] = escape(" ".join(result.splitlines())).replace("|", "&#124;")
    if not any(keys & selected for keys in by_issue.values()):
        return
    print("\n### Issue 对应的测试结果\n", file=out)
    print("分母包括三个清单中关联同一 issue 的所有用例。本次作业选中的用例须全部子测试通过且每条标记断言均已执行，才计入分子。\n", file=out)
    print("| Issue | 本次通过 / 全部关联 | 通过 | 本次未验证通过 | 原报告场景的实测结果 | 本次未选 |\n"
          "| --- | --- | --- | --- | --- | --- |", file=out)
    for number, keys in sorted(by_issue.items()):
        if keys.isdisjoint(selected):
            continue
        passed, outstanding, outcomes, other = [], [], [], []
        for key in sorted(keys):
            case = cases[key]
            link = f"[`{case.name}`]({source}/{case.path}#L{case.line})"
            if key not in selected:
                other.append(link)
                continue
            group = passed if key in verified else outstanding
            group.append(link)
            if (key, number) in notes:
                outcomes.append(notes[key, number])
        print(f"| [#{number}]({repo}/issues/{number}) | {len(passed)}/{len(keys)} "
              f"| {', '.join(passed) or '—'} | {', '.join(outstanding) or '—'} | {'<br>'.join(outcomes) or '—'} "
              f"| {', '.join(other) or '—'} |", file=out)


# These standalone explanatory lines introduce terminology, a list or an example.
# Match their full source text within the stated section. Changes need a fresh review.
DESCRIPTIVE_LINES = {
    "RFC.md": {
        ("1.1", "本文档中的关键词 **必须（MUST）**、**严禁（MUST NOT）**、**应当（SHOULD）**、"
                 "**可以（MAY）** 均按 RFC 2119 解释。凡标注“必须/严禁”的条款，参考实现与第三方兼容实现均不得偏离。"),
        ("3.1", "核心 CLI 选项（优先级最高）："),
        ("3.2", "示例："),
        ("3.4", "标准环境变量映射："),
    },
}


def body_lines(lines):
    """Index prose, list items and table data rows in numbered sections, excluding fenced examples."""
    sections = {}
    section = None
    fence = None
    for n, raw in enumerate(lines, 1):
        line = raw.strip()
        if fence:
            if re.fullmatch(re.escape(fence[0]) + "{" + str(len(fence)) + ",}", line):
                fence = None
            continue
        if match := re.match(r"^(`{3,}|~{3,})", line):
            fence = match[1]
            continue
        if line.startswith("#"):
            if match := re.match(r"^#{2,4} (\d+(?:\.\d+)*)(?:\.\s|\s)", line):
                section = match[1]
                if section in sections:
                    raise ValueError(f"duplicate numbered section §{section} at line {n}")
                sections[section] = []
            elif line.startswith("## "):
                section = None
            continue
        if not section or not line or line == "---":
            continue
        if line.startswith("|"):
            if re.fullmatch(r"[ |:\-]+", line):
                continue
            if n < len(lines) and re.fullmatch(r"[ |:\-]+", lines[n].strip()) and "|" in lines[n]:
                continue
        sections[section].append(n)
    if fence is not None:
        raise ValueError("unterminated fenced example")
    return {key: value for key, value in sections.items() if value}


def evidence_by_source_line(spec, requirements):
    # Use LF byte boundaries to agree with the catalog anchors and GitHub line numbers.
    source = spec.read_bytes().decode("utf-8").split("\n")
    linked = {req.line for req in requirements.values() if req.document.name == spec.name
              and req.excerpt == source[req.line - 1].strip() and any(ref.startswith("!") for ref in req.refs)}
    for section, lines in body_lines(source).items():
        for line in lines:
            excerpt = source[line - 1].strip()
            descriptive = (section, excerpt) in DESCRIPTIVE_LINES.get(spec.name, ())
            yield section, line, excerpt, line in linked, descriptive


def check_body_witnesses(spec, requirements):
    prefix = "R" if spec.name == "RUNTIME.md" else ""
    for section, line, excerpt, linked, descriptive in evidence_by_source_line(spec, requirements):
        if not linked and not descriptive:
            raise ValueError(f"docs/{spec.name}:{line} §{prefix}{section}: needs a full-line executable witness: {excerpt}")


def report_inventory(spec, requirements, out, spec_url=None):
    sections = {}
    for section, line, _, executable, descriptive in evidence_by_source_line(spec, requirements):
        sections.setdefault(section, []).append((line, executable, descriptive))
    print(f"### {spec.stem} 正文逐行索引\n", file=out)
    print("数字为已有完整断言锚点的原文行数及正文总行数。一行可能含多项义务。"
          "说明行只包括术语和栏目引导。\n", file=out)
    print("| 小节 | 已关联行 / 正文行 | 待核对行 | 说明行 |\n| --- | --- | --- | --- |", file=out)
    for section, entries in sections.items():
        pending = [n for n, linked, descriptive in entries if not linked and not descriptive]
        notes = [n for n, _, descriptive in entries if descriptive]
        refs = [", ".join(f"[{n}]({spec_url}#L{n})" if spec_url else str(n) for n in lines) or "—"
                for lines in (pending, notes)]
        count = sum(linked for _, linked, _ in entries)
        print(f"| §{section} | {count} / {len(entries)} | {refs[0]} | {refs[1]} |", file=out)

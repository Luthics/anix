"""Inventory RFC body lines independently from the hand-maintained test catalog."""
import re


def body_lines(spec):
    """Index prose, list items and table data rows in numbered sections, excluding fenced examples."""
    sections = {}
    section = None
    fence = None
    lines = spec.read_text(encoding="utf-8").splitlines()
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
    return {key: value for key, value in sections.items() if value}


def report_inventory(spec, requirements, out, spec_url=None):
    sections = body_lines(spec)
    linked = {req.line for req in requirements.values() if req.document.name == spec.name and any(ref.startswith("!") for ref in req.refs)}
    print(f"### {spec.stem} 正文逐行索引\n", file=out)
    print("数字为已有断言锚点的原文行数及正文总行数。一行可能含多项义务。"
          "待核对列包含尚无直接断言锚点的正文、列表或表格行，含说明性文字。\n", file=out)
    print("| 小节 | 已关联行 / 正文行 | 待核对行 |\n| --- | --- | --- |", file=out)
    for section, lines in sections.items():
        pending = [n for n in lines if n not in linked]
        refs = ", ".join(f"[{n}]({spec_url}#L{n})" if spec_url else str(n) for n in pending)
        print(f"| §{section} | {len(lines) - len(pending)} / {len(lines)} | {refs or '—'} |", file=out)

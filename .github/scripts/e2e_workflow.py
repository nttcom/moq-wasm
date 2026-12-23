"""Shared parser for .github/workflows/e2e.yml."""

from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github/workflows/e2e.yml"


def workflow_lines(workflow=WORKFLOW):
    return workflow.read_text(encoding="utf-8").splitlines()


def case_blocks():
    lines = workflow_lines()
    blocks = []
    index = 0
    while index < len(lines):
        if lines[index].strip() != 'case "$path" in':
            index += 1
            continue
        patterns_line = lines[index + 1].strip()
        if not patterns_line.endswith(")"):
            index += 2
            continue
        patterns = patterns_line[:-1].split("|")
        start = index
        body = []
        index += 2
        while index < len(lines) and lines[index].strip() != "esac":
            body.append(lines[index].strip())
            index += 1
        blocks.append((patterns, body, start))
        index += 1
    return blocks

"""Parses the changes job of e2e.yml."""

import re
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github/workflows/e2e.yml"


def workflow_lines():
    return WORKFLOW.read_text(encoding="utf-8").splitlines()


def case_blocks():
    """Patterns and statements of each branch of a `case "$path"`."""
    blocks = []
    in_case = False
    for line in workflow_lines():
        line = line.strip()
        if line == 'case "$path" in':
            in_case, opens_branch = True, True
        elif line == "esac":
            in_case = False
        elif in_case:
            if opens_branch:
                patterns, _, line = line.partition(")")
                blocks.append((patterns.split("|"), []))
            blocks[-1][1].append(line.strip())
            opens_branch = line.endswith(";;")
    return blocks


def suite_patterns():
    """Maps each browser suite to the path patterns that select it."""
    patterns = {}
    for block_patterns, body in case_blocks():
        for statement in body:
            match = re.fullmatch(r"([a-z_]+)=true", statement.removesuffix(";;").strip())
            if match:
                patterns.setdefault(match.group(1), []).extend(block_patterns)
    return patterns

#!/usr/bin/env python3
"""Fail when the working tree breaks a repo rule more often than BASE does.

Usage: check-repo-rules.py BASE

Compares the files that differ from BASE, so violations BASE already has are not reported.
Rules: fixed waits in Python tests.

A line may break a rule on purpose when it, or the line above, carries a comment
`rule-exception: <reason>; until YYYY-MM-DD; approved by <name>`.
An exception fails the check once its date has passed, wherever it is.
"""

import ast
import datetime
import re
import subprocess
import sys
from collections import Counter
from typing import NamedTuple

EXCEPTION = re.compile(r"(?:#|//) rule-exception: \S.*; until (\d{4}-\d\d-\d\d); approved by \S")


class Violation(NamedTuple):
    line: int
    # What makes two violations the same one after the code around them moved.
    key: str
    advice: str


def git(*arguments):
    return subprocess.run(["git", *arguments], check=True, capture_output=True, text=True).stdout


def is_python_test(path):
    return path.endswith(".py") and "/tests/" in path


def fixed_waits(source):
    """Sleeps a Python test relies on to have been long enough.

    Skips sleep(0), a sleep polling in `while <condition>`, and tests on the virtual clock.
    """

    def visit(node, exempt):
        if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
            names = [argument.arg for argument in node.args.args]
            exempt = exempt or any(name.startswith("virtual_") and name.endswith("clock") for name in names)
        if isinstance(node, ast.While) and not isinstance(node.test, ast.Constant):
            exempt = True
        if isinstance(node, ast.Call) and not exempt and node.args:
            call = ast.unparse(node)
            zero = isinstance(node.args[0], ast.Constant) and node.args[0].value == 0
            if not zero and ast.unparse(node.func) in ("asyncio.sleep", "time.sleep"):
                yield Violation(node.lineno, call, f"{call} fails under load: {WAIT_ADVICE}")
        for child in ast.iter_child_nodes(node):
            yield from visit(child, exempt)

    return list(visit(ast.parse(source), False))


WAIT_ADVICE = "await the event itself, or take the `virtual_clock` fixture (sdk/python/tests/conftest.py)"

RULES = [(is_python_test, fixed_waits)]


def violations(path, source):
    lines = source.splitlines()
    for applies, check in RULES:
        if applies(path):
            for violation in check(source):
                if not any(EXCEPTION.search(line) for line in lines[max(0, violation.line - 2) : violation.line]):
                    yield violation


def read(path):
    try:
        with open(path, encoding="utf-8") as file:
            return file.read()
    except FileNotFoundError:
        return ""


def added_lines(base, path):
    """Line numbers of `path` that the working tree adds to `base`."""
    added = set()
    diff = git("diff", "--unified=0", "--no-renames", base, "--", path)
    for start, count in re.findall(r"^@@ -\S+ \+(\d+)(?:,(\d+))? @@", diff, re.M):
        added.update(range(int(start), int(start) + int(count or 1)))
    return added


def added_violations(base):
    """Violations on added lines whose key is more frequent in the working tree than in `base`."""
    tracked = git("diff", "--name-only", "--no-renames", base).splitlines()
    untracked = git("ls-files", "--others", "--exclude-standard").splitlines()
    in_base = set(git("ls-tree", "-r", "--name-only", base).splitlines())
    before, after, found = Counter(), Counter(), []
    for path in [*tracked, *untracked]:
        if not any(applies(path) for applies, _ in RULES):
            continue
        if path in in_base:
            before.update(violation.key for violation in violations(path, git("show", f"{base}:{path}")))
        added = None if path in untracked else added_lines(base, path)
        for violation in violations(path, read(path)):
            after[violation.key] += 1
            if added is None or violation.line in added:
                found.append((path, violation))
    return [(path, violation) for path, violation in found if after[violation.key] > before[violation.key]]


def expired_exceptions():
    today = datetime.date.today().isoformat()
    grep = subprocess.run(["git", "grep", "-n", "rule-exception: ", "--", "*.py", "*.rs"], capture_output=True, text=True)
    for hit in grep.stdout.splitlines():
        match = EXCEPTION.search(hit)
        if match and match[1] < today:
            path, line, _ = hit.split(":", 2)
            yield path, Violation(int(line), "", f"this rule-exception ended on {match[1]}: fix the line")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    failures = [*added_violations(sys.argv[1]), *expired_exceptions()]
    for path, violation in failures:
        print(f"{path}:{violation.line}: {violation.advice}")
    if failures:
        sys.exit(1)


if __name__ == "__main__":
    main()

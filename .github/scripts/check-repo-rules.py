#!/usr/bin/env python3
"""Fail when the working tree breaks a repo rule more often than BASE does.

Usage: check-repo-rules.py BASE

Compares the files that differ from BASE, so violations BASE already has are not reported.
Rules: fixed waits in Python tests; names outside .agents/rules/log-fields.md and values inside the
message in INFO and above logs and spans of crates/, services/, and sdk/.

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

LOG_FIELDS = ".agents/rules/log-fields.md"
LOG_CALL = re.compile(r"\b(?:(?:info|warn|error)(?:_span)?!|instrument)\s*\(")
STRING = re.compile(r'r(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"', re.S)
# Strings and character literals first, so a `//` inside one is not taken for a comment.
COMMENT = re.compile(rf"({STRING.pattern}|'(?:\\.|[^'\\])')|//[^\n]*", re.S)


def is_production_rust(path):
    return path.endswith(".rs") and path.startswith(("crates/", "services/", "sdk/"))


def arguments(source, start):
    """Splits the argument list that opens just before `start` at its top-level commas."""
    parts, depth, begin, at = [], 0, start, start
    while at < len(source):
        if string := STRING.match(source, at):
            at = string.end()
            continue
        # A quote character is the only literal that would unbalance the scan.
        if source.startswith("'\"'", at):
            at += 3
            continue
        character = source[at]
        if character in "([{":
            depth += 1
        elif character in ")]}":
            if depth == 0:
                break
            depth -= 1
        elif character == "," and depth == 0:
            parts.append(source[begin:at].strip())
            begin = at + 1
        at += 1
    return [part for part in [*parts, source[begin:at].strip()] if part]


def log_fields(source):
    """Fields and messages of INFO and above events and spans that break AGENTS.md §7."""
    vocabulary = set()
    for row in read(LOG_FIELDS).splitlines():
        if row.startswith("| `"):
            vocabulary.update(re.findall(r"`([^`]+)`", row.split("|")[1]))
    source = COMMENT.sub(lambda match: match[1] or " " * len(match[0]), source)

    found = []
    for call in LOG_CALL.finditer(source):
        line = source.count("\n", 0, call.start()) + 1
        parts = arguments(source, call.end())
        is_span = not call[0].startswith(("info!", "warn!", "error!"))
        if call[0].startswith("instrument"):
            if any(re.fullmatch(r'level = "(debug|trace)"', part) for part in parts):
                continue
            fields = next((part for part in parts if part.startswith("fields(")), None)
            parts = arguments(fields, len("fields(")) if fields else []
        for part in parts:
            if STRING.match(part):
                # A span's name comes before its fields; an event's message after them.
                if is_span:
                    continue
                if re.search(r"(?<!\{)\{(?!\{)", part):
                    found.append(Violation(line, f"message {part}", f"{part} holds a value: log it as a field"))
                break
            if re.match(r"(target|parent|name):", part):
                continue
            field = re.match(r"[%?]?([\w.]+)", part)
            if field and field[1] not in vocabulary:
                advice = f"log field `{field[1]}` is not in {LOG_FIELDS}: use its name for this value, or add a row"
                found.append(Violation(line, f"field {field[1]}", advice))
    return found


RULES = [(is_python_test, fixed_waits), (is_production_rust, log_fields)]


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

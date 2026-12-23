#!/usr/bin/env python3
"""Fail when the working tree breaks a repo rule more often than BASE does.

Usage: check-repo-rules.py BASE

Compares the files that differ from BASE, so violations BASE already has are not reported.
Rules: fixed waits in Python tests, Rust test code, and browser E2E tests; names outside
.agents/rules/log-fields.md and values inside the message in INFO and above logs and spans of
crates/, services/, and sdk/.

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


def fixed_waits(_path, source):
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
RUST_WAIT_ADVICE = (
    "await the event itself, poll in a `while`/`loop`, or run on a paused clock "
    "(`#[tokio::test(start_paused = true)]` or `tokio::time::pause()`); helpers such as "
    "`next_event` and `within` (crates/moqt/src/modules/test_support.rs) wait for events"
)
BROWSER_WAIT_ADVICE = (
    "wait for the condition with Playwright `expect.poll(...)` or a helper such as "
    "`expectVideoDecoded` (tests/browser-e2e/live-viewer-e2e-arrange.ts), "
    "`expectCatalogStatus`/`expectVideoPlaying` (tests/browser-e2e/meeting-e2e-arrange.ts), "
    "or `expectPlayerStatus` (tests/browser-e2e/player-status-e2e-arrange.ts)"
)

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


def log_fields(_path, source):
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


def mask(source, pattern):
    """Blanks matches while keeping line breaks and character positions."""

    def blank(match):
        return "".join("\n" if character == "\n" else " " for character in match[0])

    return pattern.sub(blank, source)


RUST_LITERAL_OR_COMMENT = re.compile(
    rf"({STRING.pattern}|'(?:\\.|[^'\\])')|//[^\n]*|/\*.*?\*/", re.S
)
SLEEP_CALL = re.compile(r"(?<![\w:.])(?:(?:tokio::time|std::time|std::thread|thread|time)::sleep|sleep)\s*\(")
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
FUNCTION = re.compile(
    r"\b(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+\w+"
)
POLLING_BLOCK = re.compile(r"\b(?:while|loop)\b")


def rust_test_file(path):
    return bool(re.search(r"(?:^|[/_])(?:tests|test_support)(?:/|\.rs$)", path))


def rust_braces(masked):
    pairs, polling, stack, last_boundary = {}, [], [], 0
    for index, character in enumerate(masked):
        if character == "{":
            is_polling = bool(POLLING_BLOCK.search(masked[last_boundary:index]))
            stack.append((index, is_polling))
            last_boundary = index + 1
        elif character == "}":
            if stack:
                opening, is_polling = stack.pop()
                pairs[opening] = index
                if is_polling:
                    polling.append((opening, index))
            last_boundary = index + 1
        elif character == ";":
            last_boundary = index + 1
    return pairs, polling


def rust_cfg_test_ranges(masked, brace_pairs):
    ranges = []
    for attribute in CFG_TEST.finditer(masked):
        declaration = re.match(
            r"(?:\s*#\[[^\]]*\])*\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{",
            masked[attribute.end() :],
        )
        if declaration:
            opening = attribute.end() + declaration.end() - 1
            if opening in brace_pairs:
                ranges.append((attribute.start(), brace_pairs[opening]))
    return ranges


def rust_call_end(masked, start):
    depth, index = 0, start
    while index < len(masked):
        if masked[index] == "(":
            depth += 1
        elif masked[index] == ")":
            depth -= 1
            if depth == 0:
                break
        index += 1
    return index + 1


def rust_functions(masked, brace_pairs):
    functions = []
    for match in FUNCTION.finditer(masked):
        opening = masked.find("{", match.end())
        semicolon = masked.find(";", match.end())
        if opening == -1 or (semicolon != -1 and semicolon < opening) or opening not in brace_pairs:
            continue
        start = match.start()
        while True:
            prefix = masked[:start].rstrip()
            if not prefix.endswith("]"):
                break
            depth, index = 0, len(prefix) - 1
            while index >= 0:
                if prefix[index] == "]":
                    depth += 1
                elif prefix[index] == "[":
                    depth -= 1
                    if depth == 0:
                        break
                index -= 1
            if index > 0 and prefix[index - 1] == "#":
                start = index - 1
            else:
                break
        functions.append((start, brace_pairs[opening]))
    return functions


def rust_paused(masked, functions):
    """Functions that pause time themselves or call a helper that does."""
    paused, helpers = set(), set()
    for match in re.finditer(r"\bstart_paused\b|\btime::pause\s*\(", masked):
        enclosing = [index for index, (start, end) in enumerate(functions) if start <= match.start() <= end]
        if not enclosing:
            continue
        index = min(enclosing, key=lambda i: functions[i][1] - functions[i][0])
        paused.add(index)
        attributes = masked[functions[index][0] : functions[index][1]]
        if not re.search(r"#\[[^\]]*\btest\b", attributes):
            helpers.add(re.search(r"\bfn\s+(\w+)", attributes)[1])
    if helpers:
        call = re.compile(rf"(?<!fn )\b(?:{'|'.join(helpers)})\s*\(")
        paused.update(index for index, (start, end) in enumerate(functions) if call.search(masked, start, end))
    return paused


def rust_fixed_waits(path, source):
    masked = mask(source, RUST_LITERAL_OR_COMMENT)
    brace_pairs, polling = rust_braces(masked)
    functions = rust_functions(masked, brace_pairs)
    paused = rust_paused(masked, functions)
    test_ranges = [(0, len(masked))] if rust_test_file(path) else rust_cfg_test_ranges(masked, brace_pairs)
    found = []
    for call in SLEEP_CALL.finditer(masked):
        if re.search(r"\bfn\s+$", masked[: call.start()]):
            continue
        if not any(start <= call.start() <= end for start, end in test_ranges):
            continue
        if any(start < call.start() < end for start, end in polling):
            continue
        enclosing = [index for index, (start, end) in enumerate(functions) if start <= call.start() <= end]
        if enclosing and min(enclosing, key=lambda i: functions[i][1] - functions[i][0]) in paused:
            continue
        end = rust_call_end(masked, call.start())
        # `_ = sleep(..) => ..` is the timeout arm of a `select!`.
        if re.match(r"\s*=>", masked[end:]):
            continue
        text = re.sub(r"\s+", " ", source[call.start() : end])
        line = source.count("\n", 0, call.start()) + 1
        found.append(Violation(line, text, f"{text} fails under load: {RUST_WAIT_ADVICE}"))
    return found


JS_LITERAL_OR_COMMENT = re.compile(
    r"(`(?:\\.|[^`\\])*`|'(?:\\.|[^'\\\n])*'|\"(?:\\.|[^\"\\\n])*\")|//[^\n]*|/\*.*?\*/",
    re.S,
)
WAIT_FOR_TIMEOUT = re.compile(r"\bwaitForTimeout\s*\(")


def is_browser_test(path):
    return path.startswith("tests/browser-e2e/") and path.endswith((".ts", ".mjs"))


def browser_fixed_waits(path, source):
    masked = mask(source, JS_LITERAL_OR_COMMENT)
    found = []
    for match in WAIT_FOR_TIMEOUT.finditer(masked):
        line = source.count("\n", 0, match.start()) + 1
        found.append(Violation(line, "waitForTimeout", f"waitForTimeout fails under load: {BROWSER_WAIT_ADVICE}"))
    return found


RULES = [
    (is_python_test, fixed_waits),
    (lambda path: path.endswith(".rs"), rust_fixed_waits),
    (is_production_rust, log_fields),
    (is_browser_test, browser_fixed_waits),
]


def violations(path, source):
    lines = source.splitlines()
    for applies, check in RULES:
        if applies(path):
            for violation in check(path, source):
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
    grep = subprocess.run(
        ["git", "grep", "-n", "rule-exception: ", "--", "*.py", "*.rs", "*.ts", "*.mjs"], capture_output=True, text=True
    )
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

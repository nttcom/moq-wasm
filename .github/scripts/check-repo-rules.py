#!/usr/bin/env python3
"""Fail when the working tree breaks a repo rule more often than BASE does.

Usage: check-repo-rules.py BASE

Compares the files that differ from BASE, so violations BASE already has are not reported.
Rules:
- Python tests, Rust test code, and browser E2E tests do not wait for a fixed time.
- INFO and above logs and spans of crates/, services/, and sdk/ use the names of
  .agents/rules/log-fields.md and keep values out of the message.
- ERROR logs of production code there carry a field that names what they are about.
- Python tests and Rust test code do not probe for a free port that a server binds later.
- A function whose body has 7 lines or more is not a copy of one in another file.

A line may break a rule on purpose when it, or the line above, carries a comment
`rule-exception: <reason>; until YYYY-MM-DD; approved by <name>`.
An exception fails the check once its date has passed, wherever it is.
"""

import ast
import datetime
import io
import re
import subprocess
import sys
import tarfile
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from functools import cache
from typing import NamedTuple

SOURCES = ("*.rs", "*.ts", "*.tsx", "*.mjs", "*.py")
EXCEPTION = re.compile(r"(?:#|//) rule-exception: \S.*; until (\d{4}-\d\d-\d\d); approved by \S")


class Violation(NamedTuple):
    line: int
    # What makes two violations the same one after the code around them moved.
    key: str
    advice: str


def git(*arguments):
    # Not every source file is text: a .ts file can be a video.
    return subprocess.run(["git", *arguments], check=True, capture_output=True, text=True, errors="replace").stdout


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


def python_port_probes(_path, source):
    """Ports returned out of the `with` block whose socket held them."""
    found = []
    for block in ast.walk(ast.parse(source)):
        for item in block.items if isinstance(block, ast.With) else ():
            socket = item.optional_vars and ast.unparse(item.optional_vars)
            opened = ast.unparse(item.context_expr).startswith("socket.socket(")
            if not (socket and opened and re.search(rf"\b{socket}\.bind\(\(.*, 0\)\)", ast.unparse(block))):
                continue
            port = f"{socket}.getsockname()[1]"
            for node in ast.walk(block):
                if isinstance(node, ast.Return) and node.value and port in ast.unparse(node.value):
                    found.append(Violation(node.lineno, port, f"{port} {PORT_ADVICE}"))
    return found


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
    "or `expectPlayerStatus` (tests/browser-e2e/player-status-e2e-arrange.ts); a duration that is itself "
    "the test's input, such as the seconds to record, needs a `rule-exception` (AGENTS.md §9)"
)

ENTITY_ADVICE = (
    "has no field that names what it is about: OTLP logs do not inherit span fields, so add its ID, "
    "such as `session_id`, `recording_id`, `call_id`, or `url.path`"
)

PORT_ADVICE = (
    "gives the port up before the server binds it, so another test can take it: "
    "pass port 0 to the server and read the bound port back"
)

# Fields that tell what went wrong, not what it went wrong with.
ERROR_DETAILS = {"error", "error_code", "error_reason"}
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


def log_fields(path, source):
    """Fields and messages of INFO and above events and spans that break AGENTS.md §7."""
    vocabulary = set()
    for row in read(LOG_FIELDS).splitlines():
        if row.startswith("| `"):
            vocabulary.update(re.findall(r"`([^`]+)`", row.split("|")[1]))
    masked = mask(source, RUST_LITERAL_OR_COMMENT)
    source = COMMENT.sub(lambda match: match[1] or " " * len(match[0]), source)

    found = []
    for call in LOG_CALL.finditer(source):
        if masked[call.start()] == " ":  # In a string or a block comment.
            continue
        line = source.count("\n", 0, call.start()) + 1
        parts = arguments(source, call.end())
        is_span = not call[0].startswith(("info!", "warn!", "error!"))
        if call[0].startswith("instrument"):
            if any(re.fullmatch(r'level = "(debug|trace)"', part) for part in parts):
                continue
            fields = next((part for part in parts if part.startswith("fields(")), None)
            parts = arguments(fields, len("fields(")) if fields else []
        names, message = set(), ""
        for part in parts:
            if STRING.match(part):
                # A span's name comes before its fields; an event's message after them.
                if is_span:
                    continue
                if re.search(r"(?<!\{)\{(?!\{)", part):
                    found.append(Violation(line, f"message {part}", f"{part} holds a value: log it as a field"))
                message = part
                break
            if re.match(r"(target|parent|name):", part):
                continue
            field = re.match(r"[%?]?([\w.]+)", part)
            if field:
                names.add(field[1])
            if field and field[1] not in vocabulary:
                advice = f"log field `{field[1]}` is not in {LOG_FIELDS}: use its name for this value, or add a row"
                found.append(Violation(line, f"field {field[1]}", advice))
        if call[0].startswith("error!") and names <= ERROR_DETAILS and not in_rust_test(path, masked, call.start()):
            found.append(Violation(line, f"entity {message}", f"ERROR log {message} {ENTITY_ADVICE}"))
    return found


@cache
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


@cache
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


@cache
def rust_cfg_test_ranges(masked):
    brace_pairs, _ = rust_braces(masked)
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


def in_rust_test(path, masked, position):
    return rust_test_file(path) or any(start <= position <= end for start, end in rust_cfg_test_ranges(masked))


def closing_end(masked, start, brackets="()"):
    """Index after the bracket that closes the first one opened from `start` on."""
    depth, index = 0, start
    while index < len(masked):
        if masked[index] == brackets[0]:
            depth += 1
        elif masked[index] == brackets[1]:
            depth -= 1
            if depth == 0:
                break
        index += 1
    return index + 1


def body_opening(masked, start):
    """The `{` that opens the body of the signature at `start`, or None for a declaration without one."""
    depth = 0
    for token in re.compile(r"[\[\]{;]").finditer(masked, start):
        if token[0] == "[":
            depth += 1
        elif token[0] == "]":
            depth -= 1
        elif depth == 0:  # The `;` of an array type such as `[u8; 4]` is inside brackets.
            return token.start() if token[0] == "{" else None
    return None


def rust_functions(masked, brace_pairs):
    functions = []
    for match in FUNCTION.finditer(masked):
        opening = body_opening(masked, match.end())
        if opening not in brace_pairs:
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
    found = []
    for call in SLEEP_CALL.finditer(masked):
        if re.search(r"\bfn\s+$", masked[: call.start()]):
            continue
        if not in_rust_test(path, masked, call.start()):
            continue
        if any(start < call.start() < end for start, end in polling):
            continue
        enclosing = [index for index, (start, end) in enumerate(functions) if start <= call.start() <= end]
        if enclosing and min(enclosing, key=lambda i: functions[i][1] - functions[i][0]) in paused:
            continue
        end = closing_end(masked, call.start())
        # `_ = sleep(..) => ..` is the timeout arm of a `select!`.
        if re.match(r"\s*=>", masked[end:]):
            continue
        text = re.sub(r"\s+", " ", source[call.start() : end])
        line = source.count("\n", 0, call.start()) + 1
        found.append(Violation(line, text, f"{text} fails under load: {RUST_WAIT_ADVICE}"))
    return found


UNWRAPPED = r"(?:\s*\.await\b|\s*\?|\s*\.(?:unwrap|expect)\([^()]*\))*"
PORT_OF_TEMPORARY = re.compile(rf"{UNWRAPPED}\s*\.local_addr\(\){UNWRAPPED}\s*\.port\(\)")


def rust_port_probes(path, source):
    """Ports of a socket that is bound to port 0 and dropped in one expression."""
    masked = mask(source, RUST_LITERAL_OR_COMMENT)
    found = []
    for call in re.finditer(r"[\w:]*\bbind\(", masked):
        end = closing_end(masked, call.start())
        port = PORT_OF_TEMPORARY.match(masked, end)
        if port and re.search(r':0"|,\s*0\s*\)', source[call.end() : end]) and in_rust_test(path, masked, call.start()):
            text = re.sub(r"\s*\n\s*", "", source[call.start() : port.end()])
            found.append(Violation(source.count("\n", 0, call.start()) + 1, text, f"{text} {PORT_ADVICE}"))
    return found


JS_LITERAL_OR_COMMENT = re.compile(
    r"(`(?:\\.|[^`\\])*`|'(?:\\.|[^'\\\n])*'|\"(?:\\.|[^\"\\\n])*\")|//[^\n]*|/\*.*?\*/",
    re.S,
)
WAIT_FOR_TIMEOUT = re.compile(r"\bwaitForTimeout\s*\(")
TIMERS_PROMISES = re.compile(
    r"""import\s*\{[^}]*\bsetTimeout\b(?:\s+as\s+(\w+))?[^}]*\}\s*from\s*["'](?:node:)?timers/promises["']"""
)
# The callback hands its own resolver to the timer.
TIMER_PROMISE = re.compile(
    r"\bnew\s+Promise\b[^(]*\(\s*\(?\s*(\w+)\s*(?:,\s*\w+\s*)?\)?\s*=>\s*\{?\s*(?=setTimeout\s*\(\s*\1\s*,)"
)
CALLBACK_END = re.compile(r"\s*;?\s*\}?\s*\)")
RACE = re.compile(r"\bPromise\s*\.\s*race\s*(?:<[^()]*>\s*)?\(")
# `const sleep = (ms) =>` and `function sleep(ms) { return` in front of a timer promise. Not an exported one,
# whose calls are in other files, or one with a default delay, whose calls do not show it.
SLEEP_HELPER = re.compile(
    r"(?:^|[;\n])[ \t]*(?:async\s+)?(?:function\s+(\w+)|const\s+(\w+)\s*=\s*(?:async\s*)?)\s*"
    r"\(\s*(\w+)[^()=]*\)[^(){};]*(?:=>\s*\{?|\{)\s*(?:return|await)?\s*$"
)
JS_LOOP = re.compile(r"(?<![\w$.])(?:while|for|do)\b")
JS_LOOP_BODY = re.compile(r"\s*(\{)|[^\n]*")


def is_browser_test(path):
    return path.startswith("tests/browser-e2e/") and path.endswith((".ts", ".mjs"))


def js_loop_bodies(masked):
    """Ranges of loop bodies: a block, or the rest of the line."""
    for loop in JS_LOOP.finditer(masked):
        start = loop.end() if loop[0] == "do" else closing_end(masked, loop.end())
        body = JS_LOOP_BODY.match(masked, start)
        yield start, closing_end(masked, start, "{}") if body[1] else body.end()


def js_calls(masked, name):
    """Start, end, and first argument of each call of `name`."""
    for call in re.finditer(rf"(?<![\w$.])(?<!function ){name}\s*\(", masked):
        yield call.start(), closing_end(masked, call.start()), arguments(masked, call.end())[:1]


def js_sleeps(source, masked):
    """Start, end, and delay of each `setTimeout` that resolves a promise and does nothing else."""
    for timers in TIMERS_PROMISES.finditer(source):
        yield from js_calls(masked, timers[1] or "setTimeout")
    for promise in TIMER_PROMISE.finditer(masked):
        # More code in the callback races the timer against something else.
        if not CALLBACK_END.match(masked, closing_end(masked, promise.end())):
            continue
        delay = arguments(masked, masked.index("(", promise.end()) + 1)[1:2]
        helper = SLEEP_HELPER.search(masked, max(0, promise.start() - 200), promise.start())
        if helper and delay == [helper[3]]:
            yield from js_calls(masked, helper[1] or helper[2])
        else:
            yield promise.start(), closing_end(masked, promise.start()), delay


def browser_fixed_waits(_path, source):
    """Sleeps a browser test relies on to have been long enough.

    Skips a delay of 0, a sleep polling in a loop, and the timeout of a `Promise.race`.
    """
    masked = mask(source, JS_LITERAL_OR_COMMENT)
    exempt = [*js_loop_bodies(masked)]
    exempt += [(race.start(), closing_end(masked, race.start())) for race in RACE.finditer(masked)]
    waits = [(match.start(), "waitForTimeout") for match in WAIT_FOR_TIMEOUT.finditer(masked)]
    for start, end, delay in js_sleeps(source, masked):
        if delay not in ([], ["0"]) and not any(begin <= start < stop for begin, stop in exempt):
            waits.append((start, re.sub(r"\s+", " ", source[start:end])))
    return [
        Violation(source.count("\n", 0, start) + 1, key, f"{key} fails under load: {BROWSER_WAIT_ADVICE}")
        for start, key in waits
    ]


GENERATED = re.compile(r"@generated|do not edit|auto-?generated", re.I)
FUNCTION_LINE = re.compile(
    r"\s*(?:(?:pub(?:\([^)]*\))?|export|default|async|const|unsafe)\s+)*"
    r"(?:(?:fn|function\*?|def)\s+(\w+)|const\s+(\w+)\s*=\s*(?:async\s*)?\((?:.*=>\s*\{)?$)"
)
# A line as far left as the function's own that still belongs to its signature.
SIGNATURE_LINE = re.compile(r"\s*(?:[)\]>{]|\}.*\{$|where\b)")
COPY_LINES = 7


def parsed(source):
    try:
        return ast.parse(source)
    except SyntaxError:
        return ast.Module([], [])


def functions(path, source, shortest=COPY_LINES):
    """Line, name, and body of each function of `shortest` lines or more, read from the indentation that formatters give it."""
    if GENERATED.search(source, 0, 500):
        return
    lines = source.splitlines()
    if path.endswith(".py"):
        for node in ast.walk(parsed(source)):
            if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
                body = [line.strip() for line in lines[node.body[0].lineno - 1 : node.end_lineno]]
                body = [line for line in body if line and not line.startswith("#")]
                if len(body) >= shortest:
                    yield node.lineno, node.name, "\n".join(body)
        return
    for start, line in enumerate(lines):
        head = FUNCTION_LINE.match(line)
        if not head:
            continue
        indent, body = len(line) - len(line.lstrip()), []
        for index in range(start + 1, len(lines)):
            text = lines[index].strip()
            if text and len(lines[index]) - len(lines[index].lstrip()) <= indent:
                if not SIGNATURE_LINE.match(lines[index]):
                    break
                body.clear()
            elif text and not text.startswith("//"):
                body.append(text)
        if len(body) >= shortest:
            yield start + 1, head[1] or head[2], "\n".join(body)


def working_tree_functions():
    """Shareable functions of each source file of the working tree."""
    paths = git("ls-files", "--cached", "--others", "--exclude-standard", *SOURCES).splitlines()
    # Reading in parallel: a virus scanner makes the first read of a file slow.
    with ThreadPoolExecutor() as pool:
        return {path: list(functions(path, source)) for path, source in zip(paths, pool.map(read, paths))}


def files_by_body(functions_by_path):
    files = defaultdict(set)
    for path, found in functions_by_path.items():
        for _, _, body in found:
            files[body].add(path)
    return files


def shared_bodies(path, other, text, shortest):
    """How many function bodies of `shortest` lines or more two files have in common."""
    first, second = ({body for *_, body in functions(file, text(file), shortest)} for file in (path, other))
    return len(first & second)


def added_copies(changed, base, added):
    """Functions of `changed` files on added lines whose body another file has too, under any name.

    `base` maps the changed files to their text in the base. Two files that shared as many functions there, and a
    body that as many files had, are not new: an edit of both copies and a renamed file.
    """

    def base_text(path):
        return base.get(path, "") if path in changed else read(path)

    new = {path: list(functions(path, read(path))) for path in changed}
    copies = [(path, *function) for path, found in new.items() for function in found if function[0] in added[path]]
    if not copies:
        return
    now = working_tree_functions()
    files = files_by_body(now)
    files_before = files_by_body(now | {path: list(functions(path, base_text(path))) for path in changed})
    allowed = [copy for copy in copies if excepted(read(copy[0]).splitlines(), copy[1])]
    allowed_bodies = Counter(body for *_, body in allowed)
    for copy in copies:
        path, line, name, body = copy
        others = files[body] - {path}
        if copy in allowed or not others or len(files[body]) - allowed_bodies[body] <= len(files_before[body]):
            continue
        other = min(others)
        # Counting every length too leaves out copies that grow past COPY_LINES together. Counting only long ones too
        # leaves out an edit of both copies that also adds a short function to both.
        if all(shared_bodies(path, other, read, n) > shared_bodies(path, other, base_text, n) for n in (1, COPY_LINES)):
            at, original = next((at, original) for at, original, text in now[other] if text == body)
            advice = f"`{name}` is a copy of `{original}` in {other}:{at}"
            yield path, Violation(line, "", f"{advice}: import that one, or move it to a shared module")


RULES = [
    (is_python_test, fixed_waits),
    (is_python_test, python_port_probes),
    (lambda path: path.endswith(".rs"), rust_fixed_waits),
    (lambda path: path.endswith(".rs"), rust_port_probes),
    (is_production_rust, log_fields),
    (is_browser_test, browser_fixed_waits),
]


def excepted(lines, line):
    return any(EXCEPTION.search(text) for text in lines[max(0, line - 2) : line])


def violations(path, source):
    lines = source.splitlines()
    for applies, check in RULES:
        if applies(path):
            for violation in check(path, source):
                if not excepted(lines, violation.line):
                    yield violation


def read(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as file:
            return file.read()
    except OSError:  # Deleted, or a link or submodule that git lists like a file.
        return ""


def added_lines(base, paths):
    """Line numbers that the working tree adds to each of `paths` in `base`."""
    added = defaultdict(set)
    diff = git("diff", "--unified=0", "--no-renames", "--src-prefix=a/", "--dst-prefix=b/", base, "--", *paths)
    for match in re.finditer(r"^diff --git a/(.*) b/\1$|^@@ -\S+ \+(\d+)(?:,(\d+))? @@", diff, re.M):
        path = match[1] or path
        if match[2]:
            added[path].update(range(int(match[2]), int(match[2]) + int(match[3] or 1)))
    return added


def base_sources(base, paths):
    if not paths:
        return {}
    archive = subprocess.run(["git", "archive", base, "--", *paths], check=True, capture_output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(archive)) as files:
        return {file.name: files.extractfile(file).read().decode(errors="replace") for file in files if file.isfile()}


def added_violations(base):
    """Violations on added lines whose key is more frequent in the working tree than in `base`."""
    tracked = git("diff", "--name-only", "--no-renames", base).splitlines()
    untracked = git("ls-files", "--others", "--exclude-standard").splitlines()
    paths = [path for path in [*tracked, *untracked] if path.endswith(tuple(glob[1:] for glob in SOURCES))]
    in_base = set(git("ls-tree", "-r", "--name-only", base).splitlines())
    sources = base_sources(base, [path for path in paths if path in in_base])
    added = added_lines(base, paths)
    added.update({path: range(1, len(read(path).splitlines()) + 1) for path in untracked if path in paths})
    before, after, found = Counter(), Counter(), []
    for path in paths:
        before.update(violation.key for violation in violations(path, sources.get(path, "")))
        for violation in violations(path, read(path)):
            after[violation.key] += 1
            if violation.line in added[path]:
                found.append((path, violation))
    found = [(path, violation) for path, violation in found if after[violation.key] > before[violation.key]]
    return [*found, *added_copies(paths, sources, added)]


def expired_exceptions():
    today = datetime.date.today().isoformat()
    grep = subprocess.run(
        ["git", "grep", "-n", "rule-exception: ", "--", *SOURCES], capture_output=True, text=True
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

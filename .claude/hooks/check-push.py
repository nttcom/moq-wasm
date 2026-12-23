#!/usr/bin/env python3
"""PreToolUse hook for Bash: denies `git push` when Cargo.lock or formatting is stale.

Runs `cargo metadata --locked` and `cargo fmt --all -- --check` in the pushed checkout,
following a leading `cd` and `git -C`. Runs no build.
"""

import json
import os
import re
import shlex
import subprocess
import sys


def segments(command):
    lexer = shlex.shlex(command, posix=True, punctuation_chars=";&|()\n")
    lexer.whitespace = " \t\r"
    lexer.commenters = ""
    lexer.whitespace_split = True
    try:
        tokens = list(lexer)
    except ValueError:
        return
    words = []
    for token in [*tokens, ";"]:
        if token.strip(";&|()\n"):
            words.append(token)
        elif words:
            yield words
            words = []


def resolve(directory, path):
    return os.path.normpath(os.path.join(directory, os.path.expanduser(path)))


def push_directories(command, cwd):
    """Directories of the checkouts each `git push` in `command` pushes."""
    directories, directory = [], cwd
    for words in segments(command):
        if words[0] == "cd" and len(words) > 1:
            directory = resolve(directory, words[1])
            continue
        position = 0
        while position < len(words) and re.match(r"^[A-Za-z_]\w*=", words[position]):
            position += 1
        if position >= len(words) or os.path.basename(words[position]) != "git":
            continue
        args, index, checkout = words[position + 1 :], 0, directory
        while index < len(args):
            argument = args[index]
            if argument == "-C" and index + 1 < len(args):
                checkout = resolve(checkout, args[index + 1])
                index += 2
                continue
            if argument.startswith("-C") and len(argument) > 2:
                checkout = resolve(checkout, argument[2:])
                index += 1
                continue
            if argument in ("-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"):
                index += 2
                continue
            if argument.startswith("-"):
                index += 1
                continue
            if argument == "push" and checkout not in directories:
                directories.append(checkout)
            break
    return directories


def has_cargo(directory):
    while True:
        if os.path.isfile(os.path.join(directory, "Cargo.toml")):
            return True
        parent = os.path.dirname(directory)
        if parent == directory:
            return False
        directory = parent


def run(directory, *arguments):
    try:
        return subprocess.run(arguments, cwd=directory, capture_output=True, text=True)
    except OSError as error:
        return subprocess.CompletedProcess(arguments, 1, "", str(error))


def check(directory):
    reasons = []
    metadata = run(directory, "cargo", "metadata", "--locked", "--format-version", "1")
    if metadata.returncode != 0:
        lines = (metadata.stderr or metadata.stdout).strip().splitlines()
        detail = lines[0] if lines else "cargo metadata --locked failed"
        reasons.append(
            f"Cargo.lock is out of date ({detail}): run `cargo metadata --format-version 1 >/dev/null` and commit Cargo.lock"
        )
    formatting = run(directory, "cargo", "fmt", "--all", "--", "--check")
    if formatting.returncode != 0:
        lines = (formatting.stderr or formatting.stdout).strip().splitlines()
        detail = lines[0] if lines else "cargo fmt --all -- --check failed"
        reasons.append(f"formatting is not clean ({detail}): run `cargo fmt --all` and commit")
    return "; ".join(reasons) if reasons else None


def main():
    call = json.load(sys.stdin)
    command = call.get("tool_input", {}).get("command", "")
    if "push" not in command:
        return
    cwd = call.get("cwd") or os.getcwd()
    reasons = []
    for directory in push_directories(command, cwd):
        if not has_cargo(directory):
            continue
        reason = check(directory)
        if reason:
            reasons.append(reason)
    if not reasons:
        return
    reason = "Push blocked: " + "; ".join(reasons)
    decision = {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}
    print(json.dumps({"hookSpecificOutput": decision}))


if __name__ == "__main__":
    main()

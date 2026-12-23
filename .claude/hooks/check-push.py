#!/usr/bin/env python3
"""PreToolUse hook for Bash: denies `git push` when Cargo.lock or formatting is stale.

Follows a leading `cd` and `git -C`; runs no build. Lets the push through when it cannot tell:
a path holding a shell expansion, or a cargo failure of another kind.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

from shell_words import simple_commands


def resolve(directory, path):
    return os.path.normpath(os.path.join(directory, os.path.expanduser(path)))


def push_directories(command, cwd):
    directories, directory = [], cwd
    for words in simple_commands(command):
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
            if argument in ("-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"):
                index += 2
                continue
            if argument.startswith("-"):
                index += 1
                continue
            deletes = {"-d", "--delete"} & set(args[index:])
            if argument == "push" and not deletes and checkout not in directories:
                directories.append(checkout)
            break
    return directories


def has_cargo(directory):
    return any(os.path.isfile(os.path.join(parent, "Cargo.toml")) for parent in [Path(directory), *Path(directory).parents])


def run(directory, *arguments):
    try:
        return subprocess.run(arguments, cwd=directory, capture_output=True, text=True)
    except OSError as error:
        return subprocess.CompletedProcess(arguments, 1, "", str(error))


def check(directory):
    reasons = []
    metadata = run(directory, "cargo", "metadata", "--locked", "--format-version", "1")
    if metadata.returncode != 0 and "because --locked was passed" in metadata.stderr:
        reasons.append("Cargo.lock is out of date: run `cargo metadata --format-version 1 >/dev/null` and commit Cargo.lock")
    formatting = run(directory, "cargo", "fmt", "--all", "--", "--check")
    if formatting.returncode != 0 and formatting.stdout.startswith("Diff in "):
        detail = formatting.stdout.splitlines()[0]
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
        if not os.path.isdir(directory) or not has_cargo(directory):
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

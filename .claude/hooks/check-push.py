#!/usr/bin/env python3
"""PreToolUse hook for Bash: denies `git push` when Cargo.lock or formatting is stale.

Follows `cd` and `git -C`, also checking where a conditional `cd` may have left the shell; runs no build. Lets the push through when it cannot tell:
a path holding a shell expansion, or a cargo failure of another kind.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

from shell_words import command_words, commands_and_operators

BRANCH_WORDS = {"if", "while", "until", "for", "case"}


def resolve(directory, path):
    return os.path.normpath(os.path.join(directory, os.path.expanduser(path)))


def push_directories(command, cwd):
    """The directories a `git push` of the command may run in.

    Once a branch, loop, subshell, `||`, or finished `&& cd` is seen, the shell may be in any directory it visited.
    """
    directories = []
    visited = [cwd]  # The last one is where the shell is while `branching` is false.
    branching, conditional_cd, previous = False, False, ";"
    for words, operator in commands_and_operators(command):
        simple = command_words(words)
        head = words[: len(words) - len(simple) + 1]  # The leading reserved words and the command name.
        branching = branching or not BRANCH_WORDS.isdisjoint(head)
        candidates = visited if branching else visited[-1:]
        if simple[:1] == ["cd"] and len(simple) > 1:
            moved = dict.fromkeys(resolve(directory, simple[1]) for directory in candidates)
            if branching:  # Else every relative `cd` would double the list; `main` skips a missing directory anyway.
                moved = dict.fromkeys(filter(os.path.isdir, moved))
            visited = [directory for directory in visited if directory not in moved] + list(moved)
            conditional_cd = conditional_cd or previous == "&&"
        elif simple:
            directories += pushed_checkouts(simple, candidates)
        # A list goes on to the next line after `&&`, `||`, or `|`.
        if words or operator != "\n" or previous not in ("&&", "||", "|"):
            previous = operator
            list_ended = operator in (";", ";;", "&", "\n")
            branching = branching or operator in ("(", "||") or (conditional_cd and list_ended)
    return list(dict.fromkeys(directories))


def pushed_checkouts(words, directories):
    """The checkouts a simple command pushes from, when the shell is in one of `directories`."""
    position = 0
    while position < len(words) and re.match(r"^[A-Za-z_]\w*=", words[position]):
        position += 1
    if position >= len(words) or os.path.basename(words[position]) != "git":
        return []
    args, index = words[position + 1 :], 0
    while index < len(args):
        argument = args[index]
        if argument == "-C" and index + 1 < len(args):
            directories = [resolve(directory, args[index + 1]) for directory in directories]
            index += 2
            continue
        if argument in ("-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"):
            index += 2
            continue
        if argument.startswith("-"):
            index += 1
            continue
        deletes = {"-d", "--delete"} & set(args[index:])
        return directories if argument == "push" and not deletes else []
    return []


def has_cargo(directory):
    return any(os.path.isfile(os.path.join(parent, "Cargo.toml")) for parent in [Path(directory), *Path(directory).parents])


def run(directory, *arguments):
    try:
        return subprocess.run(arguments, cwd=directory, capture_output=True, text=True)
    except OSError as error:
        return subprocess.CompletedProcess(arguments, 1, "", str(error))


def workspace_root(directory):
    """The root of the directory's workspace, or the directory when cargo cannot tell."""
    located = run(directory, "cargo", "locate-project", "--workspace", "--message-format", "plain")
    return os.path.dirname(located.stdout.strip()) if located.returncode == 0 else directory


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
    checkouts = [path for path in push_directories(command, cwd) if os.path.isdir(path) and has_cargo(path)]
    for root in dict.fromkeys(map(workspace_root, checkouts)):
        reason = check(root)
        if reason:
            reasons.append(f"{root}: {reason}")
    if not reasons:
        return
    reason = "Push blocked: " + "; ".join(reasons)
    decision = {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}
    print(json.dumps({"hookSpecificOutput": decision}))


if __name__ == "__main__":
    main()

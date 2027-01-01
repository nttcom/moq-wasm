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

from shell_words import PREFIX_WORDS, command_words, commands_and_operators


def resolve(directory, path):
    return os.path.normpath(os.path.join(directory, os.path.expanduser(path)))


def union(*directory_lists):
    return list(dict.fromkeys(directory for directories in directory_lists for directory in directories))


def push_directories(command, cwd):
    """The directories a `git push` of the command may run in.

    A heuristic: for a relative `b`, it misses the `b` of `cd a || cd b`.
    """
    directories = []
    current = [cwd]  # Where the shell may be here.
    # Open compound commands: (state to return to, ends of earlier branches). A subshell has no branches.
    frames = []
    list_entry, list_conditional, previous = current, False, ";"
    for words, operator in commands_and_operators(command):
        for word in words:
            if word in ("if", "while", "until", "for", "case"):
                frames.append((current, []))
            elif word in ("elif", "else") and frames and frames[-1][1] is not None:
                entry, ends = frames[-1]
                ends.append(current)
                current = entry
            elif word in ("fi", "done", "esac") and frames and frames[-1][1] is not None:
                entry, ends = frames.pop()
                current = union(entry, *ends, current)
            if word not in PREFIX_WORDS:
                break
        simple = command_words(words)
        if simple[:1] == ["cd"] and len(simple) > 1:
            moved = [resolve(directory, simple[1]) for directory in current]
            current = union(current, moved) if previous == "||" else moved
            list_conditional = list_conditional or previous == "&&"
        elif simple:
            for checkout in pushed_checkouts(simple, current):
                if checkout not in directories:
                    directories.append(checkout)
        if operator == "(":
            frames.append(((current, list_entry, list_conditional), None))
        elif operator == ")" and frames and frames[-1][1] is None:  # Not the `)` of a `case` pattern.
            (current, list_entry, list_conditional), _ = frames.pop()
        elif operator == ";;" and frames and frames[-1][1] is not None:
            entry, ends = frames[-1]
            ends.append(current)
            current = entry
        # A list goes on to the next line after `&&`, `||`, or `|`.
        if words or operator != "\n" or previous not in ("&&", "||", "|"):
            if operator in (";", ";;", "&", "\n"):
                if list_conditional:  # A `cd` after `&&` did not run when an earlier command of the list failed.
                    current = union(list_entry, current)
                list_entry, list_conditional = current, False
            previous = operator
    return directories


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
            reasons.append(f"{directory}: {reason}")
    if not reasons:
        return
    reason = "Push blocked: " + "; ".join(reasons)
    decision = {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}
    print(json.dumps({"hookSpecificOutput": decision}))


if __name__ == "__main__":
    main()

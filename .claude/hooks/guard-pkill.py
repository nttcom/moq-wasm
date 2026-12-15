#!/usr/bin/env python3
"""PreToolUse hook for Bash: denies a pkill or killall that matches a process of another worktree.

Every worktree runs the same binaries under the same relative paths, so a pattern such as
`target/debug/relay` also stops the relays other agents are testing with. Sees only the
command itself, not the scripts it runs. Patterns holding a shell variable are let through.
"""

import json
import os
import re
import shlex
import subprocess
import sys

SIGNAL = re.compile(r"-(\d+|[A-Z][A-Z0-9]+)")


def output(*command, cwd=None):
    return subprocess.run(command, cwd=cwd, capture_output=True, text=True).stdout


def kill_invocations(command):
    """Yields the pgrep arguments that select what each pkill or killall in `command` would stop."""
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
            continue
        if words and os.path.basename(words[0]) in ("pkill", "killall"):
            arguments = [word for word in words[1:] if not SIGNAL.fullmatch(word) and not re.match(r"\d*[<>]", word)]
            if arguments and not any("$" in word for word in arguments):
                exact = ["-x"] if os.path.basename(words[0]) == "killall" else []
                yield [*exact, *arguments]
        words = []


def working_directories(pids):
    """Maps each PID to its working directory."""
    directories, pid = {}, None
    for line in output("lsof", "-a", "-d", "cwd", "-Fpn", "-p", ",".join(pids)).splitlines():
        if line.startswith("p"):
            pid = line[1:]
        elif line.startswith("n"):
            directories[pid] = line[1:]
    return directories


def main():
    call = json.load(sys.stdin)
    command = call.get("tool_input", {}).get("command", "")
    if "pkill" not in command and "killall" not in command:
        return
    cwd = call.get("cwd") or os.getcwd()
    own = output("git", "rev-parse", "--show-toplevel", cwd=cwd).strip()
    roots = re.findall(r"^worktree (.+)$", output("git", "worktree", "list", "--porcelain", cwd=cwd), re.M)

    ours, theirs = [], []
    for arguments in kill_invocations(command):
        pids = output("pgrep", *arguments).split()
        for pid, directory in (working_directories(pids) if pids else {}).items():
            # A worktree may sit inside the main checkout, so the deepest root owns the directory.
            owner = max((root for root in roots if f"{directory}/".startswith(f"{root}/")), key=len, default=None)
            if owner == own:
                ours.append(pid)
            elif owner:
                theirs.append(f"{pid} ({owner})")
    if not theirs:
        return
    advice = f"Run `kill {' '.join(ours)}` to stop only yours." if ours else "None of the matches is yours."
    reason = f"This would stop processes of other worktrees: {', '.join(theirs)}. {advice}"
    decision = {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}
    print(json.dumps({"hookSpecificOutput": decision}))


main()

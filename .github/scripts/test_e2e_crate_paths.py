"""Run with: python3 -m unittest discover .github/scripts"""

import fnmatch
import re
import shlex
import unittest

from e2e_workflow import (
    PYTHON_WORKFLOW,
    appended_suites,
    dependency_closure,
    on_paths,
    suite_patterns,
    workflow_lines,
)

PYTHON_ROOTS = ("python", "relay", "vts", "auth-token")
EXPECTED_SUITES = frozenset(
    {
        "auth",
        "cache-eviction",
        "camera_detection",
        "cascading-relay",
        "chat_moderation",
        "compat",
        "console",
        "cross_version",
        "fetch",
        "live-translate",
        "live_translate",
        "live_viewer",
        "media",
        "meeting",
        "meeting_transcription",
        "message",
        "moqtsink",
        "multiple-publishers",
        "object-dedup",
        "ptz_tracking",
        "robot_teleop",
        "sip_gateway",
    }
)


def expand_tokens(tokens, arrays, loop_suite=None):
    expanded = []
    for token in tokens:
        match = re.fullmatch(r"\$\{(\w+)\[@\]\}", token)
        if match:
            expanded.extend(arrays[match.group(1)])
        elif "$suite" in token:
            if loop_suite is None:
                raise AssertionError(f"$suite in {token} is outside a for suite loop")
            expanded.append(token.replace("$suite", loop_suite))
        else:
            expanded.append(token)
    return expanded


def add_lock_select_roots(command, arrays, roots, loop_suite=None):
    if command.startswith("if lock_selects "):
        args_text, rest = command[len("if lock_selects ") :].split("; then ", 1)
        rest = rest.removesuffix("; fi")
        targets = [part.strip() for part in rest.split(";") if part.strip()]
    elif command.startswith("lock_selects "):
        args_text, rest = command[len("lock_selects ") :].split(" && ", 1)
        targets = [part.strip() for part in rest.split(" && ") if part.strip()]
    else:
        raise AssertionError(f"unexpected lock_selects command: {command}")
    packages = expand_tokens(shlex.split(args_text), arrays, loop_suite)
    for target in targets:
        match = re.fullmatch(r"([a-z_]+)=true", target)
        if match:
            roots.setdefault(match.group(1), []).extend(packages)
            continue
        appended = appended_suites(target)
        if appended is not None:
            for suite in expand_tokens(appended, arrays, loop_suite):
                roots.setdefault(suite, []).extend(packages)


def lock_select_roots():
    lines = workflow_lines()
    arrays = {}
    roots = {}
    index = 0
    while index < len(lines):
        line = lines[index].strip()
        match = re.fullmatch(r"([a-z_]+)=\((.*)\)", line)
        if match:
            arrays[match.group(1)] = expand_tokens(shlex.split(match.group(2)), arrays)
            index += 1
            continue
        match = re.fullmatch(r"for suite in (.+); do", line)
        if match:
            suites = match.group(1).split()
            index += 1
            commands = []
            while index < len(lines) and lines[index].strip() != "done":
                command = lines[index].strip()
                if command.startswith(("if lock_selects ", "lock_selects ")):
                    commands.append(command)
                index += 1
            for suite in suites:
                for command in commands:
                    add_lock_select_roots(command, arrays, roots, suite)
            index += 1
            continue
        if line.startswith(("if lock_selects ", "lock_selects ")):
            add_lock_select_roots(line, arrays, roots)
        index += 1
    return roots


def is_selected(directory, patterns):
    target = f"{directory}/src/lib.rs"
    included = any(
        fnmatch.fnmatchcase(target, pattern)
        for pattern in patterns
        if not pattern.startswith("!")
    )
    excluded = any(
        fnmatch.fnmatchcase(target, pattern[1:])
        for pattern in patterns
        if pattern.startswith("!")
    )
    return included and not excluded


class E2ECratePaths(unittest.TestCase):
    def test_suites_match_expected(self):
        # Arrange
        expected = EXPECTED_SUITES

        # Act
        roots = lock_select_roots()
        patterns = suite_patterns()

        # Assert
        self.assertEqual(set(roots), expected, "e2e.yml lock_selects suites")
        self.assertEqual(set(patterns), expected, "e2e.yml changes case suites")

    def test_case_patterns_cover_suite_dependencies(self):
        # Arrange
        roots = lock_select_roots()
        patterns = suite_patterns()

        # Act
        missing = {
            suite: sorted(
                directory
                for directory in dependency_closure(packages)
                if not is_selected(directory, patterns[suite])
            )
            for suite, packages in sorted(roots.items())
        }

        # Assert
        for suite, directories in missing.items():
            with self.subTest(suite=suite):
                self.assertEqual(
                    directories,
                    [],
                    f"e2e.yml changes case for {suite} misses workspace path dependencies",
                )

    def test_on_paths_cover_suite_dependencies(self):
        # Arrange
        roots = lock_select_roots()
        patterns = on_paths()

        # Act
        missing = {
            suite: sorted(
                directory
                for directory in dependency_closure(packages)
                if not is_selected(directory, patterns)
            )
            for suite, packages in sorted(roots.items())
        }

        # Assert
        for suite, directories in missing.items():
            with self.subTest(suite=suite):
                self.assertEqual(
                    directories,
                    [],
                    "e2e.yml on.paths misses workspace path dependencies",
                )

    def test_python_workflow_case_covers_dependencies(self):
        # Arrange
        patterns = suite_patterns(PYTHON_WORKFLOW)["pytest"]

        # Act
        missing = sorted(
            directory
            for directory in dependency_closure(PYTHON_ROOTS)
            if not is_selected(directory, patterns)
        )

        # Assert
        self.assertEqual(
            missing,
            [],
            "python.yml changes case misses workspace path dependencies",
        )

    def test_python_workflow_on_paths_cover_dependencies(self):
        # Arrange
        patterns = on_paths(PYTHON_WORKFLOW)

        # Act
        missing = sorted(
            directory
            for directory in dependency_closure(PYTHON_ROOTS)
            if not is_selected(directory, patterns)
        )

        # Assert
        self.assertEqual(
            missing,
            [],
            "python.yml on.paths misses workspace path dependencies",
        )


if __name__ == "__main__":
    unittest.main()

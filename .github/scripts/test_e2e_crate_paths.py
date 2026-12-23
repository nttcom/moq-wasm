"""Run with: python3 -m unittest discover .github/scripts"""

import fnmatch
import re
import shlex
import tomllib
import unittest
from functools import cache
from pathlib import Path

from e2e_workflow import case_blocks, workflow_lines

REPO = Path(__file__).resolve().parents[2]
PYTHON_WORKFLOW = REPO / ".github/workflows/python.yml"
PYTHON_ROOTS = ("python", "relay", "vts", "auth-token")
DEPENDENCY_TABLES = ("dependencies", "build-dependencies")
EXPECTED_SUITES = frozenset(
    {
        "auth",
        "cache-eviction",
        "camera_detection",
        "cascading-relay",
        "chat_moderation",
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
    }
)


def manifest_path_dependencies(directory, manifest):
    tables = [manifest, *manifest.get("target", {}).values()]
    for table in tables:
        for table_name in DEPENDENCY_TABLES:
            for spec in table.get(table_name, {}).values():
                if isinstance(spec, dict) and "path" in spec:
                    path = (REPO / directory / spec["path"]).resolve()
                    yield path.relative_to(REPO).as_posix()


@cache
def workspace_path_dependencies():
    """Map each workspace package directory to its workspace path dependencies."""
    workspace = tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
    manifests = {}
    for pattern in workspace["members"]:
        for directory in sorted(REPO.glob(pattern)):
            manifest = directory / "Cargo.toml"
            if manifest.is_file():
                relative = directory.resolve().relative_to(REPO).as_posix()
                manifests[relative] = tomllib.loads(manifest.read_text(encoding="utf-8"))
    package_directories = {
        manifest["package"]["name"]: directory for directory, manifest in manifests.items()
    }
    dependencies = {}
    for directory, manifest in manifests.items():
        dependencies[directory] = {
            path for path in manifest_path_dependencies(directory, manifest)
        }
        missing = sorted(path for path in dependencies[directory] if path not in manifests)
        if missing:
            raise AssertionError(
                f"{directory}/Cargo.toml has path dependencies outside the workspace: {missing}"
            )
    return package_directories, dependencies


def dependency_closure(packages, dependencies):
    package_directories, _ = workspace_path_dependencies()
    closure = set()
    pending = [package_directories[package] for package in packages]
    while pending:
        directory = pending.pop()
        if directory in closure:
            continue
        closure.add(directory)
        pending.extend(dependencies[directory])
    return closure


def on_paths(workflow=None):
    patterns = []
    in_paths = False
    lines = workflow_lines() if workflow is None else workflow_lines(workflow)
    for line in lines:
        if line.strip() == "paths: &paths":
            in_paths = True
            continue
        if not in_paths:
            continue
        if line.strip().startswith("push:"):
            break
        match = re.fullmatch(r'\s*-\s+"?([^"\s]+)"?\s*', line)
        if match:
            patterns.append(match.group(1))
    return patterns


def loop_suites_before(index):
    for line in reversed(workflow_lines()[:index]):
        match = re.fullmatch(r"\s*for suite in (.+); do", line)
        if match:
            return match.group(1).split()
    raise AssertionError(f"no for suite loop encloses the case block at line {index + 1}")


def appended_suites(statement):
    match = re.fullmatch(r"compose_suites\+=\((.+)\);?", statement)
    if not match:
        return None
    return [token.strip('"') for token in match.group(1).split()]


def suite_patterns():
    patterns = {}
    for block_patterns, body, start in case_blocks():
        if any('"$suite"' in pattern for pattern in block_patterns):
            for suite in loop_suites_before(start):
                expanded = [pattern.replace('"$suite"', suite) for pattern in block_patterns]
                patterns.setdefault(suite, []).extend(expanded)
            continue
        for statement in body:
            statement = statement.removesuffix(";;").strip()
            match = re.fullmatch(r"([a-z_]+)=true", statement)
            if match:
                patterns.setdefault(match.group(1), []).extend(block_patterns)
                continue
            appended = appended_suites(statement)
            if appended is not None:
                for suite in appended:
                    patterns.setdefault(suite, []).extend(block_patterns)
    return patterns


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


def python_case_patterns():
    patterns = []
    for line in workflow_lines(PYTHON_WORKFLOW):
        match = re.fullmatch(r"\s*(.+)\) pytest=true ;;", line)
        if match:
            patterns.extend(match.group(1).split("|"))
    if not patterns:
        raise AssertionError("no pytest=true case block in python.yml")
    return patterns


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
        _, dependencies = workspace_path_dependencies()
        roots = lock_select_roots()
        patterns = suite_patterns()

        # Act
        missing = {
            suite: sorted(
                directory
                for directory in dependency_closure(packages, dependencies)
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
        _, dependencies = workspace_path_dependencies()
        roots = lock_select_roots()
        patterns = on_paths()

        # Act
        missing = {
            suite: sorted(
                directory
                for directory in dependency_closure(packages, dependencies)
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
        _, dependencies = workspace_path_dependencies()
        patterns = python_case_patterns()

        # Act
        missing = sorted(
            directory
            for directory in dependency_closure(PYTHON_ROOTS, dependencies)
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
        _, dependencies = workspace_path_dependencies()
        patterns = on_paths(PYTHON_WORKFLOW)

        # Act
        missing = sorted(
            directory
            for directory in dependency_closure(PYTHON_ROOTS, dependencies)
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

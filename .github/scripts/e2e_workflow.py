"""Parses e2e.yml and python.yml, and follows the workspace path dependencies their filters must cover."""

import re
import tomllib
from functools import cache
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github/workflows/e2e.yml"
PYTHON_WORKFLOW = REPO / ".github/workflows/python.yml"
# Build dependencies can change the built binary; dev-dependencies are not built.
DEPENDENCY_TABLES = ("dependencies", "build-dependencies")


def workflow_lines(workflow=WORKFLOW):
    return workflow.read_text(encoding="utf-8").splitlines()


def case_blocks(workflow=WORKFLOW):
    """Patterns and statements of each branch of a `case "$path"`, with the line its `case` is on."""
    blocks = []
    start = None
    for index, line in enumerate(workflow_lines(workflow)):
        line = line.strip()
        if line == 'case "$path" in':
            start, opens_branch = index, True
        elif line == "esac":
            start = None
        elif start is not None:
            if opens_branch:
                patterns, _, line = line.partition(")")
                blocks.append((patterns.split("|"), [], start))
            blocks[-1][1].append(line.strip())
            opens_branch = line.endswith(";;")
    return blocks


def on_paths(workflow=WORKFLOW):
    patterns = []
    in_paths = False
    for line in workflow_lines(workflow):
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


def loop_suites_before(index, workflow):
    for line in reversed(workflow_lines(workflow)[:index]):
        match = re.fullmatch(r"\s*for suite in (.+); do", line)
        if match:
            return match.group(1).split()
    raise AssertionError(f"no for suite loop encloses the case block at line {index + 1}")


def appended_suites(statement):
    match = re.fullmatch(r"compose_suites\+=\((.+)\);?", statement)
    if not match:
        return None
    return [token.strip('"') for token in match.group(1).split()]


def suite_patterns(workflow=WORKFLOW):
    """Maps each suite the changes job can select to the path patterns that select it."""
    patterns = {}
    for block_patterns, body, start in case_blocks(workflow):
        if any('"$suite"' in pattern for pattern in block_patterns):
            for suite in loop_suites_before(start, workflow):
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


def dependency_closure(packages):
    package_directories, dependencies = workspace_path_dependencies()
    closure = set()
    pending = [package_directories[package] for package in packages]
    while pending:
        directory = pending.pop()
        if directory in closure:
            continue
        closure.add(directory)
        pending.extend(dependencies[directory])
    return closure

"""Shared parser and dependency helpers for .github/workflows/e2e.yml."""

import tomllib
from functools import cache
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github/workflows/e2e.yml"
# Build dependencies run when `cargo build -p relay` compiles the image, so they
# can change the binary; dev-dependencies are not built.
DEPENDENCY_TABLES = ("dependencies", "build-dependencies")


def workflow_lines(workflow=WORKFLOW):
    return workflow.read_text(encoding="utf-8").splitlines()


def case_blocks():
    lines = workflow_lines()
    blocks = []
    index = 0
    while index < len(lines):
        if lines[index].strip() != 'case "$path" in':
            index += 1
            continue
        patterns_line = lines[index + 1].strip()
        if not patterns_line.endswith(")"):
            index += 2
            continue
        patterns = patterns_line[:-1].split("|")
        start = index
        body = []
        index += 2
        while index < len(lines) and lines[index].strip() != "esac":
            body.append(lines[index].strip())
            index += 1
        blocks.append((patterns, body, start))
        index += 1
    return blocks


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

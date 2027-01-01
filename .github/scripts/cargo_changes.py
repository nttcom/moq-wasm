#!/usr/bin/env python3
"""Print the cargo packages that a change since BASE can rebuild, one name per line.

Usage: cargo_changes.py BASE ROOT... < CHANGED_PATHS

A package is printed when a ROOT package is or depends on it, and
- its Cargo.lock entry differs between BASE and the working tree, or
- CHANGED_PATHS, one path per line, names a file it is built from.

Dependencies are normal and build ones, of any target. An empty BASE counts every Cargo.lock
entry as changed. A ROOT missing from Cargo.lock is an error.
"""

import json
import subprocess
import sys
import tomllib
from collections import defaultdict
from pathlib import Path


def packages_by_name(packages):
    by_name = defaultdict(list)
    for package in packages:
        by_name[package["name"]].append(json.dumps(package, sort_keys=True))
    return {name: sorted(entries) for name, entries in by_name.items()}


def workspace_manifests(repository):
    """Manifest of each workspace member, by its directory."""
    members = tomllib.loads((repository / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["members"]
    return {
        path.parent.relative_to(repository).as_posix(): tomllib.loads(path.read_text(encoding="utf-8"))
        for member in members
        for path in repository.glob(f"{member}/Cargo.toml")
    }


def package_directories(repository):
    """Directory of each workspace member, by package name."""
    return {manifest["package"]["name"]: directory for directory, manifest in workspace_manifests(repository).items()}


def built_dependencies(manifest):
    return {
        spec.get("package", name) if isinstance(spec, dict) else name
        for table in [manifest, *manifest.get("target", {}).values()]
        for kind in ("dependencies", "build-dependencies")
        for name, spec in table.get(kind, {}).items()
    }


def dependency_closure(repository, roots):
    """The packages that building `roots` builds, `roots` included."""
    dependencies = defaultdict(set)
    for package in tomllib.loads((repository / "Cargo.lock").read_text(encoding="utf-8"))["package"]:
        # An entry is "name", "name version", or "name version (source)".
        dependencies[package["name"]].update(dep.split()[0] for dep in package.get("dependencies", []))
    for manifest in workspace_manifests(repository).values():
        # Cargo.lock does not tell a dev-dependency from the others.
        dependencies[manifest["package"]["name"]] &= built_dependencies(manifest)
    missing = [root for root in roots if root not in dependencies]
    if missing:
        sys.exit(f"not in Cargo.lock: {' '.join(missing)}")
    closure, pending = set(), list(roots)
    while pending:
        name = pending.pop()
        if name not in closure:
            closure.add(name)
            pending.extend(dependencies[name])
    return closure


def changed_lock_entries(base, repository):
    head_text = (repository / "Cargo.lock").read_text(encoding="utf-8")
    head, old = packages_by_name(tomllib.loads(head_text)["package"]), {}
    if base:
        old_text = subprocess.run(
            ["git", "show", f"{base}:Cargo.lock"], capture_output=True, text=True, check=True
        ).stdout
        old = packages_by_name(tomllib.loads(old_text).get("package", []))
    return {name for name in head.keys() | old.keys() if head.get(name) != old.get(name)}


def builds_from(directory, path):
    """Whether the package in `directory` is built from `path`: its own tests and Markdown are not."""
    return path.startswith(f"{directory}/") and not (
        path.startswith(f"{directory}/tests/") or path.endswith((".md", ".test.ts"))
    )


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    base, roots = sys.argv[1], sys.argv[2:]
    paths = sys.stdin.read().splitlines()
    repository = Path()
    changed = {
        name
        for name, directory in package_directories(repository).items()
        if any(builds_from(directory, path) for path in paths)
    }
    if "Cargo.lock" in paths:
        changed |= changed_lock_entries(base, repository)
    for name in sorted(changed & dependency_closure(repository, roots)):
        print(name)


if __name__ == "__main__":
    main()

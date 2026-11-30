#!/usr/bin/env python3
"""Print the Cargo.lock packages that differ between BASE and the working tree, one name per line.

Usage: cargo-lock-changes.py BASE [ROOT...]

With ROOT package names, print only the changed packages that a root is or depends on,
following every dependency Cargo.lock records (normal, dev, build, any target).
An empty BASE counts every package as changed. A ROOT missing from Cargo.lock is an error.
"""

import json
import subprocess
import sys
import tomllib
from collections import defaultdict


def packages_by_name(packages):
    by_name = defaultdict(list)
    for package in packages:
        by_name[package["name"]].append(json.dumps(package, sort_keys=True))
    return {name: sorted(entries) for name, entries in by_name.items()}


def dependency_closure(packages, roots):
    dependencies = defaultdict(set)
    for package in packages:
        # An entry is "name", "name version", or "name version (source)".
        dependencies[package["name"]].update(dep.split()[0] for dep in package.get("dependencies", []))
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


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    base, roots = sys.argv[1], sys.argv[2:]
    with open("Cargo.lock", "rb") as file:
        head_packages = tomllib.load(file).get("package", [])
    head = packages_by_name(head_packages)
    old = {}
    if base:
        old_text = subprocess.run(
            ["git", "show", f"{base}:Cargo.lock"], capture_output=True, text=True, check=True
        ).stdout
        old = packages_by_name(tomllib.loads(old_text).get("package", []))

    changed = {name for name in head.keys() | old.keys() if head.get(name) != old.get(name)}
    if roots:
        changed &= dependency_closure(head_packages, roots)
    for name in sorted(changed):
        print(name)


if __name__ == "__main__":
    main()

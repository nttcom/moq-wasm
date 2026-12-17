"""Run with: python3 -m unittest discover .github/scripts"""

import re
import tomllib
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEPLOY = REPO / ".github/workflows/deploy.yml"
# The browser SDK builds noise-suppressor as its own wasm, not as a dependency of wasm.
SDK_ROOTS = ("wasm", "noise-suppressor", "python", "moq-wasm")


def load_packages():
    packages = {}
    cargo_files = [
        *sorted((REPO / "crates").glob("*/Cargo.toml")),
        *sorted((REPO / "sdk").glob("*/Cargo.toml")),
    ]
    for path in cargo_files:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
        dependencies = {}
        tables = [data.get("dependencies", {}), data.get("build-dependencies", {})]
        for target in data.get("target", {}).values():
            tables.append(target.get("dependencies", {}))
            tables.append(target.get("build-dependencies", {}))
        for table in tables:
            for key, spec in table.items():
                dependencies[key] = {"version": spec} if isinstance(spec, str) else spec
        packages[data["package"]["name"]] = {
            "dir": path.parent.relative_to(REPO),
            "features": data.get("features", {}),
            "dependencies": dependencies,
        }
    return packages


def sdk_crates(packages):
    """Crates under crates/ that the SDK roots build from through enabled non-dev dependencies."""
    requested = {name: set() for name in packages}
    default_enabled = set(SDK_ROOTS)
    reachable = set(SDK_ROOTS)
    processed = {}
    pending = list(SDK_ROOTS)
    while pending:
        name = pending.pop()
        state = (frozenset(requested[name]), name in default_enabled)
        if processed.get(name) == state:
            continue
        processed[name] = state
        package = packages[name]
        features = package["features"]
        dependencies = package["dependencies"]

        enabled_dependencies = set()
        dependency_features = {}
        conditional_features = []
        queue = list(requested[name])
        if name in default_enabled:
            queue.append("default")

        seen = set()
        while queue:
            feature = queue.pop()
            if feature in seen:
                continue
            seen.add(feature)
            if feature in features:
                for item in features[feature]:
                    if item.startswith("dep:"):
                        enabled_dependencies.add(item.removeprefix("dep:"))
                    elif "/" in item:
                        dependency, child_feature = item.split("/", 1)
                        if dependency.endswith("?"):
                            conditional_features.append((dependency[:-1], child_feature))
                        else:
                            enabled_dependencies.add(dependency)
                            dependency_features.setdefault(dependency, set()).add(child_feature)
                    else:
                        queue.append(item)
            elif feature in dependencies and dependencies[feature].get("optional", False):
                enabled_dependencies.add(feature)

        for dependency, child_feature in conditional_features:
            spec = dependencies.get(dependency)
            if spec and (not spec.get("optional", False) or dependency in enabled_dependencies):
                dependency_features.setdefault(dependency, set()).add(child_feature)

        for key, spec in dependencies.items():
            if spec.get("optional", False) and key not in enabled_dependencies:
                continue
            target = spec.get("package", key)
            if target not in packages:
                continue
            reachable.add(target)
            requested[target].update(spec.get("features", []))
            requested[target].update(dependency_features.get(key, ()))
            if spec.get("default-features", True):
                default_enabled.add(target)
            pending.append(target)

    return {
        packages[name]["dir"].parts[1]
        for name in reachable
        if packages[name]["dir"].parts[0] == "crates"
    }


def indented_block(lines, header, indent):
    start = lines.index(header) + 1
    end = start
    while end < len(lines) and (not lines[end].strip() or len(lines[end]) - len(lines[end].lstrip()) > indent):
        end += 1
    return lines[start:end]


def push_path_crates(lines):
    paths_block = indented_block(indented_block(indented_block(lines, "on:", 0), "  push:", 2), "    paths:", 4)
    return {
        match.group(1)
        for line in paths_block
        if (match := re.fullmatch(r'\s*-\s+"?crates/([^/"]+)/\*\*"?\s*', line))
    }


def changed_job_crates(lines):
    changes_text = "\n".join(indented_block(lines, "  changes:", 2))
    return set(re.findall(r"crates/([^/|*)\s]+)/\*", changes_text))


def cargo_lock_roots(lines):
    changes_text = "\n".join(indented_block(lines, "  changes:", 2))
    match = re.search(r'cargo-lock-changes\.py\s+"\$DIFF_BASE"\s+([^\n")]+)', changes_text)
    return tuple(match.group(1).split()) if match else ()


class SdkCratePaths(unittest.TestCase):
    def test_push_paths_match_sdk_crates(self):
        # Arrange
        expected = sdk_crates(load_packages())
        lines = DEPLOY.read_text(encoding="utf-8").splitlines()

        # Act / Assert
        self.assertEqual(push_path_crates(lines), expected, "deploy.yml on.push.paths")

    def test_changed_job_patterns_match_sdk_crates(self):
        # Arrange
        expected = sdk_crates(load_packages())
        lines = DEPLOY.read_text(encoding="utf-8").splitlines()

        # Act / Assert
        self.assertEqual(changed_job_crates(lines), expected, "deploy.yml jobs.changes case pattern")
        self.assertEqual(cargo_lock_roots(lines), SDK_ROOTS, "deploy.yml cargo-lock-changes.py roots")


if __name__ == "__main__":
    unittest.main()

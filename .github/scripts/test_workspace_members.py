"""Run with: python3 -m unittest discover .github/scripts"""

import tomllib
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


def workspace_packages():
    root = tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
    excludes = set(root.get("exclude", ()))
    paths = []
    for pattern in root["members"]:
        for cargo_toml in sorted(REPO.glob(f"{pattern}/Cargo.toml")):
            rel = cargo_toml.parent.relative_to(REPO).as_posix()
            if rel not in excludes:
                paths.append(rel)
    packages = {}
    for rel in paths:
        data = tomllib.loads((REPO / rel / "Cargo.toml").read_text(encoding="utf-8"))
        deps = set()
        tables = [data.get("dependencies", {}), data.get("build-dependencies", {}), data.get("dev-dependencies", {})]
        for target in data.get("target", {}).values():
            tables.extend([target.get("dependencies", {}), target.get("build-dependencies", {}), target.get("dev-dependencies", {})])
        for table in tables:
            for key, spec in table.items():
                deps.add(spec.get("package", key) if isinstance(spec, dict) else key)
        packages[data["package"]["name"]] = (rel, deps)
    return root, packages


class DefaultMembers(unittest.TestCase):
    def test_default_members_are_gstreamer_free_non_test_packages(self):
        # Arrange
        root, packages = workspace_packages()
        gstreamer_packages = {
            name for name, (_, deps) in packages.items() if any(dep.startswith("gstreamer") for dep in deps)
        }
        changed = True
        while changed:
            changed = False
            for name, (_, deps) in packages.items():
                if name not in gstreamer_packages and (deps & gstreamer_packages):
                    gstreamer_packages.add(name)
                    changed = True

        # Act
        expected = {
            rel
            for name, (rel, _) in packages.items()
            if name not in gstreamer_packages and not rel.startswith("tests/")
        }
        actual = set(root.get("default-members", ()))

        # Assert
        self.assertEqual(actual, expected, "Cargo.toml default-members")


if __name__ == "__main__":
    unittest.main()

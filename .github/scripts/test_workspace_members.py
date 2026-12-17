"""Run with: python3 -m unittest discover .github/scripts"""

import json
import subprocess
import unittest
from functools import cache
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


@cache
def cargo_metadata():
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=REPO,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip())
    return json.loads(result.stdout)


def workspace_packages():
    metadata = cargo_metadata()
    packages = {}
    for package in metadata["packages"]:
        rel = Path(package["manifest_path"]).parent.relative_to(REPO).as_posix()
        packages[package["name"]] = (rel, {dependency["name"] for dependency in package["dependencies"]})
    return metadata, packages


class DefaultMembers(unittest.TestCase):
    def test_default_members_are_gstreamer_free_non_test_packages(self):
        # Arrange
        metadata, packages = workspace_packages()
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
        packages_by_id = {package["id"]: package for package in metadata["packages"]}
        actual = {
            Path(packages_by_id[package_id]["manifest_path"]).parent.relative_to(REPO).as_posix()
            for package_id in metadata["workspace_default_members"]
        }

        # Assert
        self.assertEqual(actual, expected, "Cargo.toml default-members")


if __name__ == "__main__":
    unittest.main()

"""Run with: python3 -m unittest discover .github/scripts"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("cargo_changes.py")
LOCK = """
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["library", "other", "serde"]

[[package]]
name = "library"
version = "0.1.0"

[[package]]
name = "other"
version = "0.1.0"

[[package]]
name = "serde"
version = "{serde}"
"""

APP_MANIFEST = """
[package]
name = "app"

[dependencies]
serde = "1"

[target.'cfg(unix)'.dependencies]
library = { path = "../crates/library" }

[dev-dependencies]
other = { path = "../crates/other" }
"""


class CargoChanges(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.workspace = Path(directory.name)
        self.write("Cargo.toml", "[workspace]\nmembers = ['crates/*', 'app']\n")
        for name, path in {"app": "app", "library": "crates/library", "other": "crates/other"}.items():
            self.write(f"{path}/Cargo.toml", f'[package]\nname = "{name}"\n')
        self.write("app/Cargo.toml", APP_MANIFEST)
        self.write("Cargo.lock", LOCK.format(serde="1.0.0"))
        for command in (["init", "-q"], ["add", "."], ["-c", "user.name=t", "-c", "user.email=t", "commit", "-qm", "base"]):
            subprocess.run(["git", *command], cwd=self.workspace, check=True)

    def write(self, path, text):
        file = self.workspace / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text, encoding="utf-8")

    def changes(self, *roots, paths, base="HEAD"):
        command = [sys.executable, str(SCRIPT), base, *roots]
        result = subprocess.run(
            command, cwd=self.workspace, input="\n".join(paths), capture_output=True, text=True, check=True
        )
        return result.stdout.split()

    def test_a_file_changes_its_package_for_every_root_that_depends_on_it(self):
        # Act / Assert
        self.assertEqual(self.changes("app", paths=["crates/library/src/lib.rs"]), ["library"])
        self.assertEqual(self.changes("other", paths=["crates/library/src/lib.rs"]), [])

    def test_a_dev_dependency_does_not_count(self):
        # Act / Assert
        self.assertEqual(self.changes("app", paths=["crates/other/src/lib.rs"]), [])

    def test_files_no_package_is_built_from_change_nothing(self):
        # Arrange
        paths = ["app/README.md", "app/tests/case.rs", "app/web/page.test.ts", "application/main.rs", "docs/app"]

        # Act / Assert
        self.assertEqual(self.changes("app", paths=paths), [])

    def test_a_lock_entry_counts_only_when_it_differs_from_the_base(self):
        # Arrange
        self.write("Cargo.lock", LOCK.format(serde="1.0.1"))

        # Act / Assert
        self.assertEqual(self.changes("app", paths=["Cargo.lock"]), ["serde"])
        self.assertEqual(self.changes("other", paths=["Cargo.lock"]), [])

    def test_without_a_base_every_lock_entry_counts(self):
        # Act / Assert
        self.assertEqual(self.changes("app", paths=["Cargo.lock"], base=""), ["app", "library", "serde"])


if __name__ == "__main__":
    unittest.main()

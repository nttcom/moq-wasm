"""Run with: python3 -m unittest discover .github/scripts"""

import re
import tomllib
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
E2E = REPO / ".github/workflows/e2e.yml"
RELAY_MANIFEST = REPO / "services/relay/Cargo.toml"
# Build dependencies run when `cargo build -p relay` compiles the image, so they
# can change the binary; dev-dependencies are not built.
DEPENDENCY_TABLES = ("dependencies", "build-dependencies")


def manifest_path_deps(manifest):
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    tables = [data]
    tables.extend(data.get("target", {}).values())
    for table in tables:
        for name in DEPENDENCY_TABLES:
            for spec in table.get(name, {}).values():
                if isinstance(spec, dict) and "path" in spec:
                    yield manifest.parent / spec["path"]


def relay_input_dirs():
    directories = set()
    pending = [RELAY_MANIFEST]
    seen = set()
    while pending:
        manifest = pending.pop()
        if manifest in seen:
            continue
        seen.add(manifest)
        directories.add(manifest.parent.relative_to(REPO).as_posix())
        for dependency in manifest_path_deps(manifest):
            pending.append((dependency / "Cargo.toml").resolve())
    return directories


def relay_image_hash_globs():
    workflow = E2E.read_text(encoding="utf-8")
    match = re.search(r"RELAY_IMAGE_TAG: \$\{\{ hashFiles\(([^)]*)\) \}\}", workflow)
    if not match:
        raise AssertionError("e2e.yml has no RELAY_IMAGE_TAG hashFiles call")
    entries = re.findall(r"'([^']*)'", match.group(1))
    return {entry.removesuffix("/**") for entry in entries if entry.endswith("/**")}


class RelayImageHashInputs(unittest.TestCase):
    def test_relay_image_hash_matches_path_dependencies(self):
        # Arrange
        expected = relay_input_dirs()

        # Act
        actual = relay_image_hash_globs()

        # Assert
        self.assertEqual(actual, expected, "e2e.yml RELAY_IMAGE_TAG hashFiles directories")


if __name__ == "__main__":
    unittest.main()

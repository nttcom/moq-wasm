"""Run with: python3 -m unittest discover .github/scripts"""

import re
import unittest

from cargo_changes import dependency_closure, package_directories
from e2e_workflow import REPO, WORKFLOW


def relay_image_hash_globs():
    workflow = WORKFLOW.read_text(encoding="utf-8")
    match = re.search(r"RELAY_IMAGE_TAG: \$\{\{ hashFiles\(([^)]*)\) \}\}", workflow)
    if not match:
        raise AssertionError("e2e.yml has no RELAY_IMAGE_TAG hashFiles call")
    entries = re.findall(r"'([^']*)'", match.group(1))
    return {entry.removesuffix("/**") for entry in entries if entry.endswith("/**")}


class RelayImageHashInputs(unittest.TestCase):
    def test_relay_image_hash_matches_path_dependencies(self):
        # Arrange
        built = dependency_closure(REPO, ["relay"])
        expected = {directory for name, directory in package_directories(REPO).items() if name in built}

        # Act
        actual = relay_image_hash_globs()

        # Assert
        self.assertEqual(actual, expected, "e2e.yml RELAY_IMAGE_TAG hashFiles directories")


if __name__ == "__main__":
    unittest.main()

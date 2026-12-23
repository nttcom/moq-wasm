"""Run with: python3 -m unittest discover .github/scripts"""

import re
import unittest

from e2e_workflow import WORKFLOW, dependency_closure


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
        expected = dependency_closure(["relay"])

        # Act
        actual = relay_image_hash_globs()

        # Assert
        self.assertEqual(actual, expected, "e2e.yml RELAY_IMAGE_TAG hashFiles directories")


if __name__ == "__main__":
    unittest.main()

"""Run with: python3 -m unittest discover .github/scripts"""

import re
import unittest

from e2e_workflow import REPO, dependency_closure, workspace_path_dependencies

E2E = REPO / ".github/workflows/e2e.yml"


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
        _, dependencies = workspace_path_dependencies()
        expected = dependency_closure(["relay"], dependencies)

        # Act
        actual = relay_image_hash_globs()

        # Assert
        self.assertEqual(actual, expected, "e2e.yml RELAY_IMAGE_TAG hashFiles directories")


if __name__ == "__main__":
    unittest.main()

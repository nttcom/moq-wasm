"""Run with: python3 -m unittest discover .github/scripts"""

import os
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

ACTION = Path(__file__).resolve().parents[1] / "actions/list-changed-files/action.yml"


def script():
    return textwrap.dedent(ACTION.read_text(encoding="utf-8").split("      run: |\n")[1])


class ListChangedFiles(unittest.TestCase):
    def test_a_renamed_file_lists_its_old_and_new_paths(self):
        # Arrange
        with tempfile.TemporaryDirectory() as directory:
            def git(*arguments):
                command = ["git", "-c", "user.name=a", "-c", "user.email=a@example.com", *arguments]
                return subprocess.run(command, cwd=directory, capture_output=True, text=True, check=True).stdout.strip()

            git("init", "-q")
            Path(directory, "old.rs").write_text("fn main() {}\n")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("mv", "old.rs", "new.rs")
            git("commit", "-qm", "move")
            environment = {**os.environ, "EVENT_NAME": "push", "BEFORE": base, "GITHUB_OUTPUT": os.devnull}

            # Act
            subprocess.run(["bash", "-c", script()], cwd=directory, env=environment, check=True)

            # Assert
            listed = Path(directory, "changed-files.txt").read_text().splitlines()
            self.assertEqual(listed, ["new.rs", "old.rs"])


if __name__ == "__main__":
    unittest.main()

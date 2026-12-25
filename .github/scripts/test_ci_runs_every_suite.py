"""Run with: python3 -m unittest discover .github/scripts"""

import re
import subprocess
import unittest

from e2e_workflow import PYTHON_WORKFLOW, REPO, WORKFLOW, on_paths, suite_patterns

COMMENT = re.compile(r"^\s*#.*\n|[ \t]#.*", re.M)
STEP = re.compile(r"^ {6}- .*\n(?:(?: {8}.*)?\n)*", re.M)
COMMANDS = re.compile(r"^ {8}run:(.*\n(?:(?: {10}.*)?\n)*)", re.M)
DIRECTORY = re.compile(r"^ {8}working-directory: (.+)", re.M)
MATRIX = re.compile(r"\$\{\{ matrix\.(\w+) \}\}")
# At the start of a command, after its environment: a script that is only an argument is not run.
SUITE_SCRIPT = re.compile(r"""^\s*(?:\w+=(?:"[^"]*"|\S*) )*\./(tests/[^/]+/run\.sh)""", re.M)
PYTEST = re.compile(r"^\s*uv run(?: .*)? pytest(?!\S)", re.M)


def starts_for(path, filters):
    """Whether a change of `path` starts the workflow: the last pattern that matches decides."""
    starts = False
    for pattern in filters:
        # `*` stops at a slash and `**` does not.
        regex = re.escape(pattern.removeprefix("!")).replace(r"\*\*", ".*").replace(r"\*", "[^/]*")
        if re.fullmatch(regex, path):
            starts = not pattern.startswith("!")
    return starts


def steps():
    """Commands and working directory of every step, with the text of its workflow."""
    for workflow in sorted((REPO / ".github/workflows").glob("*.yml")):
        text = COMMENT.sub("", workflow.read_text(encoding="utf-8"))
        for step in STEP.findall(text):
            step = step.replace("- ", "  ", 1)
            commands, directory = COMMANDS.search(step), DIRECTORY.search(step)
            yield commands[1] if commands else "", directory[1] if directory else "", text


def filled(value, workflow_text):
    """`value` once per value that the changes job can give the `matrix.<key>` in it."""
    key = MATRIX.search(value)
    if not key:
        return [value]
    if key[1] == "suite":
        lists = re.findall(r"(?:compose_suites\+=\(|for suite in )([^);]+)", workflow_text)
        values = " ".join(lists).split()
    else:
        values = re.findall(rf'"{key[1]}":"([^"]+)"', workflow_text)
    return [value.replace(key[0], each) for each in values]


class CiRunsEverySuite(unittest.TestCase):
    def test_a_workflow_starts_for_every_path_it_selects_a_suite_on(self):
        for workflow in (WORKFLOW, PYTHON_WORKFLOW):
            # Arrange
            filters = on_paths(workflow)
            selecting = {pattern for patterns in suite_patterns(workflow).values() for pattern in patterns}

            # Act: a `*` of a shell pattern also matches files in subdirectories
            missing = [pattern for pattern in sorted(selecting) if not starts_for(pattern.replace("*", "a/b"), filters)]

            # Assert
            with self.subTest(workflow=workflow.name):
                self.assertEqual(missing, [], f"add these to on.pull_request.paths of {workflow.name}")

    def test_every_suite_script_is_run(self):
        # Arrange
        scripts = {path.relative_to(REPO).as_posix() for path in REPO.glob("tests/*/run.sh")}

        # Act
        run = {
            path
            for commands, _, text in steps()
            for script in SUITE_SCRIPT.findall(commands)
            for path in filled(script, text)
        }

        # Assert
        self.assertEqual(sorted(scripts - run), [], "no workflow runs these: add a step with the line `./tests/<suite>/run.sh`, or a suite to compose_suites in e2e.yml")

    def test_every_example_with_tests_is_tested(self):
        # Arrange
        listing = subprocess.run(
            ["git", "ls-files", "examples/python/*/test_*.py", "services/model-servers/*/test_*.py"], cwd=REPO, check=True, capture_output=True, text=True
        )
        projects = {"/".join(path.split("/")[:3]) for path in listing.stdout.splitlines()}

        # Act
        tested = {
            path
            for commands, directory, text in steps()
            if PYTEST.search(commands)
            for path in filled(directory, text)
        }

        # Assert
        self.assertEqual(sorted(projects - tested), [], "no workflow step has the line `uv run pytest` and one of these as its working-directory")


if __name__ == "__main__":
    unittest.main()

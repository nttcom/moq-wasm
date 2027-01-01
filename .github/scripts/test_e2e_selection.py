"""Run with: python3 -m unittest discover .github/scripts"""

import json
import os
import re
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from e2e_workflow import REPO, WORKFLOW

FILTER_STEP = re.compile(r"- name: Detect changed E2E inputs\n(?:.*\n)*?        run: \|\n((?: {10}.*\n|\n)+)")
JOBS = {
    "console",
    "cross_version",
    "live_translate",
    "live_viewer",
    "media",
    "meeting",
    "meeting_transcription",
    "message",
    "robot_teleop",
    "sip_gateway",
}
BOT_EXAMPLES = {"camera_detection", "chat_moderation", "ptz_tracking"}
COMPOSE_SUITES = {
    "auth",
    "cache-eviction",
    "cascading-relay",
    "compat",
    "fetch",
    "live-translate",
    "moqtsink",
    "multiple-publishers",
    "object-dedup",
}


def bash_is_old():
    version = subprocess.run(["bash", "-c", "echo $BASH_VERSINFO"], capture_output=True, text=True)
    return int(version.stdout) < 5


def selected_by(*paths):
    """The suites the changes job of e2e.yml selects when `paths` change."""
    script = textwrap.dedent(FILTER_STEP.search(WORKFLOW.read_text(encoding="utf-8"))[1])
    with tempfile.TemporaryDirectory() as directory:
        for entry in REPO.iterdir():
            (Path(directory) / entry.name).symlink_to(entry)
        (Path(directory) / "changed-files.txt").write_text("\n".join(paths) + "\n", encoding="utf-8")
        output = Path(directory) / "github-output"
        environment = {**os.environ, "DIFF_BASE": "HEAD", "GITHUB_OUTPUT": str(output)}
        subprocess.run(["bash", "-c", script], cwd=directory, env=environment, check=True)
        outputs = dict(line.split("=", 1) for line in output.read_text(encoding="utf-8").splitlines())
    jobs = {job for job in JOBS if outputs[job] == "true"}
    bot_examples = {row["example"] for row in json.loads(outputs["bot_examples"])}
    return jobs | bot_examples | set(json.loads(outputs["compose_suites"]))


@unittest.skipIf(bash_is_old(), "the runners have bash 5")
class E2ESelection(unittest.TestCase):
    def test_a_crate_every_suite_builds_selects_every_suite(self):
        # Act / Assert
        self.assertEqual(selected_by("crates/moqt/src/lib.rs"), JOBS | BOT_EXAMPLES | COMPOSE_SUITES)

    def test_a_crate_selects_only_the_suites_that_build_it(self):
        # Arrange
        expected = {
            "crates/noise-suppressor/src/lib.rs": {
                "auth",
                "camera_detection",
                "chat_moderation",
                "console",
                "live-translate",
                "live_translate",
                "live_viewer",
                "media",
                "meeting",
                "meeting_transcription",
                "message",
                "ptz_tracking",
                "robot_teleop",
                "sip_gateway",
            },
            "crates/transcode/src/lib.rs": {"console", "live_viewer", "robot_teleop"},
            "examples/rust/live-translate/src/main.rs": {"live-translate", "live_translate"},
            "examples/rust/moq-cli/src/main.rs": {"auth", "ptz_tracking"},
            "examples/rust/moq-robot-policy/src/main.rs": {"robot_teleop"},
            "examples/rust/moq-robot-sim/src/main.rs": {"robot_teleop"},
            "sdk/gstreamer/src/lib.rs": {"moqtsink"},
            "sdk/python/src/lib.rs": {
                "camera_detection",
                "chat_moderation",
                "meeting_transcription",
                "ptz_tracking",
            },
            "services/bot-dispatcher/src/main.rs": {
                "camera_detection",
                "chat_moderation",
                "console",
                "live_viewer",
                "meeting_transcription",
                "ptz_tracking",
                "robot_teleop",
            },
            "services/console/src/main.rs": {"console"},
            "services/ingest-gateway/src/main.rs": {"live_viewer"},
            "services/recorder/src/main.rs": {"console", "live_viewer", "robot_teleop"},
            "services/sip-gateway/src/main.rs": {"sip_gateway"},
            "services/temporary-apps/src/main.rs": {
                "camera_detection",
                "chat_moderation",
                "live_translate",
                "meeting_transcription",
                "ptz_tracking",
            },
        }

        for path, suites in expected.items():
            with self.subTest(path):
                # Act / Assert
                self.assertEqual(selected_by(path), suites)

    def test_a_test_client_selects_its_suite(self):
        # Act / Assert
        self.assertEqual(selected_by("tests/fetch-e2e/run.sh"), {"fetch"})

    def test_unit_tests_and_markdown_select_nothing(self):
        # Act
        selected = selected_by("sdk/js/src/index.test.ts", "sdk/python/tests/conftest.py", "crates/moqt/README.md")

        # Assert
        self.assertEqual(selected, set())


if __name__ == "__main__":
    unittest.main()

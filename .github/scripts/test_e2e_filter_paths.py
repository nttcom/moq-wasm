"""Run with: python3 -m unittest discover .github/scripts"""

import fnmatch
import re
import unittest
from pathlib import Path

from e2e_workflow import WORKFLOW, case_blocks

REPO = Path(__file__).resolve().parents[2]
BROWSER_ROOTS = ("tests/browser-e2e/", "examples/browser/test-pages/")
IMPORT = re.compile(r"""(?:from\s+|import\s*\(\s*|import\s+)["']([^"']+)["']""")
TEST_PAGE = re.compile(r"""["']/moq-wasm/test-pages/([^"']+)["']""")
EXTENSIONS = ("", ".ts", ".tsx", ".mjs", ".js")
INDEX_FILES = ("index.ts", "index.tsx", "index.js", "index.mjs")
PATH_ON_COMMAND = re.compile(r"tests/browser-e2e/[\w./-]+\.(?:mjs|spec\.ts)")
NODE_PATH = re.compile(r"\bnode\s+(tests/browser-e2e/[\w./-]+\.mjs)")
# The changes job passes these runners to `node ${{ matrix.runner }}` as JSON matrix rows.
MATRIX_RUNNER = re.compile(r'"runner":"(tests/browser-e2e/[\w./-]+\.mjs)"')

# Runners and specs each browser E2E job runs, from e2e.yml jobs, matrix rows,
# and examples/browser/package.json e2e scripts.
BROWSER_JOBS = {
    "media": (
        "tests/browser-e2e/run-media-e2e.mjs",
        "tests/browser-e2e/run-media-dred-e2e.mjs",
        "tests/browser-e2e/specs/media/media-e2e.spec.ts",
        "tests/browser-e2e/specs/media/media-dred-e2e.spec.ts",
        "tests/browser-e2e/specs/media/media-cmaf-e2e.spec.ts",
        "tests/browser-e2e/specs/media/remote-broadcast-e2e.spec.ts",
        "tests/browser-e2e/specs/media/skip-silence-e2e.spec.ts",
        "tests/browser-e2e/run-e2ee-e2e.mjs",
        "tests/browser-e2e/specs/e2ee/e2ee-e2e.spec.ts",
    ),
    "message": (
        "tests/browser-e2e/run-message-e2e.mjs",
        "tests/browser-e2e/run-datagram-e2e.mjs",
        "tests/browser-e2e/run-whiteboard-e2e.mjs",
        "tests/browser-e2e/specs/messaging/message-e2e.spec.ts",
        "tests/browser-e2e/specs/messaging/datagram-e2e.spec.ts",
        "tests/browser-e2e/specs/messaging/whiteboard-e2e.spec.ts",
    ),
    "robot_teleop": (
        "tests/browser-e2e/run-robot-teleop-e2e.mjs",
        "tests/browser-e2e/specs/robot-teleop/robot-teleop-e2e.spec.ts",
    ),
    "chat_moderation": (
        "tests/browser-e2e/run-chat-moderation-e2e.mjs",
        "tests/browser-e2e/specs/bots/chat-moderation-e2e.spec.ts",
    ),
    "meeting_transcription": (
        "tests/browser-e2e/run-meeting-transcription-e2e.mjs",
        "tests/browser-e2e/specs/meeting/meeting-transcription-e2e.spec.ts",
    ),
    "camera_detection": (
        "tests/browser-e2e/run-camera-detection-e2e.mjs",
        "tests/browser-e2e/specs/bots/camera-detection-e2e.spec.ts",
    ),
    "ptz_tracking": (
        "tests/browser-e2e/run-ptz-tracking-e2e.mjs",
        "tests/browser-e2e/specs/bots/ptz-tracking-e2e.spec.ts",
    ),
    "live_viewer": (
        "tests/browser-e2e/run-live-viewer-e2e.mjs",
        "tests/browser-e2e/run-goaway-e2e.mjs",
        "tests/browser-e2e/specs/live-viewer/live-viewer-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-delivery-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/embed-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/onvif-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-mp4-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/recorder-serve-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/recorder-archive-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/playback-group-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-vod-e2e.spec.ts",
        "tests/browser-e2e/specs/goaway/goaway-e2e.spec.ts",
        "tests/browser-e2e/specs/goaway/recorder-goaway-e2e.spec.ts",
        "tests/browser-e2e/specs/goaway/meeting-goaway-e2e.spec.ts",
    ),
    "live_translate": (
        "tests/browser-e2e/run-live-translate-e2e.mjs",
        "tests/browser-e2e/specs/live-translate/live-translate-e2e.spec.ts",
    ),
    "meeting": (
        "tests/browser-e2e/run-meeting-e2e.mjs",
        "tests/browser-e2e/specs/meeting/meeting-e2e.spec.ts",
    ),
    "console": (
        "tests/browser-e2e/run-console-e2e.mjs",
        "tests/browser-e2e/specs/console/console-e2e.spec.ts",
    ),
}

NOT_IN_CI = {
    "tests/browser-e2e/specs/phone/phone-e2e.spec.ts": "runs only in tests/sip-gateway-e2e/run.sh",
}

# Shared setup step, not a browser E2E job runner.
WORKFLOW_SETUP = {"tests/browser-e2e/setup-media-e2e.mjs"}


def workflow_commands():
    """Browser E2E paths a `run:` step executes or a matrix `specs:` or `runner` entry passes."""
    text = WORKFLOW.read_text(encoding="utf-8")
    lines = text.splitlines()
    paths = set(MATRIX_RUNNER.findall(text))
    index = 0
    while index < len(lines):
        match = re.match(r"^\s*(?:-\s+)?(run|specs):\s*(.*)$", lines[index])
        if not match:
            index += 1
            continue
        key, rest = match.group(1), match.group(2).strip()
        index += 1
        if rest in ("|", ">", "|-", ">-"):
            indent = len(lines[index - 1]) - len(lines[index - 1].lstrip())
            while index < len(lines):
                line = lines[index]
                if line.strip() and len(line) - len(line.lstrip()) <= indent:
                    break
                pattern = PATH_ON_COMMAND if key == "specs" else NODE_PATH
                paths.update(pattern.findall(line))
                index += 1
            continue
        paths.update(PATH_ON_COMMAND.findall(rest))
    return paths


def case_patterns():
    """Maps each changes-job output variable to the path patterns that set it."""
    patterns = {}
    for block_patterns, body, _ in case_blocks():
        for statement in body:
            match = re.fullmatch(r"([a-z_]+)=true", statement)
            if match:
                patterns.setdefault(match.group(1), []).extend(block_patterns)
    return patterns


def resolve_import(source, specifier):
    if not specifier.startswith("."):
        return None
    base = (source.parent / specifier.split("?")[0].split("#")[0]).resolve()
    try:
        relative = base.relative_to(REPO).as_posix()
    except ValueError:
        return None
    for suffix in EXTENSIONS:
        candidate = REPO / (relative + suffix)
        if candidate.is_file():
            return candidate.relative_to(REPO).as_posix()
    for name in INDEX_FILES:
        candidate = base / name
        if candidate.is_file():
            return candidate.relative_to(REPO).as_posix()
    return None


def in_browser_roots(path):
    return path.startswith(BROWSER_ROOTS)


def import_closure(entries):
    seen = set()
    queue = [entry for entry in entries if in_browser_roots(entry)]
    while queue:
        path = queue.pop()
        if path in seen:
            continue
        file = REPO / path
        if not file.is_file():
            continue
        seen.add(path)
        if file.suffix not in (".ts", ".tsx", ".mjs", ".js"):
            continue
        text = file.read_text(encoding="utf-8")
        for specifier in IMPORT.findall(text):
            target = resolve_import(file, specifier)
            if target and in_browser_roots(target) and target not in seen:
                queue.append(target)
        for page in TEST_PAGE.findall(text):
            path_in_pages = page.split("?")[0].split("#")[0]
            target = f"examples/browser/test-pages/{path_in_pages}"
            if in_browser_roots(target) and target not in seen and (REPO / target).is_file():
                queue.append(target)
    return seen


class BrowserE2EFilterPaths(unittest.TestCase):
    def test_browser_job_entries_exist(self):
        # Act / Assert
        for job, entries in BROWSER_JOBS.items():
            for entry in entries:
                with self.subTest(job=job, entry=entry):
                    self.assertTrue((REPO / entry).is_file(), f"{entry} does not exist")

    def test_every_spec_is_run_or_excluded(self):
        # Arrange
        listed = {entry for entries in BROWSER_JOBS.values() for entry in entries}
        specs = {
            path.relative_to(REPO).as_posix()
            for path in REPO.glob("tests/browser-e2e/specs/**/*.spec.ts")
        }

        # Act / Assert
        self.assertEqual(sorted(specs - listed - NOT_IN_CI.keys()), [])

    def test_not_in_ci_entries_exist_and_are_not_run(self):
        # Arrange
        listed = {entry for entries in BROWSER_JOBS.values() for entry in entries}

        # Act / Assert
        for entry in NOT_IN_CI:
            with self.subTest(entry=entry):
                self.assertTrue((REPO / entry).is_file(), f"{entry} does not exist")
                self.assertNotIn(entry, listed)

    def test_matrix_specs_in_table_are_run(self):
        # Arrange: live-viewer specs run only through the live_viewer matrix `specs:` rows
        matrix_specs = {
            entry
            for entry in BROWSER_JOBS["live_viewer"]
            if entry.startswith("tests/browser-e2e/specs/live-viewer/")
        }

        # Act / Assert
        self.assertEqual(sorted(matrix_specs - workflow_commands()), [])

    def test_runners_in_table_are_run(self):
        # Arrange
        runners = {entry for entries in BROWSER_JOBS.values() for entry in entries if entry.endswith(".mjs")}

        # Act / Assert
        self.assertEqual(sorted(runners - workflow_commands()), [])

    def test_workflow_commands_are_in_table(self):
        # Arrange
        listed = {entry for entries in BROWSER_JOBS.values() for entry in entries}

        # Act / Assert
        self.assertEqual(
            sorted(workflow_commands() - listed - WORKFLOW_SETUP),
            [],
            "e2e.yml runs a path missing from BROWSER_JOBS or WORKFLOW_SETUP",
        )

    def test_import_closures_are_selected_by_changes_job(self):
        # Arrange
        patterns = case_patterns()

        # Act / Assert
        for job, entries in BROWSER_JOBS.items():
            with self.subTest(job=job):
                job_patterns = patterns.get(job, [])
                unmatched = sorted(
                    path
                    for path in import_closure(entries)
                    if not any(fnmatch.fnmatchcase(path, pattern) for pattern in job_patterns)
                )
                self.assertEqual(
                    unmatched,
                    [],
                    f"e2e.yml changes case for {job} does not select imported files",
                )


if __name__ == "__main__":
    unittest.main()

"""Run with: python3 -m unittest discover .github/scripts"""

import importlib.util
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("check_repo_rules", Path(__file__).with_name("check-repo-rules.py"))
check = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check)

TEST_FILE = "sdk/python/tests/test_a.py"


def keys(path, source):
    return [violation.key for violation in check.violations(path, source)]


class FixedWaits(unittest.TestCase):
    def test_a_fixed_sleep_is_reported(self):
        self.assertEqual(keys(TEST_FILE, "async def test():\n    await asyncio.sleep(0.1)\n"), ["asyncio.sleep(0.1)"])

    def test_yielding_polling_and_virtual_time_are_not_reported(self):
        for source in (
            "async def test():\n    await asyncio.sleep(0)\n",
            "async def test():\n    while not done:\n        await asyncio.sleep(0.01)\n",
            "async def test(virtual_room_clock):\n    await asyncio.sleep(5)\n",
        ):
            self.assertEqual(keys(TEST_FILE, source), [])

    def test_code_outside_tests_may_sleep(self):
        self.assertEqual(keys("sdk/python/python/moq_wasm/a.py", "time.sleep(1)\n"), [])

    def test_only_a_complete_exception_comment_exempts_a_line(self):
        line = "time.sleep(1)  # rule-exception: {}\n"
        self.assertEqual(keys(TEST_FILE, line.format("slow decoder; until 2999-01-01; approved by someone")), [])
        self.assertEqual(keys(TEST_FILE, line.format("slow decoder")), ["time.sleep(1)"])


class LogFields(unittest.TestCase):
    def setUp(self):
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(Path(__file__).parents[2])

    def test_unknown_fields_and_values_in_the_message_are_reported(self):
        for source, key in (
            ('tracing::info!(request_id, %reason, "refused");', "field reason"),
            ('warn!(namespace = %join(a, b), "refused");', "field namespace"),
            ('tracing::error!("failed: {error}");', 'message "failed: {error}"'),
            ('info_span!("relay.session", session.id = 1);', "field session.id"),
            ('#[tracing::instrument(skip_all, fields(uid = 1))]', "field uid"),
        ):
            self.assertEqual(keys("crates/moqt/src/a.rs", source), [key])

    def test_vocabulary_debug_logs_and_format_arguments_are_not_reported(self):
        for source in (
            'tracing::info!(target: "a", error = %format!("{error:#}"), request_id = 1, "refused"); // info!(x)',
            'tracing::debug!(reason, "refused {}", 1);',
            '#[tracing::instrument(level = "debug", fields(uid = 1))]',
        ):
            self.assertEqual(keys("crates/moqt/src/a.rs", source), [])


class AgainstBase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(directory.name)
        self.git("init", "-q")
        self.write("time.sleep(1)\n")
        self.git("add", ".")
        self.git("-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-qm", "base")

    def git(self, *arguments):
        subprocess.run(["git", *arguments], check=True)

    def write(self, source):
        Path(TEST_FILE).parent.mkdir(parents=True, exist_ok=True)
        Path(TEST_FILE).write_text(source)

    def test_a_violation_that_moved_is_not_reported(self):
        self.write("import time\n\n\ntime.sleep(1)\n")
        self.assertEqual(check.added_violations("HEAD"), [])

    def test_only_the_added_one_of_two_equal_violations_is_reported(self):
        self.write("time.sleep(1)\nx = 1\ntime.sleep(1)\n")
        self.assertEqual([violation.line for _, violation in check.added_violations("HEAD")], [3])

    def test_an_expired_exception_is_reported(self):
        # Split, so the check does not find an expired exception in this file.
        self.write("time.sleep(1)  # rule-" "exception: slow; until 2020-01-01; approved by someone\n")
        self.assertEqual([path for path, _ in check.expired_exceptions()], [TEST_FILE])


if __name__ == "__main__":
    unittest.main()

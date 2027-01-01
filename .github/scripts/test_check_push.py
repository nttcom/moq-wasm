"""Run with: python3 -m unittest discover .github/scripts"""

import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HOOKS = Path(__file__).resolve().parents[2] / ".claude/hooks"
sys.path.insert(0, str(HOOKS))
SPEC = importlib.util.spec_from_file_location("check_push", HOOKS / "check-push.py")
hook = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(hook)


def result(returncode=0, stderr="", stdout=""):
    return mock.Mock(returncode=returncode, stderr=stderr, stdout=stdout)


class PushDirectories(unittest.TestCase):
    def test_push_commands_and_their_checkouts(self):
        self.assertEqual(hook.push_directories("git push -u origin b", "/repo"), ["/repo"])
        self.assertEqual(hook.push_directories("cd sub && git push", "/repo"), ["/repo/sub"])
        self.assertEqual(hook.push_directories("git -C other push", "/repo"), ["/repo/other"])
        self.assertEqual(hook.push_directories("git status && git -C /abs push", "/repo"), ["/abs"])
        self.assertEqual(hook.push_directories("FOO=1 git push", "/repo"), ["/repo"])

    def test_a_push_after_shell_reserved_words_is_found(self):
        for command in (
            "if true; then git push; fi",
            "if false; then :; else git push; fi",
            "for b in x; do git push; done",
            "! git push",
            "{ git push; }",
            "time git push",
            "time -p git push",
        ):
            with self.subTest(command=command):
                self.assertEqual(hook.push_directories(command, "/repo"), ["/repo"])

    def test_a_cd_in_a_subshell_ends_with_the_subshell(self):
        for command in (
            "(cd other && ls); git push",
            "(cd other); git push",
            "x=$(cd other && pwd)\ngit push",
            "(cd other; ls) && git push",
        ):
            with self.subTest(command=command):
                self.assertEqual(hook.push_directories(command, "/repo"), ["/repo"])
        self.assertEqual(hook.push_directories("(cd other && git push)", "/repo"), ["/repo/other"])

    def test_a_push_after_a_conditional_cd_checks_both_directories(self):
        for command in (
            "if false; then cd other; fi; git push",
            "if false; then cd other; else :; fi; git push",
            "for d in x; do cd other; done; git push",
            "while false; do cd other; done && git push",
            "case x in y) cd other;; esac; git push",
            "false && cd other; git push",
            "false &&\ncd other\ngit push",
            "true || cd other && git push",
            "false && cd other && (ls)\ngit push",
        ):
            with self.subTest(command=command):
                self.assertEqual(sorted(hook.push_directories(command, "/repo")), ["/repo", "/repo/other"])

    def test_a_push_inside_a_branch_follows_the_cd_of_that_branch_only(self):
        self.assertEqual(hook.push_directories("if true; then cd other && git push; fi", "/repo"), ["/repo/other"])
        self.assertEqual(hook.push_directories("if true; then cd other; else git push; fi", "/repo"), ["/repo"])
        self.assertEqual(hook.push_directories("case x in a) cd other;; b) git push;; esac", "/repo"), ["/repo"])
        self.assertEqual(hook.push_directories("cd other || exit 1; git push", "/repo"), ["/repo/other"])

    def test_non_push_commands_are_ignored(self):
        for command in ("git status", "echo git push", "git log --grep push", "cd sub && git status", "git push origin --delete b"):
            self.assertEqual(hook.push_directories(command, "/repo"), [])


class Check(unittest.TestCase):
    def test_a_clean_checkout_passes(self):
        with mock.patch.object(hook, "run", return_value=result()):
            self.assertIsNone(hook.check("/repo"))

    def test_a_stale_lockfile_and_unformatted_code_are_denied_with_the_fix(self):
        def run(directory, *arguments):
            if arguments[1] == "metadata":
                return result(1, stderr="error: cannot update the lock file /repo/Cargo.lock because --locked was passed to prevent this")
            return result(1, stdout="Diff in src/lib.rs:1:")

        with mock.patch.object(hook, "run", side_effect=run):
            reason = hook.check("/repo")
        self.assertIn("Cargo.lock is out of date", reason)
        self.assertIn("cargo metadata --format-version 1", reason)
        self.assertIn("formatting is not clean", reason)
        self.assertIn("cargo fmt --all", reason)

    def test_other_cargo_failures_pass(self):
        with mock.patch.object(hook, "run", return_value=result(1, stderr="error: failed to download from the registry")):
            self.assertIsNone(hook.check("/repo"))

    def test_main_lets_a_push_from_an_expanded_path_through(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "Cargo.toml").write_text("")
            call = {"tool_input": {"command": 'cd "$(git rev-parse --show-toplevel)" && git push'}, "cwd": directory}
            stale = result(1, stderr="because --locked was passed")
            with mock.patch("sys.stdin", io.StringIO(json.dumps(call))), mock.patch("sys.stdout", io.StringIO()) as out:
                with mock.patch.object(hook, "run", return_value=stale):
                    hook.main()
            self.assertEqual(out.getvalue(), "")

    def test_main_denies_a_push_only_when_a_check_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "Cargo.toml").write_text("")
            call = {"tool_input": {"command": "git push"}, "cwd": directory}
            with mock.patch("sys.stdin", io.StringIO(json.dumps(call))), mock.patch("sys.stdout", io.StringIO()) as out:
                with mock.patch.object(hook, "run", return_value=result(1, stderr="error: cannot update the lock file /repo/Cargo.lock because --locked was passed to prevent this")):
                    hook.main()
            decision = json.loads(out.getvalue())["hookSpecificOutput"]
            self.assertEqual(decision["permissionDecision"], "deny")
            self.assertIn(f"{directory}: Cargo.lock is out of date", decision["permissionDecisionReason"])

            with mock.patch("sys.stdin", io.StringIO(json.dumps(call))), mock.patch("sys.stdout", io.StringIO()) as out:
                with mock.patch.object(hook, "run", return_value=result()):
                    hook.main()
            self.assertEqual(out.getvalue(), "")


if __name__ == "__main__":
    unittest.main()

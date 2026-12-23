"""Run with: python3 -m unittest discover .github/scripts"""

import importlib.util
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SPEC = importlib.util.spec_from_file_location("reply_language", Path(__file__).resolve().parents[2] / ".claude/hooks/reply-language.py")
hook = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(hook)

ENGLISH_REPLY = "I updated the parser and added the requested regression tests to the crate."


def user(content, **extra):
    return {"type": "user", "message": {"role": "user", "content": content}, **extra}


def assistant(content):
    blocks = [{"type": "text", "text": content}] if isinstance(content, str) else content
    return {"type": "assistant", "message": {"role": "assistant", "content": blocks}}


class ReplyLanguage(unittest.TestCase):
    def call(self, entries, **extra):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name, "transcript.jsonl")
        path.write_text("\n".join(json.dumps(entry) for entry in entries) + "\n")
        return hook.block_reason({"transcript_path": str(path), "stop_hook_active": False, **extra})

    def test_a_japanese_human_message_and_an_english_reply_blocks(self):
        self.assertIsNotNone(self.call([user("日本語で回答して"), assistant(ENGLISH_REPLY)]))

    def test_japanese_or_short_replies_do_not_block(self):
        self.assertIsNone(self.call([user("日本語で回答して"), assistant("修正しました。")]))
        self.assertIsNone(self.call([user("日本語で回答して"), assistant("Done.")]))

    def test_code_and_urls_are_removed_before_judging(self):
        reply = f"Run `cargo test` and see https://example.com/日本語 for details about the change."
        self.assertIsNotNone(self.call([user("日本語で回答して"), assistant(reply)]))

    def test_japanese_only_in_quotes_code_or_pastes_does_not_block(self):
        for message in (
            'Rename the label "参加する" to "Join"',
            "Rename `参加する` to `Join`",
            '<pasted_content id="a">\n接続に失敗しました\n</pasted_content id="a">\nWhat is this log?',
        ):
            self.assertIsNone(self.call([user(message), assistant(ENGLISH_REPLY)]))

    def test_injected_user_entries_are_ignored(self):
        injected = [
            user("日本語で回答して", isMeta=True),
            user("This session is being continued from a previous conversation 日本語"),
            user("<system-reminder>日本語</system-reminder>"),
            user("<task-notification>日本語</task-notification>"),
            user("Delegated task node:日本語"),
            user("[T3 Code: the agent sent 日本語]"),
            user("Base directory for this skill: 日本語"),
            user([{"type": "tool_result", "content": "日本語"}]),
        ]
        self.assertIsNone(self.call([user("Please fix the bug in the parser and tests."), *injected, assistant(ENGLISH_REPLY)]))

    def test_a_subagent_task_in_english_stays_silent(self):
        task = "You review one pull request in the repo. The PR title is 日本語のタイトル and the code is fine."
        self.assertIsNone(self.call([user(task), assistant(ENGLISH_REPLY)], transcript_path="/x/subagents/agent-1.jsonl"))
        self.assertIsNone(self.call([user(task), assistant(ENGLISH_REPLY)], agent_id="agent-1"))

    def test_stop_hook_active_never_blocks_again(self):
        self.assertIsNone(
            self.call([user("日本語で回答して"), assistant(ENGLISH_REPLY)], stop_hook_active=True)
        )

    def test_a_limit_notice_does_not_block(self):
        self.assertIsNone(
            self.call([user("日本語で回答して"), assistant("You've hit your weekly limit · resets Dec 24 at 5pm (Asia/Tokyo)")])
        )

    def test_main_prints_the_block_decision(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "transcript.jsonl")
            path.write_text(json.dumps(user("日本語で回答して")) + "\n" + json.dumps(assistant(ENGLISH_REPLY)) + "\n")
            call = {"transcript_path": str(path), "stop_hook_active": False}
            with mock.patch("sys.stdin", io.StringIO(json.dumps(call))), mock.patch("sys.stdout", io.StringIO()) as out:
                hook.main()
            decision = json.loads(out.getvalue())
            self.assertEqual(decision["decision"], "block")
            self.assertIn("Japanese", decision["reason"])


if __name__ == "__main__":
    unittest.main()

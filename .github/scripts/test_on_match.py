"""Run with: python3 -m unittest discover .github/scripts"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

CLAUDE = Path(__file__).resolve().parents[2] / ".claude"
BASH_HOOKS = [
    hook["command"]
    for group in json.loads((CLAUDE / "settings.json").read_text())["hooks"]["PreToolUse"]
    if group["matcher"] == "Bash"
    for hook in group["hooks"]
]


class BashHooks(unittest.TestCase):
    """Runs the commands of settings.json with a stub in place of each Python hook."""

    def started(self, command):
        call = json.dumps({"tool_input": {"command": command}})
        names = []
        with tempfile.TemporaryDirectory() as project:
            hooks = Path(project, ".claude/hooks")
            hooks.mkdir(parents=True)
            shutil.copy(CLAUDE / "hooks/on-match.sh", hooks)
            for name in ("guard-pkill.py", "check-push.py"):
                (hooks / name).write_text("#!/bin/sh\necho ${0##*/}\ncat\nexit 2\n")
                (hooks / name).chmod(0o755)
            for hook in BASH_HOOKS:
                environment = {**os.environ, "CLAUDE_PROJECT_DIR": project}
                done = subprocess.run(hook, shell=True, env=environment, input=call, capture_output=True, text=True)
                if done.stdout:
                    name, received = done.stdout.split("\n", 1)
                    self.assertEqual((done.returncode, received), (2, call))
                    names.append(name)
                else:
                    self.assertEqual(done.returncode, 0)
        return names

    def test_each_hook_starts_for_the_commands_it_can_deny(self):
        self.assertEqual(self.started("pkill relay"), ["guard-pkill.py"])
        self.assertEqual(self.started("bash <<'EOF'\nkillall \\\n  \"$B\" 100% \\n\nEOF"), ["guard-pkill.py"])
        self.assertEqual(self.started("git push"), ["check-push.py"])

    def test_no_hook_starts_for_any_other_command(self):
        self.assertEqual(self.started("ls .claude/skills"), [])


if __name__ == "__main__":
    unittest.main()

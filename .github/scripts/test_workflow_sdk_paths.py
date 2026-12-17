"""Run with: python3 -m unittest discover .github/scripts"""

import re
import subprocess
import unittest
from functools import cache
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEPLOY = REPO / ".github/workflows/deploy.yml"
# wasm and noise-suppressor build for wasm32; python and moq-wasm are native.
# The browser SDK builds noise-suppressor as its own wasm, not as a dependency of wasm.
SDK_ROOTS = (
    ("wasm", "wasm32-unknown-unknown"),
    ("noise-suppressor", "wasm32-unknown-unknown"),
    ("python", None),
    ("moq-wasm", None),
)


def cargo_tree(root, target):
    command = [
        "cargo",
        "tree",
        "--locked",
        "-p",
        root,
        "-e",
        "normal,build",
        "--no-dedupe",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ]
    if target:
        command.extend(["--target", target])
    result = subprocess.run(command, cwd=REPO, capture_output=True, text=True)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip())
    return result.stdout.splitlines()


def path_crates(lines):
    crates = set()
    for line in lines:
        match = re.search(r"\(([^()]+)\)$", line)
        if not match:
            continue
        path = Path(match.group(1))
        try:
            relative = path.relative_to(REPO)
        except ValueError:
            continue
        if len(relative.parts) == 2 and relative.parts[0] == "crates":
            crates.add(relative.parts[1])
    return crates


@cache
def sdk_crates():
    """Crates under crates/ that the SDK roots build from."""
    crates = set()
    for root, target in SDK_ROOTS:
        crates |= path_crates(cargo_tree(root, target))
    return crates


def indented_block(lines, header, indent):
    start = lines.index(header) + 1
    end = start
    while end < len(lines) and (not lines[end].strip() or len(lines[end]) - len(lines[end].lstrip()) > indent):
        end += 1
    return lines[start:end]


def push_path_crates(lines):
    paths_block = indented_block(indented_block(indented_block(lines, "on:", 0), "  push:", 2), "    paths:", 4)
    return {
        match.group(1)
        for line in paths_block
        if (match := re.fullmatch(r'\s*-\s+"?crates/([^/"]+)/\*\*"?\s*', line))
    }


def changed_job_crates(lines):
    changes_text = "\n".join(indented_block(lines, "  changes:", 2))
    return set(re.findall(r"crates/([^/|*)\s]+)/\*", changes_text))


def cargo_lock_roots(lines):
    changes_text = "\n".join(indented_block(lines, "  changes:", 2))
    match = re.search(r'cargo-lock-changes\.py\s+"\$DIFF_BASE"\s+([^\n")]+)', changes_text)
    return tuple(match.group(1).split()) if match else ()


class SdkCratePaths(unittest.TestCase):
    def test_push_paths_match_sdk_crates(self):
        # Arrange
        expected = sdk_crates()
        lines = DEPLOY.read_text(encoding="utf-8").splitlines()

        # Act / Assert
        self.assertEqual(push_path_crates(lines), expected, "deploy.yml on.push.paths")

    def test_changed_job_patterns_match_sdk_crates(self):
        # Arrange
        expected = sdk_crates()
        lines = DEPLOY.read_text(encoding="utf-8").splitlines()

        # Act / Assert
        self.assertEqual(changed_job_crates(lines), expected, "deploy.yml jobs.changes case pattern")
        self.assertEqual(
            cargo_lock_roots(lines),
            tuple(root for root, _ in SDK_ROOTS),
            "deploy.yml cargo-lock-changes.py roots",
        )


if __name__ == "__main__":
    unittest.main()

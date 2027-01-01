#!/usr/bin/env python3
"""Warn when code a Quint or tla-ts model describes changes from BASE while the model does not.

Usage: check-model-sync.py BASE

The header of a model names its code, one `// models: <path>` line per file. A model replayed on the
code (`// mbt: `, docs/architecture/moqt/models/README.md) names only code its test does not run: the Models
workflow compares the rest.
Nor does a tla-ts model that imports the SDK's code. A model with none of these, or a path that does not exist, fails the check. A warning does not.
"""

import re
import subprocess
import sys
from pathlib import Path

MODELS = ("docs/architecture/*/models/*.qnt", "docs/architecture/*/models/*.tla.ts")
TEST_MODULE = re.compile(r"^#\[cfg\(test\)\]\nmod \w+ \{", re.M)


def git(*arguments):
    return subprocess.run(["git", *arguments], check=True, capture_output=True, text=True).stdout


def behavior(source):
    """The lines of a Rust or TypeScript file that can change what it does: no unit tests, line comments, or blank lines."""
    lines = (line.strip() for line in TEST_MODULE.split(source)[0].splitlines())
    return [line for line in lines if line and not line.startswith("//")]


def check(base):
    """Returns (errors, warnings), each a list of (model, message)."""
    changed = set(git("diff", "--name-only", "--no-renames", base).splitlines())
    in_base = set(git("ls-tree", "-r", "--name-only", base).splitlines())
    errors, warnings = [], []
    for path in sorted(path for pattern in MODELS for path in Path().glob(pattern)):
        model, source = str(path), path.read_text(encoding="utf-8")
        code = re.findall(r"^// models: (\S+)$", source, re.M)
        replayed = re.search(r"^// mbt: ", source, re.M)
        imported = re.search(r"^import (?!type )[^']*from '[./]+/sdk/", source, re.M)
        if not code and not replayed and not imported:
            errors.append((model, "name the code this model describes: `// models: <path>`"))
        missing = [file for file in code if not Path(file).is_file()]
        errors += [(model, f"{file} does not exist: name the file that has its code now") for file in missing]
        if model in changed:
            continue
        stale = [
            file
            for file in code
            if file in changed
            and file in in_base
            and file not in missing
            and behavior(git("show", f"{base}:{file}")) != behavior(Path(file).read_text(encoding="utf-8"))
        ]
        if stale:
            warnings.append((model, f"this model describes {', '.join(stale)}: check that it still matches the change"))
    return errors, warnings


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    errors, warnings = check(sys.argv[1])
    for level, found in (("error", errors), ("warning", warnings)):
        for model, message in found:
            print(f"::{level} title=Model,file={model}::{model}: {message}")
    if errors:
        sys.exit(1)


if __name__ == "__main__":
    main()

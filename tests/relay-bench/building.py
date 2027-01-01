"""Builds the relays and describes what a session runs."""

import datetime
import gzip
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass, replace
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parents[1]
CACHE = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "relay-bench"
# What a build sees of the caller's environment: any other variable could change what is built.
BUILD_ENVIRONMENT = (
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
)


def log(message):
    print(message, file=sys.stderr, flush=True)


@dataclass
class Implementation:
    label: str
    name: str
    spec: dict
    source: Path
    binary: Path

    def command(self, port, tmp):
        fill = lambda text: text.format(binary=self.binary, port=port, tmp=tmp)
        return [fill(part) for part in self.spec["start"]], {key: fill(value) for key, value in self.spec["env"].items()}


def parse_impl(argument, names):
    """An `--impl` argument as label, implementation name, and binary path or None."""
    label, labelled, value = argument.partition("=")
    name, at, path = (value if labelled else label).partition("@")
    if name not in names or (at and not (labelled and path)) or not re.fullmatch(r"[\w.+-]+", label):
        raise ValueError(
            f"{argument}: expected name, label=name or label=name@path/to/relay, with a name of {', '.join(sorted(names))}"
        )
    return label, name, path or None


def load(argument):
    names = {path.stem for path in (HERE / "implementations").glob("*.toml")}
    try:
        label, name, path = parse_impl(argument, names)
    except ValueError as error:
        sys.exit(str(error))
    spec = tomllib.loads((HERE / "implementations" / f"{name}.toml").read_text())
    source = REPOSITORY if spec["revision"] == "worktree" else CACHE / name
    if path is None:
        return Implementation(label, name, spec, source, source / spec["binary"])
    if not Path(path).is_file():
        sys.exit(f"{argument}: no such file")
    return Implementation(label, name, spec, source, Path(path).absolute())


def build_environment():
    return {key: os.environ[key] for key in BUILD_ENVIRONMENT if key in os.environ}


def run_command(command, cwd=None, **options):
    return subprocess.run(command, cwd=cwd, check=True, env=build_environment(), **options)


def output(command, cwd=None):
    return run_command(command, cwd, capture_output=True, text=True).stdout.strip()


def git_state(source):
    return {
        "revision": output(["git", "rev-parse", "HEAD"], source),
        "dirty": bool(output(["git", "status", "--porcelain", "--untracked-files=normal"], source)),
    }


def checkout(implementation):
    if implementation.spec["revision"] == "worktree":
        return
    if not (implementation.source / ".git").is_dir():
        CACHE.mkdir(parents=True, exist_ok=True)
        run_command(["git", "clone", "--quiet", implementation.spec["repository"], implementation.source])
    if git_state(implementation.source)["revision"] != implementation.spec["revision"]:
        run_command(["git", "fetch", "--quiet", "origin"], implementation.source)
        run_command(["git", "checkout", "--quiet", implementation.spec["revision"]], implementation.source)


def sidecar(binary):
    return binary.with_name(binary.name + ".build.json")


def build(implementation):
    checkout(implementation)
    command = implementation.spec["build"]
    log(f"building {implementation.label}: {' '.join(command)}")
    run_command(command, implementation.source)
    record = git_state(implementation.source) | {
        "rustc": output(["rustc", "--version"], implementation.source),
        "command": command,
        "built": now(),
        "sha256": sha256(implementation.binary),
    }
    sidecar(implementation.binary).write_text(json.dumps(record, indent=2))


def build_claim(binary, digest):
    """How the binary with `digest` at `binary` was built, None when that is unknown."""
    if not sidecar(binary).is_file():
        return None
    record = json.loads(sidecar(binary).read_text())
    # A sidecar of an earlier binary at this path says nothing about this one.
    return record if record["sha256"] == digest else None


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def sha256(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def binary_size(binary):
    with tempfile.TemporaryDirectory() as tmp:
        stripped = Path(tmp) / "stripped"
        shutil.copy(binary, stripped)
        if subprocess.run(["strip", "-s", stripped]).returncode:
            # A wrapper script, for one: its size would not be the relay's.
            return {"bytes": None, "stripped_bytes": None, "gzip_bytes": None}
        return {
            "bytes": binary.stat().st_size,
            "stripped_bytes": stripped.stat().st_size,
            "gzip_bytes": len(gzip.compress(stripped.read_bytes(), 9)),
        }


def recorded_path(path):
    """A path as results record it. They are published, so no home directory."""
    # Not resolved: a build cache can make `target` a link that leaves the repository.
    path = Path(os.path.abspath(path))
    return str(path.relative_to(REPOSITORY)) if path.is_relative_to(REPOSITORY) else path.name


def session_copy(implementation, directory):
    """`implementation` running a copy of its binary, which a build cache cleaner leaves alone."""
    if not implementation.binary.is_file():
        sys.exit(f"{implementation.binary} does not exist: run `bench.py build {implementation.name}`")
    directory.mkdir()
    return replace(implementation, binary=Path(shutil.copy(implementation.binary, directory)))


def describe(implementation, copy, port):
    digest = sha256(copy)
    recorded = replace(implementation, binary=recorded_path(implementation.binary))
    command, environment = recorded.command(port, "{tmp}")
    return {
        "name": implementation.name,
        **{key: implementation.spec[key] for key in ("display_name", "repository", "licence", "notes")},
        "binary": recorded.binary,
        "sha256": digest,
        "build": build_claim(implementation.binary, digest),
        "start_command": command,
        "environment": environment,
        "size": binary_size(copy),
    }

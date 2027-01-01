"""Run with: python3 -m unittest discover .github/scripts"""

import importlib.util
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("check_model_sync", Path(__file__).with_name("check-model-sync.py"))
check_model_sync = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check_model_sync)

MODEL = "docs/architecture/a/models/a.qnt"
TLA_TS_MODEL = "docs/architecture/a/models/a.tla.ts"
CODE = "crates/a/src/a.rs"
SOURCE = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n"


class ModelSync(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(directory.name)

    def commit(self, model):
        self.write(MODEL, model)
        self.write(CODE, SOURCE)
        for arguments in (
            ["init", "-q"],
            ["add", "."],
            ["-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-qm", "base"],
        ):
            subprocess.run(["git", *arguments], check=True)

    def write(self, path, source):
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        Path(path).write_text(source)

    def found(self):
        errors, warnings = check_model_sync.check("HEAD")
        return len(errors), len(warnings)

    def test_code_changed_without_its_model_is_a_warning(self):
        self.commit(f"// models: {CODE}\n")
        self.assertEqual(self.found(), (0, 0))
        self.write(CODE, SOURCE.replace("a() {}", "a() { b() }"))
        self.assertEqual(self.found(), (0, 1))
        self.write(MODEL, f"// models: {CODE}\nmodule a {{}}\n")
        self.assertEqual(self.found(), (0, 0))

    def test_changed_tests_and_comments_are_not_reported(self):
        self.commit(f"// models: {CODE}\n")
        self.write(CODE, "// A comment.\n" + SOURCE.replace("t() {}", "t() { a() }"))
        self.assertEqual(self.found(), (0, 0))

    def test_a_replayed_model_is_reported_only_for_the_code_it_names(self):
        self.commit("// mbt: a::tests::replay\n")
        self.write(CODE, "fn b() {}\n")
        self.assertEqual(self.found(), (0, 0))
        self.commit(f"// models: {CODE}\n// mbt: a::tests::replay\n")
        self.write(CODE, "fn c() {}\n")
        self.assertEqual(self.found(), (0, 1))

    def test_a_removed_file_is_an_error(self):
        self.commit(f"// models: {CODE}\n")
        Path(CODE).unlink()
        self.assertEqual(self.found(), (1, 0))

    def test_a_model_that_names_no_code_is_an_error(self):
        self.commit("module a {}\n")
        self.assertEqual(self.found(), (1, 0))

    def test_a_handwritten_tla_ts_model_is_reported(self):
        self.commit(f"// models: {CODE}\n")
        self.write(TLA_TS_MODEL, f"// models: {CODE}\n")
        self.write(CODE, "fn b() {}\n")
        self.assertEqual(self.found(), (0, 2))

    def test_a_tla_ts_model_that_imports_the_code_names_none(self):
        self.commit(f"// models: {CODE}\n")
        self.write(TLA_TS_MODEL, "import { A } from '../../../../sdk/js/src/a'\n")
        self.assertEqual(self.found(), (0, 0))
        self.write(TLA_TS_MODEL, "import type { A } from '../../../../sdk/js/src/a'\n")
        self.assertEqual(self.found(), (1, 0))


if __name__ == "__main__":
    unittest.main()

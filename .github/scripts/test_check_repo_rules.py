"""Run with: python3 -m unittest discover .github/scripts"""

import importlib.util
import os
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("check_repo_rules", Path(__file__).with_name("check-repo-rules.py"))
check = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check)

TEST_FILE = "sdk/python/tests/test_a.py"
TIMERS = "import { setTimeout as sleep } from 'node:timers/promises'\n"
EXCEPTION = "slow decoder; until 2999-01-01; approved by someone"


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


class RustFixedWaits(unittest.TestCase):
    def test_a_fixed_sleep_in_test_code_is_reported(self):
        for path, source, key in (
            ("services/x/tests/a.rs", "tokio::time::sleep(Duration::from_millis(10)).await;\n",
             "tokio::time::sleep(Duration::from_millis(10))"),
            ("services/x/src/tests.rs", "std::thread::sleep(Duration::from_secs(1));\n",
             "std::thread::sleep(Duration::from_secs(1))"),
            ("services/x/src/a/model_based_tests.rs", "sleep(D).await;\n", "sleep(D)"),
            ("services/x/src/test_support/a.rs", "sleep(D).await;\n", "sleep(D)"),
            ("services/x/tests/a.rs", "fn rt() { b.start_paused(true); }\n#[test]\nfn a() { rt(); sleep(A) }\n#[test]\nfn b() { sleep(B) }\n",
             "sleep(B)"),
            ("services/x/src/a.rs", "#[cfg(test)]\nmod tests {\n    fn t() { tokio::time::sleep(Duration::from_secs(1)).await; }\n}\n",
             "tokio::time::sleep(Duration::from_secs(1))"),
        ):
            self.assertEqual(keys(path, source), [key])

    def test_polling_paused_and_production_sleeps_are_not_reported(self):
        for path, source in (
            ("services/x/tests/a.rs", "while !done { tokio::time::sleep(Duration::from_millis(1)).await; }\n"),
            ("services/x/tests/a.rs", "loop { tokio::time::sleep(Duration::from_millis(1)).await; }\n"),
            ("services/x/tests/a.rs", "#[tokio::test(start_paused = true)]\nasync fn t() { tokio::time::sleep(Duration::from_secs(1)).await; }\n"),
            ("services/x/tests/a.rs", "async fn t() { tokio::time::pause(); tokio::time::sleep(Duration::from_secs(1)).await; }\n"),
            ("services/x/tests/a.rs", "#[tokio::test(start_paused = true)]\nasync fn t(key: [u8; 4]) { tokio::time::sleep(Duration::from_secs(1)).await; }\n"),
            ("services/x/tests/a.rs", "clock.sleep(D).await;\n"),
            ("services/x/tests/a.rs", "tokio::select! { _ = done => {} _ = tokio::time::sleep(f(D)) => panic!() }\n"),
            ("services/x/src/a.rs", "async fn t() { tokio::time::sleep(Duration::from_secs(1)).await; }\n"),
            ("services/x/src/a.rs", "#[cfg(test)]\nmod tests {\n    // tokio::time::sleep(Duration::from_secs(1))\n}\n"),
        ):
            self.assertEqual(keys(path, source), [])

    def test_only_a_complete_exception_comment_exempts_a_line(self):
        line = "tokio::time::sleep(Duration::from_millis(1)).await;  // rule-exception: {}\n"
        self.assertEqual(keys("services/x/tests/a.rs", line.format("slow decoder; until 2999-01-01; approved by someone")), [])
        self.assertEqual(keys("services/x/tests/a.rs", line.format("slow decoder")), ["tokio::time::sleep(Duration::from_millis(1))"])


class BrowserFixedWaits(unittest.TestCase):
    def test_a_fixed_wait_is_reported(self):
        for path in ("tests/browser-e2e/specs/a.spec.ts", "tests/browser-e2e/run.mjs"):
            self.assertEqual(keys(path, "await page.waitForTimeout(1_000)\n"), ["waitForTimeout"])

    def test_a_sleep_is_reported_whatever_its_name(self):
        for source, key in (
            (f"{TIMERS}await sleep(5_000)\n", "sleep(5_000)"),
            ('import { setTimeout } from "node:timers/promises";\nawait setTimeout(S * 1_000);\n', "setTimeout(S * 1_000)"),
            (f"{TIMERS}do {{\n  poll()\n}} while (busy)\nawait sleep(5_000)\n", "sleep(5_000)"),
            ("await new Promise((done) => setTimeout(done, 33))\n", "new Promise((done) => setTimeout(done, 33))"),
            ("const pause = (ms: number) => new Promise((r) => setTimeout(r, ms))\nawait pause(5_000)\n", "pause(5_000)"),
            ("function pause(ms) {\n  return new Promise((r) => setTimeout(r, ms))\n}\nawait pause(5_000)\n", "pause(5_000)"),
            ("const pause = (ms = 5_000) => new Promise((r) => setTimeout(r, ms))\nawait pause()\n", "new Promise((r) => setTimeout(r, ms))"),
            ("export const pause = (ms) => new Promise((r) => setTimeout(r, ms))\n", "new Promise((r) => setTimeout(r, ms))"),
            ("await new Promise<void>((resolve, reject) => {\n  setTimeout(resolve, WAIT_MS);\n});\n",
             "new Promise<void>((resolve, reject) => { setTimeout(resolve, WAIT_MS); })"),
        ):
            self.assertEqual(keys("tests/browser-e2e/a.ts", source), [key])

    def test_yields_polling_and_timeouts_are_not_reported(self):
        for source in (
            "await sleep(0)\nawait sleep(0, undefined, { signal })\n",
            "while (!(await done())) {\n  await sleep(100)\n}\n",
            "while (!done) await sleep(100)\n",
            "for (let i = 0; i < 5; i += 1) {\n  await new Promise((resolve) => setTimeout(resolve, 100))\n}\n",
            "do {\n  await sleep(100)\n} while (busy)\n",
            "test.setTimeout(180_000)\nconst timer = setTimeout(() => child.kill(), 5_000)\n",
            "await new Promise((resolve) => setTimeout(resolve, 0))\n",
            "await Promise.race([closed, new Promise((resolve) => setTimeout(() => resolve(false), 3_000))])\n",
            "await Promise.race([closed, new Promise((_, reject) => setTimeout(reject, 3_000))])\n",
            "await Promise.race([closed, new Promise((resolve) => setTimeout(resolve, 3_000)), sleep(5_000)])\n",
            "await Promise.race<void>([closed, sleep(5_000)])\n",
            "const pause = (ms) => new Promise((r) => setTimeout(r, ms))\nwhile (busy()) {\n  await pause(100)\n}\n",
            "await new Promise((resolve) => { setTimeout(resolve, 5_000); child.once('exit', resolve) })\n",
        ):
            self.assertEqual(keys("tests/browser-e2e/a.ts", TIMERS + source), [])

    def test_comments_strings_and_other_files_are_not_reported(self):
        for path, source in (
            ("tests/browser-e2e/specs/a.spec.ts", "// page.waitForTimeout(1_000)\nconst s = 'waitForTimeout(1)'\n"),
            ("tests/browser-e2e/specs/a.spec.ts", "/* page.waitForTimeout(1_000) */\n"),
            ("examples/browser/a.ts", "await page.waitForTimeout(1_000)\n"),
        ):
            self.assertEqual(keys(path, source), [])

    def test_only_a_complete_exception_comment_exempts_a_line(self):
        for call, key in (("page.waitForTimeout(1_000)", "waitForTimeout"), ("sleep(1_000)", "sleep(1_000)")):
            line = f"{TIMERS}await {call}  // rule-exception: "
            self.assertEqual(keys("tests/browser-e2e/a.ts", f"{line}{EXCEPTION}\n"), [])
            self.assertEqual(keys("tests/browser-e2e/a.ts", f"{line}slow decoder\n"), [key])


class PortProbes(unittest.TestCase):
    PYTHON = "def free_port():\n    with socket.socket() as probe:\n        probe.bind(('127.0.0.1', 0))\n        {}\n"
    RUST = 'std::net::UdpSocket::bind("127.0.0.1:0")\n    .unwrap()\n    .local_addr()\n    .unwrap()\n    .port()'

    def test_a_port_whose_socket_is_closed_is_reported(self):
        for path, source, key in (
            (TEST_FILE, self.PYTHON.format("return probe.getsockname()[1]"), "probe.getsockname()[1]"),
            ("sdk/rust/src/test_support.rs", f"fn free_port() -> u16 {{\n    {self.RUST}\n}}\n",
             'std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()'),
            ("services/x/src/a.rs", "#[cfg(test)]\nmod tests {\n    fn t() { let p = TcpListener::bind((LOCALHOST, 0)).await?.local_addr()?.port(); }\n}\n",
             "TcpListener::bind((LOCALHOST, 0)).await?.local_addr()?.port()"),
        ):
            self.assertEqual(keys(path, source), [key])

    def test_a_held_socket_a_fixed_port_and_production_code_are_not_reported(self):
        for path, source in (
            (TEST_FILE, self.PYTHON.format("port = probe.getsockname()[1]\n        connect(port)")),
            (TEST_FILE, self.PYTHON.format("yield probe.getsockname()[1]")),
            (TEST_FILE, self.PYTHON.replace(", 0)", ", port + 1)").format("return probe.getsockname()[1]")),
            (TEST_FILE, self.PYTHON.format(f"return probe.getsockname()[1]  # rule-exception: {EXCEPTION}")),
            ("sdk/python/python/moq_wasm/a.py", self.PYTHON.format("return probe.getsockname()[1]")),
            ("services/x/tests/a.rs", 'let held = TcpListener::bind("127.0.0.1:0").await?;\nlet port = held.local_addr()?.port();\n'),
            ("services/x/tests/a.rs", 'let port = UdpSocket::bind("127.0.0.1:4433")?.local_addr()?.port();\n'),
            ("services/x/tests/a.rs", f"// rule-exception: {EXCEPTION}\nlet port = {self.RUST};\n"),
            ("services/x/src/a.rs", f"let port = {self.RUST};\n"),
        ):
            self.assertEqual(keys(path, source), [])


class LogFields(unittest.TestCase):
    def setUp(self):
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(Path(__file__).parents[2])

    def test_unknown_fields_and_values_in_the_message_are_reported(self):
        for source, key in (
            ('tracing::info!(request_id, %reason, "refused");', "field reason"),
            ('warn!(namespace = %join(a, b), "refused");', "field namespace"),
            ('tracing::warn!("failed: {error}");', 'message "failed: {error}"'),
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

    def test_an_error_log_that_names_nothing_is_reported(self):
        for source, key in (
            ('tracing::error!(%error, "upload task failed");', 'entity "upload task failed"'),
            ('error!(target: "a", error = format!("{error:#}"), "failed: {{}}", 1);', 'entity "failed: {{}}"'),
            ('tracing::error!("stopped");', 'entity "stopped"'),
            ("tracing::error!(?error);", "entity "),
            ('error!(error_code, error_reason = %reason, "refused");', 'entity "refused"'),
        ):
            self.assertEqual(keys("services/recorder/src/a.rs", source), [key])

    def test_named_errors_other_levels_and_test_code_are_not_reported(self):
        unnamed = 'tracing::error!(%error, "failed");'
        for path, source in (
            ("services/recorder/src/a.rs", 'tracing::error!(recording_id = %id, %error, "failed");'),
            ("services/recorder/src/a.rs", 'tracing::warn!(%error, "failed");'),
            ("services/recorder/src/a.rs", f"// {unnamed}"),
            ("services/recorder/src/a.rs", f"/* {unnamed} */"),
            ("services/recorder/src/a.rs", f"{unnamed} // rule-exception: {EXCEPTION}"),
            ("services/recorder/src/a.rs", f"#[cfg(test)]\nmod tests {{\n    fn t() {{ {unnamed} }}\n}}\n"),
            ("services/recorder/src/test_support.rs", unnamed),
            ("tests/auth-e2e/src/main.rs", unnamed),
        ):
            self.assertEqual(keys(path, source), [])


class Functions(unittest.TestCase):
    STEPS = [f"step({n})" for n in range(7)]
    BODY = "".join(f"        {step}\n" for step in STEPS)

    def found(self, path, source):
        return [(line, name, body.split("\n")) for line, name, body in check.functions(path, source)]

    def test_the_signature_and_comments_are_not_part_of_the_body(self):
        for path, source in (
            ("a.rs", f"pub(crate) async fn run<T>(\n    a: T,\n) -> u32\nwhere\n    T: B,\n{{\n    // Why.\n\n{self.BODY}}}\n"),
            ("a.ts", f"export const run = async (a: string) => {{\n{self.BODY}}}\n"),
            ("a.tsx", f"export default function run({{\n  a\n}}: {{\n  a: string\n}}) {{\n{self.BODY}}}\n"),
            ("a.mjs", f"const run = (\n  a,\n) => {{\n{self.BODY}}};\n"),
            ("a.py", f"async def run(\n    a,\n) -> None:\n    # Why.\n{self.BODY}\n\nx = 1\n"),
        ):
            self.assertEqual(self.found(path, source), [(1, "run", self.STEPS)])

    def test_a_python_body_goes_on_after_a_multiline_string(self):
        source = f'def run():\n{self.BODY}        query = """\nSELECT 1\n"""\n        return query\n'
        self.assertEqual(self.found("a.py", source), [(1, "run", [*self.STEPS, 'query = """', "SELECT 1", '"""', "return query"])])

    def test_short_bodiless_and_generated_functions_are_skipped(self):
        long = f"fn long() {{\n{self.BODY}}}\n"
        for path, source, names in (
            ("a.rs", f"fn short(\n    a: u32,\n) {{\n    // Why.\n{self.BODY.split(chr(10), 1)[1]}}}\n", []),
            ("a.rs", f"fn declared(&self) -> u32;\nfn wrapped(\n    a: u32,\n) -> u32;\nfn inline() {{ 1 }}\n{long}", ["long"]),
            ("a.rs", f"// This file is @generated by prost-build.\n{long}", []),
        ):
            self.assertEqual([name for _, name, _ in self.found(path, source)], names)


class AgainstBase(unittest.TestCase):
    COPIED = "fn {}() {{\n" + Functions.BODY + "}}\n"

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(directory.name)
        self.git("init", "-q")
        self.write("time.sleep(1)\n")
        self.commit()

    def git(self, *arguments):
        subprocess.run(["git", *arguments], check=True)

    def commit(self):
        self.git("add", ".")
        self.git("-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-qm", "base")

    def write(self, source, path=TEST_FILE):
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        Path(path).write_text(source)

    def test_a_violation_that_moved_is_not_reported(self):
        self.write("import time\n\n\ntime.sleep(1)\n")
        self.assertEqual(check.added_violations("HEAD"), [])

    def test_only_the_added_one_of_two_equal_violations_is_reported(self):
        self.write("time.sleep(1)\nx = 1\ntime.sleep(1)\n")
        self.assertEqual([violation.line for _, violation in check.added_violations("HEAD")], [3])

    def test_an_expired_exception_is_reported(self):
        # Split, so the check does not find an expired exception in this file.
        self.write("time.sleep(1)  # rule-" "exception: slow; until 2020-01-01; approved by someone\n")
        others = ["services/console/web/src/a.tsx", "tests/browser-e2e/a.ts"]
        for path in others:
            self.write("await page.waitForTimeout(1)  // rule-" "exception: slow; until 2020-01-01; approved by someone\n", path)
        self.git("add", ".")
        self.assertEqual(sorted(path for path, _ in check.expired_exceptions()), sorted([TEST_FILE, *others]))

    def test_a_function_copied_from_another_file_is_reported(self):
        self.write("use a;\n\n" + self.COPIED.format("original"), "crates/a/src/a.rs")
        self.commit()
        self.write("mod x {\n" + textwrap.indent(self.COPIED.format("copy"), "    ") + "}\n", "services/b/src/b.rs")
        [(path, violation)] = check.added_violations("HEAD")
        self.assertEqual((path, violation.line), ("services/b/src/b.rs", 2))
        self.assertIn("`copy` is a copy of `original` in crates/a/src/a.rs:3", violation.advice)

    def test_a_moved_function_and_an_excepted_copy_are_not_reported(self):
        for path in ("crates/a/src/a.rs", "crates/b/src/b.rs"):
            self.write(self.COPIED.format("run"), path)
        self.commit()
        self.git("mv", "crates/a/src/a.rs", "crates/a/src/renamed.rs")
        self.write(f"// rule-exception: {EXCEPTION}\n" + self.COPIED.format("run"), "crates/c/src/c.rs")
        self.assertEqual(check.added_violations("HEAD"), [])

    def test_an_edit_of_both_copies_is_not_reported(self):
        paths = ("crates/a/src/a.rs", "crates/b/src/b.rs")
        run, start = self.COPIED.format("run"), self.COPIED.format("start").replace("step(3)", "step(33)")
        helper = "fn helper() {\n    step(1)\n}\n"
        # The second one is too short to report before the edit. The third edit also adds a short function to both.
        for before, after in ((run, start), (run.replace("        step(0)\n", ""), start), (run, helper + start)):
            for path in paths:
                self.write(before, path)
            self.commit()
            for path in paths:
                self.write(after, path)
            self.assertEqual(check.added_violations("HEAD"), [])

    def test_a_new_copy_between_files_that_share_a_short_function_is_reported(self):
        short = "fn short() {\n    step(1)\n}\n"
        self.write(short + self.COPIED.format("run"), "crates/a/src/a.rs")
        self.write(short, "crates/b/src/b.rs")
        self.commit()
        self.write(short + self.COPIED.format("run"), "crates/b/src/b.rs")
        self.assertEqual([path for path, _ in check.added_violations("HEAD")], ["crates/b/src/b.rs"])

    def test_a_link_to_a_directory_is_skipped(self):
        os.symlink("sdk", "vendor.ts")
        self.git("add", "vendor.ts")
        self.write(self.COPIED.format("run"), "crates/a/src/a.rs")
        self.assertEqual(check.added_violations("HEAD"), [])

    def test_a_changed_file_that_is_not_text_is_skipped(self):
        for content in (b"G@\x11\xf0%", b"G@\x12\xf0%"):
            Path("video.ts").write_bytes(content)
            self.git("add", "video.ts")
            self.assertEqual(check.added_violations("HEAD"), [])
            self.commit()


if __name__ == "__main__":
    unittest.main()

"""Exercise the test-time ratchet (design/4-non-functional.md Tests 1, hgl-ai#1072)
on git trees."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

SPEC = importlib.util.spec_from_file_location("check_test_time", Path(__file__).with_name("check-test-time.py"))
test_time = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = test_time
SPEC.loader.exec_module(test_time)

ENV = {
    **{key: value for key, value in os.environ.items() if key != "HGL_AI_STRUCTURE_BASE"},
    "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid",
}

LIB = "pub fn produce() -> u32 { 1 }\n#[cfg(test)]\nmod tests;\n"
# A plain unit test with one real sleep, and the named outer watchdog that bounds a
# hung test (hgl-ai#309), whose real-time body is not counted.
TESTS = """
use std::time::Duration;

#[tokio::test]
async fn a_real_wait() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

/// The outer watchdog: polls with a wall-clock bound until `f` holds.
async fn eventually(what: &str, f: impl Fn() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(std::time::Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
"""


class TestTimeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.git("init", "-q", "-b", "main")
        self.write("crates/bridge/src/lib.rs", LIB)
        self.write("crates/bridge/src/tests.rs", TESTS)
        self.baseline({("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait")})
        self.commit("base")
        self.git("checkout", "-q", "-b", "change")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args):
        return subprocess.run(
            ["git", "-C", str(self.root), *args], check=True, env=ENV, capture_output=True, text=True
        )

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(textwrap.dedent(text))

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def baseline(self, rows):
        lines = [f"{kind}\t{path}\t{count}\t{reason}" for (kind, path), (count, reason) in rows.items()]
        self.write(test_time.BASELINE, "\n".join(lines) + "\n")

    def check(self):
        self.git("add", "-A")
        errors, _, _ = test_time.check(self.root)
        return errors

    def assertPasses(self):
        errors = self.check()
        self.assertEqual(errors, [])
        return errors

    def assertFails(self, *fragments):
        errors = self.check()
        for fragment in fragments:
            self.assertTrue(any(fragment in error for error in errors), (fragment, errors))
        return errors

    def test_the_base_tree_passes(self):
        self.assertPasses()

    def test_a_count_that_rises_fails(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "\n#[tokio::test]\nasync fn a_second_wait() {\n"
            "    tokio::time::sleep(Duration::from_millis(5)).await;\n}\n",
        )
        self.assertFails("baseline sleep 1, counted 2; a rise is rejected")

    def test_a_counted_file_with_no_entry_fails(self):
        self.write("crates/bridge/src/tests.rs", TESTS + "\nmod more;\n")
        self.write(
            "crates/bridge/src/tests/more.rs",
            "\nuse std::time::Duration;\n\n#[tokio::test]\nasync fn another_wait() {\n"
            "    tokio::time::sleep(Duration::from_millis(5)).await;\n}\n",
        )
        self.assertFails("crates/bridge/src/tests/more.rs:", "sleep counted 1 with no baseline entry")

    def test_a_fall_with_a_stale_baseline_fails_and_names_the_entry(self):
        self.baseline({("sleep", "crates/bridge/src/tests.rs"): (2, "two real waits")})
        self.assertFails("crates/bridge/src/tests.rs: baseline sleep 2, counted 1; lower the entry")

    def test_an_entry_for_a_clean_file_is_stale(self):
        self.write("crates/bridge/src/tests.rs", TESTS.replace("tokio::time::sleep", "tokio::task::yield_now"))
        self.assertFails("crates/bridge/src/tests.rs: baseline sleep entry 1 is stale (counted 0); delete it")

    def test_code_behind_the_integration_gate_is_not_counted(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "#[cfg(feature = \"integration-tests\")]\nmod live;\n",
        )
        self.write(
            "crates/bridge/src/tests/live.rs",
            "\nuse std::time::Duration;\n\n#[test]\nfn live_sleeps() {\n"
            "    std::thread::sleep(Duration::from_secs(1));\n"
            "    let _ = std::time::Instant::now();\n"
            "    std::process::Command::new(\"nats-server\");\n}\n",
        )
        self.assertPasses()

    def test_an_item_behind_the_gate_inside_a_counted_file_is_not_counted(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "\n#[cfg(all(test, feature = \"integration-tests\"))]\n"
            "#[test]\nfn live_only() {\n"
            "    std::thread::sleep(std::time::Duration::from_secs(1));\n}\n",
        )
        self.assertPasses()

    def test_the_watchdog_helper_is_not_counted(self):
        # `eventually` holds a wall-clock read and a real sleep and is named in the check.
        self.write("crates/bridge/src/tests.rs", TESTS + "\n#[test]\nfn uses_the_watchdog() {\n"
                   "    assert!(true);\n}\n")
        self.assertPasses()

    def test_a_timeout_under_a_paused_runtime_is_not_counted(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "\n#[tokio::test(start_paused = true)]\nasync fn paused_wait() {\n"
            "    let _ = tokio::time::timeout(Duration::from_secs(5), async {}).await;\n"
            "    tokio::time::sleep(Duration::from_millis(5)).await;\n}\n",
        )
        self.assertPasses()

    def test_a_tokio_virtual_instant_is_not_a_clock_read(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "\n#[test]\nfn virtual_now() {\n"
            "    let _ = tokio::time::Instant::now();\n"
            "    let _ = std::time::Instant::now();\n}\n",
        )
        self.baseline({
            ("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait"),
            ("clock", "crates/bridge/src/tests.rs"): (1, "one wall-clock read"),
        })
        self.assertPasses()

    def test_a_bare_instant_follows_the_tokio_binding(self):
        self.write(
            "crates/bridge/src/tests.rs",
            "\nuse std::time::Duration;\nuse tokio::time::Instant;\n\n#[test]\nfn virtual_now() {\n"
            "    let _ = Instant::now();\n}\n",
        )
        self.baseline({})
        self.assertPasses()

    def test_a_tests_binary_resolves_mod_declarations_as_a_crate_root(self):
        # A `crates/*/tests/*.rs` file is its own crate root: `mod common;` resolves to
        # `tests/common.rs` / `tests/common/mod.rs`, not a sidecar beside the file.
        self.write(
            "crates/console/tests/signin.rs",
            "\nmod common;\n\n#[test]\nfn uses_common() { common::helper(); }\n",
        )
        self.write(
            "crates/console/tests/common/mod.rs",
            "\nuse std::time::Duration;\n\npub fn helper() {\n"
            "    std::thread::sleep(Duration::from_millis(5));\n"
            "    let _ = hgl_ai_test_hub::HubOptions::flags().try_start();\n}\n",
        )
        self.baseline({
            ("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait"),
            ("sleep", "crates/console/tests/common/mod.rs"): (1, "shared helper sleep"),
            ("hub", "crates/console/tests/common/mod.rs"): (1, "shared helper hub start"),
        })
        self.assertPasses()

    def test_a_process_and_a_hub_start_count(self):
        self.write(
            "crates/bridge/src/tests.rs",
            TESTS + "\n#[test]\nfn starts_things() {\n"
            "    std::process::Command::new(\"git\");\n"
            "    hgl_ai_test_hub::TestHub::start();\n}\n",
        )
        self.baseline({
            ("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait"),
            ("process", "crates/bridge/src/tests.rs"): (1, "one child process"),
            ("hub", "crates/bridge/src/tests.rs"): (1, "one hub start"),
        })
        self.assertPasses()

    def test_a_duplicate_baseline_entry_is_rejected(self):
        self.write(
            test_time.BASELINE,
            "sleep\tcrates/bridge/src/tests.rs\t1\treason\n"
            "sleep\tcrates/bridge/src/tests.rs\t1\tagain\n",
        )
        with self.assertRaises(ValueError):
            test_time.parse_baseline((self.root / test_time.BASELINE).read_text())

    def test_production_code_is_not_counted(self):
        self.write(
            "crates/bridge/src/lib.rs",
            "use std::time::Duration;\npub fn produce() -> u32 {\n"
            "    std::thread::sleep(Duration::from_secs(1));\n    1\n}\n"
            "#[cfg(test)]\nmod tests;\n",
        )
        self.assertPasses()

    def test_inline_mod_resolves_nested_test_modules(self):
        self.write(
            "crates/gh/src/lib.rs",
            "pub mod forge {\n    #[cfg(test)]\n    mod tests;\n}\n",
        )
        self.write(
            "crates/gh/src/forge/tests.rs",
            "#[test]\nfn runs_cli() { std::process::Command::new(\"gh\"); }\n",
        )
        self.assertFails("crates/gh/src/forge/tests.rs:2: process counted 1 with no baseline entry")
        self.baseline({
            ("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait"),
            ("process", "crates/gh/src/forge/tests.rs"): (1, "nested test module launches cli"),
        })
        self.assertPasses()

    def test_inline_mod_path_attr_normalizes_directory_segment(self):
        self.write(
            "crates/gh/src/lib.rs",
            "pub mod forge {\n"
            "    #[allow(unused_attributes)]\n"
            "    #[path = \"../tests/forge\"]\n"
            "    pub mod write {\n"
            "        #[cfg(test)]\n"
            "        #[path = \"write_tests.rs\"]\n"
            "        pub(crate) mod tests;\n"
            "    }\n"
            "}\n",
        )
        self.write(
            "crates/gh/src/tests/forge/write_tests.rs",
            "#[test]\nfn runs_cli() { std::process::Command::new(\"gh\"); }\n",
        )
        self.assertFails(
            "crates/gh/src/tests/forge/write_tests.rs:2: process counted 1 with no baseline entry"
        )
        self.baseline({
            ("sleep", "crates/bridge/src/tests.rs"): (1, "one real wait"),
            (
                "process",
                "crates/gh/src/tests/forge/write_tests.rs",
            ): (1, "path-remapped inline module launches cli"),
        })
        self.assertPasses()


if __name__ == "__main__":
    unittest.main()

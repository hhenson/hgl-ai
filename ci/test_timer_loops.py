"""Exercise the production timer-loop and timer-unit ratchet (hgl-ai#1396) on git trees."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

SPEC = importlib.util.spec_from_file_location(
    "check_timer_loops", Path(__file__).with_name("check-timer-loops.py")
)
timer_loops = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = timer_loops
SPEC.loader.exec_module(timer_loops)

ENV = {
    **os.environ,
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@example.invalid",
}

BRIDGE_SERVICE = """
use std::time::Duration;

pub async fn heartbeat_loop() {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

pub async fn report_loop() {
    loop {
        tokio::time::sleep(Duration::from_secs(86_400)).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_only_sleep_ignored() {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}
"""


class TimerLoopsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.git("init", "-q", "-b", "main")
        self.write("crates/bridge/src/lib.rs", "pub mod service;\n")
        self.write("crates/bridge/src/service.rs", BRIDGE_SERVICE)
        self.baseline({("loop", "crates/bridge/src/service.rs"): (1, "S4e (#1399): report_loop")})
        self.commit("base")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args):
        return subprocess.run(
            ["git", "-C", str(self.root), *args],
            check=True,
            env=ENV,
            capture_output=True,
            text=True,
        )

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(textwrap.dedent(text))

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def baseline(self, rows):
        lines = [
            f"{kind}\t{path}\t{count}\t{reason}"
            for (kind, path), (count, reason) in rows.items()
        ]
        self.write(timer_loops.BASELINE, "\n".join(lines) + "\n")

    def check(self):
        self.git("add", "-A")
        errors, _, _ = timer_loops.check(self.root)
        return errors

    def assertPasses(self):
        errors = self.check()
        self.assertEqual(errors, [])

    def assertFails(self, *fragments):
        errors = self.check()
        for fragment in fragments:
            self.assertTrue(any(fragment in error for error in errors), (fragment, errors))
        return errors

    def test_base_tree_with_allowed_heartbeat_and_test_sleep_passes(self):
        self.assertPasses()

    def test_unlisted_production_loop_in_new_file_fails(self):
        self.write("crates/bridge/src/lib.rs", "pub mod service;\npub mod job;\n")
        self.write(
            "crates/bridge/src/job.rs",
            """
            use std::time::Duration;
            pub async fn run_job() {
                let _ = tokio::time::interval(Duration::from_secs(60));
            }
            """,
        )
        self.assertFails("crates/bridge/src/job.rs:", "loop counted 1 with no baseline entry")

    def test_short_imported_sleep_and_sleep_until_are_caught(self):
        self.write("crates/bridge/src/lib.rs", "pub mod service;\npub mod job;\n")
        self.write(
            "crates/bridge/src/job.rs",
            """
            use tokio::time::{Instant, sleep_until};
            pub async fn run_job() {
                sleep_until(Instant::now()).await;
            }
            """,
        )
        self.assertFails("crates/bridge/src/job.rs:", "loop counted 1 with no baseline entry")

    def test_timer_unit_generator_in_rust_and_packaging_fails_without_baseline(self):
        self.write(
            "crates/install/src/lib.rs",
            """
            pub fn render() -> &'static str {
                "[Timer]\\nOnCalendar=hourly\\n"
            }
            """,
        )
        self.assertFails(
            "crates/install/src/lib.rs:", "timer-unit counted 2 with no baseline entry"
        )
        self.baseline({
            ("loop", "crates/bridge/src/service.rs"): (1, "S4e (#1399): report_loop"),
            ("timer-unit", "crates/install/src/lib.rs"): (2, "timer template"),
        })
        self.assertPasses()

        self.write("packaging/sample.timer", "[Timer]\nStartInterval=60\n")
        self.assertFails("packaging/sample.timer:", "timer-unit counted 2 with no baseline entry")

    def test_rising_count_in_baselined_file_fails(self):
        self.write(
            "crates/bridge/src/service.rs",
            BRIDGE_SERVICE
            + "\npub async fn extra_job() {\n    std::thread::sleep(std::time::Duration::from_secs(1));\n}\n",
        )
        self.assertFails("baseline loop 1, counted 2; a rise is rejected")

    def test_lowering_count_fails_until_baseline_is_lowered_in_same_pr(self):
        self.write(
            "crates/bridge/src/service.rs",
            BRIDGE_SERVICE.replace("tokio::time::sleep(Duration::from_secs(86_400)).await;", ""),
        )
        self.assertFails("crates/bridge/src/service.rs: baseline loop entry 1 is stale (counted 0); delete it")
        self.baseline({})
        self.assertPasses()

    def test_usage_allows_reactive_earliest_but_counts_periodic_and_interval(self):
        self.write("crates/bridge/src/lib.rs", "pub mod service;\npub mod seats;\n")
        self.write("crates/bridge/src/seats.rs", "pub mod usage;\n")
        self.write(
            "crates/bridge/src/seats/usage.rs",
            """
            use tokio::time::{Instant, sleep_until};
            pub async fn run(periodic: Instant, earliest: Instant) {
                let _ = sleep_until(periodic);
                sleep_until(earliest).await;
            }
            pub async fn start_login_usage(d: std::time::Duration) {
                let _ = tokio::time::interval(d);
            }
            """,
        )
        self.baseline({
            ("loop", "crates/bridge/src/service.rs"): (1, "S4e"),
            ("loop", "crates/bridge/src/seats/usage.rs"): (2, "S4e"),
        })
        self.assertPasses()

        # Removing periodic + interval leaves only reactive `sleep_until(earliest)` -> count drops 2 -> 0.
        self.write(
            "crates/bridge/src/seats/usage.rs",
            """
            use tokio::time::{Instant, sleep_until};
            pub async fn run(earliest: Instant) {
                sleep_until(earliest).await;
            }
            """,
        )
        self.assertFails("crates/bridge/src/seats/usage.rs: baseline loop entry 2 is stale (counted 0); delete it")
        self.baseline({("loop", "crates/bridge/src/service.rs"): (1, "S4e")})
        self.assertPasses()

    def test_comments_string_literals_and_integration_gate_are_ignored(self):
        self.write(
            "crates/bridge/src/service.rs",
            BRIDGE_SERVICE
            + """
            pub fn docs_and_strings() -> &'static str {
                // tokio::time::sleep(Duration::from_secs(1));
                "std::thread::sleep(Duration::from_secs(1)); [Timer] OnCalendar=daily"
            }
            #[cfg(feature = "integration-tests")]
            pub async fn live_only() {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            """,
        )
        # Note: string literal `[Timer]` in `no_comments` IS checked for timer-unit generators
        # because unit generators render templates as string literals, whereas `loop` ignores strings.
        self.assertFails("crates/bridge/src/service.rs:", "timer-unit counted 2 with no baseline entry")

        self.write(
            "crates/bridge/src/service.rs",
            BRIDGE_SERVICE
            + """
            pub fn docs_and_strings() -> &'static str {
                // tokio::time::sleep(Duration::from_secs(1)); [Timer] OnCalendar=daily
                "std::thread::sleep(Duration::from_secs(1));"
            }
            #[cfg(feature = "integration-tests")]
            pub async fn live_only() {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            """,
        )
        self.assertPasses()

    def test_duplicate_baseline_entry_is_rejected(self):
        self.write(
            timer_loops.BASELINE,
            "loop\tcrates/bridge/src/service.rs\t1\ta\n"
            "loop\tcrates/bridge/src/service.rs\t1\tb\n",
        )
        with self.assertRaises(ValueError):
            timer_loops.parse_baseline((self.root / timer_loops.BASELINE).read_text())


if __name__ == "__main__":
    unittest.main()

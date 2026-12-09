#![cfg(feature = "integration-tests")]

#[path = "support/git.rs"]
mod git;
mod support;

use support::{Fixture, assert_output};

const BASE: &str = "ci/timer-loops-baseline.tsv";
const COMMAND: &str = "timer-loops";

#[test]
fn counts_imported_and_qualified_timers_and_units() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
use tokio::time;
use tokio::time::{sleep_until, sleep};
use std::thread;
fn worker() {
    time::interval(tick);
    tokio::time::interval(tick);
    sleep(tick);
    sleep_until(soon);
    thread::sleep(tick);
}
fn unit() { build("[Timer]\nOnCalendar=daily"); }
#[cfg(test)]
mod tests { fn f() { tokio::time::sleep(tick); } }
#[cfg(feature = "integration-tests")]
fn live() { let _ = "[Timer]"; thread::sleep(tick); }
// time::interval(tick)
const STRING: &str = "time::interval(tick)";
"#,
    );
    repo.write("packaging/demo.timer", "[Timer]\nOnUnitInactiveSec=10m\n");
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        concat!(
            "loop\tcrates/demo/src/lib.rs\t6\tTODO\n",
            "timer-unit\tcrates/demo/src/lib.rs\t2\tTODO\n",
            "timer-unit\tpackaging/demo.timer\t2\tTODO\n",
        )
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "lib.rs:6: loop counted 6",
            "demo.timer:1: timer-unit counted 2",
        ],
    );
    repo.write(BASE, &stdout);
    assert_output(repo.check(COMMAND, &[]), 0, &["loop 6, timer-unit 4"]);
    repo.write("packaging/demo.timer", "[Timer]\n");
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["timer-unit 2, counted 1; lower the entry"],
    );
    repo.write(
        "packaging/demo.timer",
        "[Timer]\nOnCalendar=daily\nStartInterval=15\n",
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["timer-unit 2, counted 3; a rise is rejected"],
    );
    repo.write(BASE, &format!("{stdout}{stdout}"));
    assert_output(repo.check(COMMAND, &[]), 2, &["duplicate loop entry"]);
}

#[test]
fn honors_internal_waits_and_only_the_reactive_usage_call() {
    let repo = Fixture::new();
    repo.init();
    repo.write("crates/bridge/src/lib.rs", "mod service;\n");
    repo.write(
        "crates/bridge/src/service.rs",
        "fn heartbeat_loop() { tokio::time::interval(tick); }\n",
    );
    repo.write("crates/seats/src/lib.rs", "mod usage;\n");
    repo.write(
        "crates/seats/src/usage.rs",
        r#"
use tokio::time::{sleep_until, interval};
fn run() {
    sleep_until(earliest);
    sleep_until(next_periodic);
    interval(tick);
}
"#,
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(stdout, "loop\tcrates/seats/src/usage.rs\t2\tTODO\n");
}

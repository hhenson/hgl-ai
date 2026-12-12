#![cfg(feature = "integration-tests")]

#[path = "support/git.rs"]
mod git;
mod support;

use support::{Fixture, assert_output};

const BASE: &str = "ci/test-sleeps-baseline.tsv";
const COMMAND: &str = "test-sleeps";

#[test]
fn counts_sleeps_polls_and_timeouts_in_test_code_only() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        r#"
fn production() { loop { std::thread::sleep(tick); } }
#[cfg(test)]
mod cases;
#[cfg(any(test, feature = "test-util"))]
fn helper() { tokio::time::sleep(tick); }
#[cfg(feature = "integration-tests")]
fn live() { let _ = timeout(limit, event); }
#[test]
fn bare() { thread::sleep(tick); }
"#,
    );
    // Reached only from test code, so the whole file counts.
    repo.write(
        "crates/demo/src/cases.rs",
        "fn case() { sleep_until(soon); }\n",
    );
    repo.write(
        "crates/demo/tests/all.rs",
        r#"
mod common;
// sleep(tick)
const TEXT: &str = "sleep(tick), sleep grace";
impl Sys for Fake { fn sleep(&self, d: Duration) {} fn timeout(&self) {} }
fn fake(sys: &Fake) { sys.sleep(tick); }
fn polls() {
    for _ in items { loop { tokio::task::yield_now().await; } }
    while !path.exists() {}
    while Instant::now() < end { check(); }
    while let Some(Event { id }) = events.recv().await { handle(id); }
    for Pair { a } in pairs { handle(a); }
    rx.recv_timeout(limit);
    request.timeout(limit);
}
"#,
    );
    // Spelt apart so this file does not count its own fixture.
    repo.write(
        "crates/demo/tests/common/mod.rs",
        &r#"
pub fn until() { while !done() { thread::sleep(tick); } }
const SCRIPT: &str = "while [ ! -e go ]; do SLEEP 0.1; done; exec SLEEP {}";
fn child() { Command::new("SLEEP"); }
"#
        .replace("SLEEP", "sleep"),
    );
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        concat!(
            "sleep\tcrates/demo/src/cases.rs\t1\tTODO\n",
            "sleep\tcrates/demo/src/lib.rs\t2\tTODO\n",
            "timeout\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "poll\tcrates/demo/tests/all.rs\t3\tTODO\n",
            "timeout\tcrates/demo/tests/all.rs\t2\tTODO\n",
            "sleep\tcrates/demo/tests/common/mod.rs\t4\tTODO\n",
            "poll\tcrates/demo/tests/common/mod.rs\t1\tTODO\n",
        )
    );
    repo.write(BASE, &stdout);
    assert_output(repo.check(COMMAND, &[]), 0, &["sleep 7, poll 4, timeout 3"]);
    repo.write(
        "crates/demo/src/cases.rs",
        "fn case() { sleep_until(soon); sleep(tick); }\n",
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["cases.rs:1: baseline sleep 1, counted 2; a rise is rejected"],
    );
    repo.write("crates/demo/src/cases.rs", "fn case() {}\n");
    assert_output(repo.check(COMMAND, &[]), 1, &["is stale"]);
}

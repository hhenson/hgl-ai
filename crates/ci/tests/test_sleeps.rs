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
    repo.commit();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    assert_eq!(
        stdout,
        concat!(
            "sleep\tcrates/demo/src/cases.rs\t1\tTODO\n",
            "sleep\tcrates/demo/src/lib.rs\t2\tTODO\n",
            "timeout\tcrates/demo/src/lib.rs\t1\tTODO\n",
            "poll\tcrates/demo/tests/all.rs\t3\tTODO\n",
            "timeout\tcrates/demo/tests/all.rs\t3\tTODO\n",
            "sleep\tcrates/demo/tests/common/mod.rs\t4\tTODO\n",
            "poll\tcrates/demo/tests/common/mod.rs\t1\tTODO\n",
        )
    );
    repo.write(BASE, &stdout);
    assert_output(repo.check(COMMAND, &[]), 0, &["sleep 7, poll 4, timeout 4"]);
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

/// The kind, file and count of every row `--print` reports for these files.
fn counted(files: &[(&str, &str)]) -> Vec<String> {
    let repo = Fixture::new();
    repo.init();
    for (path, text) in files {
        // Spelt apart so this file does not count its own fixtures.
        repo.write(path, &text.replace("SLEEP", "sleep"));
    }
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    stdout
        .lines()
        .filter(|row| !row.is_empty())
        .map(|row| row.trim_end_matches("\tTODO").replace('\t', " "))
        .collect()
}

#[test]
fn a_row_rises_above_the_merge_base_only_with_a_new_exception_reason() {
    let repo = Fixture::new();
    repo.init();
    let path = "crates/demo/tests/all.rs";
    let calls = |n: usize| format!("fn f() {{ {} }}\n", "sleep(tick); ".repeat(n));
    let row = |path: &str, n: usize, reason: &str| format!("sleep\t{path}\t{n}\t{reason}\n");
    repo.write(path, &calls(1));
    repo.write(BASE, &row(path, 1, "old"));
    repo.commit();
    repo.git(&["checkout", "-qb", "topic"]);

    repo.write(path, &calls(2));
    repo.write(BASE, &row(path, 2, "old"));
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["sleep 2 rises above 1 at the merge base"],
    );
    repo.write(BASE, &row(path, 2, "exception: "));
    assert_output(repo.check(COMMAND, &[]), 1, &["sleep 2 rises above 1"]);
    repo.write(BASE, &row(path, 2, "exception: hang guard"));
    assert_output(repo.check(COMMAND, &[]), 0, &["test-sleeps: pass"]);

    // The same reason does not cover a second rise once it is on main.
    repo.commit();
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["merge", "-q", "--ff-only", "topic"]);
    repo.git(&["checkout", "-qb", "again"]);
    repo.write(path, &calls(3));
    repo.write(BASE, &row(path, 3, "exception: hang guard"));
    assert_output(repo.check(COMMAND, &[]), 1, &["sleep 3 rises above 2"]);
    repo.write(BASE, &row(path, 3, "exception:  Hang  guard "));
    assert_output(repo.check(COMMAND, &[]), 1, &["sleep 3 rises above 2"]);
    repo.write(BASE, &row(path, 3, "exception: a second guard"));
    assert_output(repo.check(COMMAND, &[]), 0, &["test-sleeps: pass"]);

    // A new file needs the reason too; a renamed one keeps its count.
    repo.write(path, &calls(2));
    let other = "crates/demo/tests/other.rs";
    repo.write(other, &calls(1));
    let kept = row(path, 2, "exception: hang guard");
    repo.write(BASE, &format!("{kept}{}", row(other, 1, "new")));
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["other.rs: sleep 1 rises above 0"],
    );
    std::fs::remove_file(repo.root().join(other)).unwrap();
    let moved = "crates/demo/tests/moved.rs";
    repo.git(&["mv", path, moved]);
    repo.write(BASE, &row(moved, 2, "exception: hang guard"));
    repo.stage();
    assert_output(repo.check(COMMAND, &[]), 0, &["test-sleeps: pass"]);
    assert_output(
        repo.command()
            .args([COMMAND, "--base", "missing", "--root"])
            .arg(repo.root())
            .output()
            .unwrap(),
        2,
        &["no merge base with missing"],
    );
}

#[test]
fn counts_mixed_gates_standalone_tests_and_renamed_imports() {
    let lib = r#"
use tokio::time::{SLEEP as delay, timeout as bounded};
#[cfg(any(all(test, feature = "integration-tests"), feature = "test-util"))]
fn mixed() { delay(tick); }
#[tokio::test(start_paused = true)]
async fn standalone() { bounded(limit, event); delay(tick); sys.delay(tick); }
#[cfg(all(test, not(feature = "integration-tests")))]
fn unit_only() { delay(tick); }
#[cfg(any(test, target_os = "linux", feature = "test-util"))]
fn shipped() {}
#[cfg(not(feature = "test-util"))]
fn production() { delay(tick); }
"#;
    assert_eq!(
        counted(&[("crates/demo/src/lib.rs", lib)]),
        [
            "sleep crates/demo/src/lib.rs 3",
            "timeout crates/demo/src/lib.rs 1",
        ]
    );
}

#[test]
fn counts_state_probe_loops_and_clock_checks() {
    let probes = r#"
fn exit() { loop { if path.exists() { break; } } }
fn spin() { while !ready.load(Ordering::Acquire) {} }
fn matched() { loop { match child.try_wait() { Ok(Some(s)) => return s, _ => {} } } }
fn child() { while let Ok(None) = child.try_wait() {} }
fn condition() { while unsafe { libc::kill(pid, 0) } == 0 && !zombie(pid) { thread::SLEEP(tick); } }
fn bounded() { for _ in 0..100 { if flag.load(SeqCst) { break; } } }
fn deadline() {
    assert!(started.elapsed() < Duration::from_secs(25));
    assert!(tokio::time::Instant::now() < end, "late");
    assert!(limit > t.elapsed().as_millis());
    assert!(t.elapsed().as_secs() <= 5);
}
"#;
    // Waits on an event, drains, or walks listed cases: none retries.
    let events = r#"
async fn event() { while !ready.load(SeqCst) { notify.notified().await; } }
fn drain() { while let Some(x) = queue.lock().unwrap().pop() {} while let Ok(x) = rx.try_recv() {} }
async fn cases() { for count in [1, 2] { check(count); tokio::task::yield_now().await; } }
fn each() { for file in files { if !file.exists() { return; } } }
fn arm() { match kind { A => Instant::now(), B => later() }; fn at() -> Instant { Instant::now() } }
"#;
    assert_eq!(
        counted(&[
            ("crates/demo/tests/events.rs", events),
            ("crates/demo/tests/probes.rs", probes),
        ]),
        [
            "sleep crates/demo/tests/probes.rs 1",
            "poll crates/demo/tests/probes.rs 6",
            "timeout crates/demo/tests/probes.rs 4",
        ]
    );
}

#[test]
fn shell_sleeps_are_commands_after_escapes_are_decoded() {
    let scripts = r##"
const ESCAPED: &str = "#!/bin/sh\nSLEEP 30\n";
const BACKGROUND: &str = "#!/bin/sh\nSLEEP 30 &\necho $!\n";
const CONTINUED: &str = "start; \
    SLEEP 0.1";
const KEYWORDS: &str = r#"while :; do SLEEP .5; done; exec /bin/SLEEP 600 >/dev/null"#;
const PATH: &str = "env -i /usr/bin/SLEEP 1";
const PROSE: &str = "expected SLEEP 2";
const ECHO: &str = "echo SLEEP 2";
const COUNTED: &str = "SLEEP 2, counted 1";
const CMDLINE: &[u8] = b"SLEEP\x0010\0";
"##;
    assert_eq!(
        counted(&[("crates/demo/tests/scripts.rs", scripts)]),
        ["sleep crates/demo/tests/scripts.rs 6"]
    );
}

#[test]
fn production_files_outside_test_roots_count_only_their_tests() {
    let waits = "fn main() { thread::sleep(tick); }\n";
    let tested = "fn main() { sleep(tick); }\n#[cfg(test)]\nmod t { fn f() { sleep(tick); } }\n";
    assert_eq!(
        counted(&[
            ("crates/demo/build.rs", waits),
            ("crates/demo/examples/show.rs", waits),
            ("crates/demo/src/bin/tool/main.rs", tested),
        ]),
        ["sleep crates/demo/src/bin/tool/main.rs 1"]
    );
}

#[test]
fn only_an_event_wait_that_gates_the_retry_exempts_a_state_loop() {
    let spins = r#"
async fn ready() { while !path.exists() { std::future::ready(()).await; } }
async fn branch() { while !path.exists() { if first { events.recv().await; } } }
async fn other() { loop { if path.exists() { break; } flush().await; } }
async fn lock() { while !path.exists() { state.read().await; } }
async fn either() { while !path.exists() || rx.recv().await.is_some() {} }
async fn when() { loop { if path.exists() && rx.recv().await.is_none() { break; } } }
async fn negated() { loop { if !(path.exists() || rx.recv().await.is_none()) { break; } } }
async fn grouped() { loop { if first && (path.exists() || rx.recv().await.is_none()) { break; } } }
async fn mixed() { loop { if path.exists() || first && rx.recv().await.is_none() { break; } } }
async fn flagged() { loop { if path.exists() || rx.recv().is_err() { let _ = done.load(SeqCst) && break; } } }
async fn stays() { loop { if done.load(SeqCst) { break; } if path.exists() || rx.recv().await.is_none() { log(); } } }
async fn both() { loop { if path.exists() { break; } let _ = first && rx.recv().await.is_some(); } }
async fn otherwise() { while !path.exists() { if a {} else if rx.recv().await.is_some() {} } }
async fn skipped() { while !path.exists() { if early { continue; } rx.recv().await; } }
"#;
    let gated = r#"
async fn changed() { while !path.exists() { watcher.changed().await; } }
fn blocked() { loop { if path.exists() { break; } events.recv(); } }
async fn first() { while rx.recv().await.is_some() || done() { if path.exists() { break; } } }
async fn and() { while !path.exists() && rx.recv().await.is_some() {} }
async fn unless() { loop { if path.exists() || rx.recv().await.is_none() { break; } } }
async fn logged() { loop { if path.exists() || rx.recv().is_err() { log(); return; } } }
async fn either_done() { loop { if first && path.exists() || rx.recv().await.is_none() { return; } } }
fn condvar() { while !flag.load(SeqCst) { guard = ready.wait(guard).unwrap(); } }
async fn proxy() { loop { let n = socket.read(&mut buffer).await; if stop.load(SeqCst) { break; } } }
async fn armed() { loop { let saw = seen.notified(); tokio::pin!(saw); if flag.load(SeqCst) { break; } saw.await; } }
"#;
    assert_eq!(
        counted(&[
            ("crates/demo/tests/gated.rs", gated),
            ("crates/demo/tests/spins.rs", spins),
        ]),
        ["poll crates/demo/tests/spins.rs 14"]
    );
}

#[test]
fn gates_that_need_a_test_build_count_whatever_else_they_need() {
    let lib = r#"
#[cfg(all(feature = "integration-tests", target_arch = "x86_64"))]
fn live() { thread::SLEEP(tick); }
#[cfg(all(test, target_arch = "x86_64"))]
fn unit() { thread::SLEEP(tick); }
#[cfg(any(feature = "integration-tests", unix))]
fn shipped() { thread::SLEEP(tick); }
"#;
    assert_eq!(
        counted(&[("crates/demo/src/lib.rs", lib)]),
        ["sleep crates/demo/src/lib.rs 2"]
    );
}

#[test]
fn a_wrapped_shell_sleep_is_still_a_command() {
    let scripts = r##"
const ENV: &str = "env SLEEP 2";
const COMMAND: &str = "command SLEEP 2";
const OPTIONS: &str = "do /usr/bin/env -i A=1 nice -n 5 SLEEP 2; done";
const ASSIGNED: &str = "LC_ALL=C exec SLEEP 2";
const QUOTED: &str = "true; NAME='a b' X= env SLEEP 2";
const ECHO: &str = "echo env SLEEP 2";
const ECHOED: &str = "echo LC_ALL=C exec SLEEP 2";
const PROSE: &str = "the command SLEEP 2";
"##;
    assert_eq!(
        counted(&[("crates/demo/tests/scripts.rs", scripts)]),
        ["sleep crates/demo/tests/scripts.rs 5"]
    );
}

#[test]
fn listed_cases_are_not_retries_however_they_are_bound() {
    let cases = r#"
async fn listed() { for _ in [false, true] { tokio::task::yield_now().await; } }
async fn borrowed() { for _case in &[1, 2] { tokio::task::yield_now().await; } }
"#;
    let retries = r#"
async fn repeated() { for _ in [(); 100] { tokio::task::yield_now().await; } }
async fn until() { for _ in [1, 2] { if done() { break; } tokio::task::yield_now().await; } }
"#;
    assert_eq!(
        counted(&[
            ("crates/demo/tests/cases.rs", cases),
            ("crates/demo/tests/retries.rs", retries),
        ]),
        ["poll crates/demo/tests/retries.rs 2"]
    );
}

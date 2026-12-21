//! v2's real-process tests of the process start (`crates/seats/src/proc.rs`, the
//! `integration-tests` feature), on the shared half. Each waits on the run's end.
#![cfg(feature = "integration")]

use hgl_ai_kit::adaptor::proc::testing::{limits, marker, pids, sh};
use hgl_ai_kit::adaptor::proc::{
    CmdSpec, Ended, Masker, NOTE_TOKEN_ENV, alive, launch_masker, run,
};
use hgl_ai_kit::testing::hub_process::OwnedDir;

async fn run_plain(spec: &CmdSpec) -> hgl_ai_kit::adaptor::proc::Run {
    run(
        spec,
        &[],
        &Masker::default(),
        limits(),
        &marker("plain"),
        |_| {},
    )
    .await
}

/// hgl-ai#876 r5: the per-turn endpoint token is a bearer credential; a child that
/// echoes it to either stream must not put it in the captured output.
#[tokio::test]
async fn the_turn_note_token_is_masked_on_stdout_and_stderr() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let token = "synthetic-turn-token-0123456789abcdef";
    let mut spec = sh(
        "echo \"out=$HGL_AI_NOTE_TOKEN\"; echo \"err=$HGL_AI_NOTE_TOKEN\" >&2",
        d.path(),
    );
    spec.env.push((NOTE_TOKEN_ENV.into(), token.into()));
    let masker = launch_masker(&spec, &[]);
    let mut got = Vec::new();
    let r = run(&spec, &[], &masker, limits(), &marker("token-mask"), |l| {
        got.push(l.to_string())
    })
    .await;
    assert_eq!(got, ["out=[redacted]"]);
    assert_eq!(r.stderr_tail.trim(), "err=[redacted]");
    assert!(!got.join("\n").contains(token));
    assert!(!r.stderr_tail.contains(token));
}

#[tokio::test]
async fn lines_exit_and_stderr() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let mut got = Vec::new();
    let script = "echo \"$FIRST_LINE\"; printf 'b\\nc'; echo oops >&2; exit 3";
    let r = run(
        &sh(script, d.path()),
        &[("FIRST_LINE", "a")],
        &Masker::default(),
        limits(),
        &marker("t1"),
        |l| got.push(l.to_string()),
    )
    .await;
    assert_eq!(got, ["a", "b", "c"]);
    assert_eq!(r.ended, Ended::Exited(3));
    assert_eq!(r.stderr_tail.trim(), "oops");
    assert!(r.reaped);
}

#[tokio::test]
async fn an_over_long_line_is_skipped_not_fatal() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let mut got = Vec::new();
    let script = "echo before; head -c 50000 /dev/zero | tr '\\0' x; echo; echo after; head -c 5000 /dev/zero | tr '\\0' y";
    let r = run(
        &sh(script, d.path()),
        &[],
        &Masker::default(),
        limits(),
        &marker("t2"),
        |l| got.push(l.to_string()),
    )
    .await;
    assert_eq!(got, ["before", "after"]);
    assert_eq!(r.long_lines, 2);
    assert!(r.ended.success());
}

/// v2's helper was `sleep 60`; a helper that waits on a file that never ends needs no
/// sleep (hgl-ai#1941).
#[tokio::test]
async fn helpers_left_after_a_clean_exit_are_reaped() {
    let d = OwnedDir::new("kit-proc").unwrap();
    let f = d.path().join("pids");
    let script = format!(
        "tail -f /dev/null </dev/null >/dev/null 2>&1 & echo $! > {}; exit 0",
        f.display()
    );
    let r = run_plain(&sh(&script, d.path())).await;
    assert!(r.ended.success() && r.reaped, "{r:?}");
    assert!(!alive(pids(&f)[0]));
}

#[tokio::test]
async fn spawn_failures_that_a_retry_cannot_fix() {
    let d = OwnedDir::new("kit-proc").unwrap();
    for program in ["/nonexistent/agent", "hgl-ai-no-such-agent"] {
        let spec = CmdSpec {
            program: program.into(),
            ..sh("true", d.path())
        };
        let r = run_plain(&spec).await;
        assert!(
            matches!(&r.ended, Ended::CannotStart(m) if m.contains("no such executable")),
            "{:?}",
            r.ended
        );
    }
    // One argument over the system's limit (Linux: 128 KiB; macOS: 1 MiB in all).
    let mut spec = sh("true", d.path());
    spec.args.push("x".repeat(4 << 20).into());
    let r = run_plain(&spec).await;
    assert!(
        matches!(&r.ended, Ended::CannotStart(m) if m.contains("too long")),
        "{:?}",
        r.ended
    );
    // A missing directory may be made again: retried.
    let r = run_plain(&sh("true", &d.path().join("gone"))).await;
    assert!(matches!(r.ended, Ended::SpawnFailed(_)), "{:?}", r.ended);
}

//! hgl-ai#498: `hgl-ai work checkpoint` and `work status` in a task tree, and, against a
//! live hub (PC-10, #399): a bridge killed in its turn-end push, before the push or after
//! origin took it but before the record, finishes it once when it is started again and
//! never pushes it a second time. The bridge's `git` is a wrapper first on its `PATH` that
//! logs pushes and holds one at a stop point while a flag file exists.

use super::*;

#[cfg(feature = "integration-tests")]
fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH")
}

/// Pushes are logged to `<dir>/pushes`. While `<dir>/hold-before` exists a push waits
/// before it reaches origin, then fails; while `<dir>/hold-after` exists it waits after
/// origin took it. A waiting push touches `<dir>/at-push`.
#[cfg(feature = "integration-tests")]
fn git_wrapper(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let p = bin.join("git");
    std::fs::write(
        &p,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = push ]; then
    if [ -f '{d}/hold-before' ]; then
      echo push-held >> '{d}/pushes'; touch '{d}/at-push'
      while [ -f '{d}/hold-before' ]; do sleep 0.05; done
      exit 128
    fi
    '{git}' "$@"; rc=$?
    echo push >> '{d}/pushes'
    if [ -f '{d}/hold-after' ]; then
      touch '{d}/at-push'
      while [ -f '{d}/hold-after' ]; do sleep 0.05; done
    fi
    exit $rc
  fi
done
exec '{git}' "$@"
"#,
            d = dir.display(),
            git = real_git().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(feature = "integration-tests")]
fn pushes(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("pushes"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// The bridge is killed while its turn-end push waits at `hold` (`hold-before` or
/// `hold-after`), then started again; `expected` is the push log after two more turns.
#[cfg(feature = "integration-tests")]
fn killed_in_the_push_finishes_once(hold: &str, expected: &[&str]) {
    let d = Scratch::new(hold);
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    let (_bare, seed) = remote(&g, &d.0, "demo");
    // The bridge's git identity: the fleet bot's, from its global configuration.
    std::fs::write(
        d.0.join("gitconfig"),
        "[user]\n\tname = bot\n\temail = bot@example.invalid\n",
    )
    .unwrap();
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (dir, p) = seat_host(&d.0, &hub, &token, "host-a", "echo left > left.txt");
    let mut cfg = Config::load(&p).unwrap();
    cfg.bridge.work = hgl_ai_config::WorkMode::Assist;
    cfg.save(&p).unwrap();
    git_wrapper(&dir);
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let tree = dir.join("work/w1/demo-5");
    let work = || hgl_ai_tree::work::read_work(&tree).unwrap_or_default();
    let origin = |branch: &str| {
        g.run(
            &seed,
            ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .unwrap()
        .split_whitespace()
        .next()
        .map(str::to_string)
    };

    std::fs::write(dir.join(hold), "").unwrap();
    let mut bridge = start_bridge(&d.0, &dir, &p);
    send_w1(&p, "assign", "5", "[claude] Assign: demo#5 Five");
    until(
        "the turn-end push waits at its stop point",
        60,
        &log,
        || dir.join("at-push").exists(),
    );
    let branch = hgl_ai_tree::read_task(&tree).unwrap().branch.unwrap();
    let made = g
        .run(&tree.join("src"), ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(work().pending.as_deref(), Some(made.as_str()), "owed first");
    let taken = (hold == "hold-after").then(|| made.clone());
    assert_eq!(origin(&branch), taken);
    // Killed, not stopped: no shutdown step runs, and the record still owes the push.
    bridge.0.kill().unwrap();
    bridge.0.wait().unwrap();
    drop(bridge);
    std::fs::remove_file(dir.join(hold)).unwrap();
    assert_eq!(work().pending.as_deref(), Some(made.as_str()));
    // JetStream releases a crashed holder's delivery when its ack timer expires (300 s);
    // released now, as the startup drain test does.
    release_unacked(&hub, "w1");

    fake_codex(&dir, "");
    let bridge = start_bridge(&d.0, &dir, &p);
    // The redelivered assignment runs again, then a later note of the task.
    until("the redelivered assignment ran", 60, &log, || {
        call_count(&dir) == 2 && log().contains("turn ended")
    });
    send_w1(&p, "question", "5", "[claude] Question: demo#5 status?");
    until("the next turn ran", 60, &log, || {
        call_count(&dir) == 3 && log().matches("turn ended").count() >= 2
    });
    assert_eq!(pushes(&dir), expected, "{}", log());
    assert_eq!(origin(&branch).as_deref(), Some(made.as_str()));
    let rec = work();
    assert_eq!((rec.pending, rec.held), (None, None));
    stop_bridge(bridge, &log);
    drop(hub);
}

/// Fetch the seat's one unacknowledged delivery through a short ack timer and nak it.
#[cfg(feature = "integration-tests")]
fn release_unacked(hub: &Hub, seat: &str) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
            .await
            .unwrap();
        let mut inbox = bus
            .inbox_with(
                &Seat::new(seat).unwrap(),
                hgl_ai_bus::InboxOptions {
                    ack_wait: Duration::from_secs(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let held = inbox.fetch(1, Duration::from_secs(15)).await.unwrap();
        assert_eq!(held.len(), 1, "the killed turn's delivery");
        held[0].nak(Duration::ZERO).await.unwrap();
    });
}

#[cfg(feature = "integration-tests")]
#[test]
fn a_bridge_killed_before_its_push_pushes_once_after_restart() {
    killed_in_the_push_finishes_once("hold-before", &["push-held", "push"]);
}

#[cfg(feature = "integration-tests")]
#[test]
fn a_bridge_killed_after_origin_took_its_push_never_pushes_again() {
    killed_in_the_push_finishes_once("hold-after", &["push"]);
}

/// `hgl-ai work` in a turn's tree: a refused checkpoint names the line, a good one commits
/// and pushes, status shows it; with `[bridge] work = "agent"` nothing runs.
#[test]
fn the_work_commands_commit_push_and_report_in_the_turns_tree() {
    let d = Scratch::new("work-cli");
    let g = git(&d.0);
    let (_bare, seed) = remote(&g, &d.0, "demo");
    std::fs::write(
        d.0.join("gitconfig"),
        "[user]\n\tname = bot\n\temail = bot@example.invalid\n",
    )
    .unwrap();
    let (mut cfg, p) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    let trees = trees_of(&cfg, g.clone());
    let made = trees
        .create(
            &Seat::new("w1").unwrap(),
            &TaskKey {
                repo: "demo".into(),
                issue: 3,
            },
            &Create::Implement {
                title: "Three".into(),
                base: None,
            },
        )
        .unwrap();
    trees
        .work_begin(
            &made.dir,
            hgl_ai_tree::work::Stamp {
                seat: "w1".into(),
                family: "gpt".into(),
                model: "gpt-6.2-astra".into(),
            },
        )
        .unwrap();
    let branch = made.file.branch.clone().unwrap();
    let msg = d.0.join("msg.txt");
    std::fs::write(&msg, "Add three\n").unwrap();
    let run = |args: &[&str]| {
        let mut c = hgl(&p, args);
        isolate(&mut c, &d.0);
        // The bridge's PID namespace, as the bridge gives it to a turn (Linux).
        if let Some(ns) = hgl_ai_tree::work::own_pid_ns() {
            c.env(hgl_ai_tree::work::PIDNS_ENV, ns);
        }
        c.env("HGL_AI_TASK_DIR", &made.dir).output().unwrap()
    };
    let checkpoint = [
        "work",
        "checkpoint",
        "--message-file",
        msg.to_str().unwrap(),
    ];

    let o = run(&checkpoint);
    assert!(!o.status.success());
    assert!(err(&o).contains("[bridge] work = \"agent\""), "{}", err(&o));

    cfg.bridge.work = hgl_ai_config::WorkMode::Assist;
    cfg.save(&p).unwrap();
    std::fs::write(made.dir.join("src/three.txt"), "3\n").unwrap();
    std::fs::write(made.dir.join("src/x.rej"), "left\n").unwrap();
    let o = run(&checkpoint);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        err(&o).contains("hygiene") && err(&o).contains("x.rej"),
        "{}",
        err(&o)
    );
    std::fs::remove_file(made.dir.join("src/x.rej")).unwrap();

    let o = run(&checkpoint);
    assert!(o.status.success(), "{}", err(&o));
    let head = g
        .run(&made.dir.join("src"), ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(out(&o), format!("committed {head}\npushed {head}\n"));
    let pushed = g
        .run(
            &seed,
            ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .unwrap();
    assert!(pushed.starts_with(&head), "{pushed}");

    std::fs::write(made.dir.join("src/four.txt"), "4\n").unwrap();
    let o = run(&["work", "status"]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(
        s.contains(&format!("head: {head}\npushed head: {head}\n")),
        "{s}"
    );
    assert!(s.contains("changed: ?? four.txt"), "{s}");

    let mut c = hgl(&p, &["work", "status"]);
    isolate(&mut c, &d.0);
    let o = c.env_remove("HGL_AI_TASK_DIR").output().unwrap();
    assert!(
        err(&o).contains("HGL_AI_TASK_DIR is not set"),
        "{}",
        err(&o)
    );
}

/// Review 16722 P1 (Linux): sibling commands sharing a checkout, each in a PID namespace of
/// its own (as Codex runs them). A checkpoint in such a namespace cannot see the sibling's
/// git: it defers and publishes nothing. In the bridge's namespace the same git is seen and
/// the checkpoint defers on it; once it ends, the checkpoint publishes.
#[cfg(all(target_os = "linux", feature = "integration-tests"))]
#[test]
fn a_checkpoint_in_a_sandboxed_pid_namespace_defers() {
    const NAME: &str = "a_checkpoint_in_a_sandboxed_pid_namespace_defers";
    let unshare = ["-Urpf", "--mount-proc"];
    let probe = Command::new("unshare").args(unshare).arg("true").output();
    let why = match &probe {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(err(o).trim().to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(why) = why {
        outcome(&format!(
            "{NAME}: SKIPPED, no unprivileged PID namespaces (unshare -Urpf --mount-proc: {why})"
        ));
        return;
    }
    let d = Scratch::new("work-pidns");
    let g = git(&d.0);
    let (_bare, seed) = remote(&g, &d.0, "demo");
    std::fs::write(
        d.0.join("gitconfig"),
        "[user]\n\tname = bot\n\temail = bot@example.invalid\n",
    )
    .unwrap();
    let (mut cfg, p) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    cfg.bridge.work = hgl_ai_config::WorkMode::Assist;
    cfg.save(&p).unwrap();
    let trees = trees_of(&cfg, g.clone());
    let made = trees
        .create(
            &Seat::new("w1").unwrap(),
            &TaskKey {
                repo: "demo".into(),
                issue: 4,
            },
            &Create::Implement {
                title: "Four".into(),
                base: None,
            },
        )
        .unwrap();
    trees
        .work_begin(
            &made.dir,
            hgl_ai_tree::work::Stamp {
                seat: "w1".into(),
                family: "gpt".into(),
                model: "gpt-6.2-astra".into(),
            },
        )
        .unwrap();
    let branch = made.file.branch.clone().unwrap();
    let src = made.dir.join("src");
    let msg = d.0.join("msg.txt");
    std::fs::write(&msg, "Add four\n").unwrap();
    std::fs::write(src.join("four.txt"), "4\n").unwrap();
    let ns = hgl_ai_tree::work::own_pid_ns().expect("a PID namespace on Linux");
    let checkpoint = |sandboxed: bool| {
        let mut c = if sandboxed {
            let mut c = Command::new("unshare");
            c.args(unshare).arg(env!("CARGO_BIN_EXE_hgl-ai"));
            c
        } else {
            Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        };
        c.arg("--config")
            .arg(&p)
            .args(["work", "checkpoint", "--message-file"])
            .arg(&msg)
            .env_remove("HGL_AI_CONFIG")
            .env("HGL_AI_TASK_DIR", &made.dir)
            .env(hgl_ai_tree::work::PIDNS_ENV, &ns)
            .env(hgl_ai_config::install::TEST_BUNDLED_PROFILE, "1")
            .stdin(Stdio::null());
        isolate(&mut c, &d.0);
        c.output().unwrap()
    };
    let origin = || {
        g.run(
            &seed,
            ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .unwrap()
    };
    // A sibling command's git, active in the checkout.
    let mut sibling = Command::new("git")
        .current_dir(&src)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let o = checkpoint(true);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(
        err(&o).contains("PID namespace is not the bridge's"),
        "{}",
        err(&o)
    );
    assert_eq!(origin(), "", "nothing published");
    let o = checkpoint(false);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("running in the checkout"), "{}", err(&o));
    assert_eq!(origin(), "", "nothing published");
    drop(sibling.stdin.take());
    sibling.wait().unwrap();
    let o = checkpoint(false);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        !origin().is_empty(),
        "published once the sibling's git ended"
    );
    outcome(&format!(
        "{NAME}: RAN, the sibling-namespace assertions held"
    ));
}

/// A line the integration log shows whatever the test harness captures: written to the
/// process's stderr directly, not through `eprintln!`, which a passing test's capture hides.
#[cfg(all(target_os = "linux", feature = "integration-tests"))]
fn outcome(line: &str) {
    use std::io::Write as _;
    let mut e = std::io::stderr();
    let _ = writeln!(e, "{line}");
    let _ = e.flush();
}

use super::*;

fn salvage_service(h: &H) -> Arc<Service> {
    Service::new(
        trees_of(&h.cfg, h.git.clone()),
        Deps {
            closed: Arc::new(|_: &str, _: u64, _: bool| None),
            pr: h.prs.clone(),
            title: h.title.clone(),
            pulls: h.pulls.clone(),
            ready: h.ready.clone(),
        },
    )
}

#[tokio::test]
async fn salvage_replays_an_empty_task_directory_once_and_preserves_a_replacement() {
    use hgl_ai_bus::{Bus, power::DisplacedTree};
    use serde_json::json;

    let h = harness();
    let hub = hgl_ai_test_hub::TestHub::start();
    let bus = Bus::connect_url(hub.url(), None).await.unwrap();
    bus.provision().await.unwrap();
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let roles = salvage_service(&h);
    let seat = seat("w1");
    let task = TaskKey {
        repo: "demo".into(),
        issue: 42,
    };
    let what = hgl_ai_tree::Create::Implement {
        title: "Task 42".into(),
        base: None,
    };
    let create = |seq| {
        roles
            .trees
            .create_for(&seat, &task, &what, seq, &|| None)
            .unwrap()
    };
    let old = create(1);
    let generation = DisplacedTree::from(&old.record);
    let key = old.record.key();
    bus.tree_put(&old.record).await.unwrap();
    // A released journal needs no active lease.
    let journal = serde_json::from_value(json!({
        "member": {"bridge": {
            "host": h.cfg.host, "bridge": {"id":"machine.first","pid":1,"upgrading":false},
            "seats":[{"seat":seat,"role":"implementor","runtime":"codex","family":"gpt","model":"worker"}],
            "memcap_gb":1,"work_root_free_gb":1,"updated_at":"now"
        }},
        "claims":[{"name":"seat.w1","identity":1,"record":{"holder":"old","acquired_at":"then","token":"old"}}],
        "power":{"state":"sleeping","since":1,"grace_until":2},
        "grace_secs":1,"released":true,"recovery":[generation]
    })).unwrap();
    bus.power_save("power.first", &journal, 0).await.unwrap();
    let replay = async || {
        let pending = bus.power_salvage(&h.cfg.host, "machine", &seat).await?;
        for (entry, tree) in &pending {
            roles.salvage(&bridge, &seat, tree).await?;
            bus.power_salvaged(entry, tree).await?;
        }
        Ok::<_, hgl_ai_bus::BusError>(pending.len())
    };

    let work = old.dir.join("src/work");
    std::fs::write(&work, "unsaved work").unwrap();
    std::fs::remove_file(old.dir.join(hgl_ai_tree::TASK_FILE)).unwrap();
    assert!(replay().await.is_err());
    assert_eq!(std::fs::read_to_string(&work).unwrap(), "unsaved work");
    assert_eq!(
        bus.tree_entry(&key).await.unwrap().unwrap().record,
        old.record
    );
    assert_eq!(
        bus.power_salvage(&h.cfg.host, "machine", &seat)
            .await
            .unwrap(),
        [("power.first".into(), generation.clone())]
    );

    // Save the work, then recreate the state just before the final rmdir.
    hgl_ai_tree::write_task(&old.dir, &old.file).unwrap();
    roles.salvage(&bridge, &seat, &generation).await.unwrap();
    std::fs::create_dir(&old.dir).unwrap();
    let patches = || {
        std::fs::read_dir(roles.trees.layout().salvage_dir())
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>()
    };
    let saved = patches();
    assert_eq!(saved.len(), 1);
    assert!(saved[0].contains("+unsaved work"));
    assert_eq!(replay().await.unwrap(), 1);
    let (entry, revision) = bus.state_last("power.first").await.unwrap();
    assert!(entry.is_none());
    assert_eq!(replay().await.unwrap(), 0);
    assert_eq!(bus.state_last("power.first").await.unwrap().1, revision);
    assert!(bus.tree_entry(&key).await.unwrap().is_none());
    assert_eq!(patches(), saved);

    // The same interrupted removal may instead be replayed after reuse.
    let newer = create(2);
    bus.tree_put(&newer.record).await.unwrap();
    std::fs::write(&work, "new work").unwrap();
    bus.power_save("power.first", &journal, revision)
        .await
        .unwrap();
    assert_eq!(replay().await.unwrap(), 1);
    assert!(bus.state_get("power.first").await.unwrap().is_none());
    assert_eq!(hgl_ai_tree::read_task(&old.dir).unwrap(), newer.file);
    assert_eq!(std::fs::read_to_string(work).unwrap(), "new work");
    assert_eq!(
        bus.tree_entry(&key).await.unwrap().unwrap().record,
        newer.record
    );
    assert_eq!(patches(), saved);
}

#[tokio::test]
async fn salvage_accepts_only_an_empty_unmarked_regular_review() {
    let h = harness();
    let bridge = h.bridge(&h.cfg, h.bus.clone());
    let roles = salvage_service(&h);
    let seat = seat("r1");
    let tree = hgl_ai_bus::power::DisplacedTree {
        seat: seat.clone(),
        task: TaskKey {
            repo: "demo".into(),
            issue: 42,
        },
        review: true,
        created_at: "20261215T010203Z".into(),
        seq: Some(1),
        handoff_seq: None,
    };
    let dir = roles
        .trees
        .layout()
        .task_dir(&seat, &tree.task, true)
        .unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let leftover = dir.join("unknown");
    std::fs::write(&leftover, "keep").unwrap();
    assert!(roles.salvage(&bridge, &seat, &tree).await.is_err());
    std::fs::remove_file(leftover).unwrap();
    roles.salvage(&bridge, &seat, &tree).await.unwrap();
    roles.salvage(&bridge, &seat, &tree).await.unwrap();
}

#[tokio::test]
async fn salvage_reconciles_each_build_before_resuming_a_displaced_removal() {
    use hgl_ai_build::store;
    use hgl_ai_bus::{Bus, power::DisplacedTree};
    use hgl_ai_proto::build::{BuildStatus, Platform, Summary};

    let h = harness();
    let hub = hgl_ai_test_hub::TestHub::start();
    let bus = Bus::connect_url(hub.url(), None).await.unwrap();
    bus.provision().await.unwrap();
    let roles = salvage_service(&h);
    let trees = &roles.trees;
    let seat = seat("w1");
    let task = TaskKey {
        repo: "demo".into(),
        issue: 42,
    };
    trees
        .create(
            &seat,
            &task,
            &hgl_ai_tree::Create::Implement {
                title: "Task 42".into(),
                base: None,
            },
        )
        .unwrap();
    let dir = trees.existing(&seat, &task, false).unwrap();
    let file = hgl_ai_tree::read_task(&dir).unwrap();
    let generation = DisplacedTree {
        seat: seat.clone(),
        task,
        review: false,
        created_at: file.created_at,
        seq: file.seq,
        handoff_seq: file.handoff_seq,
    };
    std::fs::rename(
        dir.join(hgl_ai_tree::TASK_FILE),
        dir.join(hgl_ai_tree::REMOVING_FILE),
    )
    .unwrap();
    let unproved: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "20261207-180001-aaaaaa", "repo": "demo", "host": h.cfg.host,
        "platform": Platform::current().unwrap(), "executor": "local", "requester": seat,
        "status": "running", "started_at": "20261207T180001Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let mut proved = unproved.clone();
    proved.id = "20261207-180002-bbbbbb".into();
    proved.started_at = "20261207T180002Z".into();
    let log = |run: &Summary| dir.join("build-logs").join(&run.id);
    for run in [&unproved, &proved] {
        store::write_status(&log(run), run).unwrap();
        store::run_put(&bus, run).await.unwrap();
    }
    std::fs::write(log(&proved).join("pid"), i32::MAX.to_string()).unwrap();
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    // Confinement alone accepts an in-root link. Salvage must not take
    // the target seat's lock for a displaced record under another name.
    let alias = Seat::new("w2").unwrap();
    let linked = h.work().join(alias.as_str());
    std::os::unix::fs::symlink(dir.parent().unwrap(), &linked).unwrap();
    let mut displaced = generation.clone();
    displaced.seat = alias.clone();
    let error = roles
        .salvage(&bridge, &alias, &displaced)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("must be a real directory"),
        "{error}"
    );
    std::fs::remove_file(linked).unwrap();
    let path = FileLock::try_turn(&h.work(), &dir)
        .unwrap()
        .unwrap()
        .path()
        .to_owned();
    std::fs::remove_file(&path).unwrap();
    let unrelated = h.root.join("unrelated");
    std::fs::write(&unrelated, "keep this file").unwrap();
    std::os::unix::fs::symlink(&unrelated, &path).unwrap();
    let mut newer = generation.clone();
    newer.seq = Some(generation.seq.unwrap_or(0) + 1);
    roles.salvage(&bridge, &seat, &newer).await.unwrap();
    let refused = roles
        .salvage(&bridge, &seat, &generation)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("checking displaced turn"),
        "{refused}"
    );
    assert_eq!(
        std::fs::read_to_string(&unrelated).unwrap(),
        "keep this file"
    );
    assert!(log(&proved).join("pid").is_file());
    assert_eq!(
        store::run_get(bus, &proved.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Running
    );

    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "previous turn input").unwrap();
    let error = roles
        .salvage(&bridge, &seat, &generation)
        .await
        .unwrap_err();
    assert!(error.to_string().contains(&unproved.id), "{error}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "previous turn input"
    );
    assert!(log(&proved).join("pid").is_file());
    assert_eq!(
        store::run_get(bus, &proved.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Stopped
    );

    std::fs::write(log(&unproved).join("pid"), i32::MAX.to_string()).unwrap();
    // Stop after reconciliation at the clone lock. The prompt must already
    // be gone, and the displaced record must still make the retry possible.
    let clone_lock = path.parent().unwrap().join("demo.lock");
    std::fs::remove_file(&clone_lock).unwrap();
    std::fs::create_dir(&clone_lock).unwrap();
    let error = roles
        .salvage(&bridge, &seat, &generation)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("sleep salvage failed"),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    assert!(dir.join(hgl_ai_tree::REMOVING_FILE).is_file());
    std::fs::remove_dir(&clone_lock).unwrap();
    let mut other = unrelated_holder(&unrelated);
    std::os::unix::fs::symlink(&unrelated, dir.join("turn.lock")).unwrap();
    roles.salvage(&bridge, &seat, &generation).await.unwrap();
    assert!(other.wait().unwrap().success());
    assert!(!dir.exists());
    assert_eq!(std::fs::read(path).unwrap(), b"");
    assert_eq!(
        std::fs::read_to_string(unrelated).unwrap(),
        "keep this file"
    );
    assert_eq!(
        store::run_get(bus, &unproved.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BuildStatus::Stopped
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn split_sendbacks_bind_each_tree_to_its_pr_and_preserve_local_work() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let fence = "codex/q241b-landing-fence";
    let intent = "codex/q241c-intent-table";
    let push_branch = |branch, file, message| {
        h.git
            .run(
                &h.seed,
                ["checkout", "--quiet", "-B", branch, "origin/main"],
            )
            .unwrap();
        let head = commit(&h.git, &h.seed, file, message, message);
        h.git
            .run(&h.seed, ["push", "--quiet", "origin", branch])
            .unwrap();
        head
    };
    let fence_head = push_branch(fence, "fence.txt", "fence");
    let intent_head = push_branch(intent, "intent.txt", "intent");
    let (tx, j) = h.start(&["w1", "r1"]);
    let assign = h
        .bus
        .push("w1", note(Kind::Assign, "w1", 254, "Title derived"));
    eventually("legacy assign acked", || h.bus.events(assign) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-254");
    let src = dir.join("src");
    let legacy = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!(legacy.local(), Some("codex/q254-title-derived"));
    // A legacy checkout may already contain the PR head and unpublished changes.
    h.git
        .run(&src, ["merge", "--ff-only", &fence_head])
        .unwrap();
    let local_head = commit(&h.git, &src, "local.txt", "local commit", "local");
    std::fs::write(src.join("staged.txt"), "staged").unwrap();
    h.git.run(&src, ["add", "staged.txt"]).unwrap();
    std::fs::write(src.join("loose.txt"), "untracked").unwrap();
    let status = h.git.run(&src, ["status", "--porcelain"]).unwrap();

    let sendback = |pr, branch: &str, head: &str| {
        let mut n = note(Kind::Sendback, "w1", pr, "Findings");
        n.branch = Some(branch.into());
        n.head = Some(head.into());
        n
    };
    let f = sendback(254, fence, &fence_head);
    let mut foreign = f.clone();
    foreign.sender = seat("w2");
    let foreign = h.bus.push("w1", foreign);
    eventually("the foreign branch verdict is terminated", || {
        h.bus.events(foreign) == [Ev::Term]
    })
    .await;
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap(), legacy);
    let first = h.bus.push("w1", f.clone());
    let second = h.bus.push("w1", sendback(257, intent, &intent_head));
    eventually("both split sendbacks acked", || {
        h.bus.events(first) == [Ev::Ack] && h.bus.events(second) == [Ev::Ack]
    })
    .await;
    let sibling = hgl_ai_tree::read_task(&h.work().join("w1/demo-257")).unwrap();
    assert_eq!(sibling.branch.as_deref(), Some(intent));
    assert_eq!(sibling.start, intent_head);
    assert!(!h.work().join("w1/demo-241").exists());

    let mut review = note(Kind::Review, "r1", 257, "Review the requested commit");
    // Ask for the older commit after the PR's branch has moved.
    h.git.run(&h.seed, ["checkout", "--quiet", intent]).unwrap();
    let newer = commit(&h.git, &h.seed, "newer.txt", "new head", "new head");
    h.git
        .run(&h.seed, ["push", "--quiet", "origin", intent])
        .unwrap();
    review.head = Some(intent_head.clone());
    let requested = h.bus.push("r1", review);
    eventually("requested review acked", || {
        h.bus.events(requested) == [Ev::Ack]
    })
    .await;
    let review_dir = h.work().join("r1/demo-257-review");
    let reviewed = hgl_ai_tree::read_task(&review_dir).unwrap();
    assert_eq!(reviewed.head.as_deref(), Some(intent_head.as_str()));
    assert_eq!(reviewed.start, intent_head);
    assert_ne!(reviewed.start, newer);
    stop(tx, j).await;

    // A fresh bridge repeats the binding without resetting HEAD, the index or the session.
    let (tx, j) = h.start(&["w1"]);
    let replay = h.bus.push("w1", f);
    eventually("replayed split sendback acked", || {
        h.bus.events(replay) == [Ev::Ack]
    })
    .await;
    let bound = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!(bound.seq, legacy.seq);
    assert_eq!(bound.sessions, legacy.sessions);
    assert_eq!(bound.branch.as_deref(), Some(fence));
    assert_eq!(bound.local(), legacy.local());
    assert_eq!(
        h.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        local_head
    );
    assert_eq!(h.git.run(&src, ["status", "--porcelain"]).unwrap(), status);
    assert_eq!(
        h.git
            .run(&src, ["rev-parse", "--symbolic-full-name", "@{u}"])
            .unwrap()
            .trim(),
        format!("refs/remotes/origin/{fence}")
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-254"].branch.as_deref(),
        Some(fence)
    );
    assert!(
        h.calls("codex")
            .last()
            .unwrap()
            .stdin
            .contains(&format!("git push origin HEAD:{fence}"))
    );

    let stale = h.bus.push("w1", sendback(257, intent, &intent_head));
    eventually("the superseded sendback is acked", || {
        h.bus.events(stale) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    let prompt = &calls.last().unwrap().stdin;
    assert!(prompt.contains(&format!("head {intent_head}")));
    assert!(prompt.contains(&format!("Verdict superseded by pushed PR head {newer}")));
    assert!(prompt.contains("Findings"));
    let sibling_dir = h.work().join("w1/demo-257");
    let src = sibling_dir.join("src");
    assert_eq!(
        h.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        newer
    );

    let q = h
        .bus
        .push("w1", note(Kind::Question, "w1", 257, "Follow-up"));
    eventually("later notes of the same task are acked", || {
        h.bus.events(q) == [Ev::Ack]
    })
    .await;

    // A push that replaces the PR's history still blocks before the agent sees the verdict.
    h.git
        .run(
            &h.seed,
            [
                "push",
                "--force",
                "origin",
                &format!("{fence_head}:refs/heads/{intent}"),
            ],
        )
        .unwrap();
    let bound = hgl_ai_tree::read_task(&sibling_dir).unwrap();
    let replaced = h.bus.push("w1", sendback(257, intent, &newer));
    let before = h.calls("codex").len();
    eventually("a non-ancestor verdict blocks before a turn", || {
        !h.bus
            .sent_containing("the pushed PR head has moved")
            .is_empty()
    })
    .await;
    assert_eq!(h.calls("codex").len(), before);
    assert!(!h.bus.events(replaced).contains(&Ev::Ack));
    assert_eq!(hgl_ai_tree::read_task(&sibling_dir).unwrap(), bound);
    assert_eq!(
        h.git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim(),
        newer
    );
    stop(tx, j).await;
}

/// hgl-ai#27: a new branch is named from the issue's GitHub title (trimmed, every word
/// kept), not the note's first line; a pushed `codex/q<issue>-*` branch is resumed with no
/// title asked for; with the title unknown (the reason logged) or empty, the note's first line names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_branch_is_named_from_the_issue_title_and_a_pushed_one_is_kept() {
    logs();
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    {
        let mut t = h.titles.lock().unwrap();
        t.insert(40, Ok("  [P-F1] Parser: reject a trailing comma \n".into()));
        t.insert(41, Ok("A renamed issue".into()));
        t.insert(42, Err("HTTP 502: Bad Gateway (gh issue view 42)".into()));
        t.insert(43, Ok(" \t ".into()));
        t.insert(44, Ok("Not asked during a hold".into()));
    }
    // Issue 41's branch was pushed earlier, under the issue's old title.
    h.git
        .run(
            &h.seed,
            [
                "checkout",
                "--quiet",
                "-B",
                "codex/q41-old-title",
                "origin/main",
            ],
        )
        .unwrap();
    let pushed = commit(&h.git, &h.seed, "q41.txt", "earlier\n", "q41 work");
    h.git
        .run(
            &h.seed,
            ["push", "--quiet", "origin", "codex/q41-old-title"],
        )
        .unwrap();
    let (tx, j) = h.start(&["w1"]);
    let branch = |issue: u64| {
        hgl_ai_tree::read_task(&h.work().join(format!("w1/demo-{issue}")))
            .unwrap()
            .branch
            .unwrap()
    };
    let from_note = "class-standard-docs-roles-md-3";
    for (issue, want) in [
        (
            40,
            "codex/q40-p-f1-parser-reject-a-trailing-comma".to_string(),
        ),
        (41, "codex/q41-old-title".into()),
        (42, format!("codex/q42-{from_note}")),
        (43, format!("codex/q43-{from_note}")),
    ] {
        if issue == 44 {
            h.bus.set_state("hold", "rate limit");
        }
        let body = format!("Class: standard (docs/roles.md §3)\n\nFollow demo#{issue}.");
        let a = h.bus.push("w1", note(Kind::Assign, "w1", issue, &body));
        eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
        assert_eq!(branch(issue), want, "issue {issue}");
    }
    let f = hgl_ai_tree::read_task(&h.work().join("w1/demo-41")).unwrap();
    assert_eq!(f.start, pushed, "the pushed branch is resumed");
    assert_eq!(
        *h.asked.lock().unwrap(),
        [40, 42, 43],
        "asked only for new branches, never during a hold"
    );
    let why = logged("task=demo-42");
    assert!(
        why.iter()
            .any(|l| l.contains("issue title unknown") && l.contains("HTTP 502: Bad Gateway")),
        "the reason is logged: {why:?}"
    );
    assert!(
        logged("task=demo-43")
            .iter()
            .any(|l| l.contains("the issue title is empty"))
    );
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assign_then_sendback_resumes_then_landed_cleans_up() {
    let h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);

    let a = h.bus.push(
        "w1",
        note(
            Kind::Assign,
            "w1",
            980,
            "[claude] Assign: demo#980 Fix the thing\n\nDetails.",
        ),
    );
    eventually("assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    let dir = h.work().join("w1/demo-980");
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!(c.cwd, dir.join("src").display().to_string());
    let tmp = std::path::Path::new(&c.env["TMPDIR"]);
    if cfg!(target_os = "macos") && hgl_ai_seatbelt::needs_profile(false).unwrap() {
        assert_eq!(
            tmp.parent(),
            Some(dir.as_path()),
            "private per-turn scratch"
        );
    } else {
        assert_eq!(tmp, dir.join("tmp"));
    }
    for (k, v) in [
        ("CARGO_TARGET_DIR", dir.join("build").display().to_string()),
        ("HGL_AI_TASK_DIR", dir.display().to_string()),
        ("HGL_AI_SEAT", "w1".into()),
        ("HGL_AI_ROLE", "implementor".into()),
    ] {
        assert_eq!(c.env.get(k), Some(&v), "{k}");
    }
    assert_eq!(
        &c.args[..7],
        [
            "exec",
            "--json",
            "--strict-config",
            "--disable",
            "apps",
            "-m",
            "gpt-test-frontier"
        ]
    );
    assert!(!c.args.contains(&"resume".to_string()));
    assert!(
        c.stdin
            .contains("--- Note 1 of 1: assign from claude to w1, demo#980"),
        "the prompt on stdin"
    );
    let prompts: Vec<_> = std::fs::read_dir(dir.join("prompts")).unwrap().collect();
    assert_eq!(prompts.len(), 1, "the turn's prompt is recorded");
    assert!(h.bus.trees().contains_key("build-1.w1.demo-980"));
    let tf = hgl_ai_tree::read_task(&dir).unwrap();
    assert_eq!(tf.branch.as_deref(), Some("codex/q980-fix-the-thing"));
    assert_eq!(tf.sessions.get("codex").map(String::as_str), Some(THREAD));
    assert!(
        std::fs::read_dir(dir.join("log")).unwrap().count() >= 2,
        "turn logs"
    );

    let s = h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 980, "[claude] Sendback: fix the test"),
    );
    eventually("sendback acked", || h.bus.events(s) == [Ev::Ack]).await;
    assert_eq!(h.bus.completed_assignment(&seat("w1"), &tf.task()), Some(s));
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2);
    assert_eq!(&calls[1].args[..2], ["exec", "resume"]);
    assert!(
        calls[1].args.contains(&THREAD.to_string()),
        "resumed by the saved session id"
    );

    std::fs::write(dir.join("src/wip.txt"), "unsaved work\n").unwrap();
    let l = h.bus.push("w1", landed_for(&h, "w1", 980, false));
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(!dir.exists());
    assert!(h.bus.trees().is_empty());
    let done: Vec<Note> = h
        .bus
        .sent()
        .into_iter()
        .filter(|n| n.kind == Kind::Done)
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(
        (
            done[0].sender.as_str(),
            done[0].recipient.as_str(),
            done[0].issue
        ),
        ("w1", "claude", 980)
    );
    assert!(
        done[0].body.contains("removed demo-980"),
        "{}",
        done[0].body
    );
    assert!(
        done[0].body.contains("salvage: salvage/w1-demo-980-"),
        "{}",
        done[0].body
    );
    let salvaged: Vec<_> = std::fs::read_dir(h.work().join("salvage"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(salvaged.len(), 1);
    assert!(
        std::fs::read_to_string(salvaged[0].path())
            .unwrap()
            .contains("+unsaved work")
    );
    assert_eq!(h.calls("codex").len(), 2, "no turn for `landed`");
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_wide_review_retires_only_its_audit_tree() {
    let h = harness();
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let mut request = note(Kind::Review, "r1", 5, "[coord] Review demo#5");
    request.sender = seat("coord");
    request.head = Some(head);
    let seq = h.bus.push("r1", request.clone());
    assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
    let audit = hgl_ai_proto::WIDE_REVIEW_BIT | 5;
    request.issue = audit;
    request.body = "[coord] Wide Astra review of five Sol-only landings in demo".into();
    let seq = h.bus.push("r1", request);
    assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
    assert_eq!(h.calls("claude").len(), 2);
    assert!(!h.work().join(format!("r1/demo-{audit}-review")).exists());
    assert!(
        !h.bus
            .trees()
            .contains_key(&format!("build-1.r1.demo-{audit}-review"))
    );
    assert!(h.work().join("r1/demo-5-review").exists());
    assert!(h.bus.trees().contains_key("build-1.r1.demo-5-review"));
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_waits_for_a_valid_coordinator_before_start_or_replay() {
    for completed in [false, true] {
        let h = harness();
        let head = h.git.run(&h.seed, ["rev-parse", "HEAD"]).unwrap();
        h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
        let issue = hgl_ai_proto::WIDE_REVIEW_BIT | 5;
        let mut wide = note(
            Kind::Review,
            "r1",
            issue,
            "[coord] Wide Astra review of five Sol-only landings in demo",
        );
        wide.sender = seat("coord");
        wide.head = Some(head.trim().to_owned());
        let dir = h.work().join(format!("r1/demo-{issue}-review"));
        let key = format!("build-1.r1.demo-{issue}-review");
        let seq = h.bus.push("r1", wide.clone());
        if completed {
            h.bus.fail_ack(seq, 1);
            let (tx, j) = h.start(&["r1"]);
            h.bus
                .wait_until(|| h.bus.last_ack_attempt(seq).is_some())
                .await;
            stop(tx, j).await;
            assert_eq!(h.bus.ended("r1", "demo", issue), Some(seq));
            assert!(h.bus.events(seq).is_empty());
            assert_eq!(h.calls("claude").len(), 1);
            assert!(!dir.exists());
            assert!(!h.bus.trees().contains_key(&key));
            h.bus.redeliver("r1", seq, wide);
        }

        let mut invalid = h.cfg.clone();
        invalid.github.coord_seat = "bad seat".into();
        let (tx, j) = h.start_with(&invalid, &["r1"]);
        // A later ordinary review on the same seat can finish while the audit is held.
        let mut ordinary = note(Kind::Review, "r1", 5, "Review demo#5");
        ordinary.head = Some(head.trim().to_owned());
        let ordinary_seq = h.bus.push("r1", ordinary);
        assert_eq!(h.bus.wait_settled(ordinary_seq).await, [Ev::Ack]);
        stop(tx, j).await;
        assert_eq!(h.bus.events(seq), [Ev::Nak(h.opts.nak_delay)]);
        assert_eq!(h.bus.ended("r1", "demo", issue), completed.then_some(seq));
        assert_eq!(h.calls("claude").len(), 1 + usize::from(completed));
        assert!(!dir.exists());
        assert!(!h.bus.trees().contains_key(&key));

        // Shutdown returns the held delivery. After reloading fixed settings,
        // it can run for the first time or settle from its durable end.
        let (tx, j) = h.start(&["r1"]);
        h.bus
            .wait_until(|| h.bus.events(seq).contains(&Ev::Ack))
            .await;
        stop(tx, j).await;
        assert_eq!(h.bus.ended("r1", "demo", issue), Some(seq));
        assert_eq!(h.calls("claude").len(), 2);
        assert!(!dir.exists());
        assert!(!h.bus.trees().contains_key(&key));
    }
}

fn wide_review_request(h: &H, damage: &str) -> (u64, Note) {
    let head = h.git.run(&h.seed, ["rev-parse", "HEAD"]).unwrap();
    h.script(
        "claude",
        &format!("{damage}\ncat '{}'", fixture("claude-ok.jsonl")),
    );
    let issue = hgl_ai_proto::WIDE_REVIEW_BIT | 5;
    let mut request = note(
        Kind::Review,
        "r1",
        issue,
        "[coord] Wide Astra review of five Sol-only landings in demo",
    );
    request.sender = seat("coord");
    request.head = Some(head.trim().to_owned());
    (issue, request)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_restarts_after_either_completion_write_and_before_ack() {
    for journal_blocked in [true, false] {
        let h = harness();
        let (issue, request) = wide_review_request(&h, "");
        let journal = h.root.join("data/bridge/cleanup/r1.json");
        let obstruction = journal.with_extension("json.tmp");
        if journal_blocked {
            std::fs::create_dir_all(&obstruction).unwrap();
        } else {
            h.bus.ended_down(false, true);
        }
        let (tx, j) = h.start(&["r1"]);
        let seq = h.bus.push("r1", request.clone());
        h.bus.wait_until(|| h.bus.ended_put_attempts() > 0).await;
        stop(tx, j).await;
        assert_eq!(h.calls("claude").len(), 1);
        assert_eq!(
            h.bus.ended("r1", "demo", issue),
            journal_blocked.then_some(seq)
        );
        assert_eq!(journal.exists(), !journal_blocked);
        assert_eq!(h.bus.last_ack_attempt(seq), None);
        let dir = h.work().join(format!("r1/demo-{issue}-review"));
        assert!(dir.join("task.json").is_file());

        // The held delivery returns to the inbox on shutdown. Exercise both
        // restart paths, then lose the ACK after the cleanup journal clears.
        if journal_blocked {
            std::fs::remove_dir(&obstruction).unwrap();
        }
        h.bus.ended_down(false, false);
        h.bus.fail_ack(seq, 1);
        let (tx, j) = h.start(&["r1"]);
        h.bus
            .wait_until(|| h.bus.last_ack_attempt(seq).is_some())
            .await;
        stop(tx, j).await;
        assert_eq!(h.bus.ended("r1", "demo", issue), Some(seq));
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), "[]");
        assert!(!dir.exists());
        assert!(h.bus.trees().is_empty());

        h.bus.redeliver("r1", seq, request);
        let (tx, j) = h.start(&["r1"]);
        h.bus
            .wait_until(|| h.bus.events(seq).contains(&Ev::Ack))
            .await;
        stop(tx, j).await;
        assert_eq!(h.calls("claude").len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_requests_a_rescan_on_live_journal_overflow() {
    let mut h = harness();
    h.opts.cleanup_retry = Duration::from_millis(150);
    let (issue, request) = wide_review_request(&h, "");

    // A legacy oversized receipt occupies the journal through the live
    // completion. The startup scan has no local audit to recover yet.
    let path = h.root.join("data/bridge/cleanup/r1.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut journal = serde_json::json!({"owed":[], "receipts":[
        {"task":{"repo":"demo","issue":91},"id":"old","body":""}
    ]});
    let free = (16 << 20) - serde_json::to_vec(&journal).unwrap().len();
    journal["receipts"][0]["body"] = "x".repeat(free).into();
    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    h.bus.fail_sends(Kind::Done, 1000);
    let seq = h.bus.push("r1", request);
    let (tx, j) = h.start(&["r1"]);
    h.bus
        .wait_until(|| h.bus.ended("r1", "demo", issue) == Some(seq))
        .await;
    let key = format!("build-1.r1.demo-{issue}-review");
    assert_eq!(h.bus.trees()[&key].assign_done_seq, Some(seq));
    h.bus.fail_sends(Kind::Done, 0);
    h.bus
        .wait_until(|| h.bus.events(seq).contains(&Ev::Ack) && !h.bus.trees().contains_key(&key))
        .await;
    stop(tx, j).await;
    assert_eq!(h.calls("claude").len(), 1);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
    let reports = h.bus.sent_containing("[truncated]");
    assert_eq!(reports.len(), 1);
    hgl_ai_bus::check_note(&reports[0]).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_recovers_completion_without_the_first_hosts_journal() {
    wide_review_handover(AuditFault::End).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_retires_the_original_after_failed_journal() {
    wide_review_handover(AuditFault::Journal).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_recovers_from_the_marked_registration_alone() {
    wide_review_handover(AuditFault::Both).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_keeps_the_generation_when_task_json_is_unreadable() {
    wide_review_handover(AuditFault::TaskFile).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_retries_cleanup_when_the_missing_task_file_returns() {
    wide_review_handover(AuditFault::MissingTaskFile).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_review_handover_rescans_after_a_full_journal_drains() {
    wide_review_handover(AuditFault::Full).await;
}

enum AuditFault {
    Full,
    End,
    Journal,
    Both,
    TaskFile,
    MissingTaskFile,
}

async fn wide_review_handover(fault: AuditFault) {
    let mut h = harness();
    let journal_blocked = matches!(
        fault,
        AuditFault::Journal | AuditFault::Both | AuditFault::Full
    );
    let end_blocked = matches!(fault, AuditFault::End | AuditFault::Both);
    let unreadable = matches!(fault, AuditFault::TaskFile | AuditFault::MissingTaskFile);
    let damage = match fault {
        AuditFault::TaskFile => {
            "mv ../task.json ../saved.json && printf broken > ../task.json || exit 1"
        }
        AuditFault::MissingTaskFile => "mv ../task.json ../saved.json || exit 1",
        _ => "",
    };
    let (issue, review) = wide_review_request(&h, damage);
    let key = format!("build-1.r1.demo-{issue}-review");
    let dir = h.work().join(format!("r1/demo-{issue}-review"));
    let journal = h.root.join("data/bridge/cleanup/r1.json");
    let obstruction = journal.with_extension("json.tmp");
    if journal_blocked {
        std::fs::create_dir_all(&obstruction).unwrap();
    }
    h.bus.ended_down(false, end_blocked);
    let seq = h.bus.push("r1", review.clone());
    if unreadable {
        // Cleanup can remain pending in the original host's journal. Lose
        // the ACK so the successor must resolve the same delivery.
        h.bus.fail_ack(seq, 1);
    }
    let (tx, j) = h.start(&["r1"]);
    h.bus.wait_until(|| h.bus.ended_put_attempts() > 0).await;
    stop(tx, j).await;
    assert_eq!(
        h.bus.ended("r1", "demo", issue),
        (!end_blocked).then_some(seq)
    );
    assert_eq!(journal.exists(), !journal_blocked);
    match fault {
        AuditFault::MissingTaskFile => assert!(!dir.join("task.json").exists()),
        AuditFault::TaskFile => assert_eq!(
            std::fs::read_to_string(dir.join("task.json")).unwrap(),
            "broken"
        ),
        _ => assert!(dir.join("task.json").is_file()),
    }
    if unreadable {
        assert!(h.bus.last_ack_attempt(seq).is_some());
        assert!(!h.bus.events(seq).contains(&Ev::Ack));
        h.bus.redeliver("r1", seq, review);
    } else {
        assert_eq!(h.bus.last_ack_attempt(seq), None);
    }

    // The same service redelivers to the seat on a new host. Only the
    // first host has the worktree and can retire its registration.
    let other = h.other_host("build-2");
    h.bus.ended_down(false, false);
    let pending_end = matches!(fault, AuditFault::Both).then(|| h.bus.hold_ended_reads());
    let (tx, j) = h.start_with(&other, &["r1"]);
    let original = if let Some(reads) = pending_end {
        // The successor holds the lease but has not yet seen the end.
        // Let the original host recover its journal before either can
        // act on the shared marker.
        h.bus.ended_read_held().await;
        std::fs::remove_dir(&obstruction).unwrap();
        let original = h.start(&["r1"]);
        h.bus.ended_read_held().await;
        assert!(journal.exists());
        assert_eq!(h.bus.ended("r1", "demo", issue), None);
        assert_eq!(h.bus.trees()[&key].assign_done_seq, Some(seq));
        reads.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        Some(original)
    } else {
        None
    };
    h.bus
        .wait_until(|| h.bus.events(seq).contains(&Ev::Ack))
        .await;
    let successor = if matches!(fault, AuditFault::End | AuditFault::Full) {
        stop(tx, j).await;
        None
    } else {
        Some((tx, j, h.bus.lease_holder("seat.r1").unwrap()))
    };
    assert_eq!(h.bus.ended("r1", "demo", issue), Some(seq));
    assert_eq!(h.calls("claude").len(), 1);
    assert!(!h.root.join("build-2/data/bridge/cleanup/r1.json").exists());
    assert!(
        !h.root
            .join(format!("build-2/work/r1/demo-{issue}-review"))
            .exists()
    );
    let (tx, j) = original.unwrap_or_else(|| {
        if unreadable {
            let pending: Vec<serde_json::Value> =
                serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
            assert_eq!(pending.len(), 1, "cleanup still owed after successor ACK");
            assert_eq!(pending[0]["end"], seq);
            assert_eq!(
                pending[0]["audit"],
                serde_json::to_value(hgl_ai_bus::power::DisplacedTree::from(&h.bus.trees()[&key]))
                    .unwrap()
            );
            assert!(dir.join("src/.git").exists());
        }
        assert_eq!(
            h.bus.trees()[&key].assign_done_seq,
            Some(seq),
            "the original generation must still owe cleanup after the successor ACK"
        );
        if journal_blocked {
            std::fs::remove_dir(&obstruction).unwrap();
        }
        if matches!(fault, AuditFault::Full) {
            super::ends::full_cleanup_journal(&journal);
            h.opts.cleanup_retry = Duration::from_millis(150);
        }
        if unreadable {
            std::fs::rename(dir.join("saved.json"), dir.join("task.json")).unwrap();
        }
        h.start(&["r1"])
    });
    h.bus.wait_until(|| !h.bus.trees().contains_key(&key)).await;
    stop(tx, j).await;
    assert!(!dir.exists());
    assert_eq!(std::fs::read_to_string(journal).unwrap(), "[]");
    assert_eq!(h.calls("claude").len(), 1);
    if let Some((tx, j, holder)) = successor {
        assert!(holder.starts_with("build-2 "));
        assert_eq!(h.bus.lease_holder("seat.r1"), Some(holder));
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit_deregistration_requires_an_exact_readable_hub_generation() {
    use hgl_ai_bridge::bus::CheckoutBus;
    use hgl_ai_bus::{Bus, power::DisplacedTree};
    let hub = hgl_ai_test_hub::TestHub::start();
    let bus = Bus::connect_url(hub.url(), None).await.unwrap();
    bus.provision().await.unwrap();
    let mut record: hgl_ai_proto::TreeRecord = serde_json::from_value(serde_json::json!({
        "host":"test", "seat":"r1", "task":{"repo":"demo","issue":hgl_ai_proto::WIDE_REVIEW_BIT | 5},
        "review":true, "path":"tree", "created_at":"20261215T010203Z", "seq":9
    })).unwrap();
    let original = DisplacedTree::from(&record);
    let key = record.key();
    let js = async_nats::jetstream::new(async_nats::connect(hub.url()).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_TREES).await.unwrap();
    kv.put(&key, "{".into()).await.unwrap();
    assert!(bus.deregister_generation(&key, &original).await.is_err());
    record.seq = Some(10);
    bus.tree_put(&record).await.unwrap();
    bus.deregister_generation(&key, &original).await.unwrap();
    assert_eq!(bus.tree_entry(&key).await.unwrap().unwrap().record, record);
    bus.deregister_generation(&key, &DisplacedTree::from(&record))
        .await
        .unwrap();
    assert!(bus.tree_entry(&key).await.unwrap().is_none());
    bus.deregister_generation(&key, &original).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit_deregistration_survives_restart_and_preserves_a_replacement() {
    use hgl_ai_bus::Registry;
    let h = harness();
    let head = h
        .git
        .run(&h.seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let name = seat("r1");
    let trees = trees_of(&h.cfg, h.git.clone());
    let journal = h.root.join("data/bridge/cleanup/r1.json");
    let pending = || {
        serde_json::from_slice::<Vec<serde_json::Value>>(&std::fs::read(&journal).unwrap()).unwrap()
    };
    let task = |pr: u64| TaskKey {
        repo: "demo".into(),
        issue: hgl_ai_proto::WIDE_REVIEW_BIT | pr,
    };
    let key = |pr| hgl_ai_proto::tree_key(&h.cfg.host, &name, &task(pr), true);

    h.bus.set_tree_del_down(true);
    let (tx, j) = h.start(&["r1"]);
    for pr in [5, 10] {
        let mut request = note(
            Kind::Review,
            "r1",
            task(pr).issue,
            "[coord] Wide Astra review of five Sol-only landings in demo",
        );
        request.sender = seat("coord");
        request.head = Some(head.clone());
        let seq = h.bus.push("r1", request);
        assert_eq!(h.bus.wait_settled(seq).await, [Ev::Ack]);
        assert!(trees.existing(&name, &task(pr), true).is_none());
        assert_eq!(h.bus.trees()[&key(pr)].seq, Some(seq));
    }
    stop(tx, j).await;
    assert_eq!(pending().len(), 2);

    // The first key is reused at the same head while the bridge is down.
    trees
        .create(
            &name,
            &task(5),
            &hgl_ai_tree::Create::Review {
                head,
                base: None,
                stamp: None,
            },
        )
        .unwrap();
    let dir = trees.existing(&name, &task(5), true).unwrap();
    let mut replacement = hgl_ai_tree::read_task(&dir).unwrap();
    replacement.seq = Some(1000);
    hgl_ai_tree::write_task(&dir, &replacement).unwrap();
    h.bus
        .tree_put(&trees.record(&dir, &replacement, 0))
        .await
        .unwrap();
    // The second removal lost its last marker before the final rmdir failed.
    // The journal still identifies the exact registration to delete.
    let partial = trees.layout().task_dir(&name, &task(10), true).unwrap();
    std::fs::create_dir(&partial).unwrap();
    h.bus.set_tree_del_down(false);
    let (tx, j) = h.start(&["r1"]);
    h.bus
        .wait_until(|| !h.bus.trees().contains_key(&key(10)))
        .await;
    stop(tx, j).await;
    assert!(pending().is_empty());
    assert_eq!(h.bus.trees()[&key(5)].seq, replacement.seq);
    assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().seq, replacement.seq);
    assert_eq!(h.calls("claude").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_runs_in_a_detached_merge_and_landed_removes_it() {
    let h = harness();
    h.git
        .run(&h.seed, ["checkout", "--quiet", "-b", "feature"])
        .unwrap();
    let head = commit(&h.git, &h.seed, "f.txt", "f\n", "feature");
    h.git
        .run(&h.seed, ["push", "--quiet", "origin", "feature"])
        .unwrap();
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let mut r = note(Kind::Review, "r1", 5, "[claude] Review: demo#5");
    r.head = Some(head.clone());
    let s = h.bus.push("r1", r);
    eventually("review acked", || h.bus.events(s) == [Ev::Ack]).await;
    let dir = h.work().join("r1/demo-5-review");
    let c = &h.calls("claude")[0];
    assert_eq!(c.cwd, dir.join("src").display().to_string());
    assert_eq!(c.args[0], "-p");
    assert!(
        c.stdin.contains(&format!("review of demo#5 at {head}")),
        "the prompt names the reviewed head"
    );
    for pair in [
        ["--model", "claude-test-frontier"],
        ["--effort", "xhigh"],
        ["--permission-mode", "bypassPermissions"],
    ] {
        let i = c.args.iter().position(|a| a == pair[0]).unwrap();
        assert_eq!(c.args[i + 1], pair[1]);
    }
    assert!(!c.args.contains(&"--resume".to_string()));
    assert!(h.bus.trees().contains_key("build-1.r1.demo-5-review"));

    let mut landed = landed_for(&h, "r1", 5, true);
    landed.pr = Some(5);
    landed.head = Some("a".repeat(40)); // The PR advanced after this review.
    let l = h.bus.push("r1", landed);
    eventually("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(!dir.exists());
    let done = h.bus.sent_containing("Cleanup: demo#5 on build-1/r1");
    assert_eq!(done.len(), 1);
    assert!(done[0].body.contains("salvage: none"), "{}", done[0].body);
    stop(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn closed_drops_the_queued_notes_of_its_task() {
    let h = harness();
    let gate = h.calls.join("go");
    h.script(
        "codex",
        &format!(
            "case \"$(pwd)\" in *demo-11*) i=0; while [ ! -e '{g}' ]; do i=$((i+1)); if [ \"$i\" -ge 400 ]; then echo 'timed out waiting for gate' >&2; exit 1; fi; sleep 0.05; done;; esac\ncat '{f}'",
            g = gate.display(),
            f = fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let b = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 11, "[claude] Assign: demo#11 Busy"),
    );
    paused_until("the turn of demo#11 runs", || h.calls("codex").len() == 1).await;
    // Queued behind the running turn, then ended before it could start.
    let mut moot = note(Kind::Assign, "w1", 12, "[claude] Assign: demo#12 Moot");
    moot.priority = hgl_ai_proto::NotePriority::High;
    let a = h.bus.push("w1", moot);
    let s = h.bus.push(
        "w1",
        note(Kind::Sendback, "w1", 12, "[claude] Sendback: demo#12"),
    );
    let l = h.bus.push(
        "w1",
        note(Kind::Closed, "w1", 12, "[claude] Closed: demo#12"),
    );
    paused_until("landed acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert_eq!(h.bus.events(a), [Ev::Ack], "the queued assign is acked");
    assert_eq!(h.bus.events(s), [Ev::Ack], "and the queued sendback");
    assert!(h.bus.events(b).is_empty(), "demo#11 still runs");

    std::fs::write(&gate, "").unwrap();
    paused_until("demo#11 acked", || h.bus.events(b) == [Ev::Ack]).await;
    settle(Duration::from_millis(500)).await;
    assert!(!h.work().join("w1/demo-12").exists(), "no tree for demo#12");
    assert!(!h.bus.trees().contains_key("build-1.w1.demo-12"));
    assert_eq!(h.calls("codex").len(), 1, "no turn for demo#12");
    stop_paused(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn landed_without_a_tree_is_acked_silently() {
    let h = harness();
    let (tx, j) = h.start(&["w1"]);
    let l = h.bus.push(
        "w1",
        note(Kind::Landed, "w1", 99, "[claude] Landed: demo#99"),
    );
    eventually("acked", || h.bus.events(l) == [Ev::Ack]).await;
    assert!(h.bus.sent().iter().all(|n| n.kind != Kind::Done));
    stop(tx, j).await;
}

/// A tree that cannot be prepared (the clone cannot be fetched) holds its notes, alive and
/// undelivered, tells the controller once, and is tried again until it works.
#[tokio::test(start_paused = true)]
async fn a_tree_that_cannot_be_prepared_yet_is_tried_again() {
    let mut h = harness();
    h.opts.prep_retry = Duration::from_millis(100);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let mut n = note(Kind::Assign, "w1", 11, "[claude] Assign: later#11 Eleven");
    n.repo = Some("later".into());
    let a = h.bus.push("w1", n);
    paused_until("held after failed preparations", || {
        h.bus.progressed(a)
            && !h
                .bus
                .sent_containing("could not prepare later#11")
                .is_empty()
    })
    .await;
    settle(Duration::from_millis(500)).await;
    assert!(h.bus.events(a).is_empty(), "{:?}", h.bus.events(a));
    assert_eq!(
        h.bus.sent_containing("could not prepare").len(),
        1,
        "told once"
    );
    // The repository appears: the next try makes the tree and runs.
    remote(&h.git, &h.root, "later");
    paused_until("run once it heals", || h.bus.events(a) == [Ev::Ack]).await;
    stop_paused(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assignment_during_hold_waits_for_merged_branch_lookup() {
    let mut h = harness();
    h.opts.prep_retry = Duration::from_millis(100);
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    h.bus.set_state("hold", "rate limit");
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push("w1", note(Kind::Assign, "w1", 328, "Original"));
    eventually("assignment held", || h.bus.progressed(a)).await;
    assert!(!h.bus.events(a).contains(&Ev::Ack));
    assert!(h.calls("codex").is_empty());
    h.bus.clear_state("hold");
    eventually("assignment resumes", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_does_not_adopt_other_task_or_unrelated_pushed_branches() {
    struct Proof {
        old: String,
        head: String,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn open_branch_head(&self, _: &str, branch: &str) -> Result<Option<String>, String> {
            Ok((branch != self.old).then(|| self.head.clone()))
        }
    }
    for branch in ["codex/q999-other", "scratch-from-fork"] {
        let mut h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 328, "Original"));
        eventually("assignment acked", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-328");
        let file = hgl_ai_tree::read_task(&dir).unwrap();
        let head = h
            .git
            .run(&dir.join("src"), ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        h.pulls = Arc::new(Proof {
            old: file.branch.clone().unwrap(),
            head,
        });
        h.script(
            "codex",
            &format!(
                "git checkout -b {branch} && git push origin {branch} && cat '{}'",
                fixture("codex-ok.jsonl")
            ),
        );
        let calls = h.calls("codex").len();
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 328, "Continue"));
        eventually("turn acked", || h.bus.events(n) == [Ev::Ack]).await;
        assert_eq!(h.calls("codex").len(), calls + 1);
        assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().branch, file.branch);
        assert_eq!(h.bus.trees()["build-1.w1.demo-328"].branch, file.branch);
        let next = h
            .bus
            .push("w1", note(Kind::Note, "w1", 328, "Continue again"));
        eventually("next turn blocked", || {
            !h.bus
                .sent_containing("cannot be brought to its pushed branch")
                .is_empty()
        })
        .await;
        assert!(!h.bus.events(next).contains(&Ev::Ack));
        assert_eq!(h.calls("codex").len(), calls + 1);
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adopts_open_task_pr_even_when_old_branch_is_not_merged() {
    struct Proof {
        merged: bool,
        head: Option<String>,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(self.merged)
        }
        fn task_branch_head(
            &self,
            _: &str,
            _: u64,
            branch: &str,
        ) -> Result<Option<String>, String> {
            self.open_branch_head("", branch)
        }
        fn open_branch_head(&self, _: &str, branch: &str) -> Result<Option<String>, String> {
            Ok((branch == "claude/spec-place-assignment")
                .then(|| self.head.clone())
                .flatten())
        }
    }
    let mut h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
    eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("w1/demo-231");
    let src = dir.join("src");
    let branch = "claude/spec-place-assignment";
    h.git.run(&src, ["checkout", "-b", branch]).unwrap();
    let head = commit(&h.git, &src, "work", "work", "work");
    h.git.run(&src, ["push", "origin", branch]).unwrap();
    h.pulls = Arc::new(Proof {
        merged: false,
        head: Some(head),
    });
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
    eventually("adopted turn acked", || h.bus.events(n) == [Ev::Ack]).await;
    assert_eq!(
        hgl_ai_tree::read_task(&dir).unwrap().branch.as_deref(),
        Some(branch)
    );
    assert_eq!(
        h.bus.trees()["build-1.w1.demo-231"].branch.as_deref(),
        Some(branch)
    );
    stop(tx, j).await;
}

/// hgl-ai#1094: a task's next PR on a new branch in the same tree, the registered
/// branch's PR merged and the new one not open yet (or not naming the task).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_the_checkout_to_its_task_branch_once_the_registered_branch_merged() {
    struct Proof {
        old: String,
        merged: bool,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, branch: &str) -> Result<bool, String> {
            Ok(self.merged && branch == self.old)
        }
    }
    // (branch, pushed, registered branch merged, followed)
    let cases = [
        ("codex/q231-next", true, true, true),
        ("codex/q231-next", true, false, false),
        ("codex/q231-next", false, true, false),
        ("codex/q999-next", true, true, false),
        ("scratch-next", true, true, false),
    ];
    for (branch, pushed, merged, followed) in cases {
        let mut h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
        eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-231");
        let src = dir.join("src");
        let before = hgl_ai_tree::read_task(&dir).unwrap();
        h.git.run(&src, ["checkout", "-b", branch]).unwrap();
        let head = commit(&h.git, &src, "next", "next", "next");
        if pushed {
            h.git.run(&src, ["push", "origin", branch]).unwrap();
        }
        h.pulls = Arc::new(Proof {
            old: before.branch.clone().unwrap(),
            merged,
        });
        let calls = h.calls("codex").len();
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
        if followed {
            eventually("followed turn acked", || h.bus.events(n) == [Ev::Ack]).await;
            assert_eq!(h.calls("codex").len(), calls + 1);
            let after = hgl_ai_tree::read_task(&dir).unwrap();
            assert_eq!(after.branch.as_deref(), Some(branch));
            assert_eq!(after.start, head);
            assert_eq!(
                h.bus.trees()["build-1.w1.demo-231"].branch.as_deref(),
                Some(branch)
            );
        } else {
            eventually("mismatch blocked", || {
                !h.bus
                    .sent_containing("cannot be brought to its pushed branch")
                    .is_empty()
            })
            .await;
            assert!(!h.bus.events(n).contains(&Ev::Ack), "{branch} {merged}");
            assert_eq!(h.calls("codex").len(), calls);
            assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().branch, before.branch);
            assert_eq!(h.bus.trees()["build-1.w1.demo-231"].branch, before.branch);
        }
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_adoption_without_task_pr_proof() {
    struct Proof {
        merged: bool,
        open: bool,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(self.merged)
        }
        fn open_branch_head(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(self.open.then(|| "a".repeat(40)))
        }
    }
    for (merged, open) in [(false, true), (true, false)] {
        let mut h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
        eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-231");
        let before = hgl_ai_tree::read_task(&dir).unwrap();
        h.git
            .run(&dir.join("src"), ["checkout", "-b", "codex/q231-new"])
            .unwrap();
        h.pulls = Arc::new(Proof { merged, open });
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
        eventually("mismatch blocked", || {
            !h.bus
                .sent_containing("cannot be brought to its pushed branch")
                .is_empty()
        })
        .await;
        assert!(!h.bus.events(n).contains(&Ev::Ack));
        assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().branch, before.branch);
        assert_eq!(h.bus.trees()["build-1.w1.demo-231"].branch, before.branch);
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adoption_lookup_errors_and_hold_keep_tree_blocked() {
    struct Proof {
        fail_merged: bool,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            if self.fail_merged {
                Err("HTTP 503 token=private".into())
            } else {
                Ok(true)
            }
        }
        fn open_branch_head(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Err("unavailable".into())
        }
    }
    for case in 0..3 {
        let mut h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
        eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-231");
        let src = dir.join("src");
        let before = hgl_ai_tree::read_task(&dir).unwrap();
        h.git
            .run(&src, ["checkout", "-b", "codex/q231-new"])
            .unwrap();
        std::fs::write(src.join("untracked"), "keep").unwrap();
        h.pulls = Arc::new(Proof {
            fail_merged: case == 0,
        });
        if case == 2 {
            h.bus.set_state("hold", "rate limit");
        }
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
        eventually("mismatch blocked", || {
            !h.bus
                .sent_containing("cannot be brought to its pushed branch")
                .is_empty()
        })
        .await;
        if case == 0 {
            let notices = h.bus.sent_containing("merged PR: HTTP 503");
            assert_eq!(notices.len(), 1);
            assert!(!notices[0].body.contains("private"));
        }
        assert!(!h.bus.events(n).contains(&Ev::Ack));
        assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().branch, before.branch);
        assert_eq!(h.bus.trees()["build-1.w1.demo-231"].branch, before.branch);
        assert_eq!(
            std::fs::read_to_string(src.join("untracked")).unwrap(),
            "keep"
        );
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unproven_task_branch_is_registered_only_by_the_turn_that_pushed_it() {
    struct Proof {
        old: String,
        head: String,
        old_open: bool,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn open_branch_head(&self, _: &str, branch: &str) -> Result<Option<String>, String> {
            Ok(
                (branch == "codex/q231-new" || (branch == self.old && self.old_open))
                    .then(|| self.head.clone()),
            )
        }
    }
    for at_end in [false, true] {
        let mut h = harness();
        h.cfg.turns.seats.push(seat("w1"));
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
        eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-231");
        let src = dir.join("src");
        let before = hgl_ai_tree::read_task(&dir).unwrap();
        let head = h
            .git
            .run(&src, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        h.pulls = Arc::new(Proof {
            old: before.branch.clone().unwrap(),
            head,
            old_open: true,
        });
        if at_end {
            h.script(
                "codex",
                &format!(
                    "git checkout -b codex/q231-new && git push origin codex/q231-new && cat '{}'",
                    fixture("codex-ok.jsonl")
                ),
            );
        } else {
            h.git
                .run(&src, ["checkout", "-b", "codex/q231-new"])
                .unwrap();
            h.git
                .run(&src, ["push", "origin", "codex/q231-new"])
                .unwrap();
        }
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
        if at_end {
            eventually("turn acked", || h.bus.events(n) == [Ev::Ack]).await;
        } else {
            eventually("mismatch blocked", || {
                !h.bus
                    .sent_containing("cannot be brought to its pushed branch")
                    .is_empty()
            })
            .await;
        }
        // The turn that pushed the task's own new branch registers it (hgl-ai#1859); a
        // branch already there before the turn still needs its proof.
        let want = if at_end {
            Some("codex/q231-new".to_string())
        } else {
            before.branch.clone()
        };
        let local = hgl_ai_tree::read_task(&dir).unwrap();
        let registry = h.bus.trees();
        let registered = &registry["build-1.w1.demo-231"].branch;
        assert_eq!(
            (&local.branch, registered, h.bus.failed_events()),
            (&want, &want, vec![]),
            "checkout={:?}, pushed={:?}, events={:?}, turns={:?}",
            h.git.run(&src, ["branch", "--show-current"]),
            h.git
                .run(&src, ["ls-remote", "origin", "refs/heads/codex/q231-new"]),
            h.bus.events(n),
            h.bus
                .turns()
                .iter()
                .map(|r| (&r.outcome, &r.error))
                .collect::<Vec<_>>()
        );
        stop(tx, j).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_end_adoption_publishes_measured_size() {
    struct Proof {
        head: String,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn task_branch_head(
            &self,
            _: &str,
            _: u64,
            branch: &str,
        ) -> Result<Option<String>, String> {
            self.open_branch_head("", branch)
        }
        fn open_branch_head(&self, _: &str, branch: &str) -> Result<Option<String>, String> {
            Ok((branch == "codex/q231-new").then(|| self.head.clone()))
        }
    }
    let mut h = harness();
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
    eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let dir = h.work().join("w1/demo-231");
    let head = h
        .git
        .run(&dir.join("src"), ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    h.pulls = Arc::new(Proof { head });
    h.script(
        "codex",
        &format!(
            "git checkout -b codex/q231-new && git push origin codex/q231-new && cat '{}'",
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
    eventually("turn acked", || h.bus.events(n) == [Ev::Ack]).await;
    let rec = &h.bus.trees()["build-1.w1.demo-231"];
    assert_eq!(rec.branch.as_deref(), Some("codex/q231-new"));
    assert!(rec.size_bytes > 0);
    stop(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_open_pr_head_is_refused_before_and_after_turn() {
    struct Proof {
        observed: String,
    }
    impl crate::TaskPulls for Proof {
        fn branch_merged(&self, _: &Trees, _: &str, _: &str, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn task_branch_head(
            &self,
            _: &str,
            _: u64,
            branch: &str,
        ) -> Result<Option<String>, String> {
            self.open_branch_head("", branch)
        }
        fn open_branch_head(&self, _: &str, branch: &str) -> Result<Option<String>, String> {
            Ok((branch == "codex/q231-new").then(|| self.observed.clone()))
        }
    }
    for at_end in [false, true] {
        let mut h = harness();
        h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
        let (tx, j) = h.start(&["w1"]);
        let a = h.bus.push("w1", note(Kind::Assign, "w1", 231, "Old"));
        eventually("initial assignment", || h.bus.events(a) == [Ev::Ack]).await;
        stop(tx, j).await;
        let dir = h.work().join("w1/demo-231");
        let src = dir.join("src");
        let before = hgl_ai_tree::read_task(&dir).unwrap();
        let observed = h
            .git
            .run(&src, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        h.git
            .run(&h.seed, ["checkout", "-b", "codex/q231-new"])
            .unwrap();
        commit(&h.git, &h.seed, "advanced", "advanced", "advanced");
        h.git
            .run(&h.seed, ["push", "origin", "codex/q231-new"])
            .unwrap();
        h.pulls = Arc::new(Proof { observed });
        if at_end {
            h.script(
                "codex",
                &format!(
                    "git checkout -b codex/q231-new && cat '{}'",
                    fixture("codex-ok.jsonl")
                ),
            );
        } else {
            h.git
                .run(&src, ["checkout", "-b", "codex/q231-new"])
                .unwrap();
        }
        let calls = h.calls("codex").len();
        let (tx, j) = h.start(&["w1"]);
        let n = h.bus.push("w1", note(Kind::Note, "w1", 231, "Continue"));
        if at_end {
            eventually("turn acked", || h.bus.events(n) == [Ev::Ack]).await;
            assert_eq!(h.calls("codex").len(), calls + 1);
            let next = h
                .bus
                .push("w1", note(Kind::Note, "w1", 231, "Continue again"));
            eventually("next turn blocked", || {
                !h.bus
                    .sent_containing("could not verify the pushed PR branch")
                    .is_empty()
            })
            .await;
            assert!(!h.bus.events(next).contains(&Ev::Ack));
        } else {
            eventually("turn blocked", || {
                !h.bus
                    .sent_containing("could not verify the pushed PR branch")
                    .is_empty()
            })
            .await;
            assert!(!h.bus.events(n).contains(&Ev::Ack));
            assert_eq!(h.calls("codex").len(), calls);
        }
        assert_eq!(hgl_ai_tree::read_task(&dir).unwrap().branch, before.branch);
        assert_eq!(h.bus.trees()["build-1.w1.demo-231"].branch, before.branch);
        stop(tx, j).await;
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assignment_keyed_to_pr_uses_its_head_branch() {
    struct Pr {
        head: String,
    }
    impl crate::TaskPulls for Pr {
        fn task_pr(&self, _: &str, issue: u64) -> Result<Option<(String, String)>, String> {
            Ok((issue == 50).then(|| ("claude/spec-place-assignment".into(), self.head.clone())))
        }
    }
    let mut h = harness();
    h.git
        .run(&h.seed, ["checkout", "-b", "claude/spec-place-assignment"])
        .unwrap();
    let head = commit(&h.git, &h.seed, "change", "change", "change");
    h.git
        .run(&h.seed, ["push", "origin", "claude/spec-place-assignment"])
        .unwrap();
    h.pulls = Arc::new(Pr { head: head.clone() });
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let n = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 50, "[codex] Assign: demo#50"),
    );
    eventually("PR assignment acked", || h.bus.events(n) == [Ev::Ack]).await;
    let f = hgl_ai_tree::read_task(&h.work().join("w1/demo-50")).unwrap();
    assert_eq!(f.branch.as_deref(), Some("claude/spec-place-assignment"));
    assert_eq!(f.start, head);
    stop(tx, j).await;
}

/// hgl-ai#1769: the review requests of a review set, one note per member.
fn set_reviews(members: &[(u64, &str)]) -> Vec<Note> {
    let set = hgl_ai_proto::ReviewSet {
        id: 40,
        members: members
            .iter()
            .map(|(pr, head)| hgl_ai_proto::SetMember {
                pr: *pr,
                head: (*head).to_owned(),
            })
            .collect(),
    };
    members
        .iter()
        .map(|(pr, head)| {
            let mut r = note(Kind::Review, "r1", *pr, "[coord] Review");
            r.head = Some((*head).to_owned());
            r.review = Some(hgl_ai_proto::ReviewStamp {
                stream: None,
                earlier_scope: None,
                review_base: None,
                round: 1,
                earlier: None,
                findings: Vec::new(),
                set: Some(set.clone()),
            });
            r.validate().unwrap();
            r
        })
        .collect()
}

/// Two pushed branches, one commit each, for review heads.
fn pushed_heads(h: &H) -> (String, String) {
    let push = |branch: &str, file: &str| {
        h.git
            .run(
                &h.seed,
                ["checkout", "--quiet", "-B", branch, "origin/main"],
            )
            .unwrap();
        let head = commit(&h.git, &h.seed, file, branch, branch);
        h.git
            .run(&h.seed, ["push", "--quiet", "origin", branch])
            .unwrap();
        head
    };
    (push("set-a", "a.txt"), push("set-b", "b.txt"))
}

#[tokio::test(start_paused = true)]
async fn primary_review_uses_the_selected_creators_delivery_stamp() {
    for (kind, old, new) in [(Kind::Review, 40, 1), (Kind::Note, 1, 2)] {
        let h = harness();
        let (a, b) = pushed_heads(&h);
        h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
        let mut first = note(kind, "r1", 5, "earlier delivery");
        if kind == Kind::Review {
            first.head = Some(a);
        }
        let mut review = note(Kind::Review, "r1", 5, "new review");
        review.head = Some(b.clone());
        h.bus.deliver_in_stream("r1", 10, old, 1, first);
        h.bus.deliver_in_stream("r1", 20, new, 1, review);
        let (tx, j) = h.start(&["r1"]);
        assert_eq!(h.bus.wait_settled(old).await, [Ev::Ack]);
        assert_eq!(h.bus.wait_settled(new).await, [Ev::Ack]);
        assert_eq!(h.calls("claude").len(), 1);
        let dir = h.work().join("r1/demo-5-review");
        let f = hgl_ai_tree::read_task(&dir).unwrap();
        assert_eq!(f.head, Some(b));
        assert_eq!((f.notes_stream, f.seq), (Some(20), Some(new)));
        let end = note(Kind::Closed, "r1", 5, "closed");
        h.bus.deliver_in_stream("r1", 10, 3, 2, end.clone());
        assert_eq!(h.bus.wait_settled(3).await, [Ev::Ack]);
        assert!(dir.exists());
        h.bus.deliver_in_stream("r1", 20, 4, 1, end);
        assert_eq!(h.bus.wait_settled(4).await, [Ev::Ack]);
        assert!(!dir.exists());
        stop_after_fetch(tx, j).await;
    }
}

/// hgl-ai#1769: a review set's notes run one turn, in the first member's review tree, with
/// a review tree for each other member beside it; the first tree's task lists them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_set_runs_one_turn_with_a_review_tree_for_each_member() {
    let h = harness();
    let (a_head, b_head) = pushed_heads(&h);
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let notes = set_reviews(&[(5, &a_head), (6, &b_head)]);
    // The second member's note first: the turn still runs in the first listed member's tree.
    let (a, b) = (41, 40);
    h.bus.deliver_in_stream("r1", 20, b, 1, notes[1].clone());
    h.bus.deliver_in_stream("r1", 30, a, 1, notes[0].clone());
    eventually("both acked", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("claude");
    assert_eq!(calls.len(), 1, "one turn for the set");
    let first = h.work().join("r1/demo-5-review");
    let second = h.work().join("r1/demo-6-review");
    assert_eq!(calls[0].cwd, first.join("src").display().to_string());
    assert!(
        calls[0].stdin.contains("reviews a set of 2"),
        "{}",
        calls[0].stdin
    );
    assert!(calls[0].stdin.contains(&format!("demo#6 at {b_head}")));
    assert!(
        calls[0]
            .stdin
            .contains(&second.join("src").display().to_string())
    );
    let task = hgl_ai_tree::read_task(&first).unwrap();
    assert_eq!(
        task.set,
        [hgl_ai_proto::SetMember {
            pr: 6,
            head: b_head.clone()
        }]
    );
    let other = hgl_ai_tree::read_task(&second).unwrap();
    assert!(other.review);
    assert_eq!(other.head.as_deref(), Some(b_head.as_str()));
    assert_eq!((task.notes_stream, task.seq), (Some(30), Some(a)));
    assert_eq!((other.notes_stream, other.seq), (Some(20), Some(b)));
    let trees = h.bus.trees();
    assert!(trees.contains_key("build-1.r1.demo-5-review"));
    assert!(trees.contains_key("build-1.r1.demo-6-review"));
    let end = note(Kind::Closed, "r1", 6, "closed");
    h.bus.deliver_in_stream("r1", 10, 50, 2, end.clone());
    assert_eq!(h.bus.wait_settled(50).await, [Ev::Ack]);
    assert!(second.exists());
    h.bus.deliver_in_stream("r1", 20, 51, 1, end);
    assert_eq!(h.bus.wait_settled(51).await, [Ev::Ack]);
    assert!(!second.exists());
    assert!(first.exists());
    stop(tx, j).await;
}

/// hgl-ai#1769: a set whose other notes do not come starts with the ones that did, once
/// its gather time has passed, and makes no tree for the missing member.
#[tokio::test(start_paused = true)]
async fn a_review_set_waits_for_its_other_notes_then_starts_with_those_that_came() {
    let mut h = harness();
    h.opts.set_gather = Duration::from_secs(5);
    let (a_head, b_head) = pushed_heads(&h);
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let (tx, j) = h.start(&["r1"]);
    let notes = set_reviews(&[(5, &a_head), (6, &b_head)]);
    let a = h.bus.push("r1", notes[0].clone());
    let waited = paused_until("the set's turn starts", || h.calls("claude").len() == 1).await;
    assert!(waited >= Duration::from_secs(5), "started after {waited:?}");
    paused_until("acked", || h.bus.events(a) == [Ev::Ack]).await;
    assert!(h.work().join("r1/demo-5-review").exists());
    assert!(!h.work().join("r1/demo-6-review").exists());
    stop(tx, j).await;
}

/// hgl-ai#1769 r24 P1: a set member's review tree that another process still holds (a
/// bridge restart, a seat failover) is not removed or replaced: the whole set waits, and
/// runs once the holder lets go.
#[tokio::test(start_paused = true)]
async fn a_review_set_waits_while_another_process_holds_a_members_tree() {
    let mut h = harness();
    h.opts.busy_retry = Duration::from_millis(200);
    let (a_head, b_head) = pushed_heads(&h);
    h.script("claude", &format!("cat '{}'", fixture("claude-ok.jsonl")));
    let held_dir = h.work().join("r1/demo-6-review");
    std::fs::create_dir_all(&held_dir).unwrap();
    let live = held_dir.join("live-review.txt");
    std::fs::write(&live, "an earlier turn's work\n").unwrap();
    // An earlier turn's review tree of demo#6, at another head.
    let earlier: hgl_ai_tree::TaskFile = serde_json::from_value(serde_json::json!({
        "seat": "r1", "repo": "demo", "issue": 6, "review": true, "head": a_head,
        "base": "origin/main", "start": a_head, "created_at": "20261211T000000Z",
    }))
    .unwrap();
    hgl_ai_tree::write_task(&held_dir, &earlier).unwrap();
    let held = turn_lock_paused(&held_dir).await;
    let (tx, j) = h.start(&["r1"]);
    let notes = set_reviews(&[(5, &a_head), (6, &b_head)]);
    let a = h.bus.push("r1", notes[0].clone());
    let b = h.bus.push("r1", notes[1].clone());
    paused_until("busy told", || {
        !h.bus
            .sent_containing("still holds the turn lock")
            .is_empty()
    })
    .await;
    settle(Duration::from_millis(1000)).await;
    assert!(
        h.calls("claude").is_empty(),
        "no turn while a member is held"
    );
    assert!(live.exists(), "the held tree is left as it is");
    assert!(h.bus.events(a).is_empty() && h.bus.events(b).is_empty());
    drop(held);
    paused_until("both acked", || {
        h.bus.events(a) == [Ev::Ack] && h.bus.events(b) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("claude").len(), 1, "one turn for the set");
    assert!(!live.exists(), "made fresh once free");
    assert_eq!(
        hgl_ai_tree::read_task(&held_dir).unwrap().head.as_deref(),
        Some(b_head.as_str())
    );
    stop_paused(tx, j).await;
}

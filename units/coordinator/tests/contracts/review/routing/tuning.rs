//! One running coordinator while its figures change on disk and in the rules.
use super::*;
use hgl_ai_coordinator::Tuning;
use hgl_ai_kit::{HubError, way::Level};

async fn done(d: &Dispatch, ctx: &Ctx, m: &Message) {
    assert_eq!(d.handle(ctx, m).await, Handled::Done);
}

#[tokio::test]
async fn health_shows_the_values_in_force_and_what_was_refused() {
    let file = HostFile::new("health");
    let (_p, _, ctx, _) = setup_route(19, true, false).await;
    let d = file.start(service());
    let shown = async || {
        let mut checks = d.checks(&ctx).await;
        checks.retain(|c| c.name == "tuning");
        checks.pop().unwrap()
    };
    let defaults = "history_reads 64 (default 64), review_search_limit 100000 (default 100000), \
                    round_evidence_bytes 1200 (default 1200), escalation_bytes 1024 (default 1024), \
                    contract_rounds 4 (default 4), \
                    review_value_bytes 128 (default 128), review_reason_bytes 256 (default 256), \
                    policy_id_bytes 80 (default 80), policy_error_bytes 512 (default 512), \
                    sendback_evidence_bytes 16384 (default 16384), \
                    sendback_note_bytes 262144 (default 262144), \
                    lander_text_bytes 1024 (default 1024), \
                    land_ask_seconds 30 (default 30), \
                    land_retry_seconds 300 (default 300), \
                    land_valid_seconds 1209600 (default 1209600), \
                    step_tries 3 (default 3), \
                    step_retry_seconds 300 (default 300), \
                    step_reason_bytes 4096 (default 4096), \
                    not_run_tries 3 (default 3), \
                    failed_turn_tries 3 (default 3), \
                    accounts_look_seconds 5 (default 5), \
                    forge_conflicts 0 (default 0), \
                    seat_repeat_s 300 (default 300), \
                    document_reads 64 (default 64), \
                    not_run_wait_seconds 60 (default 60), \
                    worker_stop_reminder_seconds 86400 (default 86400), \
                    override_request_seconds 300 (default 300), \
                    again_request_seconds 70 (default 70), \
                    ready_linux_weight 1 (default 1), ready_macos_weight 1 (default 1), \
                    seat_failure_threshold 3 (default 3), triage_retry_seconds 600 (default 600), \
                    refill_files 200 (default 200), \
                    account_wait_seconds 1800 (default 1800), \
                    wait_look_seconds 300 (default 300)";
    let now = shown().await;
    assert_eq!((now.level, now.detail.as_str()), (Level::Ok, defaults));

    file.set("history_reads = 8\nready_linux_weight = 2\nready_macos_weight = 3");
    let now = shown().await;
    let eight = defaults
        .replacen("64", "8", 1)
        .replace("ready_linux_weight 1", "ready_linux_weight 2")
        .replace("ready_macos_weight 1", "ready_macos_weight 3");
    assert_eq!((now.level, &now.detail), (Level::Ok, &eight));

    // The rest of a file with one bad value still applies.
    file.set("history_reads = 0\nescalation_bytes = 512");
    let now = shown().await;
    let mixed = defaults.replacen("64", "8", 1).replacen("1024", "512", 1);
    assert_eq!(now.level, Level::Warn);
    assert_eq!(
        now.detail,
        format!("history_reads is 0, not an integer from 1 to 1024; in force: {mixed}")
    );
    // A file half written, unreadable or gone changes nothing.
    for text in ["", "[coordinator.tuning]\nhistory_reads = 9\n", "[coord"] {
        file.write(text);
        let now = shown().await;
        assert_eq!(now.level, Level::Warn, "{text}");
        assert!(now.detail.ends_with(&mixed), "{}", now.detail);
        assert!(!now.detail.contains("[coord"), "{}", now.detail);
    }
    std::fs::remove_file(&file.0).unwrap();
    assert!(shown().await.detail.ends_with(&mixed));

    file.set("");
    assert_eq!(shown().await.detail, defaults);
    assert_eq!(d.tuning.get(), Tuning::default());
}

#[tokio::test]
async fn rules_override_local_settings_until_removed() {
    let file = HostFile::new("rules");
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    let d = file.start(service());
    file.set("document_reads = 16\n[coordinator.follow.demo]\ninterval_seconds = 90");
    let checks = async || {
        let checks = d.checks(&ctx).await;
        checks
            .into_iter()
            .find(|c| c.name == "operating-rules")
            .unwrap()
    };
    let local = checks().await;
    assert_eq!(
        local.detail,
        "bind_seconds 30, follow demo enabled false interval_seconds 90"
    );
    assert_eq!(d.tuning.get().document_reads, 16);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({
            "document_reads": 8,
            "review_search_limit": 17,
            "failed_turn_tries": 0,
            "step_reason_bytes": 512,
            "bind_seconds": 45,
            "follow": {"demo": {"enabled": true}}
        });
    })
    .await;
    let active = checks().await;
    assert_eq!(active.level, Level::Ok);
    assert_eq!(
        active.detail,
        "bind_seconds 45, follow demo enabled true interval_seconds 90"
    );
    let tuning = d.tuning.get();
    assert_eq!(tuning.document_reads, 8);
    assert_eq!(tuning.review_search_limit, 17);
    assert_eq!(tuning.failed_turn_tries, 0);
    assert_eq!(tuning.step_reason_bytes, 512);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"]["document_reads"] = json!(0);
        r["coordinator"]["bind_seconds"] = json!(5);
    })
    .await;
    let refused = checks().await;
    assert_eq!(refused.level, Level::Warn);
    assert!(refused.detail.ends_with(&active.detail));
    assert_eq!(d.tuning.get(), tuning);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r.as_object_mut().unwrap().remove("coordinator");
    })
    .await;
    let restored = checks().await;
    assert_eq!((restored.level, restored.detail), (Level::Ok, local.detail));
    assert_eq!(d.tuning.get().document_reads, 16);
    assert_eq!(
        d.tuning.get().review_search_limit,
        Tuning::default().review_search_limit
    );
}

#[tokio::test]
async fn a_raised_search_limit_lets_the_next_event_ask_for_the_missing_stage() {
    let file = HostFile::new("search");
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let d = file.start(service());
    done(&d, &ctx, &m).await;
    file.set("review_search_limit = 1");
    let reply = receipt(&asks(&p)[0], 41, NEON, "clean");
    done(&d, &ctx, &reply).await;
    assert_eq!(asks(&p).len(), 1);
    let stopped = decisions(&p, "escalate");
    assert_eq!(stopped.len(), 1);
    let reason = stopped[0].body["reason"].as_str().unwrap();
    assert!(reason.contains("search limit of 1 assignments"), "{reason}");

    // A bad value keeps the limit of one.
    file.set("review_search_limit = \"many\"");
    done(&d, &ctx, &changed(42)).await;
    assert_eq!((asks(&p).len(), decisions(&p, "escalate").len()), (1, 1));

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({"review_search_limit": 1000});
    })
    .await;
    done(&d, &ctx, &changed(43)).await;
    assert_eq!(asks(&p).len(), 2, "{:?}", decisions(&p, "escalate"));
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], CARBON);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_exact_copy_stays_one_answer_after_the_evidence_bound_changes() {
    for changed_body in [false, true] {
        let file = HostFile::new(&format!("evidence-{changed_body}"));
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let d = file.start(service());
        done(&d, &ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        first.body["evidence"] = json!("x".repeat(2000));
        done(&d, &ctx, &first).await;
        assert_eq!(asks(&p).len(), 2);
        for (seq, bytes) in [(42, 64), (43, 900)] {
            file.set(&format!("round_evidence_bytes = {bytes}"));
            first.place.seq = seq;
            if changed_body {
                first.body["evidence"] = json!(format!("{} B", "x".repeat(2000)));
            }
            done(&d, &ctx, &first).await;
        }
        done(&d, &ctx, &changed(44)).await;
        assert_eq!(asks(&p).len(), 2);
        assert_eq!(decisions(&p, "escalate").len(), usize::from(changed_body));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_new_escalation_bound_does_not_repeat_the_decision_it_cut() {
    let file = HostFile::new("escalation");
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let unmatched = async |repo: String| {
        revise(&p, "rules", "doc.rules.rules", |r| {
            for rule in r["review"]["rule"].as_array_mut().unwrap() {
                rule["when"] = json!({"repo":[repo]});
            }
        })
        .await;
    };
    let reasons = || -> Vec<usize> {
        let bodies = decisions(&p, "escalate");
        let text = |m: &Message| m.body["reason"].as_str().unwrap().to_owned();
        bodies
            .iter()
            .map(|m| text(m).split_once(": ").unwrap().1.len())
            .collect()
    };
    unmatched("a".repeat(100)).await;
    file.set("escalation_bytes = 64");
    let d = file.start(played(false));
    done(&d, &ctx, &m).await;
    assert_eq!(reasons(), [64]);

    file.set("escalation_bytes = 100");
    done(&d, &ctx, &changed(42)).await;
    assert_eq!(reasons(), [64]);
    assert_eq!(all(&p, "note.escalate").len(), 1);

    // Another reason is another decision, cut at the new bound.
    unmatched("b".repeat(100)).await;
    done(&d, &ctx, &changed(43)).await;
    assert_eq!(reasons(), [64, 100]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn history_is_read_with_the_number_of_places_in_force() {
    for (tuning, most) in [("history_reads = 3", 3), ("history_reads = 7", 7)] {
        let file = HostFile::new(&format!("reads-{most}"));
        let (p, unit, ctx, mut m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        upgrade(&p, 20);
        inject(&p, &mut m);
        done(&service(), &ctx, &m).await;
        for n in 0..12 {
            let mut between = changed(0);
            between.env.id = format!("between-{n}");
            inject(&p, &mut between);
        }
        let cutoff = p.hub.stored().last().unwrap().place.seq;
        let mut answer = receipt(&asks(&p)[0], 41, NEON, "clean");
        inject(&p, &mut answer);
        let d = file.start(originals::revoke("bridge.host-b", cutoff));
        file.set(tuning);
        let hub = Altered::new(&ctx);
        let reads = hub.reads.clone();
        let mut ctx = ctx.clone();
        ctx.hub = Arc::new(hub);
        done(&d, &ctx, &answer).await;
        assert_eq!(*reads.lock().unwrap(), (0, most));
        assert_eq!(asks(&p).len(), 2);
        assert!(originals::unproved(&p).is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_later_round_shows_the_evidence_kept_when_the_finding_arrived() {
    let file = HostFile::new("round");
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let d = file.start(service());
    done(&d, &ctx, &m).await;
    file.set("round_evidence_bytes = 64");
    let mut finding = receipt(&asks(&p)[0], 10, NEON, "findings");
    finding.body["evidence"] = json!("x".repeat(2000));
    done(&d, &ctx, &finding).await;
    // The next head's events arrive under another bound.
    file.set("round_evidence_bytes = 900");
    let mut w = writer(14);
    w.body["id"] = json!("20261220T090000Z-next");
    w.body["start_head"] = json!(HEAD);
    w.body["end_head"] = json!(NEXT);
    w.body["family"] = json!("gpt");
    let mut push = pr(12, "synchronized-with-files", NEXT, Some(12));
    push.body["files"] = json!(["design/card"]);
    push.body["whole"] = json!(true);
    for m in [
        push,
        pr(13, "read", NEXT, Some(12)),
        pr(16, "unlabelled", NEXT, None),
        w,
        ready(15, NEXT, Some(40)),
        changed(17),
    ] {
        done(&d, &ctx, &m).await;
    }
    let notes = asks(&p);
    assert_eq!(notes.len(), 2);
    let text = &notes[1].body["review"]["findings"][0]["text"];
    assert_eq!(*text, json!(format!("{}…", "x".repeat(61))));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_new_judge_text_bound_shows_more_without_repeating_the_decision() {
    let file = HostFile::new("judge-text");
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let unmatched = async |repo: String| {
        revise(&p, "rules", "doc.rules.rules", |r| {
            for rule in r["review"]["rule"].as_array_mut().unwrap() {
                rule["when"] = json!({"repo":[repo]});
            }
        })
        .await;
    };
    let shown = |glob: &str| -> Vec<bool> {
        let bodies = decisions(&p, "escalate");
        let whole = |m: &Message| m.body["reason"].as_str().unwrap().contains(glob);
        bodies.iter().map(whole).collect()
    };
    let (first, second) = ("a".repeat(120), "b".repeat(120));
    unmatched(first.clone()).await;
    file.set("review_value_bytes = 100");
    let d = file.start(played(false));
    done(&d, &ctx, &m).await;
    assert_eq!(shown(&first), [false]);

    file.set("review_value_bytes = 500\nreview_reason_bytes = 500");
    done(&d, &ctx, &changed(42)).await;
    assert_eq!(shown(&first), [false]);
    assert_eq!(all(&p, "note.escalate").len(), 1);

    // Another reason is another decision, within the new bound.
    unmatched(second.clone()).await;
    done(&d, &ctx, &changed(43)).await;
    assert_eq!(shown(&second), [false, true]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn new_policy_text_bounds_show_more_without_repeating_the_decision() {
    // A group name that is too long, and a member the decoder refuses.
    for (key, member) in [("policy_id_bytes", false), ("policy_error_bytes", true)] {
        let file = HostFile::new(key);
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let broken = async |name: String| {
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["review"] = policy(19);
                if member {
                    r["review"]["reviewers"]["first"][name] = json!(["x"]);
                } else {
                    r["review"]["reviewers"][name] = json!({"model":["x"]});
                }
            })
            .await;
        };
        let shown = |name: &str| -> Vec<bool> {
            let bodies = decisions(&p, "escalate");
            let whole = |m: &Message| m.body["reason"].as_str().unwrap().contains(name);
            bodies.iter().map(whole).collect()
        };
        let (first, second) = ("a".repeat(600), "b".repeat(600));
        broken(first.clone()).await;
        file.set("review_reason_bytes = 2000\nescalation_bytes = 3000");
        let d = file.start(played(false));
        done(&d, &ctx, &m).await;
        assert_eq!(shown(&first), [false], "{key}");
        let reason = &decisions(&p, "escalate")[0].body["reason"];
        assert!(reason.as_str().unwrap().contains("aaa"), "{reason}");

        let raised = format!("review_reason_bytes = 2000\nescalation_bytes = 3000\n{key} = 1000");
        file.set(&raised);
        done(&d, &ctx, &changed(42)).await;
        assert_eq!(shown(&first), [false], "{key}");
        assert_eq!(all(&p, "note.escalate").len(), 1);

        // A bad value keeps the raised bound for the next reason.
        file.set(&raised.replace("1000", "15"));
        broken(second.clone()).await;
        done(&d, &ctx, &changed(43)).await;
        assert_eq!(shown(&second), [false, true], "{key}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_send_back_shows_what_the_bounds_in_force_allow_and_goes_once() {
    let bounds = |evidence: &str, line: &str| {
        format!("sendback_evidence_bytes = {evidence}\nlander_text_bytes = {line}")
    };
    // Evidence is cut in the note, and the lander's line when it is kept.
    for (gate, cut) in [
        (false, format!("\n> {}\n> …", "x".repeat(90))),
        (true, format!("\n> {}…\n", "x".repeat(77))),
    ] {
        let file = HostFile::new(&format!("sendback-{gate}"));
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let d = file.start(service());
        done(&d, &ctx, &m).await;
        let long = json!("x".repeat(2000));
        let failed = if gate {
            let mut m = sendbacks::refused(42, "BLOCKED", "checks_failed");
            m.body["line"] = long;
            m
        } else {
            let mut m = receipt(&asks(&p)[0], 42, NEON, "findings");
            m.body["evidence"] = long;
            m
        };
        file.set(&bounds("90", "80"));
        done(&d, &ctx, &changed(41)).await;
        // Bad values keep the last good ones.
        file.set(&bounds("63", "\"all\""));
        done(&d, &ctx, &failed).await;
        // A raised bound sends nothing again.
        file.set(&bounds("1000", "1000"));
        done(&d, &ctx, &failed).await;
        done(&d, &ctx, &changed(43)).await;
        let notes = all(&p, "note.sendback");
        assert_eq!((notes.len(), decisions(&p, "sendback").len()), (1, 1));
        let text = notes[0].body["text"].as_str().unwrap();
        assert!(text.contains(&cut), "{text}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_long_review_escalation_is_cut_to_the_note_limit_and_names_its_decision() {
    let file = HostFile::new("escalation-cut");
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let globs: Vec<_> = (0..30)
        .map(|n| format!("g{n:02}-{}", "a".repeat(96)))
        .collect();
    revise(&p, "rules", "doc.rules.rules", |r| {
        let path = r["review"]["rule"][0]["path"].clone();
        let rules: Vec<_> = (0..4)
            .map(|i| json!({"id": format!("r{i}"), "when": {"repo": globs}, "path": path}))
            .collect();
        r["review"]["rule"] = json!(rules);
    })
    .await;
    file.set("review_value_bytes = 16384\nreview_reason_bytes = 16384\nescalation_bytes = 16384");
    let d = file.start(service());
    done(&d, &ctx, &m).await;
    let said = decisions(&p, "escalate");
    let notes = all(&p, "note.escalate");
    assert_eq!((said.len(), notes.len()), (1, 1));
    let reason = said[0].body["reason"].as_str().unwrap();
    assert!(reason.len() > 8192, "{}", reason.len());
    let text = notes[0].body["text"].as_str().unwrap();
    assert!(text.len() <= 8192, "{}", text.len());
    assert!(text.chars().count() <= 8192, "{}", text.chars().count());
    assert!(text.contains(&said[0].env.id), "{text}");
    assert!(text.contains("cut here"), "{text}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn ready_placement_uses_the_current_os_weights() {
    let file = HostFile::new("ready-placement");
    let (_p, _, ctx, mut request) = setup_route(19, true, false).await;
    let d = file.start(service());
    request.env.kind = "req.coordinator.ready-placement".into();
    request.env.sender = "builder.linux".into();
    request.env.v = 1;
    let host = |label, platform, waiting| {
        json!({
            "host": label,
            "platform": platform,
            "build": {"slots": 4, "used": 0, "waiting": 0},
            "test": {"slots": 3, "used": 0, "waiting": waiting}
        })
    };
    request.body = json!({
        "candidates": [host("linux", "linux", 0), host("mac", "macos", 1)]
    });
    let before = d.request(&ctx, &request).await;
    let before = before.value.unwrap();
    assert_eq!(before["host"], "linux");
    assert!(before["reason"].as_str().unwrap().contains("weight 1"));

    file.set("ready_macos_weight = 3");
    let after = d.request(&ctx, &request).await;
    let after = after.value.unwrap();
    assert_eq!(after["host"], "mac");
    assert!(after["reason"].as_str().unwrap().contains("weight 3"));
    assert!(contract::check(&contracts(), "ready-placement-answer.v1", &after).is_empty());
}

#[tokio::test]
async fn ready_only_ranks_the_builders_current_candidates() {
    let (_p, _, ctx, _) = setup_route(19, true, false).await;
    let d = service();
    let input =
        example("coordinator/req.coordinator.ready-placement.v1.examples/ok/three-hosts.json");
    let mut req =
        Message::decode(&serde_json::to_vec(&input).unwrap(), Place::new("REQ", 1)).unwrap();
    let chosen = async |req: &Message| d.request(&ctx, req).await.value.unwrap();
    assert_eq!(chosen(&req).await["host"], "host-b");
    for missing in ["about", "repo", "issue", "head"] {
        let mut incomplete = input.clone();
        let parent = if missing == "about" {
            &mut incomplete["env"]
        } else {
            &mut incomplete["env"]["about"]
        };
        parent.as_object_mut().unwrap().remove(missing).unwrap();
        let incomplete = Message::decode(
            &serde_json::to_vec(&incomplete).unwrap(),
            Place::new("REQ", 1),
        )
        .unwrap();
        let reply = d.request(&ctx, &incomplete).await;
        assert_eq!(
            reply.state,
            hgl_ai_kit::way::State::Refused,
            "missing {missing}"
        );
        assert!(reply.reason.is_some());
    }
    req.body["platform"] = json!("linux");
    assert_eq!(chosen(&req).await["host"], "host-c");
    req.body.as_object_mut().unwrap().remove("platform");
    let mut peer = req.body["candidates"][1].clone();
    peer["host"] = json!("host-c");
    req.body["candidates"][2] = peer;
    req.body["author"] = json!("host-c");
    let tied = chosen(&req).await;
    assert_eq!(tied["host"], "host-c");
    assert!(tied["reason"].as_str().unwrap().contains("author"));
    req.body["candidates"][2]["host"] = json!("host-b");
    assert!(
        d.request(&ctx, &req)
            .await
            .reason
            .unwrap()
            .contains("duplicate")
    );
    req.body = input["body"].clone();
    req.env.sender = "bridge.host-c".into();
    assert!(d.request(&ctx, &req).await.value.is_none());
}

/// A build record with a Ready placement for this issue of `demo`. Gives its name.
async fn ready_build(p: &Player, n: usize, issue: u64) -> String {
    let mut build = example("builder/doc.builder.build.v2.examples/ok/ready-placed.json");
    let id = format!("20261228-051000-{n:06x}");
    build["id"] = json!(id);
    build["notify_parts"]["issue"] = json!(issue);
    let request = &mut build["asked"]["request"];
    request["env"]["id"] = json!(format!("ask-{n}"));
    request["env"]["about"]["issue"] = json!(issue);
    request["env"]["seat_parts"]["issue"] = json!(issue);
    request["body"]["issue"] = json!(issue);
    request["body"]["id"] = json!(id);
    let name = format!("doc.builder.build.{id}");
    let builder = p.connect("builder.host-b");
    builder.doc_create(&name, build).await.unwrap();
    name
}

#[tokio::test]
async fn why_limits_build_reads_independently_of_event_history() {
    let (p, _, ctx, _) = setup().await;
    caught_up(&p, 1).await;
    let task = hgl_ai_coordinator::Task {
        repo: "demo".into(),
        issue: 12,
    };
    for n in 0..8 {
        ready_build(&p, n, task.issue).await;
    }
    for (history_reads, document_reads) in [(64, 1), (1, 3)] {
        let tuning = Tuning {
            history_reads,
            document_reads,
            ..Tuning::default()
        };
        let hub = Altered::new(&ctx);
        let (done, _) = hgl_ai_coordinator::why::why(&hub, &task, &tuning)
            .await
            .unwrap();
        assert_eq!(done.value["ready_placements"].as_array().unwrap().len(), 8);
        assert_eq!(*hub.gets.lock().unwrap(), (0, document_reads));
    }
}

#[tokio::test]
async fn why_finds_the_placements_of_a_task_in_a_long_history_of_others() {
    let (p, _, ctx, _) = setup().await;
    caught_up(&p, 1).await;
    let task = hgl_ai_coordinator::Task {
        repo: "demo".into(),
        issue: 12,
    };
    let (first, bad, last) = (100, 150, 200);
    let mut names = Vec::new();
    for n in 0..300 {
        let own = [first, bad, last].contains(&n);
        names.push(ready_build(&p, n, if own { 12 } else { 13 }).await);
    }
    let id = |n: usize| json!(names[n].strip_prefix("doc.builder.build."));
    let tuning = Tuning {
        document_reads: 3,
        ..Tuning::default()
    };
    let shown = async |hub: &Altered| {
        let (done, beside) = hgl_ai_coordinator::why::why(hub, &task, &tuning)
            .await
            .unwrap();
        let rows = done.value["ready_placements"].as_array().unwrap();
        let builds: Vec<Value> = rows.iter().map(|r| r["build"].clone()).collect();
        (builds, beside)
    };

    // A build that cannot be read is named, and hides none of the others. A denial ends
    // the kit's listing, and an invalid value does not.
    let invalid = HubError::Invalid("no JSON".into());
    let denied = HubError::Denied {
        subject: names[bad].clone(),
        who: "coordinator".into(),
    };
    for (error, lists) in [(invalid, 1), (denied.clone(), 2)] {
        let mut hub = Altered::new(&ctx);
        hub.fail_document = Some((names[bad].clone(), error.clone()));
        let (builds, beside) = shown(&hub).await;
        assert_eq!(builds, [id(first), id(last)], "{error}");
        let named = format!("cannot read Ready placement {}: {error}", names[bad]);
        assert_eq!(beside, [named]);
        assert_eq!(*hub.gets.lock().unwrap(), (0, 3));
        let calls = hub.calls.lock().unwrap();
        let listed = calls.iter().filter(|c| *c == "doc_keys doc.builder.build.");
        assert_eq!(listed.count(), lists, "{error}");
    }

    // Where they cannot be listed again, a line says that these are not all, and why.
    let mut hub = Altered::new(&ctx);
    hub.fail_document = Some((names[bad].clone(), denied.clone()));
    hub.fail_relist = Some("doc.builder.build.");
    let (builds, beside) = shown(&hub).await;
    assert_eq!(builds, [id(first)]);
    let cut = format!(
        "Ready placements under doc.builder.build. are incomplete: {denied}; \
         listing them again: second listing failed"
    );
    assert_eq!(beside, [cut]);

    // The builds change while they are read, and the listing ends. Only what the second
    // one finds is shown: not the first build, which is gone, and the one now before it.
    let builder = p.connect("builder.host-b");
    let (now, was, gone) = (50, names[first].clone(), names[bad].clone());
    let (name, build) = (names[now].clone(), id(now));
    let hub = Altered::new(&ctx);
    *hub.during.lock().unwrap() = Some((
        |name, _| name == "doc.builder.build.20261228-051000-000096",
        Box::pin(async move {
            let read = async |name: &str| builder.doc_get(name).await.unwrap().unwrap();
            let mut doc = read(&was).await;
            doc.value["id"] = build;
            let at = read(&name).await.revision;
            builder.doc_update(&name, doc.value, at).await.unwrap();
            builder.doc_delete(&was, doc.revision).await.unwrap();
            let at = read(&gone).await.revision;
            builder.doc_delete(&gone, at).await.unwrap();
        }),
    ));
    let (builds, beside) = shown(&hub).await;
    assert_eq!(builds, [id(now), id(last)]);
    assert_eq!(beside, [""; 0]);
}

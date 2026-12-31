//! What the forge's receiver is told and asked, and what its refusals do.
use super::*;
use hgl_ai_lander::attempt::{self, digest};

/// Run the loops until `done`, past each wait after an error.
async fn past_errors(
    fleet: &Fleet,
    hub: &MemoryHub,
    idle: &tokio::sync::Notify,
    lander: &Arc<Lander>,
    done: impl Fn(&MemoryHub) -> bool,
) {
    let act = async {
        loop {
            tokio::select! {
                biased;
                () = hub.until(&done) => return,
                () = idle.notified() => fleet.clock.advance(seconds(RETRY)),
            }
        }
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
}

/// The outcomes in the journal's last state.
pub(super) fn counted(hub: &MemoryHub) -> Vec<Value> {
    let last = hub.writes().into_iter().rfind(|w| w.name == KEY).unwrap();
    let counted = last.value["counted"].as_array().cloned();
    let of = |a: Value| a["outcome"].clone();
    counted.unwrap_or_default().into_iter().map(of).collect()
}

async fn health(fleet: &Fleet, name: &str) -> Result<Value> {
    let health = Draft::new("req.lander.health", json!({}));
    let until = fleet.clock.now() + seconds(300);
    let answer = fleet.hub("operator").request(health, until).await?;
    let Answer::Reply(m) = answer else {
        anyhow::bail!("no health")
    };
    let checks = m.body["value"]["checks"].as_array().unwrap().clone();
    Ok(checks.into_iter().find(|c| c["name"] == name).unwrap())
}

#[tokio::test]
async fn an_attempt_states_every_place_that_the_judgement_read() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, landed).await;
    let all = attempts(&fleet.rig.primary);
    assert_eq!(all.len(), 1);
    let (stated, s) = (&all[0], &fleet.rig.staged);
    // The settlement moved the mark once more.
    let landed = format!("{MARK}~1");
    let message = ["show", "--no-patch", "--format=%B", &landed, "--"];
    let message = fleet.rig.primary.run_checked(&message, None, None).await?;
    let mark = attempt::Attempt::of_message(&message)?;
    assert_eq!(json!(mark), *stated);
    assert_eq!(stated["receiver"], fleet.rig.receiver);
    let land = &stated["land"];
    assert_eq!((&land["pr"], &land["by"]), (&json!(34), &json!("rules")));
    assert_eq!(
        (&land["base"], &land["head"]),
        (&json!(s.main), &json!(s.head))
    );
    assert_eq!(land["visit"], visit_of(&fleet.rig.visit, 34));
    let evidence = &land["evidence"];
    assert_eq!(evidence["issues"], json!([12]));
    let settings = std::fs::read(fleet.dir.path().join("landing.toml"))?;
    assert_eq!(evidence["settings"], digest(&settings));

    let bound = mark.land.unwrap().evidence.unwrap().hub;
    let mut names = Vec::new();
    for b in &bound {
        // Each is what the hub says of it, and nothing came after it.
        let name = match b.subject.strip_prefix("$KV.doc_") {
            Some(key) => format!("doc.{key}"),
            None => b.subject.clone(),
        };
        let at = fleet.hub("lander").stream_state(&name).await?;
        assert_eq!((&b.stream, &b.subject), (&at.stream, &at.subject));
        assert_eq!(b.created, at.created, "{name}");
        let newest = if name.starts_with("doc.") {
            let of = |w: &&hgl_ai_kit::hub::memory::Write| hgl_ai_kit::hub::matches(&name, &w.name);
            hub.writes().iter().filter(of).map(|w| w.revision.0).max()
        } else {
            super::stated(&hub, &name).iter().map(|m| m.place.seq).max()
        };
        assert!(newest.is_none_or(|n| n <= b.after), "{name}");
        if name.starts_with("doc.") && !name.ends_with('>') {
            assert_eq!(newest, Some(b.after), "{name}");
        }
        names.push(name);
    }
    names.sort();
    let gate = fleet.gates.lock().unwrap()[0].body["id"].clone();
    let work: Vec<_> = names.extract_if(.., |n| n.starts_with("doc.")).collect();
    assert_eq!(work.len(), 5, "{work:?}");
    assert_eq!(
        work[0],
        format!("doc.builder.build.{}", gate.as_str().unwrap())
    );
    assert_eq!(work[1], "doc.forge.risk.demo.34");
    assert_eq!(work[2], "doc.owner.thread.>");
    assert_eq!(work[3], "doc.rules.rules");
    assert!(work[4].starts_with("doc.tester.run."));
    assert_eq!(
        names,
        [
            "evt.bridge.turn",
            "evt.builder.built",
            "evt.builder.not_run",
            "evt.forge.comment",
            "evt.forge.issue",
            "evt.forge.pr",
            "evt.forge.review",
            "evt.roles.ready",
            "evt.roles.receipt",
            "evt.roles.signoff",
            "evt.tester.not_run",
            "evt.tester.verdict",
        ]
    );
    assert_eq!(counted(&hub), [json!("landed")]);
    running.stop().await?;
    Ok(())
}

/// How the first push fails.
#[derive(Clone, Copy, Debug)]
enum First {
    HubChanged(&'static str),
    HungUp,
    FactsChanged,
}

#[tokio::test]
async fn a_refused_attempt_is_counted_by_its_reason_and_a_new_one_lands() -> Result<()> {
    for first in [
        First::HubChanged("hgl-refused"),
        First::HubChanged("hgl-refused-v2"),
        First::HungUp,
        First::FactsChanged,
    ] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let hooks = fleet.rig.primary.path().join("hooks");
        let hub_changed = "{\"nonce\":\"NONCE\",\"reason\":\"the hub changed\",\
            \"hub\":{\"stream\":\"EVT\",\"subject\":\"evt.builder.built\",\"after\":9,\"found\":11}}\n";
        match first {
            First::HubChanged(prefix) => {
                std::fs::write(hooks.join("refuse"), format!("{prefix} {hub_changed}"))?;
            }
            First::HungUp => std::fs::write(hooks.join("hang-up"), "")?,
            First::FactsChanged => {}
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        // After the question, before the push.
        let change = async {
            if let First::FactsChanged = first {
                hub.until(saved).await;
                std::fs::write(hooks.join(FACTS), "e".repeat(64)).unwrap();
            }
        };
        tokio::join!(change, past_errors(&fleet, &hub, &idle, &lander, landed));
        let all = attempts(&fleet.rig.primary);
        assert_eq!(all.len(), 2, "{first:?}");
        assert_ne!(all[0]["nonce"], all[1]["nonce"]);
        // The gate of the first attempt served the second.
        assert_eq!(fleet.gates.lock().unwrap().len(), 1);
        assert_eq!(super::stated(&hub, LANDED).len(), 1);
        let counted = counted(&hub);
        assert_eq!(counted[1], "landed");
        let shown = health(&fleet, "attempts").await?.to_string();
        match first {
            First::HubChanged(_) => {
                assert_eq!(counted[0]["hub"]["subject"], "evt.builder.built");
                assert!(shown.contains("1 refused by the hub (evt.builder.built 1)"));
            }
            First::HungUp => {
                assert_eq!(counted[0], "unknown");
                let nonce = all[0]["nonce"].as_str().unwrap();
                assert!(
                    shown.contains(&format!("1 unknown (nonce {nonce})")),
                    "{shown}"
                );
            }
            First::FactsChanged => {
                assert_eq!(counted[0]["other"], "the forge's facts changed");
                assert!(shown.contains("1 for another reason"), "{shown}");
            }
        }
        assert!(
            shown.contains("2 of the first 20 attempts: 1 landed"),
            "{shown}"
        );
        // The figures are read again at each look.
        fleet.figures("attempts_counted=4\nattempts_hub_percent=24")?;
        let warned = health(&fleet, "attempts").await?.to_string();
        assert_eq!(
            warned.contains("more than 24 in 100"),
            !matches!(first, First::FactsChanged),
            "{warned}"
        );
        running.stop().await?;
    }
    Ok(())
}

/// The forge took the push and its answer was lost. Git says what became of it.
#[tokio::test]
async fn a_push_that_moved_main_without_an_answer_is_landed() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let hook = fleet.rig.primary.path().join("hooks/post-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\ngrep -q refs/heads/main && kill -9 $PPID\n:\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    past_errors(&fleet, &hub, &idle, &lander, landed).await;
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    assert_eq!(super::stated(&hub, LANDED).len(), 1);
    assert_eq!(counted(&hub), [json!("landed")]);
    running.stop().await?;
    Ok(())
}

/// A fleet whose lander has not seen any head yet.
async fn unseen() -> Result<(Fleet, MemoryHub, Arc<tokio::sync::Notify>)> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let lander = fleet.hub("lander");
    let revision = lander.doc_get(VISITS).await?.unwrap().revision;
    lander.doc_delete(VISITS, revision).await?;
    Ok((fleet, hub, idle))
}

/// The lander has asked for the visit of this pull request.
fn saw(hub: &MemoryHub) -> bool {
    let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
    // The record that the fleet began with stays in the log.
    last.is_some_and(|w| w.value["seen"]["34"]["told"] == 3)
}

fn lacks_review(hub: &MemoryHub) -> bool {
    let last = super::stated(hub, STATUS).pop();
    last.is_some_and(|m| row(&m, 2).0 == "missing" && row(&m, 6).0 == "holds")
}

fn is_receipt(m: &Message) -> bool {
    m.env.kind == "evt.roles.receipt"
}

/// The review again, as a new answer to a new checkout.
fn reviewed_again(facts: &[Message]) -> Message {
    let mut again = facts.iter().find(|m| is_receipt(m)).unwrap().clone();
    again.env.id = "again".into();
    again.body["receipt_checkout"]["request"] = json!(40);
    again
}

#[tokio::test]
async fn without_a_known_push_a_review_counts_only_after_the_first_observation() -> Result<()> {
    // The push is seen before the review, also where the first save fails.
    for fails in [false, true] {
        let (fleet, hub, idle) = unseen().await?;
        let facts = fleet.facts().await?;
        let at = facts
            .iter()
            .position(|m| m.env.kind == "evt.bridge.turn")
            .unwrap();
        fleet.publish(&facts[..at]).await?;
        if fails {
            hub.cut(VISITS, 0);
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        past_errors(&fleet, &hub, &idle, &lander, saw).await;
        fleet.publish(&facts[at..]).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        past_errors(&fleet, &hub, &idle, &lander, landed).await;
        running.stop().await?;
    }
    // A cutoff can come from the lander's first observation, with no
    // intervening push. A refusal alone does not prove the branch moved.
    let (fleet, hub, idle) = unseen().await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    past_errors(&fleet, &hub, &idle, &lander, lacks_review).await;
    let visits = fleet.hub("lander").doc_get(VISITS).await?.unwrap();
    let visit = &visits.value["seen"]["34"];
    assert_eq!(visit["first"], true);
    let after = visit["after"].as_u64().unwrap();
    let receipt = super::stated(&hub, "evt.roles.receipt").pop().unwrap();
    assert!(receipt.place.seq <= after);
    let status = super::stated(&hub, STATUS).pop().unwrap();
    let reason = format!(
        "which counts after EVT {after} (first receiver observation, no push bound to this visit)"
    );
    assert!(row(&status, 2).1.contains(&reason), "{status:?}");
    fleet.publish(&[reviewed_again(&facts)]).await?;
    past_errors(&fleet, &hub, &idle, &lander, landed).await;
    running.stop().await?;
    Ok(())
}

/// Tell of the fixture head's push with the complete comparison.
fn tell_push(facts: &mut [Message]) {
    let push = facts
        .iter_mut()
        .find(|m| m.body["kind"] == "pull-request-opened")
        .unwrap();
    push.body["kind"] = json!("pull-request-synchronized");
    push.body["push"] = json!(71);
}

fn say_move(fleet: &Fleet) -> Result<()> {
    let moved = fleet
        .clock
        .now()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::write(fleet.rig.primary.path().join("hooks/source-moved"), moved)?;
    Ok(())
}

#[tokio::test]
async fn a_late_first_observation_credits_the_review_with_a_move_time() -> Result<()> {
    // The incident's forge event bodies are unavailable, so replay both histories.
    for (known_push, timed) in [(false, false), (true, false), (false, true), (true, true)] {
        let (fleet, hub, idle) = unseen().await?;
        let rules = fleet.hub("rules");
        let saved = rules.doc_get("doc.rules.rules").await?.unwrap();
        let mut policy = saved.value;
        policy["review"] = json!({"rule":[{"id":"first-landing","path":[{"id":"one","stage":[{
            "id":"review", "main":"any", "proof":["bridge"],
            "reviewer":{"model":["gpt-6.3-astra","gpt-6.2-sol","gemini-4-neon"]},
            "seat_not_in":["contributors"], "writer_family_counts":true, "after_findings":true
        }]}]}]});
        rules
            .doc_update("doc.rules.rules", policy, saved.revision)
            .await?;
        let mut facts = fleet.facts().await?;
        if known_push {
            tell_push(&mut facts);
        }
        let ws = &fleet.rig.primary;
        if timed {
            say_move(&fleet)?;
        }
        fleet.clock.advance(seconds(2));
        fleet.publish(&facts).await?;
        let receipt = super::stated(&hub, "evt.roles.receipt").pop().unwrap();
        let mut ask = Message::decode(
            include_bytes!(
                "../../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
            ),
            Place::new("REQ", 1),
        )
        .map_err(|error| anyhow::anyhow!("decode coordinator landing request: {error}"))?;
        ask.env.about.as_mut().unwrap().head = Some(fleet.rig.staged.head.clone());
        let own = fleet.hub("lander");
        let mut journal = Journal::acquire(own.clone(), "demo", "setup", TTL).await?;
        journal.enqueue(&ask, fleet.clock.now()).await?;
        journal.release().await?;
        assert!(own.doc_get(VISITS).await?.is_none());

        let base = &fleet.rig.staged.main;
        let who = CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        };
        let main = ws
            .commit_tree(
                &ws.tree_of(base).await?,
                &[base],
                "main advanced",
                &who,
                Time::UNIX_EPOCH,
            )
            .await?;
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        let mut unrelated = Message::decode(
            include_bytes!("../../../../contracts/bridge/evt.bridge.seat.v1.examples/ok/idle.json"),
            Place::new("EVT", 1),
        )
        .map_err(|error| anyhow::anyhow!("decode idle bridge event: {error}"))?;
        unrelated.body["seat"]["issue"] = json!(99);
        fleet.publish(&[unrelated]).await?;
        let tail = own.events_tail().await?.seq;
        assert!(receipt.place.seq < tail);
        let (lander, running) = fleet.start(fleet.site()).await?;
        if timed {
            past_errors(&fleet, &hub, &idle, &lander, landed).await;
            assert_eq!(attempts(ws)[0]["land"]["base"], main);
            running.stop().await?;
            continue;
        }
        past_errors(&fleet, &hub, &idle, &lander, lacks_review).await;
        let visits = own.doc_get(VISITS).await?.unwrap();
        let observed = visits.value["seen"]["34"]["after"].as_u64().unwrap();
        assert!(observed >= tail);
        let status = super::stated(&hub, STATUS).pop().unwrap();
        let declined = format!("seq {}", receipt.place.seq);
        let cutoff = format!("which counts after EVT {observed} (first receiver observation");
        for text in [row(&status, 2).1, status.body["summary"].as_str().unwrap()] {
            assert!(text.contains(&declined) && text.contains(&cutoff), "{text}");
        }
        assert_eq!(status.body["main"], main);
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_first_observation_of_an_unannounced_return_needs_a_new_review() -> Result<()> {
    let (fleet, hub, idle) = unseen().await?;
    let mut facts = fleet.facts().await?;
    tell_push(&mut facts);
    let settings = fleet.dir.path().join("landing.toml");
    let rows = std::fs::read_to_string(&settings)?;
    std::fs::write(
        &settings,
        rows.replace("tier3_paths=[]", "tier3_paths=[]\nowner_bar=true"),
    )?;
    let mut old = crate::independence::architect_signoff(&fleet.rig.staged, facts.last().unwrap());
    old.env.seat = None;
    old.env.seat_parts = Some(serde_json::from_value(old.body["reviewer"].clone())?);
    let mut fresh = old.clone();
    fresh.env.id = "fresh-signoff".into();
    fresh.body["evidence"] = json!("Signed after the return.");
    facts.push(old);
    fleet.clock.advance(seconds(2));
    fleet.publish(&facts).await?;
    let receipt = super::stated(&hub, "evt.roles.receipt").pop().unwrap();
    // The source leaves and returns without either move being published.
    let next = commit(&fleet.rig.primary, &[&fleet.rig.visit], "visit-3").await?;
    for (name, to) in [
        (SOURCE, &next),
        (SOURCE, &fleet.rig.staged.head),
        (VISIT, &next),
    ] {
        fleet
            .rig
            .primary
            .run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    say_move(&fleet)?;
    fleet.clock.advance(seconds(2));
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    past_errors(&fleet, &hub, &idle, &lander, lacks_review).await;
    let saved = hub
        .writes()
        .into_iter()
        .find(|w| w.name == VISITS && w.value["seen"]["34"]["first"] == true)
        .unwrap();
    let visit = &saved.value["seen"]["34"];
    assert_eq!(visit["visit"], visit_of(&next, 34));
    assert!(receipt.place.seq <= visit["after"].as_u64().unwrap());
    let status = super::stated(&hub, STATUS).pop().unwrap();
    assert!(row(&status, 2).1.contains("receiver branch move"));
    assert_eq!(row(&status, 3).0, "missing");
    assert!(row(&status, 3).1.contains("receiver branch move"));
    fleet.publish(&[reviewed_again(&facts), fresh]).await?;
    past_errors(&fleet, &hub, &idle, &lander, landed).await;
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_branch_that_left_and_came_back_unannounced_needs_a_new_review() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    tell_push(&mut facts);
    fleet.publish(&facts).await?;
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"
    ))?;
    let mut built = example["body"].clone();
    built["repo"] = json!("demo");
    built["head"] = json!(fleet.rig.staged.head);
    built["base_sha"] = json!(fleet.rig.staged.main);
    let id = built["id"].as_str().unwrap().to_owned();
    let about = fleet.landing().about.unwrap();
    let event = Draft::new("evt.builder.built", built).v(2).about(about);
    fleet.hub("builder").publish(event).await?;
    // No event says so: only the receiver knows of the two moves.
    let next = commit(&fleet.rig.primary, &[&fleet.rig.visit], "visit-3").await?;
    let moved = ["update-ref", VISIT, &next];
    fleet.rig.primary.run_checked(&moved, None, None).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    past_errors(&fleet, &hub, &idle, &lander, lacks_review).await;
    // The status says why the review and the build do not count.
    let last = super::stated(&hub, STATUS).pop().unwrap();
    assert!(row(&last, 2).1.contains("(receiver observation)"));
    for (item, what) in [(2, " seq "), (5, id.as_str())] {
        let (status, record) = row(&last, item);
        assert_eq!(status, "missing");
        assert!(record.contains(what), "{record}");
        assert!(
            record.contains("before the branch's present visit"),
            "{record}"
        );
    }
    assert!(fleet.gates.lock().unwrap().is_empty());
    fleet.publish(&[reviewed_again(&facts)]).await?;
    past_errors(&fleet, &hub, &idle, &lander, landed).await;
    let land = &attempts(&fleet.rig.primary)[0]["land"];
    assert_eq!(land["visit"], visit_of(&next, 34));
    running.stop().await?;
    Ok(())
}

/// How often the receiver was asked about this pull request.
fn questions(fleet: &Fleet, pr: u64) -> usize {
    let file = fleet.rig.primary.path().join("hooks/questions");
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().filter(|l| *l == pr.to_string()).count()
}

/// Forge tells of pull request 36. The EVT place of that.
async fn tell(fleet: &Fleet, body: Value) -> Result<u64> {
    let event = Draft::new("evt.forge.pr", body).about(About {
        repo: Some("demo".into()),
        pr: Some(36),
        ..Default::default()
    });
    Ok(fleet.hub("forge").publish(event).await?.place.seq)
}

/// What the lander keeps of pull request 36, under `part` of its visits.
fn kept(hub: &MemoryHub, part: &str) -> Value {
    let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
    last.map_or(Value::Null, |w| w.value[part]["36"].clone())
}

fn refused(hub: &MemoryHub, at: u64) -> bool {
    kept(hub, "refused")["told"] == at
}

/// Its source branch is there for the receiver.
async fn sourced(fleet: &Fleet) -> Result<()> {
    let args = ["update-ref", "refs/pull/36/head", &fleet.rig.staged.head];
    fleet.rig.primary.run_checked(&args, None, None).await?;
    Ok(())
}

/// A failure that passes is no refusal: evidence counts from the next look on.
#[tokio::test]
async fn a_question_that_failed_once_is_answered_at_the_next_look() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    sourced(&fleet).await?;
    let moves = fleet.rig.primary.path().join("hooks/moves");
    std::fs::write(&moves, "")?;
    let opened = tell(&fleet, json!({"kind":"pull-request-opened"})).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let seen = |hub: &MemoryHub| {
        assert_eq!(kept(hub, "refused"), Value::Null);
        kept(hub, "seen")["told"] == opened
    };
    past_errors(&fleet, &hub, &idle, &lander, seen).await;
    assert!(!moves.exists());
    assert_eq!(questions(&fleet, 36), 2);
    running.stop().await?;
    Ok(())
}

/// A stacked pull request, whose base is `main` once the one below has landed.
#[tokio::test]
async fn a_refused_question_is_asked_again_once_the_base_can_have_moved() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let opened = tell(&fleet, json!({"kind":"pull-request-opened"})).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| refused(hub, opened)).await;
    sourced(&fleet).await?;
    let edited = |moved: bool| json!({"kind":"pull-request-edited","base_changed":moved});
    tell(&fleet, edited(false)).await?;
    let moved = tell(&fleet, edited(true)).await?;
    until(&lander, &hub, |hub| kept(hub, "seen")["told"] == moved).await;
    assert_eq!(kept(&hub, "refused"), Value::Null);
    assert_eq!(questions(&fleet, 36), 2);
    running.stop().await?;
    Ok(())
}

/// #3359: a pull request onto another branch, which nobody asks to land.
#[tokio::test]
async fn a_refused_question_is_not_asked_at_the_next_look() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let opened = tell(&fleet, json!({"kind":"pull-request-opened"})).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| refused(hub, opened)).await;
    // Many looks, with the visits read again from the hub.
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, landed).await;
    assert_eq!(questions(&fleet, 36), 1);
    let shown = health(&fleet, "landing").await?.to_string();
    assert!(shown.contains("no landing deferred"), "{shown}");
    let pushed = tell(&fleet, json!({"kind":"pull-request-synchronized"})).await?;
    until(&lander, &hub, |hub| refused(hub, pushed)).await;
    assert_eq!(questions(&fleet, 36), 2);
    // Once an ask names it, the health check does too.
    let ask = fleet.landing_of("land-36", 36, &"b".repeat(40));
    fleet.ask("coordinator", ask).await?;
    let _ = futures::FutureExt::now_or_never(idle.notified());
    tokio::select! {
        biased;
        () = idle.notified() => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
    let shown = health(&fleet, "landing").await?.to_string();
    assert!(shown.contains("the visit of #36 is not known"), "{shown}");
    running.stop().await?;
    Ok(())
}

/// The bucket is made again after the lander asked when it was made, and
/// before it read the document for the last time.
#[tokio::test]
async fn a_stream_made_again_while_it_is_read_is_bound_by_its_old_time() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = fences::ready(&hub, &r).await?;
    let old = hub
        .connect("lander")
        .stream_state("doc.rules.rules")
        .await?;
    let calls = std::cell::Cell::new(0);
    let position = async || {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            // With the same rules at the same revision.
            let rules = hub.connect("rules");
            let kept = rules.doc_get("doc.rules.rules").await?.unwrap();
            hub.remake_stream("KV_doc_rules");
            let again = rules.doc_create("doc.rules.rules", kept.value).await?;
            assert_eq!(again, kept.revision);
        }
        Ok(9)
    };
    let mark = r.mark.clone();
    journal
        .attempt(&r.remote, r.staged.clone(), mark, &peers.gate(), position)
        .await?;
    let now = hub
        .connect("lander")
        .stream_state("doc.rules.rules")
        .await?;
    assert_ne!(old.created, now.created);
    let bound = attempts(&r.primary)[0]["land"]["evidence"]["hub"].clone();
    let bound = bound.as_array().unwrap().iter();
    let rules = bound
        .into_iter()
        .find(|b| b["stream"] == "KV_doc_rules")
        .unwrap();
    assert_eq!(rules["created"], json!(old.created));
    Ok(())
}

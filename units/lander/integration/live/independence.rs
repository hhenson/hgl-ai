//! Both dated policies omit family_not_in on some GPT-only stages (#2410, comment 104950).
use super::*;
use hgl_ai_lander::evidence::WriterConflict;

fn sol_then(
    peers: &mut Peers,
    first: &str,
    final_model: &str,
    last: &str,
    effort: Option<&str>,
) -> Result<()> {
    let sol = &mut peers.events[5];
    sol.env.model = Some("gpt-6.2-sol".into());
    sol.body["model"] = json!("gpt-6.2-sol");
    sol.body["family"] = json!(first);
    let mut second = sol.clone();
    second.place.seq = 10;
    second.env.id = "final-review".into();
    second.env.account = Some("review-b".into());
    second.env.model = Some(final_model.into());
    second.body["model"] = json!(final_model);
    second.body["reviewer"]["role"] = json!("review-final");
    second.env.seat_parts = Some(serde_json::from_value(second.body["reviewer"].clone())?);
    second.body["family"] = json!(last);
    if let Some(value) = effort {
        second.body["receipt_effort"] = json!(value);
    }
    second.body["receipt_checkout"]["request"] = json!(21);
    peers.events.push(second);
    Ok(())
}

async fn landed_review(journal: &mut Journal, r: &Rig, hub: &dyn Hub) -> Result<Value> {
    let id = journal.record().unwrap().landed_id();
    journal.finish(&r.remote).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
    Ok(hub.fetch(&id).await?.unwrap().body["review"].take())
}

fn assert_pair(review: &Value, path: &str, first: &str, last: &str) {
    assert_eq!(review["path"], path);
    let stages = review["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 2);
    for (row, seq, family) in [(&stages[0], 6, first), (&stages[1], 10, last)] {
        assert_eq!(row["seq"], seq);
        assert_eq!(row["family"], family);
    }
}

#[tokio::test]
async fn dispatch_names_writer_families_even_when_the_policy_omits_exclusions() -> Result<()> {
    // Independent fixture families exercise the selectors on distinct seats.
    for (first, last, effort, missing) in [
        ("gpt", "gpt", Some("high"), Some("first")),
        ("gpt", "test-final", Some("high"), Some("first")),
        ("test-first", "gpt", Some("high"), Some("final")),
        ("test-first", "test-final", None, Some("final")),
        ("test-first", "test-final", Some("low"), Some("final")),
        ("test-first", "test-final", Some("high"), None),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        let revision = hub
            .connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        let mut neon = peers.events[5].clone();
        sol_then(&mut peers, first, "gpt-6.3-astra", last, effort)?;
        let result = dispatch(&mut journal, &r, &peers, 10).await;
        let Some(stage) = missing else {
            result?;
            let review = landed_review(&mut journal, &r, h.as_ref()).await?;
            assert_pair(&review, "sol-then-astra", first, last);
            continue;
        };
        let error = result.unwrap_err();
        let refusal = error.to_string();
        assert!(
            refusal.contains(&format!("policy r{revision}")),
            "{refusal}"
        );
        assert!(refusal.contains("gpt-only-complex"), "{refusal}");
        assert!(refusal.contains(&format!("{stage} missing")), "{refusal}");
        assert!(
            refusal.contains("worker.review-final.demo.12 seq 10"),
            "{refusal}"
        );
        if stage == "first" {
            assert!(refusal.contains("worker.review.demo.12 seq 6"), "{refusal}");
        }
        let conflict = error.downcast_ref::<WriterConflict>();
        if first == "gpt" || last == "gpt" {
            assert_eq!(json!(conflict.unwrap()), json!({"wrote":["gpt"]}));
            assert!(refusal.contains("writer families [gpt]"), "{refusal}");
        } else {
            assert!(conflict.is_none());
            assert!(refusal.contains("effort"), "{refusal}");
        }
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

        if first == "gpt" && last == "gpt" {
            // Both refused originals remain in the prefix. An eligible
            // alternative must still be able to take the Neon path.
            neon.place.seq = 11;
            neon.env.id = "alternative".into();
            neon.env.account = Some("review-c".into());
            neon.body["reviewer"]["role"] = json!("review-alt");
            neon.env.seat_parts = Some(serde_json::from_value(neon.body["reviewer"].clone())?);
            neon.body["receipt_checkout"]["request"] = json!(22);
            peers.events.push(neon);
            dispatch(&mut journal, &r, &peers, 11).await?;
            let review = landed_review(&mut journal, &r, h.as_ref()).await?;
            assert_eq!(review["path"], "neon");
            assert_eq!(review["stages"].as_array().unwrap().len(), 1);
            assert_eq!(review["stages"][0]["seq"], 11);
        }
    }
    Ok(())
}

/// #3470: the retained rules say per stage whether the writer's family counts.
#[tokio::test]
async fn a_writer_family_review_lands_only_where_the_stage_counts_it() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    let mut doc = earlier_credit_rules()?;
    let field = "/review/rule/0/path/0/stage/0";
    let rules = hub.connect("rules");
    let mut revision = rules.doc_create("doc.rules.rules", doc.clone()).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let sol = &mut peers.events[5];
    sol.env.model = Some("gpt-6.2-sol".into());
    sol.body["model"] = json!("gpt-6.2-sol");
    sol.body["family"] = json!("gpt");
    for counts in [None, Some(false), Some(true)] {
        if let Some(counts) = counts {
            doc.pointer_mut(field).unwrap()["writer_family_counts"] = json!(counts);
            revision = rules
                .doc_update("doc.rules.rules", doc.clone(), revision)
                .await?;
        }
        let result = dispatch(&mut journal, &r, &peers, 9).await;
        if counts == Some(true) {
            result?;
            continue;
        }
        let error = result.unwrap_err();
        let conflict = error.downcast_ref::<WriterConflict>().unwrap();
        assert_eq!(json!(conflict), json!({"wrote":["gpt"]}));
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    }
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 6);
    assert_eq!(review["stages"][0]["family"], "gpt");
    Ok(())
}

#[tokio::test]
async fn dec19_requires_an_independent_first_review_even_with_carbon_final() -> Result<()> {
    // Vary only the first family. Neither stage requires recorded effort.
    for first in ["gpt", "test-first"] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        hub.connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC19)?)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        sol_then(&mut peers, first, "gemini-4-carbon", "gemini", None)?;
        for i in [5, 9] {
            assert!(peers.events[i].body.get("receipt_effort").is_none());
        }
        let result = dispatch(&mut journal, &r, &peers, 10).await;
        if first == "gpt" {
            let error = result.unwrap_err();
            let conflict = error.downcast_ref::<WriterConflict>().unwrap();
            assert_eq!(json!(conflict), json!({"wrote":["gpt"]}));
            for detail in [
                "first-then-carbon",
                "first missing",
                "worker.review.demo.12 seq 6",
            ] {
                assert!(error.to_string().contains(detail), "{error}");
            }
            assert!(journal.record().is_none());
            assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
            assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        } else {
            result?;
            let review = landed_review(&mut journal, &r, h.as_ref()).await?;
            assert_pair(&review, "first-then-carbon", first, "gemini");
        }
    }
    Ok(())
}

#[tokio::test]
async fn writer_family_finding_still_invalidates_earlier_neon_on_replay() -> Result<()> {
    finding_on_replay("gpt", false).await
}

#[tokio::test]
async fn mismatched_stamp_finding_keeps_its_place_on_replay() -> Result<()> {
    finding_on_replay("test-alt", true).await?;
    finding_on_replay("gpt", true).await
}

async fn finding_on_replay(family: &str, bad_stamp: bool) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let mut neon = peers.events[5].clone();
    let mut finding = neon.clone();
    finding.place.seq = 10;
    finding.env.id = "finding".into();
    finding.env.account = Some("review-b".into());
    finding.env.model = Some("gpt-6.2-sol".into());
    finding.body["reviewer"]["role"] = json!("review-alt");
    finding.env.seat_parts = Some(serde_json::from_value(finding.body["reviewer"].clone())?);
    finding.body["model"] = json!("gpt-6.2-sol");
    finding.body["family"] = json!(family);
    if bad_stamp {
        finding.env.model = Some("another-model".into());
    }
    finding.body["receipt_checkout"]["request"] = json!(21);
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    neon.place.seq = 11;
    neon.env.id = "neon-republished".into();
    peers.events.extend([finding.clone(), neon.clone()]);
    let error = dispatch(&mut journal, &r, &peers, 11).await.unwrap_err();
    assert!(error.downcast_ref::<WriterConflict>().is_none());
    assert!(
        error
            .to_string()
            .contains("seq 6 is not after finding seq 10"),
        "{error}"
    );
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    neon.place.seq = 12;
    neon.env.id = "fresh-neon".into();
    neon.body["receipt_checkout"]["request"] = json!(22);
    finding.place.seq = 13;
    finding.env.id = "finding-republished".into();
    peers.events.extend([neon, finding]);
    dispatch(&mut journal, &r, &peers, 13).await?;
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 12);
    Ok(())
}

#[tokio::test]
async fn architect_bar_requires_both_signoff_and_clean_review() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let file = peers.settings.path();
    let settings = std::fs::read_to_string(file)?.replace(
        "tier3_paths=[]",
        "tier3_paths=[]\nowner_bar=true\nreview_receipt=false",
    );
    std::fs::write(file, &settings)?;
    let err = dispatch(&mut journal, &r, &peers, 9).await.unwrap_err();
    assert!(
        err.to_string().contains("missing architect signoff"),
        "{err}"
    );

    let mut signoff = Message::decode(
        include_bytes!(
            "../../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
        ),
        Place::new("EVT", 10),
    )
    .unwrap();
    signoff.env.seat = Some("architect".into());
    signoff.env.about = msg.env.about.clone();
    signoff.body["pr"] = json!(34);
    signoff.body["head"] = json!(r.staged.head);
    signoff.body["main"] = json!(r.staged.main);
    signoff.body["review_base"] = json!(r.staged.head);
    peers.events.push(signoff);
    let err = dispatch(&mut journal, &r, &peers, 10).await.unwrap_err();
    assert!(
        err.to_string().contains("missing architect signoff"),
        "{err}"
    );
    peers.events[9].body["review_base"] = json!(r.staged.main);
    peers.events[5].body["verdict"] = json!("findings");
    let err = dispatch(&mut journal, &r, &peers, 10).await.unwrap_err();
    assert!(err.to_string().contains("policy r"), "{err}");
    peers.events[5].body["verdict"] = json!("clean");

    std::fs::write(
        file,
        settings.replace("owner_bar=true", "owner_bar=true\nbar='owner'"),
    )?;
    let err = dispatch(&mut journal, &r, &peers, 10).await.unwrap_err();
    assert!(err.to_string().contains("owner approval required"), "{err}");
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    std::fs::write(file, &settings)?;
    dispatch(&mut journal, &r, &peers, 10).await?;
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 6);
    Ok(())
}

/// #6080: the architect's last word at the head counts.
#[tokio::test]
async fn an_objection_after_the_signoff_holds_the_landing_until_a_new_one() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let file = peers.settings.path();
    let settings = std::fs::read_to_string(file)?;
    std::fs::write(
        file,
        settings.replace("tier3_paths=[]", "tier3_paths=[]\nowner_bar=true"),
    )?;

    let mut signoff = Message::decode(
        include_bytes!(
            "../../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
        ),
        Place::new("EVT", 10),
    )
    .unwrap();
    signoff.env.seat = Some("architect".into());
    signoff.env.about = msg.env.about.clone();
    signoff.body["pr"] = json!(34);
    signoff.body["head"] = json!(r.staged.head);
    signoff.body["main"] = json!(r.staged.main);
    let mut objection = Message::decode(
        include_bytes!("../../../../contracts/roles/evt.roles.blocked.v1.examples/ok/blocked.json"),
        Place::new("EVT", 11),
    )
    .unwrap();
    objection.env.seat = Some("architect".into());
    objection.env.role = Some("architect".into());
    objection.env.about = msg.env.about.clone();
    let mut again = signoff.clone();
    again.place.seq = 12;
    again.env.id = "signoff-again".into();
    again.body["evidence"] = json!("Read again after the objection.");

    peers.events.extend([signoff, objection]);
    let err = dispatch(&mut journal, &r, &peers, 11).await.unwrap_err();
    assert!(
        err.to_string().contains("architect objection at EVT 11"),
        "{err}"
    );
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    peers.events.push(again);
    dispatch(&mut journal, &r, &peers, 12).await?;
    // The receiver refuses the push where another objection came meanwhile.
    let attempt = attempts(&r.primary)[0].to_string();
    assert!(attempt.contains("evt.roles.blocked"), "{attempt}");
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 6);
    Ok(())
}

#[tokio::test]
async fn historical_owner_review_cannot_approve_a_bar_or_new_omission() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

    // The same v1 approval remains in EVT after dismissal or deletion (#2960).
    let mut approval = Message::decode(
        include_bytes!(
            "../../../../contracts/forge/evt.forge.review.v1.examples/ok/owner-approval.json"
        ),
        Place::new("EVT", 10),
    )
    .unwrap();
    approval.env.about = msg.env.about.clone();
    assert_eq!(approval.body["owner"], true);
    assert_eq!(approval.body["verdict"], "approved");
    let mut unavailable = Message::decode(
        include_bytes!(
            "../../../../contracts/builder/evt.builder.not_run.v1.examples/ok/no-builder.json"
        ),
        Place::new("EVT", 11),
    )
    .unwrap();
    unavailable.env.about = msg.env.about.clone();
    unavailable.body["repo"] = json!("demo");
    unavailable.body["unit"] = json!("demo");
    unavailable.body["head"] = json!(r.staged.head);
    assert_eq!(unavailable.body["not_run_cause"], "no-builder");
    peers.events.extend([approval, unavailable]);

    let file = peers.settings.path();
    let settings = std::fs::read_to_string(file)?;
    let bar = settings.replace("tier3_paths=[]", "tier3_paths=[]\nowner_bar=true");
    for (config, reason) in [
        (
            bar.replace("owner_bar=true", "owner_bar=true\nbar='owner'"),
            "current owner approval required",
        ),
        (bar, "missing architect signoff"),
        (
            settings.replace(
                "verdicts=['linux-x86_64']",
                "verdicts=['linux-x86_64','linux-arm64']\nleft_out=['linux-arm64']",
            ),
            "unproved platform omission for linux-arm64",
        ),
    ] {
        std::fs::write(file, config)?;
        let err = dispatch(&mut journal, &r, &peers, 11).await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    }

    std::fs::write(file, format!("{settings}left_out=[]\n"))?;
    dispatch(&mut journal, &r, &peers, 11).await?;
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 6);
    Ok(())
}

#[tokio::test]
async fn finding_sets_the_cutoff_without_requiring_a_delta_proof() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let mut finding = peers.events[5].clone();
    finding.env.id = "delta-finding".into();
    finding.place.seq = 10;
    finding.body["receipt_checkout"]["request"] = json!(21);
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    finding.body["review_base"] = json!(r.staged.tree);
    peers.events.push(finding);
    let err = dispatch(&mut journal, &r, &peers, 10).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("seq 6 is not after finding seq 10"),
        "{err}"
    );
    let mut fresh = peers.events[5].clone();
    fresh.place.seq = 11;
    fresh.env.id = "fresh-clean".into();
    fresh.body["receipt_checkout"]["request"] = json!(22);
    peers.events.push(fresh);
    dispatch(&mut journal, &r, &peers, 11).await?;
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 11);
    Ok(())
}

#[tokio::test]
async fn an_open_finding_stops_a_stage_that_takes_earlier_credit() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", earlier_credit_rules()?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let mut finding = second_review(&peers.events[5], "finding", 21, "findings")?;
    finding.place.seq = 10;
    peers.events.push(finding);
    let error = dispatch(&mut journal, &r, &peers, 10).await.unwrap_err();
    // The review itself holds: the finding alone refuses.
    assert_eq!(error.to_string(), "review findings at EVT 10");
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    let mut fresh = second_review(&peers.events[5], "fresh-clean", 22, "clean")?;
    fresh.place.seq = 11;
    peers.events.push(fresh);
    dispatch(&mut journal, &r, &peers, 11).await?;
    let review = landed_review(&mut journal, &r, h.as_ref()).await?;
    assert_eq!(review["stages"][0]["seq"], 11);
    Ok(())
}

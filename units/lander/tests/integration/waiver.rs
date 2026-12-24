//! The landing settings ask for no review at tier 2 (#3267).
use super::*;
use service::{Fleet, LANDED, REFUSED, STATUS, Work, landed, row, stated, until};

const WAIVES: &str = "tier3_paths=[]\ntiers.2.review_receipt=false";

fn waive(file: &std::path::Path, rows: &str) -> Result<()> {
    let text = std::fs::read_to_string(file)?;
    assert!(text.contains("tier3_paths=[]"));
    Ok(std::fs::write(file, text.replace("tier3_paths=[]", rows))?)
}

/// The only receipt is of another head. Its EVT place stays filled.
fn no_receipt(peers: &mut Peers) {
    let about = peers.events[5].env.about.as_mut().unwrap();
    about.head = Some("f".repeat(40));
}

async fn attempt(journal: &mut Journal, r: &Rig, mark: String, peers: &Peers) -> Result<()> {
    let through = peers.events.len() as u64;
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            mark,
            &peers.gate(),
            async || Ok(through),
        )
        .await
}

#[tokio::test]
async fn a_waived_change_without_a_receipt_lands_after_restarts() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let mut r = Rig::new().await?;
    let (mut journal, mut peers) = fences::ready(&hub, &r).await?;
    no_receipt(&mut peers);
    waive(peers.settings.path(), WAIVES)?;
    let h = Arc::new(hub.connect("lander"));
    // The attempt is saved, and the lander stops before the push.
    hub.cut(KEY, 3);
    assert!(
        attempt(&mut journal, &r, r.mark.clone(), &peers)
            .await
            .is_err()
    );
    let saved = journal.record().unwrap().clone();
    let revision = saved.review.as_ref().unwrap().revision.unwrap();
    assert_eq!(
        json!(saved.review),
        json!({"revision":revision,"outcome":{"waived":{"tier":2}}})
    );
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);

    clock.advance(TTL);
    r.remote = r.restart().await?;
    let mut second = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    assert!(second.recover(&r.remote).await?.is_none());
    let staged = &r.staged;
    r.staged = r
        .remote
        .stage(34, &staged.main, &staged.head, Time::UNIX_EPOCH)
        .await?;
    let mark = r.primary.resolve_commit(MARK).await?;
    attempt(&mut second, &r, mark, &peers).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);

    // Gone again after the push: the outcome is stated from what was saved.
    clock.advance(TTL);
    r.remote = r.restart().await?;
    let mut third = Journal::acquire(h.clone(), "demo", "third", TTL).await?;
    let record = third.recover(&r.remote).await?.unwrap();
    assert_eq!(record.review, saved.review);
    let id = record.landed_id();
    third.finish(&r.remote).await?;
    let event = h.fetch(&id).await?.unwrap();
    assert_eq!(event.body["mark"], "rules");
    assert!(event.body.get("review").is_none(), "{}", event.body);
    Ok(())
}

#[tokio::test]
async fn a_waiver_removes_nothing_but_the_receipt() -> Result<()> {
    for case in [
        "bar", "tier-3", "unknown", "finding", "conflict", "chain", "freeze", "rules",
    ] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (mut journal, mut peers) = fences::ready(&hub, &r).await?;
        let clean = peers.events[5].clone();
        no_receipt(&mut peers);
        let mut rows = WAIVES.to_owned();
        let mut document = None;
        let expected = match case {
            "bar" => {
                rows += "\nowner_bar=true";
                "no receipt left"
            }
            "tier-3" => {
                peers.events[1].body["names"] = json!(["tier-3"]);
                "no receipt left"
            }
            "unknown" => {
                rows = rows.replace("[]", "['change']");
                "no receipt left"
            }
            "finding" => {
                peers.events[5] = second_review(&clean, "finding", 21, "findings")?;
                "review findings at EVT 6"
            }
            "conflict" => {
                peers.events[5] = clean.clone();
                let request = clean.body["receipt_checkout"]["request"].as_u64().unwrap();
                let mut other = second_review(&clean, "other-answer", request, "clean")?;
                other.place.seq = 10;
                peers.events.push(other);
                "conflicting review answers"
            }
            "chain" => {
                peers.events[4].body["end_head"] = json!("f".repeat(40));
                r.staged.head.as_str()
            }
            "freeze" => {
                document = Some(frozen_rules()?);
                "repository frozen"
            }
            // A freeze cannot be read from it.
            _ => {
                document = Some(json!({}));
                "review policy not readable"
            }
        };
        waive(peers.settings.path(), &rows)?;
        if let Some(document) = document {
            let rules = hub.connect("rules");
            let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
            rules.doc_update("doc.rules.rules", document, old).await?;
        }
        let error = attempt(&mut journal, &r, r.mark.clone(), &peers)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{case}: {error}");
        assert!(journal.record().is_none(), "{case}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    }
    Ok(())
}

/// With a rule for the change, with none, and with one whose condition is not known.
#[tokio::test]
async fn a_finding_on_a_waived_change_needs_a_clean_review_of_this_main() -> Result<()> {
    for when in [
        json!({}),
        json!({"authors_within":["nobody"]}),
        json!({"class":["complex"]}),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (mut journal, mut peers) = fences::ready(&hub, &r).await?;
        waive(peers.settings.path(), WAIVES)?;
        // The task has no `complexity:` label.
        peers.events[0].body["names"] = json!(["risk:ordinary"]);
        peers.events[0].body["labels"] = json!([31]);
        let mut document = earlier_credit_rules()?;
        if when != json!({}) {
            document["review"]["rule"][0]["when"] = when.clone();
        }
        let rules = hub.connect("rules");
        let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
        rules.doc_update("doc.rules.rules", document, old).await?;

        let clean = peers.events[5].clone();
        peers.events[5] = second_review(&clean, "finding", 21, "findings")?;
        let mut other = second_review(&clean, "other-main", 22, "clean")?;
        other.place.seq = 10;
        other.body["main"] = json!(r.staged.head);
        other.body["receipt_checkout"]["main"] = other.body["main"].clone();
        peers.events.push(other);
        let error = attempt(&mut journal, &r, r.mark.clone(), &peers)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error, "missing: a clean review of the current main after the findings at EVT 6",
            "{when}"
        );
        assert!(journal.record().is_none(), "{when}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);

        let mut fresh = second_review(&clean, "fresh-clean", 23, "clean")?;
        fresh.place.seq = 11;
        peers.events.push(fresh);
        attempt(&mut journal, &r, r.mark.clone(), &peers).await?;
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
        let review = json!(journal.record().unwrap().review);
        assert_eq!(review["outcome"], json!({"waived":{"tier":2}}), "{when}");
    }
    Ok(())
}

#[tokio::test]
async fn the_status_says_that_the_settings_waive_the_review() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    waive(&fleet.dir.path().join("landing.toml"), WAIVES)?;
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, landed).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    let (status, why) = row(&last, 2);
    assert_eq!(status, "holds");
    assert!(
        why.starts_with("waived: the landing settings ask for no review at tier 2"),
        "{why}"
    );
    assert!(stated(&hub, REFUSED).is_empty());
    assert!(stated(&hub, LANDED)[0].body.get("review").is_none());
    running.stop().await?;
    Ok(())
}

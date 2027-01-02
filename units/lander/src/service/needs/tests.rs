use super::*;
use crate::review_policy::{DEC14, TrainMain};
use hgl_ai_kit::{
    Clock,
    hub::memory::{Ev, MemoryHub},
};

const HOST: &str = "[lander]\nlanding='LANDING'\nfull_name='acme/{repo}'\n\
    hub={url='nats://hub',credential='seed'}\n\
    forge={url='https://forge/{repo}'}\nmirror={url='https://second/{repo}'}\n";

struct NoSite;

#[async_trait]
impl Site for NoSite {
    async fn remotes(&self, _: &str, _: &Settings, _: Option<&Remotes>) -> Result<Option<Remotes>> {
        anyhow::bail!("no remotes in forecast tests")
    }
}

fn live_settings() -> Result<(tempfile::TempDir, Live)> {
    let dir = tempfile::tempdir()?;
    let landing = dir.path().join("landing.toml");
    std::fs::write(&landing, "[landing]\noverriders=[]\n")?;
    let host = HOST.replace("LANDING", landing.to_str().context("a path")?);
    let file = dir.path().join("host.toml");
    std::fs::write(&file, host)?;
    let live = Live::open(&file)?;
    Ok((dir, live))
}

fn message(request: &Value) -> Result<Message> {
    let bytes = serde_json::to_vec(request)?;
    Message::decode(&bytes, Place::new("REQ", 3)).map_err(anyhow::Error::msg)
}

fn review_doc(toml_text: &str) -> Result<Value> {
    let review: toml::Table = toml::from_str(toml_text)?;
    Ok(json!({ "review": review }))
}

/// Write `doc.rules.rules` so that `value` lands at exact revision `target`.
async fn publish_rules_at(hub: &MemoryHub, target: u64, value: Value) -> Result<Revision> {
    assert!(target >= 1);
    let writer = hub.connect("rules");
    let mut rev = match writer.doc_get(PolicyDoc::RULES).await? {
        Some(doc) => doc.revision,
        None => writer.doc_create(PolicyDoc::RULES, value.clone()).await?,
    };
    while rev.0 < target {
        rev = writer
            .doc_update(PolicyDoc::RULES, value.clone(), rev)
            .await?;
    }
    assert_eq!(rev.0, target);
    Ok(rev)
}

#[tokio::test(start_paused = true)]
async fn contract_examples_match_published_answers_and_write_nothing() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (_dir, live) = live_settings()?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());

    // 1. Retained rules revision 42 unavailable -> exact refused example.
    let unknown_req = fixture!("lander/req.lander.needs.v1.examples/ok/unknown-labels-and-risk");
    assert!(schema::accepts("req.lander.needs.v1", &unknown_req["body"]));
    let stored_before = hub.stored().len();
    let writes_before = hub.writes().len();
    let msg = message(&unknown_req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    let body = reply.body(&msg.env.id);
    assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    assert_eq!(body, fixture!("lander/needs-answer.v1.examples/ok/refused"));
    assert_eq!(hub.stored().len(), stored_before);
    assert_eq!(hub.writes().len(), writes_before);

    // 2. Known facts -> exact open example at revision 42.
    let open_policy = review_doc(
        r#"
[[rule]]
id = "default"
[[rule.path]]
id = "only"
[[rule.path.stage]]
id = "first"
reviewer = { family = ["gpt"] }
proof = ["bridge"]
main = "current"
family_not_in = ["authors"]
"#,
    )?;
    publish_rules_at(&hub, 42, open_policy).await?;
    let forecast_req = fixture!("lander/req.lander.needs.v1.examples/ok/forecast");
    assert!(schema::accepts(
        "req.lander.needs.v1",
        &forecast_req["body"]
    ));
    let stored_before = hub.stored().len();
    let writes_before = hub.writes().len();
    let msg = message(&forecast_req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let body = reply.body(&msg.env.id);
    assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    assert_eq!(body, fixture!("lander/needs-answer.v1.examples/ok/open"));
    assert_eq!(hub.stored().len(), stored_before);
    assert_eq!(hub.writes().len(), writes_before);
    assert!(lander.repos.lock().unwrap().is_empty());
    assert!(lander.leases.lock().unwrap().is_empty());

    // 3. Unknown authors, labels and risk -> exact uncertain example at revision 42.
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (_dir, live) = live_settings()?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());
    let uncertain_policy = review_doc(
        r#"
[[rule]]
id = "sensitive"
when = { risk = ["sensitive"] }
[[rule.path]]
id = "only"
[[rule.path.stage]]
id = "first"
reviewer = { family = ["gpt", "gemini"] }
proof = ["bridge"]
main = "any"
family_not_in = ["authors", "signers"]
seat_not_in = ["contributors"]
"#,
    )?;
    publish_rules_at(&hub, 42, uncertain_policy).await?;
    let stored_before = hub.stored().len();
    let writes_before = hub.writes().len();
    let msg = message(&unknown_req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let body = reply.body(&msg.env.id);
    assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    assert_eq!(
        body,
        fixture!("lander/needs-answer.v1.examples/ok/uncertain")
    );
    assert_eq!(hub.stored().len(), stored_before);
    assert_eq!(hub.writes().len(), writes_before);
    assert!(lander.repos.lock().unwrap().is_empty());
    assert!(lander.leases.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn bad_requests_foreign_senders_invalid_rules_and_stopping_are_refused() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (_dir, live) = live_settings()?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());
    let good_policy = review_doc(DEC14)?;
    publish_rules_at(&hub, 42, good_policy).await?;

    let valid = fixture!("lander/req.lander.needs.v1.examples/ok/forecast");
    let mut foreign = valid.clone();
    foreign["env"]["sender"] = json!("rules");
    let mut wrong_version = valid.clone();
    wrong_version["env"]["v"] = json!(2);
    let mut zero_rules = valid.clone();
    zero_rules["body"]["rules"] = json!(0);

    let stored_before = hub.stored().len();
    let writes_before = hub.writes().len();
    for bad in [
        foreign,
        wrong_version,
        zero_rules,
        fixture!("lander/req.lander.needs.v1.examples/bad/labels-not-a-list-or-null"),
        fixture!("lander/req.lander.needs.v1.examples/bad/missing-authors"),
        fixture!("lander/req.lander.needs.v1.examples/bad/missing-class"),
        fixture!("lander/req.lander.needs.v1.examples/bad/risk-unknown"),
    ] {
        let msg = message(&bad)?;
        let reply = front.request(&ctx, &msg).await;
        assert_eq!(reply.state, Said::Refused, "{bad}");
        let body = reply.body(&msg.env.id);
        assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    }

    // Invalid policy rows at a retained revision refuse the request.
    let writer = hub.connect("rules");
    let bad_rev = writer
        .doc_update(PolicyDoc::RULES, json!({ "review": {} }), Revision(42))
        .await?;
    let mut asks_bad = valid.clone();
    asks_bad["body"]["rules"] = json!(bad_rev.0);
    let msg = message(&asks_bad)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    assert!(
        schema::accepts("needs-answer.v1", &reply.body(&msg.env.id)),
        "{reply:?}"
    );

    // Stopping lander refuses without touching the hub.
    lander.stopping.store(true, Ordering::Relaxed);
    let msg = message(&valid)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Refused);
    assert_eq!(reply.reason.as_deref(), Some("this lander is stopping"));
    assert!(schema::accepts("needs-answer.v1", &reply.body(&msg.env.id)));

    // Only the one explicit test update to bad_rev was written.
    assert_eq!(hub.stored().len(), stored_before);
    assert_eq!(hub.writes().len(), writes_before + 1);
    assert!(lander.repos.lock().unwrap().is_empty());
    assert!(lander.leases.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn forecast_uses_requested_revision_handles_uncertainty_and_ignores_train_main() -> Result<()>
{
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (_dir, live) = live_settings()?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());

    let policy_r1 = review_doc(
        r#"
[[rule]]
id = "other-repo"
when = { repo = ["other"] }
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "s"
proof = ["bridge"]
main = "any"

[[rule]]
id = "labelled"
when = { labels = ["security:*"] }
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "first"
proof = ["bridge"]
main = "current"
train_main = "stacked"
[[rule.path.stage]]
id = "second"
proof = ["bridge"]
after = ["first"]
seat_not_in = ["contributors", "stage:first"]
main = "disjoint"
train_main = "stacked"

[[rule]]
id = "risk-unknown-ok"
when = { class = ["complex"], risk = ["ordinary", "unknown"] }
[[rule.path]]
id = "only"
[[rule.path.stage]]
id = "first"
proof = ["bridge"]
main = "current"

[[rule]]
id = "after-match"
[[rule.path]]
id = "never"
[[rule.path.stage]]
id = "first"
proof = ["bridge"]
main = "any"
"#,
    )?;
    let writer = hub.connect("rules");
    let r1 = writer.doc_create(PolicyDoc::RULES, policy_r1).await?;
    // Publish a newer revision r2 with a completely different rule that matches nothing.
    let policy_r2 = review_doc(
        r#"
[[rule]]
id = "only-other"
when = { repo = ["other"] }
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "s"
proof = ["bridge"]
main = "any"
"#,
    )?;
    let r2 = writer.doc_update(PolicyDoc::RULES, policy_r2, r1).await?;

    let mut req = fixture!("lander/req.lander.needs.v1.examples/ok/unknown-labels-and-risk");
    req["body"]["rules"] = json!(r1.0);
    let stored_before = hub.stored().len();
    let writes_before = hub.writes().len();

    // At r1: `other-repo` is false (skipped), `labelled` is uncertain (labels=null),
    // `risk-unknown-ok` matches certainly (risk accepts "unknown"), `after-match` is not included.
    let msg = message(&req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let body = reply.body(&msg.env.id);
    assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    let value = reply.value.context("no value")?;
    assert_eq!(value["rules"], r1.0);
    let open: Vec<need::OpenRule> = serde_json::from_value(value["open"].clone())?;
    assert_eq!(open.len(), 2);
    assert_eq!(open[0].rule, "labelled");
    assert!(!open[0].certain);
    assert_eq!(open[0].paths.len(), 1);
    assert_eq!(open[0].paths[0].len(), 2);
    assert_eq!(open[0].paths[0][0].role, "review");
    assert!(!open[0].paths[0][0].last);
    assert_eq!(open[0].paths[0][0].accepts.main, TrainMain::Current);
    assert!(open[0].paths[0][0].refused.is_empty());
    assert_eq!(open[0].paths[0][1].role, "review-second");
    assert!(open[0].paths[0][1].last);
    assert_eq!(open[0].paths[0][1].accepts.main, TrainMain::Disjoint);
    assert_eq!(
        open[0].paths[0][1].accepts.after,
        [need::After {
            stage: "first".into(),
            seq: None
        }]
    );
    assert_eq!(open[1].rule, "risk-unknown-ok");
    assert!(open[1].certain);

    // At r2: no rule can apply -> open is empty.
    req["body"]["rules"] = json!(r2.0);
    let msg = message(&req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let body = reply.body(&msg.env.id);
    assert!(schema::accepts("needs-answer.v1", &body), "{body}");
    assert_eq!(reply.value.unwrap(), json!({"rules": r2.0, "open": []}));
    assert_eq!(hub.stored().len(), stored_before);
    assert_eq!(hub.writes().len(), writes_before);

    // Updating past KV history evicts r1 -> refused with matching reason.
    let mut rev = r2;
    for _ in 0..5 {
        rev = writer
            .doc_update(PolicyDoc::RULES, json!({ "review": {} }), rev)
            .await?;
    }
    let stored_after_updates = hub.stored().len();
    let writes_after_updates = hub.writes().len();
    req["body"]["rules"] = json!(r1.0);
    let msg = message(&req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Refused);
    assert_eq!(
        reply.reason.as_deref(),
        Some(format!("retained rules revision {} is unavailable", r1.0).as_str())
    );
    assert!(schema::accepts("needs-answer.v1", &reply.body(&msg.env.id)));

    // Hub read refusal also returns the unavailable reason without leaking details.
    hub.reads("lander", &[]);
    req["body"]["rules"] = json!(rev.0);
    let msg = message(&req)?;
    let reply = front.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Refused);
    assert_eq!(
        reply.reason.as_deref(),
        Some(format!("retained rules revision {} is unavailable", rev.0).as_str())
    );
    assert!(schema::accepts("needs-answer.v1", &reply.body(&msg.env.id)));

    assert_eq!(hub.stored().len(), stored_after_updates);
    assert_eq!(hub.writes().len(), writes_after_updates);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn service_handles_req_lander_needs_read_only_even_on_redelivery() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (_dir, live) = live_settings()?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let policy = review_doc(
        r#"
[[rule]]
id = "default"
[[rule.path]]
id = "only"
[[rule.path.stage]]
id = "first"
reviewer = { family = ["gpt"] }
proof = ["bridge"]
main = "current"
family_not_in = ["authors"]
"#,
    )?;
    publish_rules_at(&hub, 42, policy).await?;

    let service = Service::new("lander", "test", own).boot(clock.now(), None);
    let mut running = lander.start(service).await?;
    // Wait for the startup `evt.lander.up` to be handled before counting writes.
    let up = hub
        .stored()
        .into_iter()
        .find(|m| m.subject == "evt.lander.up")
        .context("expected startup up event")?
        .place;
    hub.until(|m| m.events(&up).contains(&Ev::Ack)).await;

    let request = fixture!("lander/req.lander.needs.v1.examples/ok/forecast");
    let expected = fixture!("lander/needs-answer.v1.examples/ok/open");
    let reply_subject = request["env"]["reply"].as_str().unwrap().to_owned();
    let bytes = serde_json::to_vec(&request)?;

    let writes_before = hub.writes().len();
    for _ in 0..2 {
        let place = hub.inject("req.lander.needs", bytes.clone());
        running.wait(|s| s.settled.contains(&place)).await;
        let reply = hub
            .take_reply(&reply_subject)
            .context("expected needs reply")?;
        assert_eq!(reply.body, expected);
    }
    // Read-only in Service: no route, dedup or state document was written on either delivery.
    assert_eq!(hub.writes().len(), writes_before);
    running.stop().await?;
    Ok(())
}

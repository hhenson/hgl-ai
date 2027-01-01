//! Played publishers on an isolated JetStream layout and real bare Git.
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{
    Clock, Delivery, Draft, Lease, LeaseError, ScriptedClock, fenced_write,
    hub::nats::NatsHub,
    lock_acquire,
    testing::layout::{LaidOut, Layout},
};

/// The hosts of the played builder and tester, as their examples state them.
const HOSTS: [(&str, &str); 2] = [("builder", "build-a"), ("tester", "test-a")];

/// A `hub.toml` with one identity for the unit, or with one for each host. The
/// tests hold for both, whichever the tree has (hgl-ai#2680).
pub(super) fn scoped(text: &str, per_host: bool) -> String {
    let text = text.replace("per_host = true\n", "");
    let own = text.lines().find(|l| l.starts_with("identity = ")).unwrap();
    text.replace(own, &format!("{own}\nper_host = {per_host}"))
}

/// What the played `unit` connects as.
pub(super) fn identity(unit: &str, per_host: bool) -> String {
    match HOSTS.iter().find(|(name, _)| per_host && *name == unit) {
        Some((_, host)) => format!("{unit}.{host}"),
        None => unit.into(),
    }
}

pub(super) async fn start() -> Result<LaidOut> {
    start_as(false).await
}

pub(super) async fn start_as(per_host: bool) -> Result<LaidOut> {
    macro_rules! rights {
        ($name:literal) => {
            (
                $name.into(),
                include_str!(concat!("../../../../contracts/", $name, "/hub.toml")).into(),
            )
        };
    }
    let worker = |(name, text): (String, String)| (name, scoped(&text, per_host));
    let layout = Layout::from_files(&[
        rights!("common"),
        rights!("lander"),
        rights!("coordinator"),
        rights!("rules"),
        worker(rights!("builder")),
        worker(rights!("tester")),
        rights!("forge"),
        rights!("owner"),
        rights!("bridge"),
    ])
    .map_err(anyhow::Error::msg)?;
    Ok(LaidOut::start(
        &layout,
        &[
            "lander",
            "operator",
            "coordinator",
            "rules",
            &identity("builder", per_host),
            &identity("tester", per_host),
            "forge",
            "owner",
            "bridge.host-a",
        ],
    )
    .await)
}

#[tokio::test]
async fn lander_can_interrupt_both_owners_of_an_automatic_build() -> Result<()> {
    use hgl_ai_kit::{Answer, Reply};
    let live = start_as(true).await?;
    let clock = Arc::new(ScriptedClock::at_epoch());
    let h = live.connect("lander", clock.clone()).await?;
    let build = "20261226-082000-abc001";
    let name = format!("doc.lander.cancel.{build}");
    let reason = "ended: the gate failed on macos-arm64";
    let marker = json!({"id":build, "reason":reason});
    h.doc_create(&name, marker.clone()).await?;
    for (unit, host) in HOSTS {
        let owner = live.connect(&identity(unit, true), clock.clone()).await?;
        let mut requests = owner.requests(unit).await?;
        let id = if unit == "builder" {
            build
        } else {
            "20261226-082000-abc002"
        };
        let kind = format!("req.{unit}.cancel");
        let body = json!({"id":id,"reason":reason});
        let ask = Draft::new(&kind, body.clone()).host(host);
        let receive = async {
            let delivery = requests.next().await.unwrap()?;
            let m = delivery.message.as_ref().unwrap();
            assert_eq!(m.env.kind, kind);
            assert_eq!(m.env.sender, "lander");
            assert_eq!(m.env.host.as_deref(), Some(host));
            assert_eq!(m.body, body);
            assert_eq!(owner.doc_get(&name).await?.unwrap().value, marker);
            owner.answer(m, Reply::accepted().body(&m.env.id)).await?;
            delivery.ack().await
        };
        let (answer, _) = tokio::try_join!(h.request(ask, clock.now() + TTL), receive)?;
        assert!(matches!(answer, Answer::Reply(_)));
    }
    Ok(())
}

pub(super) fn draft(m: &Message) -> Draft {
    let mut event = Draft::new(&m.env.kind, m.body.clone())
        .id(&m.env.id)
        .v(m.env.v);
    event.about = m.env.about.clone();
    event.seat = m.env.seat.clone();
    event.seat_parts = m.env.seat_parts.as_ref().map(|p| p.seat.clone());
    event.role = m.env.role.clone();
    event.account = m.env.account.clone();
    event.model = m.env.model.clone();
    event
}

pub(super) async fn deliver(live: &LaidOut, h: &dyn Hub, ask: Draft) -> Result<Delivery> {
    let sender = live.connect("coordinator", h.clock()).await?;
    let mut requests = h.requests("lander").await?;
    tokio::select! {
        result = sender.request(ask, h.clock().now() + TTL) => panic!("request ended before delivery {result:?}"),
        d = requests.next() => Ok(d.unwrap()?),
    }
}

// The lander has stream info rights. Until #2649 exposes them on Hub,
// measure the tail independently through the test harness.
async fn tail(live: &LaidOut) -> Result<u64> {
    Ok(live
        .admin()
        .get_stream("EVT")
        .await?
        .cached_info()
        .state
        .last_sequence)
}

struct Run {
    live: LaidOut,
    clock: Arc<ScriptedClock>,
    h: Arc<NatsHub>,
    rig: Rig,
    peers: Peers,
    journal: Journal,
}

impl Run {
    async fn new() -> Result<Self> {
        let live = start().await?;
        let clock = Arc::new(ScriptedClock::at_epoch());
        let h = Arc::new(live.connect("lander", clock.clone()).await?);
        let rig = Rig::new().await?;
        let builder = live.connect("builder", clock.clone()).await?;
        let tester = live.connect("tester", clock.clone()).await?;
        let forge = Arc::new(live.connect("forge", clock.clone()).await?);
        let bridge = live.connect("bridge.host-a", clock.clone()).await?;
        let rules = live.connect("rules", clock.clone()).await?;
        rules
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let (ask, _, mut peers) = gate_inputs(&rig, &builder, &tester, forge.clone()).await?;
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        let delivery = deliver(&live, h.as_ref(), draft(&ask)).await?;
        // Intake is injected until #2915. Order comes from the actual delivery.
        journal
            .enqueue(delivery.message.as_ref().unwrap(), clock.now())
            .await?;
        delivery.ack().await?;
        let mut events = h.consume("gate", &["evt.>".into()]).await?;
        for m in &mut peers.events {
            let publisher = match m.env.sender.as_str() {
                "forge" => forge.as_ref(),
                "bridge.host-a" => &bridge,
                "builder" => &builder,
                "tester" => &tester,
                other => panic!("unexpected publisher {other}"),
            };
            let sent = publisher.publish(draft(m)).await?;
            assert_eq!(sent.place, m.place);
            let event = events.next().await.unwrap()?;
            let received = event.message.as_ref().unwrap();
            assert_eq!(received.place, sent.place);
            assert_eq!(received.env.fixed(), m.env.fixed());
            *m = received.clone();
            event.ack().await?;
        }
        Ok(Self {
            live,
            clock,
            h,
            rig,
            peers,
            journal,
        })
    }

    async fn takeover(&mut self, name: &str) -> Result<()> {
        self.clock.advance(TTL);
        self.h = Arc::new(self.live.connect("lander", self.clock.clone()).await?);
        self.journal = Journal::acquire(self.h.clone(), "demo", name, TTL).await?;
        self.rig.remote = self.rig.restart().await?;
        Ok(())
    }
}

#[tokio::test]
async fn published_work_and_decision_survive_interruption_after_push() -> Result<()> {
    let mut run = Run::new().await?;
    let r = &run.rig;
    run.journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &run.peers.gate(),
            async || tail(&run.live).await,
        )
        .await?;
    let saved = run.journal.record().unwrap().clone();
    assert_eq!(r.primary.resolve_commit(MAIN).await?, saved.staged.merge);
    assert_ne!(r.primary.resolve_commit(MARK).await?, saved.mark);
    assert!(run.h.fetch(&saved.landed_id()).await?.is_none());
    // Acceptance won. Moving the source and its visit after the lost
    // reply must not undo the saved decision during either takeover.
    let later = commit(&r.primary, &[&saved.staged.head], "later").await?;
    let visit = commit(&r.primary, &[&r.visit], "visit-2").await?;
    let movement = format!(
        "update {} {later} {}\nupdate {} {visit} {}\n",
        SOURCE, saved.staged.head, VISIT, r.visit
    );
    r.primary
        .run_checked(&["update-ref", "--stdin"], None, Some(movement.as_bytes()))
        .await?;
    let rules = run.live.connect("rules", run.clock.clone()).await?;
    let rev = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    // A freeze holds future landings. It cannot undo an atomic move or
    // suppress publication of the original judgement.
    let mut changed: Value = serde_json::from_str(DEC19)?;
    changed["freezes"] = frozen_rules()?["freezes"].take();
    rules.doc_update("doc.rules.rules", changed, rev).await?;

    run.takeover("second").await?;
    let landed = run.journal.recover(&run.rig.remote).await?.unwrap();
    assert_eq!(landed.review, saved.review);
    // Interrupt once more after reconciling the mark, before publication.
    run.takeover("third").await?;
    run.journal.finish(&run.rig.remote).await?;
    let event = run.h.fetch(&saved.landed_id()).await?.unwrap();
    assert_eq!(event.env.about, Some(saved.ask.about()));
    assert_eq!(event.body["review"]["revision"], rev.0);
    assert_eq!(event.body["review"]["stages"][0]["seq"], 6);
    assert_eq!(event.body["merge"]["merge_commit"], saved.staged.merge);
    assert_eq!(event.place.seq, 10);
    run.takeover("fourth").await?;
    assert!(run.journal.recover(&run.rig.remote).await?.is_none());
    assert!(run.journal.queue().asks().is_empty());
    assert_eq!(run.rig.primary.resolve_commit(SOURCE).await?, later);
    assert_eq!(run.rig.primary.resolve_commit(VISIT).await?, visit);
    assert_eq!(tail(&run.live).await?, event.place.seq);
    Ok(())
}

// A bounded fixture for service catch-up (#2649). The lander checkpoints
// each original and its coverage together before acknowledging delivery.
const PREFIX: &str = "doc.lander.fixture.prefix";

async fn save_prefix(h: Arc<NatsHub>) -> Result<Lease> {
    let mut lease = lock_acquire(h.clone(), PREFIX, "first", TTL).await?;
    let mut history = h.consume("prefix", &["evt.>".into()]).await?;
    let mut rows = Vec::new();
    for seq in 1..=10 {
        let delivery = history.next().await.unwrap()?;
        assert_eq!(delivery.place(), &Place::new("EVT", seq));
        let event = delivery.message.as_ref().unwrap();
        rows.push(json!({"place":event.place, "message":event.to_json()}));
        let token = lease.revision();
        fenced_write(&mut lease, token, json!({"through":seq,"rows":rows})).await?;
        delivery.ack().await?;
    }
    Ok(lease)
}

fn reload_prefix(lease: &Lease) -> Vec<Message> {
    let rows = lease.value()["rows"].as_array().unwrap();
    assert_eq!(lease.value()["through"], rows.len());
    assert_eq!(rows.len(), 10);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let place = serde_json::from_value(row["place"].clone()).unwrap();
            assert_eq!(place, Place::new("EVT", i as u64 + 1));
            Message::decode(&serde_json::to_vec(&row["message"]).unwrap(), place).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_late_high_risk_event_blocks_dispatch_even_across_prefix_loss() -> Result<()> {
    let mut run = Run::new().await?;
    let forge = run.live.connect("forge", run.clock.clone()).await?;
    let original = run.peers.events[0].clone();
    let mut high = draft(&original).id("higher-risk");
    high.body["names"][3] = json!("risk-high");
    let position = async || {
        // The first check sees a complete stream. Inject the missing tail
        // only after the dispatch record has been durably saved.
        if run.h.doc_get(KEY).await?.unwrap().value["attempt"].is_object() {
            assert_eq!(forge.publish(high.clone()).await?.place.seq, 10);
        }
        tail(&run.live).await
    };
    let r = &run.rig;
    let err = run
        .journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &run.peers.gate(),
            position,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("evidence is not current"), "{err}");
    let id = run.journal.record().unwrap().landed_id();
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    // Retain the risk change before a later snapshot omits it. Expire
    // everything up to and including the only evidence of the higher risk.
    let mut old = save_prefix(run.h.clone()).await?;
    assert_eq!(
        forge
            .publish(draft(&original).id("latest-labels"))
            .await?
            .place
            .seq,
        11
    );
    let stream = run.live.admin().get_stream("EVT").await?;
    for seq in 1..=10 {
        assert!(stream.delete_message(seq).await?);
    }
    run.peers.events.clear();
    run.takeover("after-expiry").await?;
    let lease = lock_acquire(run.h.clone(), PREFIX, "after-expiry", TTL).await?;
    let stale = old.revision();
    assert!(matches!(
        fenced_write(&mut old, stale, json!({})).await,
        Err(LeaseError::LeaseLost { .. })
    ));
    let saved = reload_prefix(&lease);
    let r = &run.rig;
    assert!(run.journal.recover(&r.remote).await?.is_none());
    let mark = r.primary.resolve_commit(MARK).await?;
    assert_ne!(mark, r.mark);
    let staged = r
        .remote
        .stage(34, &r.staged.main, &r.staged.head, run.clock.now())
        .await?;
    let mut history = run.h.consume("restart", &["evt.>".into()]).await?;
    let latest = history.next().await.unwrap()?;
    assert_eq!(latest.place(), &Place::new("EVT", 11));
    let suffix = std::slice::from_ref(latest.message.as_ref().unwrap());
    for (prefix, rest, expected) in [
        (&saved[..0], suffix, "incomplete EVT history"),
        (&saved[1..], suffix, "incomplete EVT history"),
        (&saved[..9], suffix, "incomplete EVT history"),
        (&saved[..9], &[][..], "evidence is not current"),
        (&saved[..10], suffix, "PR tier 2 below minimum 3"),
    ] {
        run.peers.events = [prefix, rest].concat();
        let err = run
            .journal
            .attempt(
                &r.remote,
                staged.clone(),
                mark.clone(),
                &run.peers.gate(),
                async || tail(&run.live).await,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, mark);
        assert!(run.h.fetch(&id).await?.is_none());
    }
    latest.ack().await?;
    // Complete history and a tier meeting the retained floor allow a retry.
    let mut higher = draft(&run.peers.events[1]).id("higher-tier");
    higher.body["names"] = json!(["tier-3"]);
    assert_eq!(forge.publish(higher).await?.place.seq, 12);
    let event = history.next().await.unwrap()?;
    assert_eq!(event.place().seq, 12);
    run.peers
        .events
        .push(event.message.as_ref().unwrap().clone());
    event.ack().await?;
    run.journal
        .attempt(
            &r.remote,
            staged.clone(),
            mark,
            &run.peers.gate(),
            async || tail(&run.live).await,
        )
        .await?;
    run.journal.finish(&r.remote).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, staged.merge);
    assert_eq!(run.h.fetch(&id).await?.unwrap().place.seq, 13);
    Ok(())
}

#[tokio::test]
async fn an_owner_question_opened_after_save_blocks_the_push() -> Result<()> {
    let mut run = Run::new().await?;
    let owner = run.live.connect("owner", run.clock.clone()).await?;
    let mut question: Value = serde_json::from_str(include_str!(
        "../../../../contracts/owner/doc.owner.thread.v1.examples/ok/question-answered.json"
    ))?;
    question["issue"] = json!("demo#12");
    owner
        .doc_create("doc.owner.thread.q-0123abcd", question.clone())
        .await?;
    let position = async || {
        if run.h.doc_get(KEY).await?.unwrap().value["attempt"].is_object() {
            let mut open = question.clone();
            open["id"] = json!("q-0123abce");
            open["issue"] = json!("team/DEMO#34");
            open["state"] = json!("open");
            open.as_object_mut().unwrap().remove("answer");
            open.as_object_mut().unwrap().remove("messages");
            owner
                .doc_create("doc.owner.thread.q-0123abce", open)
                .await?;
        }
        tail(&run.live).await
    };
    let r = &run.rig;
    let err = run
        .journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &run.peers.gate(),
            position,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("owner thread set changed during gate"),
        "{err}"
    );
    assert!(run.journal.record().is_some());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    run.takeover("second").await?;
    assert!(run.journal.recover(&run.rig.remote).await?.is_none());
    assert!(!run.journal.queue().asks()[0].under_way);
    Ok(())
}

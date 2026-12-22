//! Played publishers on an isolated JetStream layout and real bare Git.
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{
    Clock, Delivery, Draft, ScriptedClock,
    hub::nats::NatsHub,
    testing::layout::{LaidOut, Layout},
};

pub(super) async fn start() -> Result<LaidOut> {
    macro_rules! rights {
        ($name:literal) => {
            (
                $name.into(),
                include_str!(concat!("../../../../contracts/", $name, "/hub.toml")).into(),
            )
        };
    }
    let layout = Layout::from_files(&[
        rights!("common"),
        rights!("lander"),
        rights!("coordinator"),
        rights!("rules"),
        rights!("builder"),
        rights!("tester"),
        rights!("forge"),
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
            "builder",
            "tester",
            "forge",
            "bridge.host-a",
        ],
    )
    .await)
}

fn draft(m: &Message) -> Draft {
    let mut event = Draft::new(&m.env.kind, m.body.clone())
        .id(&m.env.id)
        .v(m.env.v);
    event.about = m.env.about.clone();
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

// Only the test harness has stream administration. This independently
// measures the EVT tail even when the lander hasn't read its last event.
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
        let forge = live.connect("forge", clock.clone()).await?;
        let bridge = live.connect("bridge.host-a", clock.clone()).await?;
        let rules = live.connect("rules", clock.clone()).await?;
        rules
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let (ask, _, mut peers) = gate_inputs(&rig, &builder, &tester).await?;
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
                "forge" => &forge,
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
        .dispatch(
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
    let rules = run.live.connect("rules", run.clock.clone()).await?;
    let rev = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    rules
        .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, rev)
        .await?;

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
    assert_eq!(event.place.seq, 9);
    run.takeover("fourth").await?;
    assert!(run.journal.recover(&run.rig.remote).await?.is_none());
    assert!(run.journal.queue().asks().is_empty());
    assert_eq!(tail(&run.live).await?, event.place.seq);
    Ok(())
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
            assert_eq!(forge.publish(high.clone()).await?.place.seq, 9);
        }
        tail(&run.live).await
    };
    let r = &run.rig;
    let err = run
        .journal
        .dispatch(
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

    // A later snapshot omits risk-high. Remove the first place to simulate
    // expiry, keeping the original sequence numbers of the surviving events.
    assert_eq!(
        forge
            .publish(draft(&original).id("latest-labels"))
            .await?
            .place
            .seq,
        10
    );
    let stream = run.live.admin().get_stream("EVT").await?;
    assert!(stream.delete_message(1).await?);
    run.takeover("after-expiry").await?;
    let r = &run.rig;
    assert!(run.journal.recover(&r.remote).await?.is_none());
    let mark = r.primary.resolve_commit(MARK).await?;
    assert_ne!(mark, r.mark);
    let staged = r
        .remote
        .stage(34, &r.staged.main, &r.staged.head, run.clock.now())
        .await?;
    let mut history = run.h.consume("restart", &["evt.>".into()]).await?;
    run.peers.events.clear();
    for seq in 2..=10 {
        let event = history.next().await.unwrap()?;
        let m = event.message.as_ref().unwrap();
        assert_eq!(m.place.seq, seq);
        run.peers.events.push(m.clone());
        event.ack().await?;
    }
    for (restore, expected) in [
        (false, "incomplete EVT history"),
        (true, "PR tier 2 below minimum 3"),
    ] {
        if restore {
            // The test supplies the retained original at its actual place.
            run.peers.events.insert(0, original.clone());
        }
        let err = run
            .journal
            .dispatch(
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
    // Complete history and a tier meeting the retained floor allow a retry.
    let mut higher = draft(&run.peers.events[1]).id("higher-tier");
    higher.body["names"] = json!(["tier-3"]);
    assert_eq!(forge.publish(higher).await?.place.seq, 11);
    let event = history.next().await.unwrap()?;
    assert_eq!(event.place().seq, 11);
    run.peers
        .events
        .push(event.message.as_ref().unwrap().clone());
    event.ack().await?;
    run.journal
        .dispatch(
            &r.remote,
            staged.clone(),
            mark,
            &run.peers.gate(),
            async || tail(&run.live).await,
        )
        .await?;
    run.journal.finish(&r.remote).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, staged.merge);
    assert_eq!(run.h.fetch(&id).await?.unwrap().place.seq, 12);
    Ok(())
}

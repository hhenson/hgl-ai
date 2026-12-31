//! The tier label by the coordinator's decision (#3382).
use super::*;
use hgl_ai_kit::Clock;
use tokio::task::JoinHandle;

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    work: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.work.abort();
    }
}

fn working(ingress: &Arc<Ingress>) -> JoinHandle<()> {
    tokio::spawn(tiers::work(ingress.clone()))
}

/// The coordinator's candidate for PR 40 of task 12, at this place in EVT.
pub(super) fn decision(at: u64, head: &str, tier: u64) -> Message {
    let dir = contracts();
    let file = "coordinator/evt.coordinator.decision.v2.examples/ok/candidate-with-tier.json";
    let mut m = Message::decode(
        &std::fs::read(dir.path().join(file)).unwrap(),
        Place::new("EVT", at),
    )
    .unwrap();
    m.env.id = format!("inputs-{at}-tier-{tier}");
    m.env.about = Some(About {
        repo: Some("demo".into()),
        issue: Some(12),
        pr: Some(40),
        head: Some(head.into()),
        ..Default::default()
    });
    m.body["tier"] = json!(tier);
    m
}

/// The same, for the coordinator to publish.
fn draft(tier: u64) -> Draft {
    let Message { env, body, .. } = decision(1, HEAD, tier);
    Draft::new(env.kind, body)
        .v(env.v)
        .id(env.id)
        .about(env.about.unwrap())
}

impl Rig {
    /// Task 12 has PR 40, by a Ready.
    async fn bound() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let ready = ready_note(&ingress);
        assert_eq!(apply(&ingress, &ready).await, Handled::Done);
        let work = working(&ingress);
        Self {
            bus,
            clock,
            state,
            ingress,
            work,
        }
    }

    fn forge<T>(&self, f: impl FnOnce(&mut Forge) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    fn pull(&self, change: impl FnOnce(&mut Value)) {
        self.forge(|f| change(f.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()));
    }

    fn label(&self, names: &[&str]) {
        let rows = names.iter().map(|n| json!({"name":n})).collect::<Vec<_>>();
        self.pull(|p| p["labels"] = json!(rows));
    }

    async fn hear(&self, m: &Message) -> Handled {
        let done = tiers::handle(&self.ingress, self.ingress.hub.as_ref(), m).await;
        self.idle().await;
        done
    }

    async fn told(&self, at: u64, head: &str, tier: u64) {
        assert_eq!(self.hear(&decision(at, head, tier)).await, Handled::Done);
    }

    async fn idle(&self) {
        self.ingress.tiers.idle(self.clock.now()).await;
    }

    async fn later(&self) {
        let wait = TierFigures::default().retry_s.into();
        self.clock.advance(chrono::Duration::seconds(wait));
        self.idle().await;
    }

    async fn restart(&mut self) {
        self.work.abort();
        self.ingress = start(&self.bus, &self.state);
        tiers::load(&self.ingress).await.unwrap();
        self.work = working(&self.ingress);
        self.idle().await;
    }

    /// How far the decisions are saved.
    async fn through(&self) -> u64 {
        let doc = self.ingress.hub.doc_get("doc.forge.tiers").await;
        doc.unwrap().unwrap().value["seq"].as_u64().unwrap()
    }

    /// Every write of a label.
    fn writes(&self) -> Vec<String> {
        self.forge(|f| f.labelled.clone())
    }

    fn trouble(&self) -> String {
        self.ingress.tiers.check().detail
    }
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_without_a_tier_gets_the_computed_one_once() {
    let mut rig = Rig::bound().await;
    rig.told(5, HEAD, 2).await;
    assert_eq!(rig.writes(), ["tier-2"]);
    rig.told(5, HEAD, 2).await;
    rig.restart().await;
    rig.told(5, HEAD, 2).await;
    assert_eq!(rig.writes(), ["tier-2"]);
    // Also if somebody took the label off since: a decision is recorded once.
    rig.label(&[]);
    rig.told(5, HEAD, 2).await;
    assert_eq!(rig.writes(), ["tier-2"]);
}

#[tokio::test(start_paused = true)]
async fn the_copy_of_the_issues_reads_the_label_too() {
    let rig = Rig::bound().await;
    rig.ingress.find.take_heard();
    rig.told(5, HEAD, 2).await;
    assert_eq!(rig.ingress.find.take_heard(), [("demo".to_owned(), 40)]);
}

#[tokio::test(start_paused = true)]
async fn a_tier_as_high_or_higher_stays_and_a_lower_one_is_raised() {
    for (there, writes) in [
        (&["tier-3"][..], &[][..]),
        (&["tier-1", "tier-2"], &[]),
        (&["Tier-2"], &[]),
        (&["tier-1", "ready"], &["tier-2"]),
        (&["tier-10"], &["tier-2"]),
    ] {
        let rig = Rig::bound().await;
        rig.label(there);
        rig.told(5, HEAD, 2).await;
        assert_eq!(rig.writes(), writes, "{there:?}");
        let labels = rig.forge(|f| f.pulls[1]["labels"].clone());
        // Nothing is removed.
        assert_eq!(labels.as_array().unwrap().len(), there.len() + writes.len());
    }
}

#[tokio::test(start_paused = true)]
async fn a_risk_that_is_raised_after_the_landing_ask_raises_the_label() {
    let rig = Rig::bound().await;
    rig.told(5, HEAD, 2).await;
    rig.told(9, HEAD, 3).await;
    // The first one comes again, and is no longer the newest.
    rig.told(5, HEAD, 2).await;
    assert_eq!(rig.writes(), ["tier-2", "tier-3"]);
}

#[tokio::test(start_paused = true)]
async fn an_old_head_or_a_closed_pull_request_gets_no_label() {
    let rig = Rig::bound().await;
    rig.told(5, NEXT, 2).await;
    rig.pull(|p| p["state"] = json!("closed"));
    rig.told(6, HEAD, 2).await;
    rig.pull(|p| p["state"] = json!("open"));
    rig.later().await;
    assert_eq!(rig.writes(), Vec::<String>::new());
    assert_eq!(rig.trouble(), "retry_s 30");
}

#[tokio::test(start_paused = true)]
async fn only_an_applied_decision_on_the_tasks_own_pull_request_writes() {
    let mut rig = Rig::bound().await;
    let mut not_acted = decision(5, HEAD, 2);
    not_acted.body["state"] = json!("not-acted");
    let mut no_tier = decision(6, HEAD, 2);
    no_tier.body.as_object_mut().unwrap().remove("tier");
    // No assignment here: another fleet can write that repository.
    let mut unassigned = decision(7, HEAD, 2);
    unassigned.env.about.as_mut().unwrap().issue = Some(13);
    // The binding of task 12 is with PR 40.
    let mut other = decision(8, HEAD, 2);
    other.env.about.as_mut().unwrap().pr = Some(39);
    for m in [not_acted, no_tier, unassigned, other] {
        assert_eq!(rig.hear(&m).await, Handled::Done);
    }
    let mut foreign = decision(9, HEAD, 2);
    foreign.env.sender = "bridge.host-a".into();
    let mut short = decision(10, HEAD, 2);
    short.env.about.as_mut().unwrap().head = Some("aaaa".into());
    for m in [foreign, short, decision(11, HEAD, 4)] {
        assert!(matches!(rig.hear(&m).await, Handled::Refused(_)));
    }
    // A configured row without a matching repository writes nothing either.
    rig.work.abort();
    rig.ingress = start(&rig.bus, &rig.state);
    Arc::get_mut(&mut rig.ingress).unwrap().rows = rows(&["demo", "missing"]);
    rig.work = working(&rig.ingress);
    let mut missing = decision(12, HEAD, 2);
    missing.env.about.as_mut().unwrap().repo = Some("missing".into());
    assert_eq!(rig.hear(&missing).await, Handled::Done);
    assert_eq!(rig.writes(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn an_undefined_label_or_a_refused_write_is_told_and_tried_again() {
    let mut rig = Rig::bound().await;
    rig.forge(|f| f.defined.clear());
    rig.told(5, HEAD, 2).await;
    assert!(rig.trouble().contains("demo#40"), "{}", rig.trouble());
    assert!(rig.trouble().contains("tier-2 was not added"));
    rig.forge(|f| {
        f.defined.push("tier-2");
        f.label_answers = vec![Some(403)];
    });
    rig.later().await;
    assert!(rig.trouble().contains("refused tier-2 (HTTP 403)"));
    // A stop loses nothing.
    rig.restart().await;
    assert_eq!(rig.writes(), ["tier-2"; 3]);
    assert_eq!(rig.trouble(), "retry_s 30");
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_or_a_lost_receipt_writes_no_second_label() {
    let rig = Rig::bound().await;
    rig.forge(|f| f.label_answers = vec![None]);
    rig.told(5, HEAD, 2).await;
    assert!(rig.trouble().contains("no answer"));
    rig.later().await;
    assert_eq!(rig.writes(), ["tier-2"]);
    assert_eq!(rig.trouble(), "retry_s 30");

    let mut rig = Rig::bound().await;
    // The decision is saved, and the note that it is settled is not.
    let key = crate::fact::digest(&("demo", 40));
    rig.bus.cut(&format!("doc.forge.tier.{key}"), 1);
    rig.told(5, HEAD, 2).await;
    assert!(rig.trouble().contains("the hub could not"));
    rig.restart().await;
    rig.later().await;
    assert_eq!(rig.writes(), ["tier-2"]);
    assert_eq!(rig.trouble(), "retry_s 30");
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_is_away_holds_back_no_other_event() {
    let rig = Rig::bound().await;
    rig.forge(|f| f.pull_unavailable = true);
    rig.told(5, HEAD, 2).await;
    assert!(rig.trouble().contains("could not be read"));
    // The newer decision takes its place.
    rig.told(6, HEAD, 3).await;
    rig.forge(|f| f.pull_unavailable = false);
    rig.later().await;
    assert_eq!(rig.writes(), ["tier-3"]);
}

#[tokio::test(start_paused = true)]
async fn a_decision_that_the_consumer_passed_is_found_at_the_start() {
    let mut rig = Rig::bound().await;
    let coordinator = rig.bus.connect("coordinator");
    // No consumer gives these, as if it had passed their places already (#3469).
    coordinator.publish(draft(2)).await.unwrap();
    let last = coordinator.publish(draft(3)).await.unwrap().place;
    rig.restart().await;
    // The newest counts.
    assert_eq!(rig.writes(), ["tier-3"]);
    assert!(rig.through().await >= last.seq);
    // Neither the next start nor a delivery after all writes it again.
    rig.restart().await;
    rig.told(last.seq, HEAD, 3).await;
    assert_eq!(rig.writes(), ["tier-3"]);
    assert_eq!(rig.trouble(), "retry_s 30");
}

#[tokio::test(start_paused = true)]
async fn the_next_start_reads_on_from_the_last_decision_that_was_saved() {
    let mut rig = Rig::bound().await;
    rig.restart().await;
    let start = rig.through().await;
    let coordinator = rig.bus.connect("coordinator");
    let sent = coordinator.publish(draft(2)).await.unwrap().place;
    assert!(sent.seq > start);
    let key = crate::fact::digest(&("demo", 40));
    rig.bus.cut(&format!("doc.forge.tier.{key}"), 0);
    let m = decision(sent.seq, HEAD, 2);
    assert!(matches!(rig.hear(&m).await, Handled::Stuck(_)));
    assert_eq!(rig.through().await, start);
    assert_eq!(rig.hear(&m).await, Handled::Done);
    assert_eq!(rig.through().await, sent.seq);
    // An older one that is given again takes nothing back.
    rig.told(1, HEAD, 2).await;
    assert_eq!(rig.through().await, sent.seq);
}

#[tokio::test(start_paused = true)]
async fn decisions_that_were_gone_before_a_start_are_told_until_the_next() {
    let mut rig = Rig::bound().await;
    rig.restart().await;
    let coordinator = rig.bus.connect("coordinator");
    let sent = coordinator.publish(draft(2)).await.unwrap().place;
    rig.bus.remove(&sent);
    rig.restart().await;
    let seq = sent.seq;
    let gone = format!("1 events from EVT/{seq} to EVT/{seq} were gone");
    assert!(rig.trouble().contains(&gone), "{}", rig.trouble());
    assert_eq!(rig.writes(), Vec::<String>::new());
    rig.restart().await;
    assert_eq!(rig.trouble(), "retry_s 30");
}

#[tokio::test(start_paused = true)]
async fn retry_of_a_lost_settlement_cannot_retire_the_next_tier() {
    let mut rig = Rig::bound().await;
    rig.work.abort();
    let mut ingress = start(&rig.bus, &rig.state);
    let hub = skip::fault::FailReads::new(ingress.hub.clone());
    let key = format!("doc.forge.tier.{}", crate::fact::digest(&("demo", 40)));
    hub.answers.lock().unwrap().push_back((key.clone(), true));
    Arc::get_mut(&mut ingress).unwrap().hub = Arc::new(hub);
    rig.ingress = ingress;
    rig.work = working(&rig.ingress);
    tiers::load(&rig.ingress).await.unwrap();
    rig.told(5, HEAD, 2).await;
    assert!(rig.trouble().contains("the hub could not"));
    assert_eq!(
        rig.ingress.hub.doc_get(&key).await.unwrap().unwrap().value["settled"],
        true
    );

    // The new marker exists, but the retry still sees the old decision.
    let saving = rig.bus.gate(&format!("put:{key}"));
    let msg = decision(6, HEAD, 3);
    let mut save = std::pin::pin!(tiers::handle(&rig.ingress, rig.ingress.hub.as_ref(), &msg));
    assert!(futures::poll!(save.as_mut()).is_pending());
    saving.reached().await;
    rig.later().await;
    assert!(
        crate::adaptor::recovery::ticket(rig.ingress.hub.as_ref(), &key)
            .await
            .unwrap()
            .is_some()
    );
    rig.work.abort();
    saving.open();
    assert_eq!(save.await, Handled::Done);
    let pending = rig.ingress.unfinished("doc.forge.tier.").await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].value["tier"], 3);
}

#[tokio::test(start_paused = true)]
async fn catch_up_retries_the_missed_decisions_document_before_advancing() {
    let rig = Rig::bound().await;
    let last = rig
        .bus
        .connect("coordinator")
        .publish(draft(2))
        .await
        .unwrap()
        .place;
    let mut ingress = start(&rig.bus, &rig.state);
    let hub = skip::fault::FailReads::new(ingress.hub.clone());
    let key = format!("doc.forge.tier.{}", crate::fact::digest(&("demo", 40)));
    hub.reads.lock().unwrap().push_back(key.clone());
    Arc::get_mut(&mut ingress).unwrap().hub = Arc::new(hub);
    let mut scan = std::pin::pin!(tiers::load(&ingress));
    assert!(futures::poll!(scan.as_mut()).is_pending());
    assert!(
        ingress
            .hub
            .doc_get("doc.forge.tiers")
            .await
            .unwrap()
            .is_none()
    );
    rig.clock.advance(chrono::Duration::seconds(1));
    scan.await.unwrap();
    assert!(rig.through().await >= last.seq);
    assert!(ingress.hub.doc_get(&key).await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn cleanup_of_the_settled_tier_cannot_clear_the_replacement_after_commit() {
    let rig = Rig::bound().await;
    rig.told(5, HEAD, 2).await;
    rig.work.abort();
    let key = format!("doc.forge.tier.{}", crate::fact::digest(&("demo", 40)));
    let saving = rig.bus.gate(&format!("put:{key}"));
    let msg = decision(6, HEAD, 3);
    let mut save = std::pin::pin!(tiers::handle(&rig.ingress, rig.ingress.hub.as_ref(), &msg));
    assert!(futures::poll!(save.as_mut()).is_pending());
    saving.reached().await;

    // Recovery read the new token with the old settled document. Delay
    // its conditional removal until the replacement has committed.
    let clearing = rig.bus.gate("put:doc.forge.owed.v2.tier");
    let active = start(&rig.bus, &rig.state);
    let mut prune = std::pin::pin!(active.unfinished("doc.forge.tier."));
    assert!(futures::poll!(prune.as_mut()).is_pending());
    clearing.reached().await;
    saving.open();
    assert_eq!(save.await, Handled::Done);
    clearing.open();
    assert!(prune.await.unwrap().is_empty());
    let pending = active.unfinished("doc.forge.tier.").await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].value["tier"], 3);
}

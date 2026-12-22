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
fn decision(at: u64, head: &str, tier: u64) -> Message {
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
    let rig = Rig::bound().await;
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

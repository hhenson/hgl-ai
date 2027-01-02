//! The service and its sender on the hub in memory, with scripted channels and time.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    About, Draft, Handled, Hub, Level, Reply, Running, ScriptedClock,
    hub::memory::{MemoryClient, MemoryHub},
};
use hgl_ai_notifier::{
    channel::Notify,
    notify::{Error, Failure, Notification, Priority},
    sender::{Channels, Deliver},
    service,
    settings::{Live, Settings},
};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/hub.rs"]
mod test_hub;
use inputs::CONTRACTS;

#[path = "support/digest.rs"]
mod digest;
#[path = "support/instead.rs"]
mod instead;
#[path = "support/reports.rs"]
mod reports;
#[path = "support/stalls.rs"]
mod stalls;
#[path = "support/wakes.rs"]
mod wakes;

const RULES: &str = "doc.rules.rules";

/// Tells the test of each attempt, and answers it as scripted: `Some(why)` fails, and
/// with nothing left every one is taken.
#[derive(Clone)]
struct Script {
    answers: Arc<Mutex<VecDeque<Option<&'static str>>>>,
    seen: mpsc::UnboundedSender<Notification>,
}

#[async_trait]
impl Deliver for Script {
    async fn send(&self, n: &Notification) -> Result<&'static str, Error> {
        self.seen.send(n.clone()).unwrap();
        match self.answers.lock().unwrap().pop_front().flatten() {
            None => Ok("ntfy"),
            Some(reason) => Err(Error::Failed(vec![Failure {
                kind: "ntfy",
                reason: reason.into(),
            }])),
        }
    }
}

struct Fleet {
    bus: MemoryHub,
    clock: ScriptedClock,
    script: Script,
    attempts: mpsc::UnboundedReceiver<Notification>,
    live: Arc<Live>,
}

struct Up {
    running: Running,
    sender: JoinHandle<()>,
}

impl Up {
    /// Stopped as a killed process is: nothing more is written.
    async fn stop(self) {
        self.sender.abort();
        self.running.stop().await.unwrap();
    }
}

fn settings() -> Settings {
    Settings {
        notify: vec![Notify::Ntfy {
            url: "https://ntfy.example/topic".into(),
            token_file: None,
        }],
        console_url: Some("https://console.example".into()),
        issue_url: Some("https://forge.example/o/{repo}/issues/{n}".into()),
        ..Settings::default()
    }
}

impl Fleet {
    async fn new(answers: &[Option<&'static str>]) -> Self {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.notifier.health", &["operator"]);
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let (seen, attempts) = mpsc::unbounded_channel();
        let fleet = Self {
            bus,
            clock,
            script: Script {
                answers: Arc::new(Mutex::new(answers.iter().copied().collect())),
                seen,
            },
            attempts,
            live: Arc::new(Live::fixed(settings())),
        };
        let urgent = json!({ "urgent": [
            { "event": "evt.coordinator.decision",
              "when": { "action": ["escalate"], "state": ["applied"] } },
            { "event": "evt.roles.question", "when": { "priority": ["p1"] } },
            { "event": "evt.deploy.rolled_back" },
            { "event": "evt.receiver.report" },
            { "event": "evt.builder.fault" },
            { "event": "evt.release.stopped" },
            { "event": "evt.watcher.stall" },
            { "event": "evt.builder.done" },
            { "event": "evt.lander.override", "when": { "way": ["merge"] } },
        ]});
        let rules = fleet.bus.connect("rules");
        rules.doc_create(RULES, urgent).await.unwrap();
        fleet
    }

    fn channels(&self) -> Channels {
        let script = self.script.clone();
        Box::new(move |_| Ok(Box::new(script.clone())))
    }

    async fn start(&self) -> Up {
        self.start_with(Arc::new(self.notifier())).await
    }

    async fn start_with(&self, hub: Arc<dyn Hub>) -> Up {
        let started = service::start(hub, self.live.clone(), self.channels());
        let (running, sender) = started.await.unwrap();
        let sender = tokio::spawn(sender.run());
        Up { running, sender }
    }

    fn notifier(&self) -> MemoryClient {
        self.bus.connect("notifier")
    }

    async fn publish(&self, sender: &str, kind: &str, id: &str, about: About, body: Value) {
        let v = if kind == "evt.coordinator.decision" {
            2
        } else {
            1
        };
        let mut draft = Draft::new(kind, body).id(id);
        (draft.v, draft.about) = (v, Some(about));
        self.bus.connect(sender).publish(draft).await.unwrap();
    }

    async fn decision(&self, id: &str, action: &str, reason: &str) {
        self.decision_with_rule(id, action, "review-first", reason)
            .await;
    }

    async fn decision_with_rule(&self, id: &str, action: &str, rule: &str, reason: &str) {
        let about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..About::default()
        };
        let body = json!({ "trigger": 1, "candidates": [], "state": "applied", "to": null,
            "rule": rule, "action": action, "reason": reason });
        self.publish("coordinator", "evt.coordinator.decision", id, about, body)
            .await;
    }

    async fn question(&self, id: &str, ask: &str, body: Value) {
        self.question_of("seat-a", id, ask, body).await;
    }

    async fn question_of(&self, seat: &str, id: &str, ask: &str, body: Value) {
        let about = About {
            ask: Some(ask.into()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.question", body).id(id);
        let draft = draft.about(about).from_seat(seat, "implementor");
        let bridge = self.bus.connect("bridge.host-a");
        bridge.publish(draft).await.unwrap();
    }

    /// The hub no longer holds the event `id`.
    fn expired(&self, id: &str) {
        let stored = self.bus.stored().into_iter();
        let mut events = stored.filter(|s| s.subject.starts_with("evt."));
        let event = events.find(|s| s.decode().unwrap().env.id == id);
        self.bus.remove(&event.unwrap().place);
    }

    async fn item(&self, id: &str) -> Option<Value> {
        let name = format!("doc.notifier.item.{id}");
        self.notifier()
            .doc_get(&name)
            .await
            .unwrap()
            .map(|d| d.value)
    }

    /// The item, once it is in `state`, with the channel's last reason (`""` for none).
    async fn settled(&self, id: &str, state: &str, why: &str) -> Value {
        use futures::StreamExt;
        let name = format!("doc.notifier.item.{id}");
        let mut writes = self.notifier().doc_watch(&name).await.unwrap();
        loop {
            let v = writes.next().await.unwrap().unwrap().value;
            let reason = v["failures"][0]["reason"].as_str().unwrap_or_default();
            if v["state"] == state && reason == why {
                return v;
            }
        }
    }

    fn after(&self, seconds: i64) {
        self.clock.advance(Duration::seconds(seconds));
    }

    /// The unit's health check `name`.
    async fn check(&self, name: &str) -> (Level, String) {
        let until = self.bus.connect("operator").clock().now() + Duration::seconds(60);
        let ask = Draft::new("req.notifier.health", json!({}));
        let answer = self.bus.connect("operator").request(ask, until).await;
        let hgl_ai_kit::Answer::Reply(m) = answer.unwrap() else {
            panic!("no answer")
        };
        let (_, reply) = Reply::of(&m.body).unwrap();
        let checks = reply.value.unwrap()["checks"].clone();
        let checks: Vec<hgl_ai_kit::Check> = serde_json::from_value(checks).unwrap();
        let check = checks.into_iter().find(|c| c.name == name).unwrap();
        (check.level, check.detail)
    }
}

/// The `ok` example `name` of a contract, by its path: `<unit>/<contract>`.
fn example(contract: &str, name: &str) -> Value {
    serde_json::from_str(&CONTRACTS[&format!("{contract}.examples/ok/{name}.json")]).unwrap()
}

impl Fleet {
    /// Store `event` as it is, under its kind.
    fn inject(&self, event: &Value) -> hgl_ai_kit::Place {
        let bytes = serde_json::to_vec(event).unwrap();
        self.bus
            .inject(event["env"]["kind"].as_str().unwrap(), bytes)
    }

    /// `event`, whose item is sent, tells nothing when it comes again, also after a restart.
    async fn told_once(&mut self, mut up: Up, event: &Value) {
        let id = event["env"]["id"].as_str().unwrap();
        for restart in [false, true] {
            if restart {
                up.stop().await;
                up = self.start().await;
            }
            let again = self.inject(event);
            let status = up
                .running
                .wait(|s| s.handled.iter().any(|(at, ..)| at.seq == again.seq))
                .await;
            let last = status.handled.last().unwrap();
            assert_eq!((last.1.as_str(), &last.2), (id, &Handled::Done));
            self.check("delivery").await;
            assert!(self.attempts.try_recv().is_err(), "told once");
        }
        let items = self.notifier().doc_keys("doc.notifier.item.").await;
        assert_eq!(items.unwrap(), [format!("doc.notifier.item.{id}")]);
    }
}

fn ask(priority: &str, title: &str) -> Value {
    json!({ "type": "ask", "title": title, "priority": priority, "question": "Which?" })
}

async fn handled(up: &mut Up, id: &str) -> Handled {
    let status = up
        .running
        .wait(|s| s.handled.iter().any(|(_, i, _)| i == id))
        .await;
    let last = status.handled.into_iter().rfind(|(_, i, _)| i == id);
    last.unwrap().2
}

/// Wait until the unit cannot get past the event `id`.
async fn stuck(up: &mut Up, id: &str) {
    let held = |s: &hgl_ai_kit::Status| s.stuck.as_ref().is_some_and(|(i, _)| i == id);
    up.running.wait(held).await;
}

#[tokio::test]
async fn an_escalation_is_sent_at_once() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    fleet
        .decision("route-1", "escalate", "no route for stage review")
        .await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "demo#12 needs a decision: no route for stage review"
    );
    assert_eq!(sent.link, "https://forge.example/o/demo/issues/12");
    let item = fleet.settled("route-1", "sent", "").await;
    assert_eq!(
        item,
        json!({
            "id": "route-1", "title": sent.title, "priority": "urgent", "link": sent.link,
            "source": { "kind": "evt.coordinator.decision", "id": "route-1", "seq": 2 },
            "state": "sent", "channel": "ntfy",
            "created_at": "20261218T000000Z", "sent_at": "20261218T000000Z",
        })
    );
    assert_eq!(fleet.check("delivery").await.0, Level::Ok);
}

#[tokio::test]
async fn a_seat_recovery_is_sent_as_an_urgent_notice() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    fleet
        .decision_with_rule("recovery", "escalate", "seat-recovered", "worker is back")
        .await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "demo#12 seat recovered: worker is back");
    assert_eq!(sent.priority, Priority::Urgent);
    fleet.settled("recovery", "sent", "").await;
}

/// v2's `notification_policy`: what no row makes urgent sends nothing.
#[tokio::test]
async fn the_rules_say_what_is_urgent() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    fleet
        .decision("route-1", "alert", "the queue is long")
        .await;
    fleet
        .question("ask-3", "q-00000003", ask("p3", "Later"))
        .await;
    fleet
        .question("ask-1", "q-00000001", ask("p1", "Pick"))
        .await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: Pick");
    assert_eq!(sent.link, "https://console.example/#thread/q-00000001");
    for quiet in ["route-1", "ask-3"] {
        assert_eq!(handled(&mut up, quiet).await, Handled::Done);
        assert_eq!(fleet.item(quiet).await, None);
    }
    // A changed row counts from the next event.
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [{ "event": "evt.roles.question" }] });
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();
    fleet
        .question("ask-4", "q-00000004", ask("p3", "Now"))
        .await;
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "p3 question: Now"
    );
}

#[tokio::test]
async fn each_urgent_event_says_what_happened() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    let build = "20261218-021501-7f3a01";
    let about = |pr| About {
        repo: Some("demo".into()),
        pr,
        ..About::default()
    };
    let back = json!({ "host": "host-a", "unit": "bridge", "version": commit, "prior": commit,
        "build": build, "prior_build": build, "reason": "health: hub check failed" });
    fleet
        .publish(
            "deploy",
            "evt.deploy.rolled_back",
            "e1",
            About::default(),
            back,
        )
        .await;
    let report = json!({ "what": "end_unrecorded", "text": "the end is not recorded",
        "at": "20261218T000000Z" });
    fleet
        .publish("receiver", "evt.receiver.report", "e2", about(None), report)
        .await;
    let mut merge = json!({ "request": "r1", "by": "operator", "way": "merge",
        "item": { "repo": "demo", "pr": 12, "head": commit }, "reason": "the builder is down",
        "outcome": "done" });
    fleet
        .publish(
            "lander",
            "evt.lander.override",
            "e3",
            about(Some(12)),
            merge.clone(),
        )
        .await;
    merge["outcome"] = json!("refused");
    merge["refusal"] = json!("the head has moved");
    fleet
        .publish(
            "lander",
            "evt.lander.override",
            "e4",
            about(Some(12)),
            merge,
        )
        .await;
    let mut titles = Vec::new();
    for _ in 0..4 {
        titles.push(fleet.attempts.recv().await.unwrap().title);
    }
    assert_eq!(
        titles,
        [
            "bridge a1b2c3d4e5f6 rolled back on host-a: health: hub check failed",
            "landing on demo: the end is not recorded",
            "override lander merge demo#12 done: the builder is down",
            "override lander merge demo#12 refused, the head has moved: the builder is down",
        ]
    );
}

/// The `ok` example `name` of the builder's fault, as the hub has it.
fn fault(name: &str) -> Vec<u8> {
    CONTRACTS[&format!("builder/evt.builder.fault.v1.examples/ok/{name}.json")]
        .clone()
        .into_bytes()
}

/// hgl-ai#4563: one item for a fault, also where the event is stored twice.
#[tokio::test]
async fn a_fault_in_main_is_told_once_with_its_own_title() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    fleet.bus.inject("evt.builder.fault", fault("installed"));
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "demo checks-literals: checks-literals finds 1 fault in main, in units/demo/list.toml, \
         by the installed checks. No change is held up by it. Check whether main or the rule is \
         wrong"
    );
    assert_eq!(sent.link, "https://console.example/");
    fleet.settled("fault-1", "sent", "").await;
    let again = fleet.bus.inject("evt.builder.fault", fault("installed"));
    let status = up
        .running
        .wait(|s| s.handled.iter().any(|(at, ..)| at.seq == again.seq))
        .await;
    let last = status.handled.last().unwrap();
    assert_eq!((last.1.as_str(), &last.2), ("fault-1", &Handled::Done));
    // The next that a channel gets is the next fault, and each has one item.
    fleet.bus.inject("evt.builder.fault", fault("landed-cut"));
    let sent = fleet.attempts.recv().await.unwrap();
    let start = "demo checks-units: checks-units finds 40 faults in main, the first in \
                 units/demo/recipe.toml, by checks 2a0d3c4b5a69 of build ";
    assert!(sent.title.starts_with(start), "{}", sent.title);
    fleet.settled("fault-2", "sent", "").await;
    let items = fleet.notifier().doc_keys("doc.notifier.item.").await;
    assert_eq!(
        items.unwrap(),
        ["doc.notifier.item.fault-1", "doc.notifier.item.fault-2"]
    );
}

#[tokio::test]
async fn a_fault_in_main_without_its_row_sends_nothing() {
    let mut fleet = Fleet::new(&[]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [{ "event": "evt.receiver.report" }] });
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();
    let mut up = fleet.start().await;
    for (name, id) in [("installed", "fault-1"), ("landed-cut", "fault-2")] {
        fleet.bus.inject("evt.builder.fault", fault(name));
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await, None);
    }
    assert!(fleet.attempts.try_recv().is_err());
}

/// The `ok` example `name` of a release run or a sync that stopped.
fn stop(name: &str) -> Value {
    example("release/evt.release.stopped.v1", name)
}

/// hgl-ai#4747: one urgent item for a stop, also where its event is sent again, and one for
/// each of two that differ in their ids alone.
#[tokio::test]
async fn each_stop_of_a_release_is_told_once() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut event = stop("run-stopped");
    fleet.inject(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "hgraph: release stopped: PyPI did not answer until the limit; hgl-ai release again hgraph"
    );
    assert_eq!(sent.priority, Priority::Urgent);
    let first = "01JFX456400000000000000001";
    fleet.settled(first, "sent", "").await;
    let again = fleet.inject(&event);
    let status = up
        .running
        .wait(|s| s.handled.iter().any(|(at, ..)| at.seq == again.seq))
        .await;
    let last = status.handled.last().unwrap();
    assert_eq!((last.1.as_str(), &last.2), (first, &Handled::Done));
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err(), "told once");
    event["env"]["id"] = json!("stop-2");
    fleet.inject(&event);
    assert_eq!(fleet.attempts.recv().await.unwrap(), sent);
    fleet.settled("stop-2", "sent", "").await;
    let items = fleet.notifier().doc_keys("doc.notifier.item.").await;
    assert_eq!(
        items.unwrap(),
        [
            format!("doc.notifier.item.{first}"),
            "doc.notifier.item.stop-2".into()
        ]
    );
}

#[tokio::test]
async fn a_stop_without_its_row_sends_nothing() {
    let mut fleet = Fleet::new(&[]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [{ "event": "evt.builder.fault" }] });
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();
    let mut up = fleet.start().await;
    for name in ["run-stopped", "sync-no-main"] {
        let event = stop(name);
        fleet.inject(&event);
        let id = event["env"]["id"].as_str().unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await, None);
    }
    assert!(fleet.attempts.try_recv().is_err());
}

#[tokio::test]
async fn a_stop_without_a_command_says_what_to_put_right() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    fleet.inject(&stop("run-without-a-version-or-a-command"));
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "hgraph_spec: release stopped: The repository has no label release-blocker."
    );
}

#[tokio::test]
async fn a_long_reason_of_a_stop_is_cut_and_its_command_is_whole() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let mut event = stop("sync-other-tree-after-no-main");
    fleet.inject(&event);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert_eq!(title.chars().count(), 200, "{title}");
    let start = "hgraph: sync stopped: GitHub's main of hgraph is at ";
    assert!(title.starts_with(start), "{title}");
    let end = "…; hgl-ai release sync hgraph";
    assert!(title.ends_with(end), "{title}");
    // Masked, on one line, and a field's name at the end of the reason masks no command.
    let path = ["", "home", "someone", "key"].join("/");
    event["env"]["id"] = json!("stop-2");
    event["body"]["reason"] = json!(format!("It cannot\nread {path} with token:"));
    fleet.inject(&event);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "hgraph: sync stopped: It cannot read [redacted] with token:; hgl-ai release sync hgraph"
    );
}

/// A part of a command is never shown.
#[tokio::test]
async fn a_stop_in_a_short_title_has_its_whole_command_or_none() {
    let head = "hgraph: sync stopped";
    let whole = format!("{head}; hgl-ai release sync hgraph");
    let least = whole.chars().count();
    let some = format!("{head}: GitHub'…; hgl-ai release sync hgraph");
    let without = "hgraph: sync stopped: GitHub's hgraph has no m…".to_owned();
    for (chars, title) in [
        (least + 10, some),
        (least, whole),
        (least - 1, without),
        (20, head.into()),
    ] {
        let mut fleet = Fleet::new(&[]).await;
        let mut settings = settings();
        settings.tuning.title_chars = chars.try_into().unwrap();
        fleet.live = Arc::new(Live::fixed(settings));
        let _up = fleet.start().await;
        fleet.inject(&stop("sync-no-main"));
        assert_eq!(fleet.attempts.recv().await.unwrap().title, title);
    }
}

/// The `ok` example `name` of a release that is out.
fn release(name: &str) -> Value {
    example("release/evt.release.published.v1", name)
}

/// hgl-ai#4341: no row of the rules names a release here.
#[tokio::test]
async fn a_release_without_a_question_is_told_at_once() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    fleet.inject(&release("without-a-question"));
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent,
        Notification {
            title: "hgraph 0.9.42 is out\n\
                    PyPI: hgraph: https://pypi.example/project/hgraph/0.9.42\n\
                    Release page:"
                .into(),
            priority: Priority::Normal,
            link: "https://github.example/hgraph/releases/0.9.42".into(),
            said: None,
        }
    );
    assert_eq!(sent.headline(), "hgraph 0.9.42 is out");
    let item = fleet
        .settled("01JFX450100000000000000001", "sent", "")
        .await;
    assert_eq!(item["title"], sent.title);
}

#[tokio::test]
async fn a_release_names_what_was_let_pass() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    // After the owner's yes, with a check set aside, and no links.
    fleet.inject(&release("at-the-owners-yes"));
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "hgraph 0.9.42 is out\nSet aside, not checked: check-pypi"
    );
    assert_eq!(sent.link, "https://console.example/");
    // By an override, which states no repository and no version.
    fleet.inject(&release("v2-confirmed-by-override"));
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Release 0123456789ab is out\n\
         Let out by an override. Missing: integration on macos-arm64: not run"
    );
}

#[tokio::test]
async fn a_release_shows_headlines_up_to_the_limit_and_counts_the_rest() {
    let mut fleet = Fleet::new(&[]).await;
    let mut settings = settings();
    settings.tuning.release_headlines = 2;
    fleet.live = Arc::new(Live::fixed(settings));
    let _up = fleet.start().await;
    let mut event = release("published");
    fleet.inject(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Release 2026.12.12 is out\nNew:\n- Add the rules unit"
    );
    let entry = event["body"]["manifest"]["entries"][0].clone();
    let entries = ["One", "Two\nlines", "Three", "Four", "Five"].map(|title| {
        let mut entry = entry.clone();
        entry["title"] = json!(title);
        entry
    });
    event["body"]["manifest"]["entries"] = json!(entries);
    event["env"]["id"] = json!("release-2");
    fleet.inject(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Release 2026.12.12 is out\nNew:\n- One\n- Two lines\nand 3 more"
    );
}

#[tokio::test]
async fn running_notifier_applies_and_removes_delivery_overrides() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let rules = fleet.bus.connect("rules");
    let mut release = release("published");
    let entry = release["body"]["manifest"]["entries"][0].clone();
    let mut second = entry.clone();
    second["title"] = json!("Second headline");
    release["body"]["manifest"]["entries"] = json!([entry, second]);

    for (id, section, expected, level) in [
        (
            "live-1",
            json!({ "release_headlines": 1 }),
            "and 1 more",
            Level::Ok,
        ),
        (
            "live-2",
            json!({ "release_headlines": 2 }),
            "- Second headline",
            Level::Ok,
        ),
        (
            "live-3",
            json!({ "release_headlines": 0 }),
            "- Second headline",
            Level::Warn,
        ),
        (
            "live-4",
            json!({ "release_headlines": 1 }),
            "and 1 more",
            Level::Ok,
        ),
        ("live-5", json!({}), "- Second headline", Level::Ok),
    ] {
        let doc = rules.doc_get(RULES).await.unwrap().unwrap();
        let mut value = doc.value;
        value["notifier"] = section;
        rules.doc_update(RULES, value, doc.revision).await.unwrap();
        release["env"]["id"] = json!(id);
        fleet.inject(&release);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        let sent = fleet.attempts.recv().await.unwrap();
        assert!(sent.title.ends_with(expected), "{}", sent.title);
        assert_eq!(fleet.check("operating settings").await.0, level);
    }
    up.stop().await;
}

/// An ntfy server refuses more than 4096 bytes, and the item would be tried for ever.
#[tokio::test]
async fn a_release_with_very_much_to_tell_fits_a_channel() {
    let mut fleet = Fleet::new(&[]).await;
    let mut settings = settings();
    settings.tuning.release_headlines = 20;
    settings.tuning.title_chars = 1000;
    fleet.live = Arc::new(Live::fixed(settings));
    let _up = fleet.start().await;
    let mut event = release("without-a-question");
    let page = event["body"]["links"][0]["url"].clone();
    let commit = event["body"]["fork_commit"].clone();
    // Four bytes for each character: the most that a cut part can have.
    let long = "\u{1f600}".repeat(1000);
    let url = format!("https://pypi.example/{}", "a".repeat(900));
    let entry = json!({ "merge_commit": commit, "title": long });
    let mut links = vec![json!({ "name": "Release page", "url": page })];
    links.extend(vec![json!({ "name": long, "url": url }); 29]);
    let body = &mut event["body"];
    body["missing"] = json!(vec![long.clone(); 30]);
    body["set_aside"] = json!(vec![json!({ "step": "check-pypi", "override": "o1" }); 30]);
    body["manifest"] = json!({ "from_fork_commit": commit, "to_fork_commit": commit,
        "entries": vec![entry; 30] });
    body["links"] = json!(links);
    fleet.inject(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    let bytes = format!("{}\n{}\n", sent.title, sent.link).len();
    assert!(bytes <= 4096, "{bytes}");
    assert_eq!(sent.headline(), "hgraph 0.9.42 is out");
    assert_eq!(json!(sent.link), page);
    assert!(sent.title.ends_with("\nRelease page:"), "{}", sent.title);
    for part in [
        "Missing: ",
        "aside, not checked: check-pypi; ",
        "\n- ",
        "\nand 29 more\n",
    ] {
        assert!(sent.title.contains(part), "{part}: {}", sent.title);
    }
}

/// What is listed is counted beyond ten, and an address is whole or not there.
#[tokio::test]
async fn a_release_counts_what_it_does_not_list() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let mut event = release("without-a-question");
    let steps: Vec<_> = (1..=12).map(|n| format!("step {n}")).collect();
    event["body"]["missing"] = json!(steps);
    let url = format!("https://github.example/{}", "a".repeat(1000));
    event["body"]["links"][0]["url"] = json!(url);
    fleet.inject(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "hgraph 0.9.42 is out\n\
         Let out by an override. Missing: step 1; step 2; step 3; step 4; step 5; step 6; \
         step 7; step 8; step 9; step 10; and 2 more\n\
         Links not shown: 1\n\
         PyPI: hgraph:"
    );
    assert_eq!(sent.link, "https://pypi.example/project/hgraph/0.9.42");
}

/// The first attempt fails, so it is tried again; then neither the event given again nor
/// a restart sends it once more.
#[tokio::test]
async fn a_release_is_tried_again_and_told_once() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let up = fleet.start().await;
    let event = release("without-a-question");
    let id = "01JFX450100000000000000001";
    fleet.inject(&event);
    let first = fleet.attempts.recv().await.unwrap();
    fleet.settled(id, "unsent", "down").await;
    let (level, detail) = fleet.check("delivery").await;
    assert_eq!(level, Level::Warn);
    assert!(
        detail.contains("hgraph 0.9.42 is out (every notification"),
        "{detail}"
    );
    // Its headline alone: health is one line for each check.
    assert!(!detail.contains('\n'), "{detail}");
    fleet.after(30);
    assert_eq!(fleet.attempts.recv().await.unwrap(), first);
    fleet.settled(id, "sent", "").await;
    fleet.told_once(up, &event).await;
}

/// The `ok` example `name` of a standing role's place.
fn place(name: &str) -> Value {
    example("coordinator/evt.coordinator.place.v1", name)
}

/// hgl-ai#7268: no row of the rules names it here, and the event names no task.
#[tokio::test]
async fn a_standing_role_that_moves_waits_or_serves_again_is_told() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let mut full = place("all-full");
    full["body"]["first"]["until"] = json!("20261231T160059Z");
    // The contract's pattern takes it, and it is no time.
    let mut no_time = place("all-full");
    no_time["env"]["id"] = json!("place-waits-architect-3");
    no_time["body"]["wait"] = json!(3);
    no_time["body"]["first"]["until"] = json!("20261399T160000Z");
    let mut unknown = place("all-full");
    unknown["env"]["id"] = json!("place-waits-architect-2");
    unknown["body"]["wait"] = json!(2);
    let first = unknown["body"]["first"].as_object_mut().unwrap();
    first.remove("until").unwrap();
    for (event, title, priority) in [
        (
            place("controller-moved"),
            "controller moved from claude-b (model-a, host-a) to codex-b (model-b, host-b): \
             claude-b: 5h is spent",
            Priority::Normal,
        ),
        (
            full,
            "architect waits. Room first: claude-b (model-a) at 2026-12-31 16:00:59 UTC. It is at \
             codex-b (model-b, host-b): claude-a is at its stop, claude-b and codex-b are spent",
            Priority::High,
        ),
        (
            unknown,
            "architect waits. Room first: claude-b (model-a) at an unknown time. It is at \
             codex-b (model-b, host-b): claude-a is at its stop, claude-b and codex-b are spent",
            Priority::High,
        ),
        (
            no_time,
            "architect waits. Room first: claude-b (model-a) at an unknown time. It is at \
             codex-b (model-b, host-b): claude-a is at its stop, claude-b and codex-b are spent",
            Priority::High,
        ),
        (
            place("room-again"),
            "architect serves again at codex-b (model-b, host-b): codex-b: a new reading has room",
            Priority::Normal,
        ),
    ] {
        fleet.inject(&event);
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.title, title);
        assert_eq!(sent.priority, priority);
        assert_eq!(sent.link, "https://console.example/");
        let id = event["env"]["id"].as_str().unwrap();
        assert_eq!(fleet.settled(id, "sent", "").await["title"], title);
    }
}

#[tokio::test]
async fn a_long_reason_of_a_move_is_cut_and_its_places_are_whole() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let mut event = place("controller-moved");
    event["body"]["reason"] = json!("why ".repeat(50).trim());
    fleet.inject(&event);
    let title = fleet.attempts.recv().await.unwrap().title;
    let places =
        "controller moved from claude-b (model-a, host-a) to codex-b (model-b, host-b): why";
    assert!(title.starts_with(places), "{title}");
    assert!(title.chars().count() == 200 && title.ends_with('…'));
}

/// The longest names that the contract takes: neither a place nor the time is cut.
#[tokio::test]
async fn long_names_leave_the_places_and_the_time_whole() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let seat = "s".repeat(32);
    let names = |c: &str| (c.repeat(32), c.repeat(128), c.repeat(32));
    let [(a, m, h), (b, n, i)] = ["a", "b"].map(names);
    let reason = "why ".repeat(50).trim().to_owned();
    let cut = format!("{}…", &reason[..99]);

    let mut moved = place("controller-moved");
    moved["body"]["seat"] = json!(seat);
    moved["body"]["from"] = json!({ "account": a, "model": m, "host": h });
    moved["body"]["to"] = json!({ "account": b, "model": n, "host": i });
    moved["body"]["reason"] = json!(reason);
    fleet.inject(&moved);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        format!("{seat} moved from {a} ({m}, {h}) to {b} ({n}, {i}): {cut}")
    );

    let mut waits = place("all-full");
    waits["body"]["seat"] = json!(seat);
    waits["body"]["at_place"] = json!({ "account": a, "model": m, "host": h });
    waits["body"]["first"] = json!({ "account": b, "model": n, "until": "20261231T160000Z" });
    waits["body"]["reason"] = json!(reason);
    for (id, when) in [
        ("place-waits-s-1", "2026-12-31 16:00:00 UTC"),
        ("place-waits-s-2", "an unknown time"),
    ] {
        waits["env"]["id"] = json!(id);
        fleet.inject(&waits);
        assert_eq!(
            fleet.attempts.recv().await.unwrap().title,
            format!(
                "{seat} waits. Room first: {b} ({n}) at {when}. It is at {a} ({m}, {h}): {cut}"
            )
        );
        let first = waits["body"]["first"].as_object_mut().unwrap();
        first.remove("until");
    }
}

/// The same event again, also after a restart, is one line.
#[tokio::test]
async fn a_move_given_again_is_told_once() {
    let mut fleet = Fleet::new(&[]).await;
    let up = fleet.start().await;
    let event = place("controller-moved");
    let id = "place-moved-controller-2";
    fleet.inject(&event);
    fleet.attempts.recv().await.unwrap();
    fleet.settled(id, "sent", "").await;
    fleet.told_once(up, &event).await;
}

/// v2's `an_undelivered_p1_is_kept_and_retried` and `disk_notifications_are_kept_until_
/// delivered_and_sent_once`.
#[tokio::test]
async fn an_undelivered_item_is_kept_shown_and_tried_again() {
    let mut fleet = Fleet::new(&[Some("HTTP 500"), Some("HTTP 502")]).await;
    let _up = fleet.start().await;
    fleet.decision("route-1", "escalate", "why").await;
    fleet.attempts.recv().await.unwrap();
    let item = fleet.settled("route-1", "unsent", "HTTP 500").await;
    assert_eq!(
        item["failures"],
        json!([{ "kind": "ntfy", "reason": "HTTP 500" }])
    );
    assert_eq!(item["next_at"], "20261218T000030Z");
    let (level, detail) = fleet.check("delivery").await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("demo#12 needs a decision: why"), "{detail}");
    assert!(detail.contains("HTTP 500"), "{detail}");
    // The health check wakes the sender, and it is not time yet.
    fleet.after(29);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    fleet.after(1);
    fleet.attempts.recv().await.unwrap();
    // The wait doubles.
    let item = fleet.settled("route-1", "unsent", "HTTP 502").await;
    assert_eq!(item["next_at"], "20261218T000130Z");
    fleet.after(60);
    fleet.attempts.recv().await.unwrap();
    let item = fleet.settled("route-1", "sent", "").await;
    assert_eq!(item["sent_at"], "20261218T000130Z");
    assert_eq!(item.get("next_at"), None);
    fleet.after(86_400);
    assert_eq!(fleet.check("delivery").await.0, Level::Ok);
    assert!(fleet.attempts.try_recv().is_err(), "sent once");
}

/// v2's `one_sender_holds_each_status` and `a_delivered_notice_is_not_claimed_again`: an
/// event given again, and a restart, send nothing twice.
#[tokio::test]
async fn an_event_given_again_and_a_restart_send_once() {
    let mut fleet = Fleet::new(&[]).await;
    let up = fleet.start().await;
    // The hub goes away before the event is acknowledged, so the event comes again.
    fleet.bus.cut("ack:EVT/2", 0);
    fleet.decision("route-1", "escalate", "why").await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("route-1", "sent", "").await;
    up.sender.abort();
    up.running.join().await.unwrap_err();
    let mut up = fleet.start().await;
    assert_eq!(handled(&mut up, "route-1").await, Handled::Done);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
}

/// v2's `disk_restoration_retries_injected_read_failures`, by the item itself: what was
/// not delivered is taken back at the start, and goes once the wait is over.
#[tokio::test]
async fn a_restart_takes_back_what_is_not_delivered() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let up = fleet.start().await;
    fleet.decision("route-1", "escalate", "why").await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("route-1", "unsent", "down").await;
    up.stop().await;
    let _up = fleet.start().await;
    let (level, detail) = fleet.check("delivery").await;
    assert_eq!(level, Level::Warn, "{detail}");
    assert!(fleet.attempts.try_recv().is_err(), "it keeps its wait");
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("route-1", "sent", "").await;
}

/// v2's `a_failed_hub_write_leaves_the_status_unhandled` and `deliver_gate_speed_page`'s
/// `accepted`: with no record of it nothing is sent, and what a channel took is not sent
/// again where only its record failed.
#[tokio::test]
async fn a_hub_that_goes_away_loses_and_repeats_nothing() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let name = "doc.notifier.item.route-1";
    fleet.bus.cut(name, 0);
    fleet.decision("route-1", "escalate", "why").await;
    stuck(&mut up, "route-1").await;
    assert!(fleet.attempts.try_recv().is_err());
    // The hub is back; then it fails as the delivery is recorded.
    fleet.bus.cut(name, 1);
    let recording = fleet.bus.gate(&format!("put:{name}"));
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    recording.reached().await;
    recording.open();
    fleet.check("delivery").await;
    assert_eq!(fleet.item("route-1").await.unwrap()["state"], "unsent");
    fleet.after(30);
    fleet.settled("route-1", "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err(), "sent once");
}

/// v2's `p1_retry`: a question no longer open is dropped, and only that one.
#[tokio::test]
async fn a_withdrawn_question_is_not_tried_again() {
    let mut fleet = Fleet::new(&[Some("down"), Some("down")]).await;
    let mut up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000001", ask("p1", "One"))
        .await;
    fleet
        .question("ask-2", "q-00000002", ask("p1", "Two"))
        .await;
    for id in ["ask-1", "ask-2"] {
        fleet.attempts.recv().await.unwrap();
        fleet.settled(id, "unsent", "down").await;
    }
    let gone = json!({ "type": "withdraw", "reason": "superseded" });
    fleet.question("gone-1", "q-00000001", gone).await;
    assert_eq!(handled(&mut up, "gone-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");
    fleet.after(30);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: Two");
    fleet.settled("ask-2", "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());
}

/// The owner unit refuses the withdrawal of a seat that did not ask, so the question is open.
#[tokio::test]
async fn another_seats_withdrawal_drops_nothing() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let mut up = fleet.start().await;
    let ask = ask("p1", "One");
    fleet.question("ask-1", "q-00000001", ask).await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("ask-1", "unsent", "down").await;
    let gone = json!({ "type": "withdraw", "reason": "" });
    let thread = "q-00000001";
    fleet.question_of("seat-b", "gone-1", thread, gone).await;
    assert_eq!(handled(&mut up, "gone-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "unsent");
    fleet.after(30);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: One");
    fleet.settled("ask-1", "sent", "").await;
}

/// The channels were down for longer than the hub keeps an event.
#[tokio::test]
async fn a_question_is_withdrawn_after_its_event_has_expired() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let mut up = fleet.start().await;
    let ask = ask("p1", "One");
    fleet.question("ask-1", "q-00000001", ask).await;
    fleet.attempts.recv().await.unwrap();
    let item = fleet.settled("ask-1", "unsent", "down").await;
    assert_eq!(
        item["asked"],
        json!({ "ask": "q-00000001", "seat": "seat-a" })
    );
    fleet.expired("ask-1");
    let gone = json!({ "type": "withdraw", "reason": "" });
    fleet.question("gone-1", "q-00000001", gone).await;
    assert_eq!(handled(&mut up, "gone-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");
}

/// An item of an earlier version does not say whose question it is. Its event does, and
/// where that has expired too, the withdrawal holds nothing back.
#[tokio::test]
async fn a_withdrawal_reads_the_event_of_an_older_item() {
    for (expired, state) in [(false, "dropped"), (true, "unsent")] {
        let mut fleet = Fleet::new(&[Some("down")]).await;
        let mut up = fleet.start().await;
        let ask = ask("p1", "One");
        fleet.question("ask-1", "q-00000001", ask).await;
        fleet.attempts.recv().await.unwrap();
        fleet.settled("ask-1", "unsent", "down").await;
        let (hub, name) = (fleet.notifier(), "doc.notifier.item.ask-1");
        let mut doc = hub.doc_get(name).await.unwrap().unwrap();
        doc.value.as_object_mut().unwrap().remove("asked").unwrap();
        let written = hub.doc_update(name, doc.value, doc.revision).await;
        written.unwrap();
        if expired {
            fleet.expired("ask-1");
        }
        let gone = json!({ "type": "withdraw", "reason": "" });
        fleet.question("gone-1", "q-00000001", gone).await;
        assert_eq!(handled(&mut up, "gone-1").await, Handled::Done);
        assert_eq!(fleet.item("ask-1").await.unwrap()["state"], state);
    }
}

/// It is withdrawn while a channel has it: the record says what happened.
#[tokio::test]
async fn a_question_taken_as_it_is_withdrawn_is_recorded_as_sent() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let gate = fleet.bus.gate("put:doc.notifier.item.ask-1");
    fleet
        .question("ask-1", "q-00000001", ask("p1", "One"))
        .await;
    fleet.attempts.recv().await.unwrap();
    gate.reached().await;
    let gone = json!({ "type": "withdraw", "reason": "" });
    fleet.question("gone-1", "q-00000001", gone).await;
    assert_eq!(handled(&mut up, "gone-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");
    gate.open();
    fleet.settled("ask-1", "sent", "").await;
}

#[tokio::test]
async fn the_first_start_sends_only_what_is_recent() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.decision("old", "escalate", "long ago").await;
    fleet.after(3601);
    fleet.decision("recent", "escalate", "just now").await;
    let mut up = fleet.start().await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "demo#12 needs a decision: just now");
    assert_eq!(handled(&mut up, "old").await, Handled::Done);
    assert_eq!(fleet.item("old").await, None);
    fleet.settled("recent", "sent", "").await;
    up.stop().await;
    // Only the first start passes anything over: what came while it was down is sent.
    fleet
        .decision("while-down", "escalate", "nobody was there")
        .await;
    fleet.after(86_400);
    let _up = fleet.start().await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "demo#12 needs a decision: nobody was there");
}

#[tokio::test]
async fn an_event_waits_for_rules_that_cannot_be_read() {
    let mut fleet = Fleet::new(&[]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let broken = json!({ "urgent": ["evt.coordinator.decision"] });
    let at = rules.doc_update(RULES, broken, now.revision).await.unwrap();
    let mut up = fleet.start().await;
    fleet.decision("route-1", "escalate", "why").await;
    stuck(&mut up, "route-1").await;
    assert_eq!(fleet.check("urgent").await.0, Level::Warn);
    rules.doc_update(RULES, now.value, at).await.unwrap();
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    let (level, detail) = fleet.check("urgent").await;
    assert_eq!(level, Level::Ok);
    assert!(
        detail.ends_with("not read by this version: evt.builder.done"),
        "{detail}"
    );
}

/// A new item waits for no other, and new channels are tried at once.
#[tokio::test]
async fn a_new_item_goes_ahead_and_new_channels_are_tried_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    let write = |topic: &str| {
        let text = format!(
            "[notifier]\n[[notifier.notify]]\nkind = \"ntfy\"\nurl = \"https://ntfy.example/{topic}\""
        );
        std::fs::write(&path, text).unwrap();
    };
    write("a");
    let mut fleet = Fleet::new(&[Some("down"), Some("down"), Some("down")]).await;
    fleet.live = Arc::new(Live::at(path.clone()));
    let _up = fleet.start().await;
    fleet.decision("route-1", "escalate", "first").await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("route-1", "unsent", "down").await;
    fleet.decision("route-2", "escalate", "second").await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert!(sent.title.ends_with("second"), "{sent:?}");
    fleet.settled("route-2", "unsent", "down").await;
    // Both are due, with one failure each; the third has none.
    let gate = fleet.bus.gate("get:doc.notifier.item.route-1");
    fleet.after(30);
    gate.reached().await;
    fleet.decision("route-3", "escalate", "third").await;
    fleet.settled("route-3", "unsent", "").await;
    gate.open();
    let next = fleet.attempts.recv().await.unwrap();
    assert!(next.title.ends_with("first"), "{next:?}");
    let next = fleet.attempts.recv().await.unwrap();
    assert!(next.title.ends_with("third"), "{next:?}");
    let next = fleet.attempts.recv().await.unwrap();
    assert!(next.title.ends_with("second"), "{next:?}");
    // The first waits for a minute, unless the channels change.
    write("b");
    fleet.check("delivery").await;
    let next = fleet.attempts.recv().await.unwrap();
    assert!(next.title.ends_with("first"), "{next:?}");
}

#[tokio::test]
async fn with_no_channel_an_item_shows_as_not_delivered() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.live = Arc::new(Live::default());
    let hub: Arc<dyn Hub> = Arc::new(fleet.notifier());
    let real = hgl_ai_notifier::sender::channels();
    let (_running, sender) = service::start(hub, fleet.live.clone(), real).await.unwrap();
    let sender = tokio::spawn(sender.run());
    fleet.decision("route-1", "escalate", "why").await;
    let (level, _) = fleet.check("channels").await;
    assert_eq!(level, Level::Warn);
    let item = fleet.settled("route-1", "unsent", "").await;
    assert_eq!(item.get("channel"), None);
    sender.abort();
}

#[tokio::test]
async fn records_that_are_long_over_are_deleted_at_a_start() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let item = |id: &str, state: &str, created: &str| {
        json!({ "id": id, "title": "t", "priority": "urgent", "link": "", "state": state,
            "created_at": created, "next_at": "20270101T000000Z" })
    };
    for (id, state, created) in [
        ("old-sent", "sent", "20261117T235959Z"),
        ("old-dropped", "dropped", "20261117T235959Z"),
        ("old-unsent", "unsent", "20261117T235959Z"),
        ("new-sent", "sent", "20261118T000000Z"),
    ] {
        let name = format!("doc.notifier.item.{id}");
        hub.doc_create(&name, item(id, state, created))
            .await
            .unwrap();
    }
    let _up = fleet.start().await;
    let left = hub.doc_keys("doc.notifier.item.").await.unwrap();
    assert_eq!(
        left,
        ["doc.notifier.item.new-sent", "doc.notifier.item.old-unsent"]
    );
}

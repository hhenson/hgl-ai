// Exercise the unit and each of its neighbours on the kit's hub in memory.
use hgl_ai_coordinator::{Dispatch, Inbox, Kept, Live, NotInMix, Notes, Worker};
use hgl_ai_kit::{
    Ctx, Draft, Handled, Hub, Message, Place, Reply, Service,
    testing::{
        contract,
        hub_process::OwnedDir,
        player::{Fixtures, Player, UnitToml},
    },
};

fn assert_touch_clean(kept: &Kept) {
    let check = kept.touch_check();
    assert_eq!(check.level, hgl_ai_kit::Level::Ok, "{check:?}");
}

/// Post-step helper across all contract tests: every step on `Dispatch`
/// must leave `touch-misses` empty.
#[async_trait::async_trait]
trait CheckedDispatch {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled;
    async fn way(
        &self,
        ctx: &Ctx,
        req: &Message,
        ov: &hgl_ai_kit::way::Override,
    ) -> hgl_ai_kit::way::WayOutcome;
    async fn way_or_later(
        &self,
        ctx: &Ctx,
        req: &Message,
        ov: &hgl_ai_kit::way::Override,
    ) -> Option<hgl_ai_kit::way::WayOutcome>;
    async fn request(&self, ctx: &Ctx, req: &Message) -> Reply;
    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        req: &Message,
        reply: Reply,
    ) -> Result<bool, hgl_ai_kit::HubError>;
    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check>;
}

#[async_trait::async_trait]
impl CheckedDispatch for Dispatch {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        let outcome = hgl_ai_kit::Unit::handle(self, ctx, m).await;
        assert_touch_clean(&self.kept);
        outcome
    }

    async fn way(
        &self,
        ctx: &Ctx,
        req: &Message,
        ov: &hgl_ai_kit::way::Override,
    ) -> hgl_ai_kit::way::WayOutcome {
        let outcome = hgl_ai_kit::Unit::way(self, ctx, req, ov).await;
        assert_touch_clean(&self.kept);
        outcome
    }

    async fn way_or_later(
        &self,
        ctx: &Ctx,
        req: &Message,
        ov: &hgl_ai_kit::way::Override,
    ) -> Option<hgl_ai_kit::way::WayOutcome> {
        let outcome = hgl_ai_kit::Unit::way_or_later(self, ctx, req, ov).await;
        assert_touch_clean(&self.kept);
        outcome
    }

    async fn request(&self, ctx: &Ctx, req: &Message) -> Reply {
        let outcome = hgl_ai_kit::Unit::request(self, ctx, req).await;
        assert_touch_clean(&self.kept);
        outcome
    }

    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        req: &Message,
        reply: Reply,
    ) -> Result<bool, hgl_ai_kit::HubError> {
        let outcome = hgl_ai_kit::Unit::answer_or_later(self, ctx, req, reply).await;
        assert_touch_clean(&self.kept);
        outcome
    }

    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        hgl_ai_kit::Unit::checks(self, ctx).await
    }
}
use row::POOL;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

// Cargo runs a test in its package's directory, and pack.sh keeps the same
// layout. A path fixed at build time would read the checkout instead.
const CONTRACTS: &str = "../../contracts";

fn manifest() -> PathBuf {
    "unit.toml".into()
}
fn contracts() -> Vec<PathBuf> {
    let root = Path::new(CONTRACTS);
    [
        "common",
        "lander",
        "coordinator",
        "forge",
        "bridge",
        "state",
        "usage",
        "rules",
        "roles",
        "builder",
        "tester",
        "owner",
        "scheduler",
    ]
    .map(|name| root.join(name))
    .into()
}
fn example(path: &str) -> Value {
    let path = Path::new(CONTRACTS).join(path);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

static LABELLED: LazyLock<Value> =
    LazyLock::new(|| example("forge/evt.forge.issue.v1.examples/ok/labelled.json"));
static UNIT: LazyLock<UnitToml> = LazyLock::new(|| UnitToml::load(&manifest()).unwrap());
static FIXTURES: LazyLock<Fixtures> = LazyLock::new(fixed_fixtures);

fn fixed_fixtures() -> Fixtures {
    let mut ready = example("state/doc.state.task.v1.examples/ok/ready.json");
    ready["issue"] = LABELLED["body"]["number"].clone();
    let mut rules = example("rules/doc.rules.v2.examples/ok/v3-mix-with-model-families.json");
    rules["mix"][0]["class"] = json!("complex");
    let mut f = Fixtures::new()
        .doc("doc.state.task.v1", "ready", ready)
        .doc("doc.rules.v2", "rules", rules.clone())
        .doc(
            "doc.bridge.seat.v2",
            "control.designer",
            example("bridge/doc.bridge.seat.v2.examples/ok/control-seat.json"),
        )
        // The same document: without one, the player writes each v3 example.
        .doc(
            "doc.bridge.seat.v3",
            "control.designer",
            example("bridge/doc.bridge.seat.v3.examples/ok/control-seat.json"),
        )
        .reply("req.bridge.bind.v1", Reply::done())
        .reply("req.lander.land.v1", Reply::accepted())
        .doc(
            "doc.lander.queue.v1",
            "other-repo",
            example("lander/doc.lander.queue.v1.examples/ok/empty.json"),
        );
    let usage_example =
        example("usage/doc.usage.account.v1.examples/ok/v3-login-under-a-second-user.json");
    for (i, (name, a)) in rules["accounts"].as_object().unwrap().iter().enumerate() {
        let mut usage = usage_example.clone();
        usage["login"] = json!(name);
        usage["account"] = json!(format!("{i:012x}"));
        for field in ["host", "runtime", "user"] {
            usage[field] = a[field].clone();
        }
        let key = format!("{}.{i:012x}", a["runtime"].as_str().unwrap());
        f = f.doc("doc.usage.account.v1", &key, usage);
    }
    f
}

fn fixtures(player: &mut Player) {
    player.fixtures = (*FIXTURES).clone();
}

const IMPL_INBOX: &str = "note.worker.impl.hgl-ai.2385";

struct CutDelivery;
#[async_trait::async_trait]
impl Notes for CutDelivery {
    async fn send(
        &self,
        hub: &dyn Hub,
        seat: &hgl_ai_kit::Seat,
        note: Draft,
    ) -> anyhow::Result<u64> {
        let step = note.about.as_ref().unwrap().step.as_ref().unwrap();
        let decision = hub.fetch(step).await?.unwrap();
        if note.kind == "note.assign" || note.kind == "note.review" {
            assert_eq!(decision.body["binding"]["worker"], json!(seat));
        }
        Err(hgl_ai_kit::HubError::Unreachable {
            url: "memory".into(),
            reason: "inbox unavailable".into(),
        }
        .into())
    }
}

fn dispatch() -> Dispatch {
    Dispatch {
        notes: Arc::new(Inbox),
        landing: serde_json::from_value(example(
            "lander/file.lander.landing.v1.examples/ok/tiers-and-bar.json",
        ))
        .unwrap(),
        bind_seconds: 30,
        tuning: Default::default(),
        kept: Default::default(),
    }
}

#[tokio::test]
async fn service_plays_examples() {
    play_examples(&contracts()).await.assert_clean();
}

/// The public contracts lack this bad Ready until they can take it (#2958).
#[tokio::test]
async fn service_refuses_the_example_of_an_empty_ready_branch() {
    refuses_ready("first-issue-branch", "empty-branch", |body| {
        body["branch"] = json!("");
    })
    .await;
}

/// The public contracts lack this one too (#7232).
#[tokio::test]
async fn service_refuses_the_example_of_a_tested_run_without_its_build() {
    refuses_ready("names-its-run", "tested-without-build", |body| {
        body["tested"].as_object_mut().unwrap().remove("build");
    })
    .await;
}

/// Play the contracts with one more bad Ready, which is this good one but for the edit.
async fn refuses_ready(good: &str, name: &str, edit: impl FnOnce(&mut Value)) {
    let dir = OwnedDir::new("coordinator-contracts").unwrap();
    copy_dir(Path::new(CONTRACTS), dir.path());
    let mut bad = example(&format!("roles/evt.roles.ready.v1.examples/ok/{good}.json"));
    // The player keeps a bad event's id, and an example of evt.forge.refused.v1
    // names the good Ready's. That one must not find this.
    bad["env"]["id"] = json!(format!("ready-{name}"));
    edit(&mut bad["body"]);
    let file = format!("roles/evt.roles.ready.v1.examples/bad/{name}.json");
    let file = dir.path().join(file);
    std::fs::write(&file, bad.to_string()).unwrap();
    let roots: Vec<_> = contracts()
        .iter()
        .map(|root| dir.path().join(root.file_name().unwrap()))
        .collect();
    let report = play_examples(&roots).await;
    report.assert_clean();
    assert!(report.played.contains(&file.display().to_string()));
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let from = entry.unwrap().path();
        let to = to.join(from.file_name().unwrap());
        if from.is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

async fn play_examples(roots: &[PathBuf]) -> contract::Report {
    let kept = Kept::default();
    let seen = kept.clone();
    let mut report = contract::service_with(roots, &manifest(), fixtures, move |hub| {
        let d = Dispatch {
            kept: seen.clone(),
            ..dispatch()
        };
        async move {
            let now = hub.clock().now();
            d.start(
                Service::new("coordinator", env!("CARGO_PKG_VERSION"), hub)
                    .boot(now, None)
                    .started(now),
            )
            .await
        }
    })
    .await;
    assert_touch_clean(&kept);
    // The good request answers an escalation that no example makes, so this one
    // refusal is right. review/routing/one_more.rs plays the request in full.
    let good = "req.coordinator.again.v1.examples/ok/controller.json: ";
    let all = report.findings.len();
    report
        .findings
        .retain(|f| !(f.contains(good) && f.contains("there is no escalation")));
    assert_eq!(all - report.findings.len(), 1, "{:?}", report.findings);
    // The rules of the examples have no architect. place.rs plays the request in full.
    let good = "req.coordinator.move.v1.examples/ok/architect.json: ";
    let all = report.findings.len();
    report
        .findings
        .retain(|f| !(f.contains(good) && f.contains("there is no standing role architect")));
    assert_eq!(all - report.findings.len(), 1, "{:?}", report.findings);
    // Nor does an example prove whose pull request the good requests for the
    // review of a landed head name. review/routing/landed.rs plays those in full.
    let good = "req.coordinator.review.v1.examples/ok/";
    let right = [
        "are not known: it is proved to be of no task yet",
        "not read yet",
    ];
    let all = report.findings.len();
    report
        .findings
        .retain(|f| !(f.contains(good) && right.iter().any(|why| f.contains(why))));
    assert_eq!(all - report.findings.len(), 3, "{:?}", report.findings);
    report
}

/// The bridge's document for the implementor of the labelled issue.
const IMPL_DOC: &str = "doc.bridge.seat.worker.impl.hgl-ai.2385";

async fn setup() -> (Player, UnitToml, Ctx, Message) {
    let mut p = Player::new(&contracts()).unwrap();
    let unit = (*UNIT).clone();
    p.limit_reads(&unit);
    p.hub.reads("coordinator", &["note.>".into()]);
    fixtures(&mut p);
    assert_eq!(p.supply_docs(&unit).await, Vec::<String>::new());
    let ctx = Ctx {
        hub: p.connect("coordinator"),
        unit: "coordinator".into(),
    };
    let message = Message::decode(
        &serde_json::to_vec(&*LABELLED).unwrap(),
        Place::new("EVT", 1),
    )
    .unwrap();
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"] = json!({"place":message.place.seq,"id":message.env.id});
    })
    .await;
    (p, unit, ctx, message)
}

#[tokio::test]
async fn issue_opened_checks_the_optional_title_in_utf8_bytes() {
    let (p, _, ctx, mut m) = setup().await;
    let d = dispatch();
    m.body = json!({"kind":"issue-opened","number":m.body["number"]});
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);

    let limit = "é".repeat(512);
    m.body["title"] = json!(limit);
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    for title in [json!(format!("{limit}x")), json!(""), Value::Null] {
        m.body["title"] = title;
        assert!(matches!(d.handle(&ctx, &m).await, Handled::Refused(_)));
    }
    assert!(p.hub.sent_calls().is_empty());
}

#[tokio::test]
async fn replay_after_exact_write_keeps_the_last_slot_without_a_tree() {
    for (point, after) in [("evt.coordinator.decision", 0), (IMPL_INBOX, 0), (POOL, 1)] {
        let (mut p, unit, ctx, m) = setup().await;
        let answering = p.answer_requests(&unit).await;
        let mut d = dispatch();
        if point == IMPL_INBOX {
            d.notes = Arc::new(CutDelivery);
        } else {
            p.hub.cut(point, after);
        }
        let first = d.handle(&ctx, &m).await;
        assert!(
            matches!(first, Handled::Stuck(_)),
            "{point} {first:?} {:?}",
            p.hub.sent_calls()
        );
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let messages: Vec<_> = p.hub.stored().iter().map(|s| s.decode().unwrap()).collect();
        let kinds: Vec<_> = messages.iter().map(|m| m.env.kind.as_str()).collect();
        let decision = messages
            .iter()
            .find(|m| m.env.kind == "evt.coordinator.decision")
            .unwrap();
        let step = &decision.env.id;
        assert_eq!(
            kinds
                .iter()
                .filter(|k| **k == "evt.coordinator.decision")
                .count(),
            1
        );
        assert_eq!(kinds.iter().filter(|k| **k == "note.assign").count(), 1);
        // Count calls before MemoryHub's duplicate suppression.
        assert_eq!(
            p.hub
                .sent_calls()
                .iter()
                .filter(|(subject, _)| *subject == IMPL_INBOX)
                .count(),
            1
        );
        assert_eq!(kinds.first(), Some(&"req.bridge.bind"));
        assert_eq!(kinds.last(), Some(&"note.assign"));
        assert_eq!(
            messages
                .last()
                .unwrap()
                .env
                .about
                .as_ref()
                .unwrap()
                .step
                .as_ref(),
            Some(step)
        );
        for bind in messages.iter().filter(|m| m.env.kind == "req.bridge.bind") {
            assert_eq!(bind.body["step"], *step);
            for k in ["worker", "host", "account", "model", "number"] {
                assert_eq!(bind.body[k], decision.body["binding"][k]);
            }
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

async fn revise(p: &Player, unit: &str, key: &str, edit: impl FnOnce(&mut Value)) {
    let h = p.connect(unit);
    let mut d = h.doc_get(key).await.unwrap().unwrap();
    edit(&mut d.value);
    h.doc_update(key, d.value, d.revision).await.unwrap();
}

/// A bridge's reading of the login `name` on its host.
fn read_login(seq: u64, host: &str, name: &str, signed_in: bool) -> Message {
    let file = if signed_in { "claude" } else { "not-signed-in" };
    let mut e = example(&format!(
        "bridge/evt.bridge.account.v1.examples/ok/{file}.json"
    ));
    e["env"]["sender"] = json!(format!("bridge.{host}"));
    e["env"]["id"] = json!(format!("login-{seq}"));
    e["body"]["login"] = json!(name);
    if signed_in {
        e["body"]["host"] = json!(host);
    }
    let bytes = serde_json::to_vec(&e).unwrap();
    Message::decode(&bytes, Place::new("EVT", seq)).unwrap()
}

fn inject(p: &Player, m: &mut Message) {
    m.place = p.hub.inject(&m.env.kind, m.encode());
}

async fn fold(p: &Player, through: &Message) {
    revise(p, "state", "doc.state.task.ready", |r| {
        r["folded"] = json!({"place":through.place.seq,"id":through.env.id});
    })
    .await;
}

async fn timeline(p: &Player, events: &[&Message]) {
    timeline_part(p, events, 1, 1).await;
}

async fn timeline_part(p: &Player, events: &[&Message], part: usize, parts: usize) {
    let last = events.last().unwrap();
    let rows: Vec<_> = events
        .iter()
        .map(|m| {
            json!({
                "place":m.place.seq,"id":m.env.id,"kind":m.env.kind,"sender":m.env.sender,
                "at":"20261219T090000Z","state":"QUEUED"
            })
        })
        .collect();
    let mut doc = example("state/doc.state.timeline.v1.examples/ok/assigned-and-coding.json");
    doc["issue"] = events[0].body["number"].clone();
    doc["rows"] = json!(rows);
    doc["folded"] = json!({"place":last.place.seq,"id":last.env.id});
    let mut key = format!("doc.state.timeline.hgl-ai.{}", doc["issue"]);
    if part == 1 {
        doc["parts"] = json!(parts);
    } else {
        doc.as_object_mut().unwrap().remove("parts");
        doc["part"] = json!(part);
        key.push_str(&format!(".{part}"));
    }
    p.connect("state").doc_create(&key, doc).await.unwrap();
}

#[tokio::test]
async fn no_independent_final_review_parks_the_task_and_names_the_reason() {
    let (mut p, unit, ctx, m) = setup().await;
    let d = dispatch();
    revise(&p, "rules", "doc.rules.rules", |r| {
        for row in r["models"].as_object_mut().unwrap().values_mut() {
            row["family"] = json!("only");
        }
    })
    .await;
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let stored = p.hub.stored();
    assert_eq!(stored.len(), 1);
    let decision = stored[0].decode().unwrap();
    assert_eq!(decision.body["action"], "park");
    let why = decision.body["reason"].as_str().unwrap();
    assert!(
        why.contains("review-final") && why.contains("only"),
        "{why}"
    );
    assert_eq!(decision.body["for"], "family");
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

async fn next_task(p: &Player, m: &Message) -> Message {
    let mut second = m.clone();
    second.place.seq = 2;
    second.env.id.push('x');
    second.body["number"] = json!(1234);
    revise(p, "state", "doc.state.task.ready", |r| {
        r["folded"] = json!({"place":2,"id":second.env.id});
        r["issue"] = second.body["number"].clone();
    })
    .await;
    second
}

#[tokio::test]
async fn a_refused_bind_releases_the_last_slot_without_a_decision_or_note() {
    let (mut p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("turn running"));
    let answering = p.answer_requests(&unit).await;
    assert_eq!(
        dispatch().handle(&ctx, &m).await,
        Handled::Refused("turn running".into())
    );
    // Redelivery after the rollback cannot revive the refused step.
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(p.hub.stored().len(), 1);
    assert_eq!(p.hub.stored()[0].subject, "req.bridge.bind");
    assert!(answering.findings().is_empty());
    drop(answering);

    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    let second = next_task(&p, &m).await;
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    let last = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(last.env.kind, "note.assign");
    assert_eq!(
        last.env.about.unwrap().issue,
        second.body["number"].as_u64()
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unanswered_bind_reserves_room_and_retries_the_same_step_with_a_fresh_id() {
    let (p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    let d = dispatch();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| h.stored().iter().any(|s| s.subject == "req.bridge.bind"))
            .await;
        let request = p.hub.stored()[0].decode().unwrap();
        p.clock.set(request.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    assert_eq!(p.hub.stored().len(), 1);

    let answering = p.answer_requests(&unit).await;
    let second = next_task(&p, &m).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    let parked = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(parked.body["action"], "park");
    assert!(
        parked.body["reason"]
            .as_str()
            .unwrap()
            .contains("tasks in hand")
    );
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let log = p.hub.stored();
    let binds: Vec<_> = log
        .iter()
        .filter(|s| s.subject == "req.bridge.bind")
        .map(|s| s.decode().unwrap())
        .collect();
    assert_eq!(binds.len(), 2);
    assert_ne!(binds[0].env.id, binds[1].env.id);
    assert_eq!(binds[0].body, binds[1].body);
    let note = log.last().unwrap().decode().unwrap();
    assert_eq!(note.env.kind, "note.assign");
    assert_eq!(
        note.env.about.unwrap().step.as_deref(),
        binds[0].body["step"].as_str()
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_late_refusal_cannot_release_an_inflight_binding_without_a_fence() {
    for void_wins in [false, true] {
        let (p, _, ctx, m) = setup().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(1)
        })
        .await;
        let d = dispatch();
        let bridge = p.connect("bridge.host-a");
        let key = IMPL_DOC;
        let (outcome, request) = tokio::join!(d.handle(&ctx, &m), async {
            p.hub.until(|h| !h.stored().is_empty()).await;
            let req = p.hub.stored()[0].decode().unwrap();
            p.clock.set(req.env.until.unwrap());
            req
        });
        assert_eq!(outcome, Handled::Done);
        let mut binding = request.body.clone();
        let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
        let seat =
            json!({"seat":worker,"bindings":[],"repo":worker["repo"],"issue":worker["issue"]});
        let rev = bridge.doc_create(key, seat.clone()).await.unwrap();
        let mut written = seat.clone();
        written["bindings"] = json!([binding]);
        let gate = p.hub.gate(&format!("put:{key}"));
        let second = next_task(&p, &m).await;
        let (write, ()) = tokio::join!(bridge.doc_update(key, written, rev), async {
            gate.reached().await;
            let (retry, ()) = tokio::join!(d.handle(&ctx, &m), async {
                answer_bind(&p, 1, Reply::refused("late")).await;
                p.hub.until(|h| h.stored().len() >= 3).await;
                let fence = p.hub.stored()[2].decode().unwrap();
                assert_eq!(fence.body["void"], true);
                for field in ["step", "worker", "host", "number"] {
                    assert_eq!(fence.body[field], request.body[field]);
                }
                assert!(fence.body.get("account").is_none() && fence.body.get("model").is_none());
                if void_wins {
                    let mut fenced = seat.clone();
                    fenced["voided"] = json!([binding["number"]]);
                    bridge.doc_update(key, fenced, rev).await.unwrap();
                    answer_bind(&p, 2, Reply::done()).await;
                } else {
                    answer_bind(&p, 2, Reply::refused("late")).await;
                }
            });
            if void_wins {
                assert!(matches!(retry, Handled::Refused(_)));
                let (admitted, ()) =
                    tokio::join!(d.handle(&ctx, &second), answer_bind(&p, 3, Reply::done()));
                assert_eq!(admitted, Handled::Done);
            } else {
                assert!(matches!(retry, Handled::Stuck(_)));
                assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
                let parked = p.hub.stored()[3].decode().unwrap();
                assert_eq!(parked.body["action"], "park");
                assert!(
                    parked.body["reason"]
                        .as_str()
                        .unwrap()
                        .contains("tasks in hand")
                );
            }
            gate.open();
        });
        if void_wins {
            assert!(matches!(write, Err(hgl_ai_kit::HubError::Conflict { .. })));
        } else {
            write.unwrap();
            let (recovered, ()) = tokio::join!(
                d.handle(&ctx, &m),
                answer_bind(&p, 4, Reply::refused("late"))
            );
            assert_eq!(recovered, Handled::Done);
        }
        let log = p.hub.stored();
        let note = log.last().unwrap().decode().unwrap();
        assert_eq!(note.env.kind, "note.assign");
        let assigned = if void_wins { &second } else { &m };
        assert_eq!(
            note.env.about.unwrap().issue,
            assigned.body["number"].as_u64()
        );
    }
}

fn bind_requests(p: &Player) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.env.kind == "req.bridge.bind").collect()
}

/// Handle the event while this host's bridge gives no answer. A bind on any
/// other host is done.
async fn with_silence(d: Dispatch, p: &Player, ctx: &Ctx, m: &Message, silent: &str) -> Handled {
    in_silence(p, silent, d.handle(ctx, m)).await
}

/// Do this while the bridge of the `silent` host answers no bind.
async fn in_silence<T>(p: &Player, silent: &str, work: impl Future<Output = T>) -> T {
    let mut n = bind_requests(p).len();
    let answers = async {
        loop {
            p.hub.until(|_| bind_requests(p).len() > n).await;
            let bind = bind_requests(p)[n].clone();
            n += 1;
            if bind.body["host"] == silent {
                p.clock.set(bind.env.until.unwrap());
                continue;
            }
            let bridge = format!("bridge.{}", bind.body["host"].as_str().unwrap());
            let reply = Reply::done().body(&bind.env.id);
            p.connect(&bridge).answer(&bind, reply).await.unwrap();
        }
    };
    tokio::select! {
        outcome = work => outcome,
        _ = answers => unreachable!(),
    }
}

/// The wakes of binds with no answer, once the watch has published this many.
async fn binds_due(p: &Player, ctx: &Ctx, n: usize) -> Vec<Message> {
    let due = || {
        let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        sent.filter(|m| m.body["rule"] == "bind-again")
            .collect::<Vec<_>>()
    };
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    p.hub.until(|_| due().len() >= n).await;
    watch.abort();
    due()
}

async fn open_binds(ctx: &Ctx) -> (hgl_ai_kit::Level, String) {
    let checks = dispatch().checks(ctx).await;
    let check = checks.into_iter().find(|c| c.name == "open-binds").unwrap();
    (check.level, check.detail)
}

async fn answer_bind(p: &Player, index: usize, reply: Reply) {
    p.hub.until(|h| h.stored().len() > index).await;
    let req = p.hub.stored()[index].decode().unwrap();
    assert_eq!(req.env.kind, "req.bridge.bind");
    p.connect("bridge.host-a")
        .answer(&req, reply.body(&req.env.id))
        .await
        .unwrap();
}

#[tokio::test]
async fn pending_holder_is_exempt_from_rotation_on_resend_and_recheck() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    p.hub.cut("evt.coordinator.decision", 0);
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    revise(&p, "rules", "doc.rules.rules", |r| r["mix"] = json!([])).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let calls = p.hub.sent_calls();
    assert_eq!(calls[0].0, "req.bridge.bind");
    assert_eq!(calls[1].0, "req.bridge.bind");
    assert_ne!(calls[0].1, calls[1].1);
    assert_eq!(calls[2].0, "evt.coordinator.decision");
    assert_eq!(calls[3].0, IMPL_INBOX.to_owned());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_delayed_picture_cannot_free_the_last_slot() {
    let (p, unit, ctx, mut m) = setup().await;
    inject(&p, &mut m);
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    // State has the task, but not its label yet.
    let mut doc = late_state::unwritten(&p, &m).await;
    let folded = std::mem::replace(&mut doc["folded"], json!({"place":0,"id":"opened"}));
    late_state::written(&p, doc).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert!(p.hub.sent_calls().is_empty());
    revise(&p, "state", "doc.state.task.hgl-ai.2385", |r| {
        r["folded"] = folded;
    })
    .await;
    let wake = late_state::woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    let second = next_task(&p, &m).await;
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    let last = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(last.body["action"], "park");
    assert!(
        last.body["reason"]
            .as_str()
            .unwrap()
            .contains("tasks in hand")
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unskipped_label_is_ordered_only_against_labels_for_its_task() {
    let (p, unit, ctx, mut m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    inject(&p, &mut m);
    let doc = late_state::unwritten(&p, &m).await;
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let mut close = m.clone();
    close.place.seq = 2;
    close.env.id.push('x');
    close.body = json!({"kind":"issue-closed","number":1234,"closed_at":"2026-12-18T10:00:00Z"});
    assert_eq!(d.handle(&ctx, &close).await, Handled::Done);
    late_state::written(&p, doc).await;
    let wake = late_state::woken(&p, &ctx).await;
    assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );

    let mut ambiguous = m.clone();
    ambiguous.place.seq = 30;
    ambiguous.env.id.push('y');
    ambiguous.body["names"] = json!(["complexity:complex", "complexity:simple", "risk:ordinary"]);
    assert_eq!(d.handle(&ctx, &ambiguous).await, Handled::Done);
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let row = row::saved(&ctx).await;
    assert_eq!(row["task"]["issue"], m.body["number"]);
    assert_eq!(row["work"]["class"], "complex");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_started_task_keeps_its_class_during_label_edits_without_parking_again() {
    for visible in [false, true] {
        let (p, unit, ctx, m) = setup().await;
        // Room for the control seat and both implementors.
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["accounts"]["claude-a"]["models"]["claude-opus-5-5"]["workers"] = json!(3);
        })
        .await;
        let answering = p.answer_requests(&unit).await;
        let d = dispatch();
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        let bind = p.hub.stored()[0].decode().unwrap().body;
        if visible {
            p.connect("bridge.host-a")
                .doc_create(
                    IMPL_DOC,
                    json!({
                        "seat":bind["worker"],"repo":bind["worker"]["repo"],
                        "issue":bind["worker"]["issue"],"bindings":[bind]
                    }),
                )
                .await
                .unwrap();
        }
        let mut edit = m.clone();
        edit.place.seq = 2;
        edit.env.id.push('r');
        fold(&p, &edit).await;
        assert_eq!(d.handle(&ctx, &edit).await, Handled::Done);
        assert_eq!(p.hub.stored().len(), 3);
        edit.place.seq = 3;
        edit.env.id.push('s');
        edit.body["names"] = json!(["ready", "complexity:complex"]);
        fold(&p, &edit).await;
        assert_eq!(d.handle(&ctx, &edit).await, Handled::Done);
        let mut second = next_task(&p, &m).await;
        second.place.seq = 4;
        fold(&p, &second).await;
        assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
        let note = p.hub.stored().pop().unwrap().decode().unwrap();
        assert_eq!(note.env.kind, "note.assign", "{}", note.body);
        assert_eq!(
            note.env.about.unwrap().issue,
            second.body["number"].as_u64()
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_unstarted_task_drops_its_incomplete_class() {
    let (p, _, ctx, mut m) = setup().await;
    revise(&p, "state", "doc.state.task.ready", |r| {
        r.as_object_mut().unwrap().remove("queue");
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    m.place.seq += 1;
    m.env.id.push('s');
    m.body["names"] = json!(["ready"]);
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let row = row::saved(&ctx).await;
    assert!(row["work"]["class"].is_null());
    assert!(p.hub.stored().is_empty());
}

#[tokio::test]
async fn taskless_turns_and_completions_need_no_about() {
    let (p, _, ctx, _) = setup().await;
    let mut turn = example("bridge/evt.bridge.turn.v2.examples/ok/started.json");
    turn["body"] = example("bridge/doc.bridge.seat.v2.examples/ok/control-distil-end.json")["turns"][0]["body"].clone();
    turn["env"]["role"] = json!("architect");
    turn["env"]["seat"] = json!("architect");
    let done = example("roles/evt.roles.done.v2.examples/ok/triaged.json");
    for (i, mut event) in [turn, done].into_iter().enumerate() {
        event["env"].as_object_mut().unwrap().remove("about");
        let m = Message::decode(
            &serde_json::to_vec(&event).unwrap(),
            Place::new("EVT", i as u64 + 1),
        )
        .unwrap();
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    assert!(p.hub.stored().is_empty());
}

#[tokio::test]
async fn a_later_queue_cannot_start_an_earlier_class() {
    let (p, unit, ctx, mut ready) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let mut earlier = ready.clone();
    earlier.env.id.push('x');
    earlier.body["names"] = json!(["complexity:simple", "risk:ordinary"]);
    inject(&p, &mut earlier);
    inject(&p, &mut ready);
    fold(&p, &ready).await;
    timeline(&p, &[&earlier, &ready]).await;
    // Even a simple offer would have room.
    revise(&p, "rules", "doc.rules.rules", |r| {
        let mut simple = r["mix"][0].clone();
        simple["class"] = json!("simple");
        r["mix"].as_array_mut().unwrap().push(simple);
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &earlier).await, Handled::Done);
    assert!(p.hub.sent_calls().is_empty());
    assert_eq!(dispatch().handle(&ctx, &ready).await, Handled::Done);
    let note = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(note.body["class"], "complex");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_overtaken_label_waits_for_the_timeline_then_survives_an_edit() {
    let (p, unit, ctx, mut m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    inject(&p, &mut m);
    let edit = example("forge/evt.forge.issue.v1.examples/ok/edited.json");
    let mut edit =
        Message::decode(&serde_json::to_vec(&edit).unwrap(), Place::new("EVT", 2)).unwrap();
    inject(&p, &mut edit);
    fold(&p, &edit).await;
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    assert!(p.hub.sent_calls().is_empty());
    timeline(&p, &[&m, &edit]).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_state_slot_counts_for_the_repository_only() {
    let (p, unit, ctx, mut m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    // Keep the player's example PR out of this repository.
    for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
        revise(&p, "state", &key, |r| r["repo"] = json!("other")).await;
    }
    let assigned = example("state/doc.state.task.v1.examples/ok/assigned.json");
    p.connect("state")
        .doc_create("doc.state.task.assigned", assigned)
        .await
        .unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1);
        r["fleet"] = json!({"open_prs":{"hgl-ai":1}});
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let decision = p.hub.stored()[0].decode().unwrap();
    assert!(
        decision.body["reason"]
            .as_str()
            .unwrap()
            .contains("cap reached")
    );
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"]["open_prs"]["hgl-ai"] = json!(2)
    })
    .await;
    m.place.seq += 1;
    m.env.id.push('x');
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"] = json!({"place":m.place.seq,"id":m.env.id});
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_pull_links_an_existing_slot_even_before_the_task_lists_the_pull() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
        revise(&p, "state", &key, |r| r["repo"] = json!("other")).await;
    }
    let assigned = example("state/doc.state.task.v1.examples/ok/assigned.json");
    let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
    pr["task"]["issue"] = assigned["issue"].clone();
    let state = p.connect("state");
    state
        .doc_create("doc.state.task.assigned", assigned)
        .await
        .unwrap();
    state.doc_create("doc.state.pr.linked", pr).await.unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"] = json!({"open_prs":{"hgl-ai":2}});
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let note = p.hub.stored().pop().unwrap().decode().unwrap();
    assert_eq!(note.env.kind, "note.assign", "{}", note.body);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_late_retry_refusal_cannot_undo_an_existing_bind() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    p.hub.cut("evt.coordinator.decision", 0);
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    assert!(answering.findings().is_empty());
    drop(answering);

    let request = p.hub.stored()[0].decode().unwrap();
    let mut binding = request.body;
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let seat = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],
        "bindings":[binding]});
    p.connect("bridge.host-a")
        .doc_create(IMPL_DOC, seat)
        .await
        .unwrap();
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("late"));
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let log = p.hub.stored();
    assert_eq!(log.len(), 4);
    assert_eq!(log[1].subject, "req.bridge.bind");
    assert_eq!(log[2].decode().unwrap().env.id, binding["step"]);
    assert_eq!(log[3].decode().unwrap().env.kind, "note.assign");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_fenced_binding_ends_the_retry_without_another_void() {
    for (fence, rules_refusal) in [
        ("cleared", false),
        ("other", false),
        ("later", false),
        ("void", false),
        ("void", true),
    ] {
        let (mut p, unit, ctx, m) = setup().await;
        let d = dispatch();
        let (result, request) = tokio::join!(d.handle(&ctx, &m), async {
            p.hub.until(|h| !h.stored().is_empty()).await;
            let req = p.hub.stored()[0].decode().unwrap();
            p.clock.set(req.env.until.unwrap());
            req
        });
        assert_eq!(result, Handled::Done);
        let mut binding = request.body;
        let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
        let reason = if rules_refusal {
            format!(
                "the mix gives {} no {} on {}",
                worker["role"],
                binding["model"].as_str().unwrap(),
                binding["account"].as_str().unwrap()
            )
        } else {
            "late".into()
        };
        let mut seat = json!({"seat":worker,"repo":worker["repo"],
            "issue":worker["issue"],"bindings":[]});
        if fence == "cleared" {
            seat["cleared"] = json!(true);
        } else {
            if fence == "void" {
                binding["void"] = json!(true);
            } else {
                binding["step"] = json!("other-step");
                if fence == "later" {
                    binding["number"] = json!(2);
                }
            }
            seat["bindings"] = json!([binding]);
        }
        p.connect("bridge.host-a")
            .doc_create(IMPL_DOC, seat)
            .await
            .unwrap();
        p.fixtures = p
            .fixtures
            .reply("req.bridge.bind.v1", Reply::refused(reason.clone()));
        let answering = p.answer_requests(&unit).await;
        assert_eq!(
            d.handle(&ctx, &m).await,
            Handled::Refused(reason),
            "{fence}"
        );
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        assert_eq!(p.hub.stored().len(), 2 + usize::from(rules_refusal));
        let journal = row::pool(&ctx).await;
        assert!(row::within(&journal.value)["pending"].is_null());
        assert_eq!(
            row::within(&journal.value)["refused_offers"].is_array(),
            rules_refusal
        );
        assert_eq!(journal.value["reservations"], json!([]));
        assert!(answering.findings().is_empty());
    }
}

async fn unanswered_bind_with_running_turn(
    p: &Player,
    ctx: &Ctx,
    m: &Message,
) -> (Message, Message) {
    let d = dispatch();
    let (outcome, request) = tokio::join!(d.handle(ctx, m), async {
        p.hub.until(|h| !h.stored().is_empty()).await;
        let req = p.hub.stored()[0].decode().unwrap();
        p.clock.set(req.env.until.unwrap());
        req
    });
    assert_eq!(outcome, Handled::Done);

    let worker = &request.body["worker"];
    let mut end = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    end["body"]["seat"] = worker.clone();
    end["body"]["task"] = json!({"repo":worker["repo"],"issue":worker["issue"]});
    end["env"]["about"] = end["body"]["task"].clone();
    let finish = Message::decode(&serde_json::to_vec(&end).unwrap(), Place::new("EVT", 2)).unwrap();
    let key = IMPL_DOC;
    let mut running =
        example("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json")["turn"].clone();
    running["id"] = finish.body["id"].clone();
    running.as_object_mut().unwrap().remove("binding");
    p.connect("bridge.host-a").doc_create(key, json!({
        "seat":worker,"repo":worker["repo"],"issue":worker["issue"],"turn":running,"bindings":[]
    })).await.unwrap();
    (request, finish)
}

async fn cut_after_void_request(p: &Player, index: usize, finish: Option<&Message>, written: bool) {
    let reason = if finish.is_some() {
        "turn running"
    } else {
        "late"
    };
    answer_bind(p, index, Reply::refused(reason)).await;
    p.hub.until(|h| h.stored().len() > index + 1).await;
    let fence = p.hub.stored()[index + 1].decode().unwrap();
    assert_eq!(fence.body["void"], true);
    revise(p, "bridge.host-a", IMPL_DOC, |doc| {
        doc.as_object_mut().unwrap().remove("turn");
        if let Some(finish) = finish {
            doc["turns"] = json!([{"id":finish.env.id,"body":finish.body}]);
        }
        if written {
            let mut binding = p.hub.stored()[0].decode().unwrap().body;
            binding.as_object_mut().unwrap().remove("worker");
            doc["bindings"] = json!([binding]);
        } else {
            doc["voided"] = json!([fence.body["number"]]);
        }
    })
    .await;
    p.hub.cut(
        if written {
            "evt.coordinator.decision"
        } else {
            POOL
        },
        0,
    );
    answer_bind(p, index + 1, Reply::done()).await;
}

#[tokio::test]
async fn a_cut_after_void_preserves_the_turn_wait_and_retries_once() {
    let (p, unit, ctx, m) = setup().await;
    let (request, finish) = unanswered_bind_with_running_turn(&p, &ctx, &m).await;
    let d = dispatch();
    let (retry, ()) = tokio::join!(
        d.handle(&ctx, &m),
        cut_after_void_request(&p, 1, Some(&finish), false)
    );
    assert!(matches!(retry, Handled::Stuck(_)));

    let restarted = dispatch();
    let (replay, ()) = tokio::join!(
        restarted.handle(&ctx, &m),
        answer_bind(&p, 3, Reply::refused("number voided"))
    );
    assert!(matches!(replay, Handled::Refused(_)));
    let answering = p.answer_requests(&unit).await;
    assert_eq!(restarted.handle(&ctx, &finish).await, Handled::Done);
    assert_eq!(restarted.handle(&ctx, &finish).await, Handled::Done);
    let log = p.hub.stored();
    assert_eq!(log.len(), 7);
    let fresh = log[4].decode().unwrap();
    assert_eq!(fresh.env.kind, "req.bridge.bind");
    assert_eq!(fresh.body["number"], 2);
    assert_ne!(fresh.body["step"], request.body["step"]);
    assert_eq!(log[5].decode().unwrap().body["trigger"], finish.place.seq);
    assert_eq!(log[6].decode().unwrap().env.kind, "note.assign");
    assert!(answering.findings().is_empty());
}

async fn deliver_to_service(p: &Player, running: &mut hgl_ai_kit::Running, m: &mut Message) {
    inject(p, m);
    let status = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == m.env.id) || s.stuck.is_some())
        .await;
    // The service also reads its own decisions, so find this delivery's.
    let (place, _, handled) = status
        .handled
        .iter()
        .find(|(_, id, _)| *id == m.env.id)
        .unwrap();
    assert_eq!(place, &m.place);
    assert_eq!(*handled, Handled::Done);
}

#[tokio::test]
async fn a_turn_completed_during_skip_retries_only_a_voided_bind() {
    enum Case {
        Voided,
        Written,
        CutAfterAssignment,
        RelabelBeforeEnd,
        RelabelWithoutWait,
    }
    for case in [
        Case::Voided,
        Case::Written,
        Case::CutAfterAssignment,
        Case::RelabelBeforeEnd,
        Case::RelabelWithoutWait,
    ] {
        let written = matches!(case, Case::Written);
        let cut_after_assignment = matches!(case, Case::CutAfterAssignment);
        let waiting = !matches!(case, Case::RelabelWithoutWait);
        let (mut p, _, ctx, mut m) = setup().await;
        let (request, mut finish) = unanswered_bind_with_running_turn(&p, &ctx, &m).await;
        if !waiting {
            revise(&p, "bridge.host-a", IMPL_DOC, |doc| {
                doc.as_object_mut().unwrap().remove("turn");
            })
            .await;
        }
        inject(&p, &mut m);
        let now = ctx.hub.clock().now();
        let d = dispatch();
        let kept = d.kept.clone();
        let mut running = d
            .start(
                Service::new("coordinator", "v1", ctx.hub.clone())
                    .boot(now, None)
                    .started(now),
            )
            .await
            .unwrap();
        // The original request, the label and service up precede the retry.
        cut_after_void_request(&p, 3, waiting.then_some(&finish), written).await;
        running.wait(|s| s.stuck.is_some()).await;
        let override_body =
            |way| json!({"way":way, "item":{"id":m.env.id}, "reason":"bind recovery"});
        let skip = p
            .ask("coordinator", "override", override_body("skip"))
            .unwrap();
        running.wait(|s| s.answered.contains(&skip)).await;
        assert_eq!(
            Reply::of(&p.reply(&skip).unwrap().body).unwrap().1,
            Reply::done()
        );

        let mut events = vec![&m];
        let mut relabel = m.clone();
        if matches!(case, Case::RelabelBeforeEnd | Case::RelabelWithoutWait) {
            relabel.env.id.push('x');
            relabel.body["names"]
                .as_array_mut()
                .unwrap()
                .push(json!("priority"));
            deliver_to_service(&p, &mut running, &mut relabel).await;
            events.push(&relabel);
        }
        if waiting {
            deliver_to_service(&p, &mut running, &mut finish).await;
            events.push(&finish);
        }
        let latest = *events.last().unwrap();
        fold(&p, latest).await;
        timeline(&p, &events).await;
        let next = p.hub.stored().len();
        let mut unskip = p
            .ask("coordinator", "override", override_body("unskip"))
            .unwrap();
        answer_bind(&p, next + 1, Reply::refused("number consumed")).await;
        p.hub.until(|h| h.stored().len() > next + 2).await;
        if p.hub.stored()[next + 2].subject == "req.bridge.bind" {
            if cut_after_assignment {
                p.hub.cut(POOL, 0);
            }
            answer_bind(&p, next + 2, Reply::done()).await;
        }
        running.wait(|s| s.answered.contains(&unskip)).await;
        if cut_after_assignment {
            // Only the original delivery is still owed. It must resume
            // the new step without sending its assignment twice.
            assert_eq!(
                Reply::of(&p.reply(&unskip).unwrap().body).unwrap().1.state,
                hgl_ai_kit::State::Refused
            );
            unskip = p
                .ask("coordinator", "override", override_body("unskip"))
                .unwrap();
            running.wait(|s| s.answered.contains(&unskip)).await;
        }
        assert_eq!(
            Reply::of(&p.reply(&unskip).unwrap().body).unwrap().1,
            Reply::done()
        );
        running.stop().await.unwrap();
        assert_touch_clean(&kept);
        let row = row::saved(&ctx).await;
        assert!(row["pending"].is_null());
        assert!(row["deferred"].is_null());
        assert_eq!(dispatch().handle(&ctx, latest).await, Handled::Done);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let log = p.hub.stored();
        let binds: Vec<_> = log
            .iter()
            .filter(|s| s.subject == "req.bridge.bind")
            .map(|s| s.decode().unwrap())
            .collect();
        assert_eq!(binds.len(), if written { 4 } else { 5 });
        assert_eq!(binds[3].body, request.body);
        if !written {
            assert_eq!(binds[4].body["number"], 2);
            assert_ne!(binds[4].body["step"], request.body["step"]);
        }
        let trigger = if written {
            m.place.seq
        } else {
            latest.place.seq
        };
        // One of each, whose IDs have the same part of their own.
        let own = |subject: &str, kind: &str| {
            let sent = log.iter().filter(|s| s.subject == subject);
            let ids: Vec<_> = sent.map(|s| s.decode().unwrap().env.id).collect();
            assert_eq!(ids.len(), 1, "{ids:?}");
            let own = ids[0].strip_prefix(&format!("{kind}-{trigger}-"));
            own.unwrap().to_owned()
        };
        let decided = own("evt.coordinator.decision", "route");
        assert_eq!(decided, own(IMPL_INBOX, "assign"));
    }
}

// Save a wait but leave the bridge number unresolved.
async fn stall_void(p: &Player, ctx: &Ctx, m: &Message) {
    let first = p.hub.stored().len();
    let d = dispatch();
    let (result, ()) = tokio::join!(d.handle(ctx, m), async {
        answer_bind(p, first, Reply::refused("turn running")).await;
        answer_bind(p, first + 1, Reply::refused("late")).await;
    });
    assert!(matches!(result, Handled::Stuck(_)));
}

// Refuse the old number and accept a replacement if admission selects one.
async fn replay_consumed_number(p: &Player, ctx: &Ctx, m: &Message) {
    let first = p.hub.stored().len();
    let d = dispatch();
    let replay = d.handle(ctx, m);
    tokio::pin!(replay);
    let outcome = tokio::select! {
        result = &mut replay => result,
        () = async {
            answer_bind(p, first, Reply::refused("number consumed")).await;
            p.hub.until(|h| h.stored().len() > first + 1).await;
            if p.hub.stored()[first + 1].subject == "req.bridge.bind" {
                answer_bind(p, first + 1, Reply::done()).await;
            }
        } => replay.await,
    };
    assert_eq!(outcome, Handled::Done);
}

#[tokio::test]
async fn a_removed_class_during_skip_survives_only_a_proven_write() {
    for written in [false, true] {
        let (p, _, ctx, m) = setup().await;
        let (request, finish) = unanswered_bind_with_running_turn(&p, &ctx, &m).await;
        stall_void(&p, &ctx, &m).await;
        revise(&p, "bridge.host-a", IMPL_DOC, |doc| {
            doc.as_object_mut().unwrap().remove("turn");
        })
        .await;
        assert_eq!(dispatch().handle(&ctx, &finish).await, Handled::Done);
        let mut edit = m.clone();
        edit.place.seq = finish.place.seq + 1;
        edit.env.id.push('x');
        edit.body["names"] = json!(["ready"]);
        fold(&p, &edit).await;
        assert_eq!(dispatch().handle(&ctx, &edit).await, Handled::Done);

        revise(&p, "bridge.host-a", IMPL_DOC, |doc| {
            if written {
                let mut binding = request.body;
                binding.as_object_mut().unwrap().remove("worker");
                doc["bindings"] = json!([binding]);
            } else {
                doc["voided"] = json!([request.body["number"]]);
            }
        })
        .await;
        replay_consumed_number(&p, &ctx, &m).await;
        let row = row::saved(&ctx).await;
        assert!(row["pending"].is_null() && row["deferred"].is_null());
        assert_eq!(
            row["work"]["class"],
            if written {
                json!("complex")
            } else {
                Value::Null
            }
        );
        let log = p.hub.stored();
        assert_eq!(log.len(), if written { 6 } else { 4 });
        if written {
            assert_eq!(log[5].decode().unwrap().env.kind, "note.assign");
        }
    }
}

#[tokio::test]
async fn a_second_wait_during_skip_recovers_a_label_between_turn_ends() {
    let (p, _, ctx, mut m) = setup().await;
    let (_, mut first) = unanswered_bind_with_running_turn(&p, &ctx, &m).await;
    inject(&p, &mut m);
    stall_void(&p, &ctx, &m).await;
    inject(&p, &mut first);
    assert_eq!(dispatch().handle(&ctx, &first).await, Handled::Done);

    let mut second = first.clone();
    second.env.id.push('y');
    second.body["id"] = json!("20261219T090000Z-next");
    revise(&p, "bridge.host-a", IMPL_DOC, |doc| {
        doc["turn"]["id"] = second.body["id"].clone();
    })
    .await;
    stall_void(&p, &ctx, &m).await;
    let mut skipped = m.clone();
    skipped.env.id.push('x');
    inject(&p, &mut skipped);
    inject(&p, &mut second);
    fold(&p, &second).await;
    timeline(&p, &[&m, &first, &skipped, &second]).await;
    revise(&p, "bridge.host-a", IMPL_DOC, |doc| {
        doc.as_object_mut().unwrap().remove("turn");
        doc["voided"] = json!([1]);
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    replay_consumed_number(&p, &ctx, &m).await;
    let row = row::saved(&ctx).await;
    assert_eq!(row["work"]["labels_at"], skipped.place.seq);
    let log = p.hub.stored();
    let note = log.last().unwrap().decode().unwrap();
    let id = format!("assign-{}-", second.place.seq);
    assert!(note.env.id.starts_with(&id), "{}", note.env.id);
}

#[tokio::test]
async fn a_running_turn_defers_admission_until_that_worker_finishes() {
    let (mut p, unit, ctx, m) = setup().await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("turn running"));
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    let mut end = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    let worker = json!({"kind":"worker","role":"impl","repo":m.env.about.as_ref().unwrap().repo,"issue":m.body["number"]});
    let key = IMPL_DOC;
    let mut running =
        example("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json")["turn"].clone();
    running["id"] = end["body"]["id"].clone();
    running.as_object_mut().unwrap().remove("binding");
    p.connect("bridge.host-a").doc_create(key, json!({
        "seat":worker,"repo":worker["repo"],"issue":worker["issue"],"turn":running,"bindings":[]
    })).await.unwrap();
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Refused(_)));
    assert!(answering.findings().is_empty());
    drop(answering);
    assert_eq!(p.hub.stored()[0].decode().unwrap().body["worker"], worker);
    end["body"]["task"] = json!({"repo":worker["repo"],"issue":worker["issue"]});
    end["body"]["seat"] = worker;
    end["env"]["about"] = end["body"]["task"].clone();
    let finish = Message::decode(&serde_json::to_vec(&end).unwrap(), Place::new("EVT", 3)).unwrap();
    let mut other = finish.clone();
    other.body["id"] = json!("20261219T080000Z-earlier");
    other.place.seq = 2;
    other.env.id.push('x');
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(p.hub.stored().len(), 1);
    fold(&p, &other).await;
    assert!(matches!(d.handle(&ctx, &finish).await, Handled::Stuck(_)));
    timeline(&p, &[&m, &other]).await;
    revise(&p, "bridge.host-a", key, |r| {
        r.as_object_mut().unwrap().remove("turn");
        r["turns"] = json!([{"id":finish.env.id, "body":finish.body}]);
    })
    .await;
    // Re-read the mix before trying again.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"][0]["accounts"] = json!(["claude-b"]);
        r["dispatch_hold"] = json!({"next":4});
    })
    .await;
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    assert_eq!(d.handle(&ctx, &finish).await, Handled::Done);
    assert_eq!(d.handle(&ctx, &finish).await, Handled::Done);
    let log = p.hub.stored();
    assert_eq!(
        log.len(),
        4,
        "{:?}",
        log.last().unwrap().decode().unwrap().body
    );
    assert_eq!(log[1].decode().unwrap().body["account"], "claude-b");
    assert_eq!(log[2].decode().unwrap().body["trigger"], 3);
    assert_eq!(log[3].decode().unwrap().env.kind, "note.assign");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_turn_end_recovers_the_class_of_a_skipped_relabel() {
    let (mut p, unit, ctx, mut label) = setup().await;
    let mut first = label.clone();
    first.body["names"] = json!(["ready", "complexity:simple", "risk:ordinary"]);
    first.env.id.push('x');
    inject(&p, &mut first);
    fold(&p, &first).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let mut simple = r["mix"][0].clone();
        simple["class"] = json!("simple");
        r["mix"].as_array_mut().unwrap().push(simple);
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("turn running"));
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert!(matches!(d.handle(&ctx, &first).await, Handled::Refused(_)));
    assert!(answering.findings().is_empty());
    drop(answering);
    inject(&p, &mut label);
    fold(&p, &label).await;
    p.hub.cut(POOL, 0);
    assert!(matches!(d.handle(&ctx, &label).await, Handled::Stuck(_)));
    let mut end = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    end["body"]["seat"] = p.hub.stored()[1].decode().unwrap().body["worker"].clone();
    end["body"]["task"] =
        json!({"repo":label.env.about.as_ref().unwrap().repo,"issue":label.body["number"]});
    end["env"]["about"] = end["body"]["task"].clone();
    let mut finish =
        Message::decode(&serde_json::to_vec(&end).unwrap(), Place::new("EVT", 3)).unwrap();
    inject(&p, &mut finish);
    fold(&p, &finish).await;
    timeline_part(&p, &[&first], 1, 2).await;
    assert!(matches!(d.handle(&ctx, &finish).await, Handled::Stuck(_)));
    timeline_part(&p, &[&label, &finish], 2, 2).await;
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    assert_eq!(d.handle(&ctx, &finish).await, Handled::Done);
    let note = p.hub.stored().last().unwrap().decode().unwrap();
    assert_eq!(note.env.kind, "note.assign");
    assert_eq!(note.body["class"], "complex");
    let calls = p.hub.sent_calls();
    assert_eq!(d.handle(&ctx, &label).await, Handled::Done);
    assert_eq!(p.hub.sent_calls(), calls);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn closure_survives_a_cut_while_rotating_the_pool_and_a_stale_seat() {
    let landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    let closed = json!({"kind":"issue-closed","closed_at":"2026-12-18T10:00:00Z"});
    frees_the_last_place(landed["env"]["kind"].as_str().unwrap(), &landed["body"]).await;
    frees_the_last_place("evt.forge.issue", &closed).await;
}

/// N is 1. The end of its one task admits the next, before and after a cut.
async fn frees_the_last_place(kind: &str, body: &Value) {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let first = p.hub.stored()[0].decode().unwrap();
    p.connect("bridge.host-a")
        .doc_create(
            IMPL_DOC,
            json!({
                "seat":first.body["worker"],"repo":first.body["worker"]["repo"],
                "issue":first.body["worker"]["issue"],"bindings":[first.body]
            }),
        )
        .await
        .unwrap();
    let mut close = m.clone();
    close.place.seq = 2;
    close.env.id.push('c');
    close.env.kind = kind.into();
    close.body = body.clone();
    if kind == "evt.forge.issue" {
        close.body["number"] = m.body["number"].clone();
    } else {
        close.env.sender = "lander".into();
        let about = close.env.about.as_mut().unwrap();
        about.issue = m.body["number"].as_u64();
        about.head = Some("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f".into());
    }
    assert_eq!(d.handle(&ctx, &close).await, Handled::Done);
    let mut other = close.clone();
    other.place.seq = 3;
    other.env.id.push('x');
    if kind == "evt.forge.issue" {
        other.body["number"] = json!(4567);
    } else {
        other.env.about.as_mut().unwrap().issue = Some(4567);
    }
    let key = row::archive("hgl-ai", m.body["number"].as_u64().unwrap());
    p.hub.cut(&key, 0);
    assert!(matches!(d.handle(&ctx, &other).await, Handled::Stuck(_)));
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    let pool = row::pool(&ctx).await;
    assert!(
        !pool
            .value
            .to_string()
            .contains(&m.body["number"].to_string())
    );
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    // The bind, its decision and note, the end's decision and note, then the
    // decision of the other end, which nobody else is told.
    assert_eq!(p.hub.stored().len(), 6);
    let mut second = next_task(&p, &m).await;
    second.place.seq = 4;
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["folded"]["place"] = json!(4)
    })
    .await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_routing_sidecar_keeps_the_decision_identity_but_no_recipient() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let one = dispatch();
    let two = dispatch();
    let (a, b) = tokio::join!(one.handle(&ctx, &m), two.handle(&ctx, &m));
    assert!(a == Handled::Done || b == Handled::Done);
    let events: Vec<_> = p
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.coordinator.decision")
        .collect();
    assert_eq!(events.len(), 1);
    let decision = events[0].decode().unwrap();
    assert_eq!(
        decision.env.about.as_ref().unwrap().issue,
        m.body["number"].as_u64()
    );
    assert_eq!(decision.env.to, None);
    assert!(decision.body["to"].is_null());
    assert_eq!(
        p.hub
            .stored()
            .iter()
            .filter(|s| s.subject == IMPL_INBOX)
            .count(),
        1
    );
    assert!(answering.findings().is_empty());
}

async fn helper_limits(p: &Player, account: usize, model: usize) {
    revise(p, "rules", "doc.rules.rules", |r| {
        let a = &mut r["accounts"]["claude-a"];
        a["workers"] = json!(account);
        a["models"]["claude-opus-5-5"]["workers"] = json!(model);
    })
    .await;
}

async fn try_start(p: &Player, ctx: &Ctx, label: &mut Message, limit: Option<&str>) {
    label.place.seq += 1;
    label.env.id.push('x');
    fold(p, label).await;
    assert_eq!(dispatch().handle(ctx, label).await, Handled::Done);
    let last = p.hub.stored().pop().unwrap().decode().unwrap();
    if let Some(reason) = limit {
        assert_eq!(last.body["action"], "park");
        assert!(
            last.body["reason"].as_str().unwrap().contains(reason),
            "{last:?}"
        );
    } else {
        assert_eq!(last.env.kind, "note.assign");
        assert_eq!(last.env.about.unwrap().issue, label.body["number"].as_u64());
    }
}

async fn bound_helpers(
    p: &Player,
    ctx: &Ctx,
    m: &Message,
    role: &str,
) -> (Worker, Worker, Message) {
    let (other, completion) = match role {
        "debug" => ("test", "debug"),
        "test" => ("debug", "tests"),
        _ => unreachable!(),
    };
    revise(p, "rules", "doc.rules.rules", |r| {
        r["seat"] = json!([]);
        let author = &mut r["mix"][0];
        author["models"].as_array_mut().unwrap().truncate(1);
        author["models"][0]["accounts"] = json!(["claude-a"]);
        let models = author["models"].clone();
        for role in ["debug", "test"] {
            r["mix"]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":role, "class":"complex", "models":models}));
        }
    })
    .await;
    helper_limits(p, 2, 3).await;
    assert_eq!(dispatch().handle(ctx, m).await, Handled::Done);
    let bind = p.hub.stored()[0].decode().unwrap().body;
    let author: Worker = serde_json::from_value(bind["worker"].clone()).unwrap();
    let helper = author.task.worker(role);
    let peer = author.task.worker(other);
    // The author and both idle helpers have visible binding 1.
    for worker in [&author, &helper, &peer] {
        p.connect("bridge.host-a")
            .doc_create(
                &format!("doc.bridge.seat.{}", worker.seat().key().unwrap()),
                json!({"seat":worker.parts(),"repo":worker.task.repo,"issue":worker.task.issue,
                    "bindings":[bind]}),
            )
            .await
            .unwrap();
    }
    let mut event = example(&format!(
        "roles/evt.roles.done.v2.examples/ok/{completion}.json"
    ));
    event["env"]["about"]["repo"] = json!(helper.task.repo);
    event["env"]["about"]["issue"] = json!(helper.task.issue);
    let done =
        Message::decode(&serde_json::to_vec(&event).unwrap(), Place::new("EVT", 10)).unwrap();
    (helper, peer, done)
}

#[tokio::test]
async fn later_helper_ask_holds_one_slot_across_rereads_until_done_or_cancelled() {
    for role in ["debug", "test"] {
        let (p, unit, ctx, m) = setup().await;
        let hub = ctx.hub.as_ref();
        let answering = p.answer_requests(&unit).await;
        let (helper, peer, done) = bound_helpers(&p, &ctx, &m, role).await;
        let ask = done.body["ask"].as_str().unwrap();
        let binding = dispatch().reserve_ask(hub, &helper, ask).await.unwrap();
        assert_eq!(binding.number, 1);
        // The visible author bind reconciled normally.
        let pool = row::pool(&ctx).await;
        assert_eq!(pool.value["reservations"], json!([]));
        let mut next = next_task(&p, &m).await;
        try_start(&p, &ctx, &mut next, Some("account limit")).await;
        helper_limits(&p, 3, 2).await;
        try_start(&p, &ctx, &mut next, Some("model limit")).await;
        assert_eq!(
            dispatch().reserve_ask(hub, &helper, ask).await.unwrap(),
            binding
        );
        dispatch().cancel_ask(hub, &helper, ask).await.unwrap();
        assert!(dispatch().open_ask(hub, &helper, ask).await.is_err());
        dispatch().reserve_ask(hub, &peer, "peer").await.unwrap();
        dispatch().open_ask(hub, &peer, "peer").await.unwrap();
        dispatch().cancel_ask(hub, &peer, "peer").await.unwrap();

        dispatch().reserve_ask(hub, &helper, "later").await.unwrap();
        // A late done must leave both a pending and an open successor alone.
        assert_eq!(dispatch().handle(&ctx, &done).await, Handled::Done);
        next.place.seq = done.place.seq;
        try_start(&p, &ctx, &mut next, Some("model limit")).await;
        dispatch().open_ask(hub, &helper, "later").await.unwrap();
        dispatch().open_ask(hub, &helper, "later").await.unwrap();
        assert_eq!(dispatch().handle(&ctx, &done).await, Handled::Done);
        try_start(&p, &ctx, &mut next, Some("model limit")).await;
        helper_limits(&p, 2, 3).await;
        try_start(&p, &ctx, &mut next, Some("account limit")).await;
        // A third slot is enough for the peer while the helper is open.
        helper_limits(&p, 3, 3).await;
        dispatch().reserve_ask(hub, &peer, "another").await.unwrap();
        dispatch().cancel_ask(hub, &peer, "another").await.unwrap();
        helper_limits(&p, 2, 2).await;
        let mut finish = done;
        finish.place.seq = next.place.seq + 1;
        finish.env.id.push('x');
        finish.env.about.as_mut().unwrap().ask = Some("later".into());
        finish.body["ask"] = json!("later");
        assert_eq!(dispatch().handle(&ctx, &finish).await, Handled::Done);
        next.place.seq = finish.place.seq;
        try_start(&p, &ctx, &mut next, None).await;
        assert!(answering.findings().is_empty());
        assert_eq!(
            p.hub
                .stored()
                .iter()
                .filter(|s| s.subject == "req.bridge.bind")
                .count(),
            2
        );
    }
}

/// A refusal for good differs from a wait for room, also while there is none
/// (#4333). It changes nothing, and the same ask is taken once a row is there.
#[tokio::test]
async fn an_ask_for_a_role_that_the_mix_lacks_is_refused_and_does_not_wait() {
    for role in ["debug", "test"] {
        let (p, unit, ctx, m) = setup().await;
        let hub = ctx.hub.as_ref();
        let answering = p.answer_requests(&unit).await;
        let (helper, _, _) = bound_helpers(&p, &ctx, &m, role).await;
        let reserve = async || dispatch().reserve_ask(hub, &helper, "ask").await;
        // The author has the one place on the account.
        helper_limits(&p, 1, 1).await;
        let full = reserve().await.unwrap_err();
        assert!(full.downcast_ref::<NotInMix>().is_none(), "{full}");

        let pool = async || row::pool(&ctx).await;
        let (before, stored) = (pool().await, p.hub.stored().len());
        let text = format!("the mix has no row with an account for the role {role}");
        let place = |r: &Value| {
            let mut rows = r["mix"].as_array().unwrap().iter();
            rows.position(|row| row["role"] == role).unwrap()
        };
        revise(&p, "rules", "doc.rules.rules", |r| {
            let at = place(r);
            r["mix"][at]["class"] = json!("simple");
        })
        .await;
        let refused = reserve().await.unwrap_err();
        assert!(refused.downcast_ref::<NotInMix>().is_some(), "{refused}");
        assert_eq!(refused.to_string(), format!("{text} and the class Complex"));

        let mut row = Value::Null;
        revise(&p, "rules", "doc.rules.rules", |r| {
            let at = place(r);
            row = r["mix"].as_array_mut().unwrap().remove(at);
        })
        .await;
        let refused = reserve().await.unwrap_err();
        let want = NotInMix {
            role: role.into(),
            class: None,
        };
        assert_eq!(refused.downcast_ref::<NotInMix>(), Some(&want));
        assert_eq!(refused.to_string(), text);
        assert_eq!(pool().await.revision, before.revision);
        assert_eq!(p.hub.stored().len(), stored);

        row["class"] = json!("complex");
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"].as_array_mut().unwrap().push(row);
        })
        .await;
        helper_limits(&p, 2, 2).await;
        assert_eq!(reserve().await.unwrap().number, 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn replay_after_a_task_switch_cannot_reserve_an_ended_ask() {
    for role in ["debug", "test"] {
        let (p, unit, ctx, m) = setup().await;
        let hub = ctx.hub.as_ref();
        let answering = p.answer_requests(&unit).await;
        let (helper, _, mut done) = bound_helpers(&p, &ctx, &m, role).await;
        helper_limits(&p, 2, 2).await;
        let mut switch = m;
        for (open, cancel) in [(false, false), (true, false), (false, true), (true, true)] {
            let ask = format!("ask-{open}-{cancel}");
            let binding = dispatch().reserve_ask(hub, &helper, &ask).await.unwrap();
            if open {
                dispatch().open_ask(hub, &helper, &ask).await.unwrap();
            }
            if cancel {
                dispatch().cancel_ask(hub, &helper, &ask).await.unwrap();
            } else {
                done.env.about.as_mut().unwrap().ask = Some(ask.clone());
                done.body["ask"] = json!(ask);
                done.env.id.push('x');
                assert_eq!(dispatch().handle(&ctx, &done).await, Handled::Done);
            }

            // Archive the helper's row, leaving the last slot free.
            switch.place.seq = done.place.seq + 1;
            switch.env.id.push('x');
            switch.body = json!({"kind":"issue-closed","number":switch.place.seq,
                "closed_at":"2026-12-18T10:00:00Z"});
            assert_eq!(dispatch().handle(&ctx, &switch).await, Handled::Done);
            done.place.seq += 2;
            let replay = dispatch()
                .reserve_ask(hub, &helper, &ask)
                .await
                .unwrap_err();
            assert_eq!(replay.to_string(), "ask already ended", "{role} {ask}");
            let fresh = format!("fresh-{ask}");
            assert_eq!(
                dispatch().reserve_ask(hub, &helper, &fresh).await.unwrap(),
                binding
            );
            dispatch().cancel_ask(hub, &helper, &fresh).await.unwrap();
        }
        assert!(answering.findings().is_empty());
    }
}

/// A host file whose coordinator figures a test changes.
struct HostFile(std::path::PathBuf);

impl HostFile {
    fn new(name: &str) -> Self {
        let name = format!("coordinator-{}-{name}.toml", std::process::id());
        let file = Self(std::env::temp_dir().join(name));
        file.set("");
        file
    }
    fn set(&self, tuning: &str) {
        self.write(&format!(
            "[coordinator]\nlanding = \"landing.toml\"\nbind_seconds = 30\n\
             hub = {{ url = \"nats://hub:4222\", credential = \"hub.nk\" }}\n\
             [coordinator.tuning]\n{tuning}\n"
        ));
    }
    fn write(&self, text: &str) {
        std::fs::write(&self.0, text).unwrap();
    }
    fn start(&self, d: Dispatch) -> Dispatch {
        Dispatch {
            tuning: Live::at(self.0.clone()),
            ..d
        }
    }
}

impl Drop for HostFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[path = "contracts/accounts.rs"]
mod accounts;
#[path = "contracts/allowance.rs"]
mod allowance;
#[path = "unit/faulty_read_hub.rs"]
mod faulty_read_hub;
#[path = "contracts/followed.rs"]
mod followed;
#[path = "contracts/helper.rs"]
mod helper;
#[path = "contracts/landing.rs"]
mod landing;
#[path = "contracts/late_state.rs"]
mod late_state;
#[path = "contracts/main_results.rs"]
mod main_results;
#[path = "contracts/place.rs"]
mod place;
#[path = "contracts/question.rs"]
mod question;
#[path = "contracts/reads.rs"]
mod reads;
#[path = "contracts/refill.rs"]
mod refill;
#[path = "contracts/remade.rs"]
mod remade;
#[path = "contracts/review.rs"]
mod review;
#[path = "contracts/room.rs"]
mod room;
#[path = "contracts/row.rs"]
mod row;
#[path = "contracts/start_labels.rs"]
mod start_labels;
#[path = "contracts/step.rs"]
mod step;
#[path = "contracts/triage.rs"]
mod triage;
#[path = "contracts/waiting.rs"]
mod waiting;
#[path = "contracts/why.rs"]
mod why;

pub(crate) async fn assert_tasks_covered(ctx: &Ctx) {
    let open = row::open_items(ctx.hub.as_ref()).await;
    hgl_ai_kit::testing::waits::assert_covered(ctx.hub.as_ref(), "coordinator", &open).await;
}

#[test]
fn landing_settings_contract() {
    contract::files(&contracts(), &manifest(), |_, value| {
        serde_json::from_value::<hgl_ai_coordinator::LandingSettings>(value.clone())
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .assert_clean();
}

#[tokio::test]
async fn retained_closed_and_landed_pulls_take_no_slot_and_an_open_pull_takes_one() {
    let (p, unit, ctx, mut m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
        revise(&p, "state", &key, |r| r["repo"] = json!("other")).await;
    }
    for (number, mark) in [
        (40, "closed"),
        (41, "landed"),
        (42, "open"),
        (42, "open-again"),
    ] {
        let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
        pr["number"] = json!(number);
        match mark {
            "closed" => pr["closed"] = json!(true),
            "landed" => pr["landed"] = json!({"seq":1}),
            _ => (),
        }
        p.connect("state")
            .doc_create(&format!("doc.state.pr.{mark}"), pr)
            .await
            .unwrap();
    }
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"] = json!({"open_prs":{"hgl-ai":1}})
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(
        p.hub.stored()[0].decode().unwrap().body["reason"],
        "cap reached: hgl-ai 1 of 1 open pull requests, with the started tasks that have none yet"
    );
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"]["open_prs"]["hgl-ai"] = json!(2)
    })
    .await;
    m.place.seq += 1;
    m.env.id.push('x');
    fold(&p, &m).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(
        p.hub.stored().last().unwrap().decode().unwrap().env.kind,
        "note.assign"
    );
    assert!(answering.findings().is_empty());
}

include!("../../../ci/v3-unit.rs");

//! A builder and a tester that keep records and build nothing, and the events of the lander,
//! the bridges and the forge. Each starts from an example of its contract.
#![allow(dead_code)]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    Ctx, Hub, Message, Reply, Running, Service, Unit,
    clock::utc_stamp,
    hub::{Place, memory::MemoryClient, new_id},
};
use hgl_ai_release::schema;
use serde_json::{Value, json};

use super::{inputs::CONTRACTS, world::Bench};

/// An example that its contract accepts.
pub fn example(name: &str) -> Value {
    serde_json::from_str(&CONTRACTS[name]).unwrap()
}

#[derive(Clone)]
pub struct Fleet {
    builder: MemoryClient,
    tester: MemoryClient,
    /// Each body that asked for a build, also one that was asked again.
    pub asked: Arc<Mutex<Vec<Value>>>,
    count: Arc<Mutex<u64>>,
    /// How far the clocks behind new ids are behind the unit's.
    pub behind: Arc<Mutex<Duration>>,
}

#[async_trait]
impl Unit for Fleet {
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        assert!(
            schema::accepts("req.builder.run.v2", &msg.body),
            "{:?}",
            msg.body
        );
        self.asked.lock().unwrap().push(msg.body.clone());
        let id = msg.body["id"].as_str().unwrap();
        let mut build = example("builder/doc.builder.build.v2.examples/ok/gate-test-plan.json");
        for key in ["id", "repo", "head", "purpose", "unit", "platform", "arch"] {
            build[key] = msg.body[key].clone();
        }
        build["status"] = json!("queued");
        build["steps"] = json!([]);
        build["asked"] = json!({ "request": { "env": msg.env, "body": msg.body } });
        for of_a_gate in ["compared", "test_plan"] {
            build.as_object_mut().unwrap().remove(of_a_gate);
        }
        let key = format!("doc.builder.build.{id}");
        if self.builder.doc_get(&key).await.unwrap().is_none() {
            self.put(&self.builder, &key, build).await;
        }
        Reply::accepted()
    }
}

impl Fleet {
    pub async fn start(bench: &Bench) -> (Self, Running) {
        let fleet = Self {
            builder: bench.bus.connect("builder.build-a"),
            tester: bench.bus.connect("tester.test-a"),
            asked: Arc::default(),
            count: Arc::default(),
            behind: Arc::new(Mutex::new(Duration::zero())),
        };
        let hub = Arc::new(bench.bus.connect("builder.build-a"));
        let service = Service::new("builder", "0.1.0", hub).start(fleet.clone());
        (fleet, service.await.unwrap())
    }

    fn next(&self, bench: &Bench) -> String {
        let mut count = self.count.lock().unwrap();
        *count += 1;
        let at = bench.now() - *self.behind.lock().unwrap();
        format!("{}-{:06x}", at.format("%Y%m%d-%H%M%S"), *count)
    }

    async fn put(&self, hub: &MemoryClient, key: &str, value: Value) {
        match hub.doc_get(key).await.unwrap() {
            None => hub.doc_create(key, value).await.unwrap(),
            Some(old) => hub.doc_update(key, value, old.revision).await.unwrap(),
        };
    }

    pub async fn build(&self, id: &str) -> Value {
        let key = format!("doc.builder.build.{id}");
        self.builder.doc_get(&key).await.unwrap().unwrap().value
    }

    /// Change the record of a build, which passed every step but for what `with` says.
    pub async fn built(&self, id: &str, with: impl FnOnce(&mut Value)) {
        let mut build = self.build(id).await;
        build["status"] = json!("pass");
        build["tree"] = json!(head(90));
        build["version"] = build["head"].clone();
        build["fingerprint"] = json!(format!("doc.builder.admit.{}", "a".repeat(64)));
        build["steps"] = json!([{ "name": "compile", "status": "pass" }]);
        with(&mut build);
        assert!(schema::accepts("doc.builder.build.v2", &build), "{build}");
        self.put(&self.builder, &format!("doc.builder.build.{id}"), build)
            .await;
    }

    /// `fresh` of a build that is judged: each names the other.
    pub async fn fresh(&self, bench: &Bench, id: &str) -> String {
        let new = self.again(bench, id).await;
        let by = json!({ "by": new, "override": "fresh" });
        self.change(&self.builder, &format!("doc.builder.build.{id}"), |old| {
            old["replaced"] = by;
        })
        .await;
        self.change(&self.builder, &format!("doc.builder.build.{new}"), |new| {
            new["replaces"] = json!(id);
        })
        .await;
        new
    }

    /// Another build for the same asker, as `build again` makes one.
    pub async fn again(&self, bench: &Bench, id: &str) -> String {
        let new = self.next(bench);
        let mut build = self.build(id).await;
        build["id"] = json!(new);
        build["status"] = json!("queued");
        build.as_object_mut().unwrap().remove("replaced");
        self.put(&self.builder, &format!("doc.builder.build.{new}"), build)
            .await;
        new
    }

    /// The record of the tests of a build, which passed but for what `with` says. Its id.
    pub async fn tested(&self, bench: &Bench, id: &str, with: impl FnOnce(&mut Value)) -> String {
        let run_id = self.next(bench);
        let build = self.build(id).await;
        let mut run = example("tester/doc.tester.run.v2.examples/ok/release-replaced.json");
        run.as_object_mut().unwrap().remove("replaced");
        run["id"] = json!(run_id);
        run["build"] = json!(id);
        run["asked"]["event"]["build"] = json!(id);
        run["fingerprint"] = json!(format!("doc.tester.admit.{}", "b".repeat(64)));
        run["tree"] = build["tree"].clone();
        run["base_sha"] = build["base_sha"].clone();
        for key in ["repo", "head", "platform", "arch", "purpose", "unit"] {
            run[key] = build[key].clone();
        }
        if let Some(version) = build.get("version") {
            run["version"] = version.clone();
        }
        run["asked"]["event"]["purpose"] = build["purpose"].clone();
        run["asked"]["event"]["unit"] = build["unit"].clone();
        with(&mut run);
        assert!(schema::accepts("doc.tester.run.v2", &run), "{run}");
        self.put(&self.tester, &format!("doc.tester.run.{run_id}"), run)
            .await;
        run_id
    }

    /// The build and its tests passed.
    pub async fn pass(&self, bench: &Bench, id: &str) {
        self.built(id, |_| {}).await;
        self.tested(bench, id, |_| {}).await;
    }

    /// The run's record is changed, as `fresh` marks one.
    pub async fn change_run(&self, id: &str, with: impl FnOnce(&mut Value)) {
        let key = format!("doc.tester.run.{id}");
        self.change(&self.tester, &key, with).await;
    }

    async fn change(&self, hub: &MemoryClient, key: &str, with: impl FnOnce(&mut Value)) {
        let mut record = hub.doc_get(key).await.unwrap().unwrap().value;
        with(&mut record);
        self.put(hub, key, record).await;
    }
}

/// An event at its place, as the unit is given it.
pub fn event(bench: &Bench, seq: u64, mut whole: Value, kind: &str) -> Message {
    whole["env"]["time"] = json!(utc_stamp(bench.now()));
    assert!(schema::accepts(kind, &whole["body"]), "{whole}");
    Message {
        env: serde_json::from_value(whole["env"].take()).unwrap(),
        body: whole["body"].take(),
        place: Place::new("EVT", seq),
    }
}

/// The head of a pull request.
pub fn head(pr: u64) -> String {
    format!("{:040x}", 0xb000_0000 + pr)
}

/// A landing by the lander on its review, for the task `issue`.
pub fn landed(pr: u64, commit: &str, issue: Option<u64>) -> Value {
    let mut whole = example("lander/evt.lander.landed.v1.examples/ok/review-two-stages.json");
    whole["env"]["about"] = json!({ "repo": "hgraph", "pr": pr, "head": head(pr) });
    if let Some(issue) = issue {
        whole["env"]["about"]["issue"] = json!(issue);
    }
    whole["body"]["merge"]["merge_commit"] = json!(commit);
    whole["body"]["merge"]["resulting_main"] = json!(commit);
    whole
}

/// A reviewer's receipt, by the bridge of host-b, for the head of a pull request, for the task
/// `issue`. Each answers a request of its own; [`answers`] names another.
pub fn receipt(pr: u64, issue: u64, verdict: &str) -> Value {
    let head = head(pr);
    let mut whole = example("roles/evt.roles.receipt.v2.examples/ok/v3-effort-of-its-turn.json");
    whole["env"]["about"] = json!({ "repo": "hgraph", "issue": issue, "pr": pr, "head": head });
    let seat = json!({
        "kind": "worker", "role": "review-final", "repo": "hgraph", "issue": issue,
    });
    whole["env"]["seat_parts"] = seat.clone();
    let body = &mut whole["body"];
    body["reviewer"] = seat;
    (body["repo"], body["pr"], body["head"]) = (json!("hgraph"), json!(pr), json!(head));
    body["verdict"] = json!(verdict);
    static REQUEST: AtomicU64 = AtomicU64::new(900_000);
    answers(whole, REQUEST.fetch_add(1, Ordering::Relaxed))
}

/// The receipt as the answer to the request at this place.
pub fn answers(mut receipt: Value, request: u64) -> Value {
    receipt["body"]["receipt_checkout"]["request"] = json!(request);
    receipt
}

/// `hgraph` with 0.9.41 out and one landing since, #3 on its review, which GitHub's `main` has
/// and whose rehearsal passed there. The landing.
pub async fn hgraph(bench: &Bench, subject: &str) -> String {
    let world = &bench.world;
    let old = world.land("hgraph", "Old (#2)", &[]);
    world.publish("hgraph", "0.9.41", &old, bench.now() - Duration::days(1));
    let cut = world.land("hgraph", subject, &[]);
    world.rehearsed("hgraph");
    let msg = event(bench, 1, landed(3, &cut, None), "evt.lander.landed.v1");
    bench.preparer().landed(&msg).await.unwrap();
    cut
}

/// The commit status `windows` of a commit, set by this login.
pub fn windows(bench: &Bench, commit: &str, state: &str, by: &str) {
    let row = json!({
        "context": "windows", "state": state, "by": by, "at": "20261224T055500Z", "text": "",
        "url": "https://builds.example/1",
    });
    let mut board = bench.board.lock().unwrap();
    board.statuses.insert(commit.to_owned(), vec![row]);
}

impl Fleet {
    /// Every proof of the run passes at its cut.
    pub async fn pass_all(&self, bench: &Bench, run: &Value) {
        let commit = run["commit"].as_str().unwrap();
        windows(bench, commit, "success", "windows-check");
        for proof in run["proofs"].as_array().into_iter().flatten() {
            if let Some(id) = proof["build"].as_str() {
                self.pass(bench, id).await;
            }
        }
    }
}

/// `evt.owner.answer` with this body, from `sender`.
pub fn answer(bench: &Bench, seq: u64, sender: &str, repo: Option<&str>, body: Value) -> Message {
    let mut env = json!({
        "id": new_id(), "kind": "evt.owner.answer", "v": 1, "time": "20261224T060000Z",
        "sender": sender,
    });
    if let Some(repo) = repo {
        env["about"] = json!({ "repo": repo });
    }
    let whole = json!({ "env": env, "body": body });
    event(bench, seq, whole, "evt.owner.answer.v1")
}

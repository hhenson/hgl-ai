#![cfg(feature = "integration")]

#[path = "live/adaptor.rs"]
mod adaptor;
#[path = "live/dates.rs"]
mod dates;
#[path = "../src/service/tests/forward.rs"]
mod forward;
#[path = "live/jetstream.rs"]
mod jetstream;
#[path = "live/pending.rs"]
mod pending;
#[path = "live/risk.rs"]
mod risk;
#[path = "live/service.rs"]
mod service;

use anyhow::Result;
use hgl_ai_kit::clock::Time;
use hgl_ai_lander::{
    git::{CommitIdentity, GitEndpoint, GitWorkspace, Pushed},
    landing::{MAIN, MARK, Remotes, Staged},
};

/// The source branch of pull request 34, and the ref that counts its moves.
const SOURCE: &str = "refs/heads/author";
const VISIT: &str = "refs/test/visit";
const FACTS: &str = "facts";

/// Make `ws` a forge with the played receiver. Its identity is beside the
/// hook, so no copy of the refs has it.
async fn receive(ws: &GitWorkspace) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let hooks = ws.path().join("hooks");
    std::fs::create_dir_all(&hooks)?;
    let id = hgl_ai_kit::hub::new_id();
    std::fs::write(hooks.join("id"), &id)?;
    std::fs::write(hooks.join(FACTS), "f".repeat(64))?;
    let hook = hooks.join("pre-receive");
    std::fs::write(&hook, include_str!("live/receiver.sh"))?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let options = ["config", "receive.advertisePushOptions", "true"];
    ws.run_checked(&options, None, None).await?;
    Ok(id)
}

/// The visit as the played receiver states it.
fn visit_of(commit: &str, pr: u64) -> String {
    format!("{commit}{pr:024}")
}

/// Every landing that reached the played receiver, as it was stated.
fn attempts(ws: &GitWorkspace) -> Vec<Value> {
    let text = std::fs::read_to_string(ws.path().join("hooks/attempts")).unwrap_or_default();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

struct Rig {
    primary: Arc<GitWorkspace>,
    _mirror: GitWorkspace,
    remote: Remotes,
    staged: Staged,
    mark: String,
    visit: String,
    receiver: String,
}

async fn commit(ws: &GitWorkspace, parents: &[&str], name: &str) -> Result<String> {
    commit_in(ws, parents, &[], name).await
}

async fn commit_in(
    ws: &GitWorkspace,
    parents: &[&str],
    dirs: &[&str],
    name: &str,
) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(name.as_bytes()),
        )
        .await?;
    let mut tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("100644 blob {}\t{name}\n", blob.trim()).as_bytes()),
        )
        .await?;
    for dir in dirs.iter().rev() {
        tree = ws
            .run_checked(
                &["mktree"],
                None,
                Some(format!("040000 tree {}\t{dir}\n", tree.trim()).as_bytes()),
            )
            .await?;
    }
    ws.commit_tree(
        tree.trim(),
        parents,
        name,
        &CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        },
        Time::UNIX_EPOCH,
    )
    .await
}

impl Rig {
    async fn new() -> Result<Self> {
        let primary = Arc::new(GitWorkspace::new().await?);
        let mirror = GitWorkspace::new().await?;
        let endpoint =
            |ws: &GitWorkspace| GitEndpoint::unauthenticated(ws.path().to_str().unwrap());
        let visit = commit(&primary, &[], "visit-1").await?;
        let remote = Remotes::new(endpoint(&primary), endpoint(&mirror)).await?;
        let receiver = receive(&primary).await?;
        let main = commit_in(&primary, &[], &["units", "demo"], "base").await?;
        let head = commit_in(&primary, &[&main], &["units", "demo"], "change").await?;
        primary
            .run_checked(&["update-ref", SOURCE, &head], None, None)
            .await?;
        primary
            .run_checked(&["update-ref", VISIT, &visit], None, None)
            .await?;
        primary
            .run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        primary
            .run_checked(&["update-ref", "refs/pull/34/head", &head], None, None)
            .await?;
        let mark = remote.advance_mark().await?;
        let staged = remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        Ok(Self {
            primary,
            _mirror: mirror,
            remote,
            staged,
            mark,
            visit,
            receiver,
        })
    }
    async fn restart(&self) -> Result<Remotes> {
        Remotes::new(self.remote.forge.clone(), self.remote.mirror.clone()).await
    }

    fn asked(&self) -> Asked {
        Asked {
            receiver: self.receiver.clone(),
            visit: visit_of(&self.visit, 34),
            facts: "f".repeat(64),
            issues: vec![12],
            after: 0,
            trail: Vec::new(),
            moved: None,
            began: 0,
        }
    }

    /// The push of an attempt that binds one place, without the journal.
    async fn push(&self, remote: &Remotes, staged: &Staged, mark: &str) -> Result<String> {
        let (next, _, pushed) = self.push_attempt(remote, staged, mark).await?;
        anyhow::ensure!(pushed.taken, "{}", pushed.output);
        Ok(next)
    }

    async fn push_attempt(
        &self,
        remote: &Remotes,
        staged: &Staged,
        mark: &str,
    ) -> Result<(String, String, Pushed)> {
        let bound = Bound {
            stream: "EVT".into(),
            subject: "evt.forge.pr".into(),
            after: 9,
            created: Time::UNIX_EPOCH,
        };
        let land = Land {
            repo: None,
            issue: None,
            pr: staged.pr,
            base: staged.main.clone(),
            head: staged.head.clone(),
            visit: visit_of(&self.visit, 34),
            by: By::Rules,
            evidence: Some(Evidence {
                issues: vec![],
                facts: "f".repeat(64),
                hub: vec![bound],
                settings: "0".repeat(64),
            }),
        };
        remote.ready(staged, mark).await?;
        let attempt = Attempt::new(&self.receiver, &hgl_ai_kit::hub::new_id(), Some(land));
        let next = remote.mark(mark, &attempt).await?;
        let pushed = remote.land(staged, mark, &next).await?;
        Ok((next, attempt.nonce, pushed))
    }
}

#[tokio::test]
async fn lost_reply_after_atomic_move_finishes_the_identical_merge() -> Result<()> {
    let r = Rig::new().await?;
    let m = &r.staged.merge;
    assert_eq!(r._mirror.resolve_commit("refs/landing/34").await?, *m);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    let next = r.push(&r.remote, &r.staged, &r.mark).await?;
    assert_ne!(next, r.mark);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, *m);
    assert_eq!(r.primary.resolve_commit(MARK).await?, next);
    // No checkpoint after the push. Recovery uses a fresh object store.
    let later = commit(&r.primary, &[m], "later").await?;
    r.primary
        .run_checked(&["update-ref", MAIN, &later], None, None)
        .await?;
    let restarted = r.restart().await?;
    let (mark, landed) = restarted.resume(&r.staged, &r.mark, &r.receiver).await?;
    assert!(landed);
    assert_ne!(mark, next);
    // It is known to have landed before the second host has it.
    let shown = restarted.ws.remote_ref(&restarted.mirror, MAIN).await?;
    assert_eq!(shown, None);
    restarted.mirror_main(m, &r.receiver).await?;
    assert_eq!(r._mirror.resolve_commit(MAIN).await?, *m);
    assert!(
        r.restart()
            .await?
            .resume(&r.staged, &r.mark, &r.receiver)
            .await?
            .1
    );
    assert_eq!(r.primary.resolve_commit(MAIN).await?, later);
    Ok(())
}

#[tokio::test]
async fn lost_push_fenced_before_read_rejects_the_late_move_whole() -> Result<()> {
    let r = Rig::new().await?;
    let restart = r.restart().await?;
    let (new, landed) = restart.resume(&r.staged, &r.mark, &r.receiver).await?;
    assert!(!landed);
    assert!(r.push(&r.remote, &r.staged, &r.mark).await.is_err());
    assert_eq!(r.primary.resolve_commit(MARK).await?, new);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    let again = restart
        .stage(34, &r.staged.main, &r.staged.head, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(again, r.staged);
    Ok(())
}

#[tokio::test]
async fn recovery_verifies_both_parents_in_order_and_tree_before_mirroring() -> Result<()> {
    let r = Rig::new().await?;
    let mut invalid = r.staged.clone();
    invalid.merge.clone_from(&invalid.main);
    assert!(
        r.restart()
            .await?
            .resume(&invalid, &r.mark, &r.receiver)
            .await
            .is_err()
    );
    let mark = r.remote.advance_mark().await?;
    r.push(&r.remote, &r.staged, &mark).await?;
    let mut wrong = r.staged.clone();
    std::mem::swap(&mut wrong.head, &mut wrong.main);
    assert!(
        r.restart()
            .await?
            .resume(&wrong, &r.mark, &r.receiver)
            .await
            .is_err()
    );
    wrong = r.staged.clone();
    wrong.tree = r.primary.tree_of(&wrong.main).await?;
    assert_ne!(wrong.tree, r.staged.tree);
    assert!(
        r.restart()
            .await?
            .resume(&wrong, &r.mark, &r.receiver)
            .await
            .is_err()
    );
    assert_eq!(r.remote.ws.remote_ref(&r.remote.mirror, MAIN).await?, None);
    assert!(
        r.restart()
            .await?
            .resume(&r.staged, &r.mark, &r.receiver)
            .await?
            .1
    );
    Ok(())
}

#[tokio::test]
async fn a_new_base_or_head_blocks_both_updates() -> Result<()> {
    for changed in [MAIN, "refs/pull/34/head"] {
        let r = Rig::new().await?;
        let other = commit(&r.primary, &[&r.staged.main], "other").await?;
        r.primary
            .run_checked(&["update-ref", changed, &other], None, None)
            .await?;
        assert!(r.push(&r.remote, &r.staged, &r.mark).await.is_err());
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        assert_eq!(
            r.primary.resolve_commit(MAIN).await?,
            if changed == MAIN {
                other
            } else {
                r.staged.main
            }
        );
    }
    Ok(())
}

use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_lander::{
    attempt::{Attempt, Bound, By, Evidence, Land},
    count::Fate,
    evidence::{Checked, Target},
    journal::{Asked, Gate, Journal, Saved, Work, Works},
    queue::Withdrawal,
    review_facts::MainFact,
    review_judge::{Limits, judge},
    review_policy::PolicyDoc,
};

use hgl_ai_kit::{Hub, Message, Place};
use serde_json::{Value, json};
use std::sync::Arc;

struct Peers {
    events: Vec<Message>,
    settings: tempfile::NamedTempFile,
    asked: Asked,
    work: Works,
    /// What the played adaptor reads: the events of the last gate.
    given: Arc<std::sync::Mutex<Vec<Message>>>,
    adaptor: adaptor::Adaptor,
    _playing: adaptor::Playing,
}
static NO_ISSUES: std::sync::LazyLock<hgl_ai_lander::risk::Issues> =
    std::sync::LazyLock::new(Default::default);
static NO_REPOSITORIES: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
static HOLD_LABELS: std::sync::LazyLock<[String; 2]> =
    std::sync::LazyLock::new(|| ["hold", "freeze"].map(String::from));
impl Peers {
    fn gate(&self) -> Gate<'_, Message> {
        *self.given.lock().unwrap() = self.events.clone();
        Gate {
            asked: Ok(&self.asked),
            events: &self.events,
            passed: &[],
            settings: self.settings.path(),
            scope: &["units/demo/base", "units/demo/change"],
            full_repo: "acme/demo",
            issues: &NO_ISSUES,
            risk_wait: chrono::Duration::seconds(30),
            write_v5: false,
            write_scoped: false,
            write_v9: &NO_REPOSITORIES,
            hold_labels: &|| HOLD_LABELS.to_vec(),
            wait_labels: &[],
            started: false,
            limits: Limits::default(),
            unit: "demo",
            rows: None,
            checks: None,
            work: &self.work,
            revoked: &|_, _| false,
            news: &|| false,
            held: &|| Box::pin(async { Ok(()) }),
        }
    }
}
async fn dispatch_inputs<'a>(r: &'a Rig, hub: &MemoryHub) -> Result<(Message, Checked<'a>, Peers)> {
    for unit in [
        include_str!("../../../contracts/forge/hub.toml"),
        include_str!("../../../contracts/owner/hub.toml"),
    ] {
        hub.rights(&toml::from_str(unit)?);
    }
    let forge = Arc::new(hub.connect("forge"));
    gate_inputs(r, &hub.connect("builder"), &hub.connect("tester"), forge).await
}

async fn gate_inputs<'a>(
    r: &'a Rig,
    builder: &dyn Hub,
    tester: &dyn Hub,
    forge: Arc<dyn Hub>,
) -> Result<(Message, Checked<'a>, Peers)> {
    let mut ask = Message::decode(
        include_bytes!(
            "../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
        ),
        Place::new("REQ", 1),
    )
    .unwrap();
    ask.env.about.as_mut().unwrap().head = Some(r.staged.head.clone());
    let mut writer = Message::decode(
        include_bytes!("../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json"),
        Place::new("EVT", 5),
    )
    .unwrap();
    let mut review = Message::decode(
        include_bytes!("../../../contracts/roles/evt.roles.receipt.v2.examples/ok/findings.json"),
        Place::new("EVT", 6),
    )
    .unwrap();
    writer.body["family"] = json!("gpt");
    writer.body["start_head"] = json!(r.staged.main);
    writer.body["end_head"] = json!(r.staged.head);
    let about = review.env.about.as_mut().unwrap();
    about.issue = Some(12);
    about.pr = Some(34);
    about.head = Some(r.staged.head.clone());
    let seat = json!({"kind":"worker","role":"review","repo":"demo","issue":12});
    review.env.seat = None;
    review.env.account = Some("review-a".into());
    review.env.model = Some("gemini-4-neon".into());
    review.env.seat_parts = Some(serde_json::from_value(seat.clone()).unwrap());
    review.body = json!({"pr":34,"repo":"demo","head":r.staged.head,"main":r.staged.main,
        "reviewer":seat,"family":"gemini","model":"gemini-4-neon","verdict":"clean",
        "evidence":"reviewed merge","receipt_checkout":{"base":"main","request":20,"main":r.staged.main}});
    let t = Target {
        repo: "demo",
        pr: 34,
        issue: 12,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let mut events = tier::events(t);
    for m in &mut events {
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
    }
    events[0].body["number"] = json!(12);
    events[2].body["files"] = json!(["units/demo/base", "units/demo/change"]);
    events.extend([writer, review]);
    let mut built = Message::decode(
        include_bytes!("../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
        Place::new("EVT", 7),
    )
    .unwrap();
    built.env.about = ask.env.about.clone();
    let mut run: Value = serde_json::from_str(include_str!(
        "../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))?;
    for d in [&mut built.body, &mut run] {
        d["head"] = json!(r.staged.head);
        d["base_sha"] = json!(r.staged.main);
        d["tree"] = json!(r.staged.tree);
    }
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/req.builder.run.v2.examples/ok/gate.json"
    ))?;
    request["env"]["about"] = json!(ask.env.about);
    for k in ["id", "repo", "unit", "head"] {
        request["body"][k] = built.body[k].clone();
    }
    request["body"]["base"] = json!(r.staged.main);
    request["body"]["issue"] = json!(34);
    let mut build = built.body.clone();
    build["asked"] = json!({"request":request});
    let mut tested = built.clone();
    tested.env.id = "verdict".into();
    tested.env.sender = "tester".into();
    tested.env.kind = "evt.tester.verdict".into();
    tested.env.v = 1;
    tested.place.seq = 8;
    tested.body = run.clone();
    tested.body.as_object_mut().unwrap().remove("asked");
    tested.body["word"] = json!("pass");
    for (hub, kind, d) in [(builder, "build", build), (tester, "run", run)] {
        let sender = hub.identity();
        let key = format!("doc.{sender}.{kind}.{}", d["id"].as_str().unwrap());
        hub.doc_create(&key, d).await?;
    }
    let mut threads = Message::decode(
        include_bytes!(
            "../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
        ),
        Place::new("EVT", 9),
    )
    .unwrap();
    threads.env.about = ask.env.about.clone();
    events.extend([built, tested, threads]);
    let facts = Checked::check(
        t,
        &["complexity:complex".into(), "risk:ordinary".into()],
        &events,
        |s| s == r.staged.main,
        |_| unreachable!(),
        |_, _| false,
    )
    .unwrap();
    let settings = tempfile::NamedTempFile::new()?;
    std::fs::write(
        settings.path(),
        "[landing]\noverriders=[]\n[github.gate.demo]\ntier3_paths=[]\n[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n",
    )?;
    let work = [(
        ("demo".into(), "linux-x86_64".into()),
        Work {
            build: 7,
            verdict: 8,
            build_recipe: 41,
            test_recipe: 7,
            packed: std::collections::BTreeMap::new(),
            base: None,
        },
    )]
    .into();
    let given = Arc::new(std::sync::Mutex::new(events.clone()));
    let (adaptor, _playing) = adaptor::Adaptor::play(forge, adaptor::Events::Given(given.clone()));
    Ok((
        ask,
        facts,
        Peers {
            asked: r.asked(),
            given,
            adaptor,
            _playing,
            settings,
            events,
            work,
        },
    ))
}

/// A dispatch that read EVT as far as its gate did.
trait Attempts {
    async fn attempt(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_, Message>,
        current: impl AsyncFn() -> Result<u64>,
    ) -> Result<()>;
}

impl Attempts for Journal {
    async fn attempt(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_, Message>,
        current: impl AsyncFn() -> Result<u64>,
    ) -> Result<()> {
        let read = gate.events.iter().map(|m| m.place.seq).max().unwrap();
        let proof = self
            .proving(remote, gate, &staged)
            .await?
            .wait(gate)
            .await?;
        self.dispatch(remote, staged, mark, gate, &proof, || current(), || read)
            .await
    }
}

async fn dispatch(journal: &mut Journal, r: &Rig, peers: &Peers, through: u64) -> Result<()> {
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(through),
        )
        .await
}

/// The EVT tail. The hub also stores the requests to the forge.
fn last_event(hub: &MemoryHub) -> u64 {
    let stored = hub.stored();
    let events = stored.iter().filter(|m| m.place.stream == "EVT");
    events.map(|m| m.place.seq).max().unwrap()
}

const KEY: &str = "doc.lander.dispatch.demo";
const TTL: chrono::Duration = chrono::Duration::seconds(60);
const DEC14: &str =
    include_str!("../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-14.json");
const DEC19: &str =
    include_str!("../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-19.json");

async fn reject_corrupt(mut value: Value) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    value.as_object_mut().unwrap().remove("_lease");
    h.doc_create(KEY, value).await?;
    assert!(Journal::acquire(h, "demo", "restart", TTL).await.is_err());
    Ok(())
}

#[tokio::test]
async fn lost_reply_and_changed_rules_keep_the_successful_decision_once() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    let r = Rig::new().await?;
    let (mut msg, facts, peers) = dispatch_inputs(&r, &hub).await?;
    let rules = hub.connect("rules");
    let rev = rules
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let old = PolicyDoc::read(h.as_ref(), &Limits::default())
        .await
        .unwrap();
    let check = judge(Ok(&old), &facts.change, &facts.receipts);
    assert!(check.holds(), "{check}");
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let mut stale = r.staged.clone();
    stale.main = "f".repeat(40);
    assert!(
        journal
            .attempt(
                &r.remote,
                stale,
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9)
            )
            .await
            .is_err()
    );
    assert!(journal.record().is_none());
    assert!(!journal.queue().asks()[0].under_way);
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(9),
        )
        .await?;
    assert!(
        journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9)
            )
            .await
            .is_err()
    );
    let saved = journal.record().unwrap();
    assert_eq!(saved.review, check);
    let public = "doc.lander.queue.demo";
    let view = h.doc_get(public).await?.unwrap().value;
    assert_eq!(view, journal.queue().document());
    assert_eq!(view["asks"][0]["under_way"], true);
    assert_eq!(view["asks"][0]["issue"], 12);
    let id = saved.landed_id();
    let doc = h.doc_get(KEY).await?.unwrap();
    for (path, bad) in [
        ("/attempt/staged/merge", json!(r.staged.main)),
        ("/attempt/staged/merge", json!(r.staged.head)),
        ("/attempt/unit/platforms", json!([])),
        ("/attempt/unit/platforms", json!(["other"])),
        ("/attempt/ask/issue", json!(99)),
        ("/asks/0/revision", json!(1)),
        ("/attempt", Value::Null),
    ] {
        let mut corrupt = doc.value.clone();
        *corrupt.pointer_mut(path).unwrap() = bad;
        reject_corrupt(corrupt).await?;
    }
    // A real push took place, but that cannot make a broken decision valid.
    let stage = &doc.value["attempt"]["review"]["outcome"]["holds"]["stages"][0];
    let mut repeated_seq = stage.clone();
    repeated_seq["stage"] = json!("another");
    let mut repeated_stage = stage.clone();
    repeated_stage["seq"] = json!(99);
    for (path, bad) in [
        ("/revision", json!(0)),
        ("/outcome/holds/rule", json!("")),
        ("/outcome/holds/path", json!("")),
        ("/outcome/holds/stages", json!([])),
        ("/outcome/holds/stages", json!([stage, repeated_seq])),
        ("/outcome/holds/stages", json!([stage, repeated_stage])),
        ("/outcome/holds/stages/0/seq", json!(0)),
        ("/outcome/holds/stages/0/seat", json!("")),
        ("/outcome/holds/stages/0/family", json!("")),
        ("/outcome/holds/stages/0/model", json!("")),
    ] {
        let mut corrupt = doc.value.clone();
        *corrupt["attempt"]["review"].pointer_mut(path).unwrap() = bad;
        reject_corrupt(corrupt).await?;
    }

    let ask = &saved.ask;
    let item =
        json!({"id":ask.request,"at":ask.revision,"head":ask.head,"pr":ask.pr,"repo":ask.repo});
    assert_eq!(journal.withdraw(&item).await?, Withdrawal::Reconcile);
    let next = rules
        .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, rev)
        .await?;
    let new = PolicyDoc::read(h.as_ref(), &Limits::default())
        .await
        .unwrap();
    assert_eq!(new.revision(), next.0);
    let current = judge(Ok(&new), &facts.change, &facts.receipts);
    assert!(!current.holds());
    clock.advance(TTL);
    let restarted = r.restart().await?;
    let mut second = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    assert!(journal.finish(&r.remote).await.is_err());
    let settled = second.recover(&restarted).await?.unwrap();
    assert_eq!(settled.review, check);
    let settled = second.recover(&restarted).await?.unwrap();
    assert_eq!(settled.review, check);
    assert!(h.fetch(&id).await?.is_none());
    // Cut the settlement after both refreshes and publication.
    hub.cut(KEY, 2);
    assert!(second.finish(&restarted).await.is_err());
    let event = h.fetch(&id).await?.unwrap();
    assert_eq!(event.env.about, msg.env.about);
    assert_eq!(event.body["review"]["revision"], rev.0);
    assert_eq!(event.body["review"]["stages"][0]["seat"]["issue"], 12);
    assert_eq!(
        event.body["units"],
        json!([{"unit":"demo","platforms":["linux-x86_64"]}])
    );
    assert!(second.queue().asks()[0].under_way);
    clock.advance(TTL);
    let mut again = Journal::acquire(h.clone(), "demo", "third", TTL).await?;
    hub.cut("evt.lander.landed", 0);
    again.finish(&restarted).await?;
    assert_eq!(h.fetch(&id).await?.unwrap().place, event.place);
    assert!(again.queue().asks().is_empty());
    assert_eq!(
        h.doc_get(public).await?.unwrap().value,
        json!({"repo":"demo","asks":[]})
    );
    assert!(again.recover(&restarted).await?.is_none());
    msg.env.id = "retry".into();
    msg.place.seq += 1;
    again.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let refusal = again
        .attempt(
            &restarted,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(9),
        )
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refusal, current.to_string());
    assert!(refusal.contains(&format!("policy r{next}")) && refusal.contains("final missing"));
    Ok(())
}

#[tokio::test]
async fn missed_attempt_settles_only_after_fencing_and_never_publishes() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let r = Rig::new().await?;
    let (mut msg, _, peers) = dispatch_inputs(&r, &hub).await?;
    let mut journal = Journal::acquire(h.clone(), "demo", "one", TTL).await?;
    msg.env.about.as_mut().unwrap().issue = None;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    assert!(
        journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9)
            )
            .await
            .is_err()
    );
    assert!(journal.record().is_none());
    journal
        .withdraw(&json!({"repo":"demo","pr":34,"head":r.staged.head,"at":1,"id":msg.env.id}))
        .await?;
    msg.env.about.as_mut().unwrap().issue = Some(12);
    msg.env.id = "bound".into();
    msg.place.seq += 1;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    hub.cut(KEY, 3);
    assert!(
        journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9)
            )
            .await
            .is_err()
    );
    let id = journal.record().unwrap().landed_id();
    clock.advance(TTL);
    let mut next = Journal::acquire(h.clone(), "demo", "two", TTL).await?;
    assert!(next.recover(&r.restart().await?).await?.is_none());
    assert!(!next.queue().asks()[0].under_way);
    assert_eq!(next.queue().asks()[0].revision, 3);
    assert!(journal.recover(&r.remote).await.is_err());
    assert!(h.fetch(&id).await?.is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    Ok(())
}

/// Nobody can tell the next holder that nothing was pushed (#3359).
#[tokio::test]
async fn a_lease_lost_between_the_save_and_the_push_is_not_counted_against_the_hub() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = fences::ready(&hub, &r).await?;
    let reads = std::cell::Cell::new(0);
    let position = async || {
        reads.set(reads.get() + 1);
        // At the second check, after the save.
        if reads.get() == 2 {
            clock.advance(TTL);
        }
        Ok(9)
    };
    let (staged, mark, gate) = (r.staged.clone(), r.mark.clone(), peers.gate());
    let sent = journal.attempt(&r.remote, staged, mark, &gate, position);
    assert!(sent.await.is_err());
    assert!(journal.record().is_some());
    assert!(attempts(&r.primary).is_empty());
    let h = Arc::new(hub.connect("lander"));
    let mut next = Journal::acquire(h, "demo", "second", TTL).await?;
    assert!(next.recover(&r.restart().await?).await?.is_none());
    let counted = next.counted();
    assert!(counted.outcomes().eq([&Fate::Lost]));
    assert!(!counted.over(1, 0));
    let line = counted.line(20);
    assert!(
        line.contains("0 unknown, 1 not known whether pushed"),
        "{line}"
    );
    Ok(())
}

#[tokio::test]
async fn main_disjoint_global_overlap_shared_then_reverted_and_renamed() -> Result<()> {
    use hgl_ai_lander::evidence::main_carries;
    let ws = GitWorkspace::new().await?;
    let author = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    let tree = ws.run_checked(&["mktree"], None, Some(b"")).await?;
    let base = ws
        .commit_tree(tree.trim(), &[], "base", &author, Time::UNIX_EPOCH)
        .await?;
    let head = commit(&ws, &[&base], "mine").await?;
    let main = commit(&ws, &[&base], "other").await?;
    assert_eq!(
        main_carries(&ws, &head, &base, &main, &[]).await?,
        MainFact::Disjoint
    );
    assert!(matches!(
        main_carries(&ws, &head, &base, &main, &["other".into()]).await?,
        MainFact::NotCarried(_)
    ));
    let touched = ws
        .commit_tree(
            &ws.tree_of(&head).await?,
            &[&base],
            "also touched",
            &author,
            Time::UNIX_EPOCH,
        )
        .await?;
    assert!(matches!(
        main_carries(&ws, &head, &base, &touched, &[]).await?,
        MainFact::NotCarried(_)
    ));
    let reverted = ws
        .commit_tree(tree.trim(), &[&head], "reverted", &author, Time::UNIX_EPOCH)
        .await?;
    assert!(matches!(
        main_carries(&ws, &head, &base, &reverted, &[]).await?,
        MainFact::NotCarried(_)
    ));
    // Removing a file of the head before the reviewed base can still move
    // the head's edits, even if the next diff shows only a new name.
    let deleted = ws
        .commit_tree(tree.trim(), &[&head], "removed", &author, Time::UNIX_EPOCH)
        .await?;
    let renamed = commit(&ws, &[&head], "new-name").await?;
    let later = commit(&ws, &[&renamed], "newer-name").await?;
    assert!(matches!(
        main_carries(&ws, &deleted, &renamed, &later, &[]).await?,
        MainFact::NotCarried(_)
    ));
    Ok(())
}

#[path = "live/tier.rs"]
mod tier;

fn frozen_rules() -> Result<Value> {
    let mut doc: Value = serde_json::from_str(DEC14)?;
    doc["freezes"] = json!({"demo":{"reason":"release","by":"owner","at":"20261218T000000Z"}});
    Ok(doc)
}

/// One stage that a clean receipt from before a finding still fills.
fn earlier_credit_rules() -> Result<Value> {
    let mut doc: Value = serde_json::from_str(DEC14)?;
    let stage = json!({"id":"only","proof":["bridge"],"main":"current"});
    doc["review"] = json!({"rule":[{"id":"any","path":[{"id":"one","stage":[stage]}]}]});
    Ok(doc)
}

/// Another seat's answer to its own checkout request.
fn second_review(clean: &Message, id: &str, request: u64, verdict: &str) -> Result<Message> {
    let mut m = clean.clone();
    m.env.id = id.into();
    m.env.account = Some("review-b".into());
    m.body["reviewer"]["role"] = json!("review-alt");
    m.env.seat_parts = Some(serde_json::from_value(m.body["reviewer"].clone())?);
    m.body["receipt_checkout"]["request"] = json!(request);
    m.body["verdict"] = json!(verdict);
    if verdict == "findings" {
        m.body["findings"] = json!([{"rule":"PC-10"}]);
    }
    Ok(m)
}

#[tokio::test]
async fn a_repository_freeze_blocks_before_save_until_its_exact_end() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, peers) = dispatch_inputs(&r, &hub).await?;
    let mut doc = frozen_rules()?;
    doc["freezes"]["demo"]["until"] = json!("20261218T000001Z");
    let rev = hub
        .connect("rules")
        .doc_create("doc.rules.rules", doc)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let dispatch = async |journal: &mut Journal| {
        journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9),
            )
            .await
    };
    let refusal = dispatch(&mut journal).await.unwrap_err();
    assert_eq!(
        refusal.to_string(),
        format!("repository frozen at rules r{rev}")
    );
    assert!(journal.record().is_none());
    assert!(!journal.queue().asks()[0].under_way);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    clock.advance(chrono::Duration::seconds(1));
    dispatch(&mut journal).await?;
    assert_eq!(journal.record().unwrap().review.revision, Some(rev.0));
    journal.finish(&r.remote).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
    Ok(())
}

#[tokio::test]
async fn changed_evidence_after_save_requires_reconciliation_without_a_push() -> Result<()> {
    for change in [
        "tail",
        "work",
        "rules",
        "freeze",
        "settings",
        "takeover",
        "revocation",
    ] {
        let (hub, clock) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, peers) = dispatch_inputs(&r, &hub).await?;
        let h = Arc::new(hub.connect("lander"));
        let rules = hub.connect("rules");
        let rev = rules
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        use std::sync::atomic::{AtomicBool, Ordering};
        let first = AtomicBool::new(true);
        let mut gate = peers.gate();
        // Simulate a changed exclusion on the second check, after saving
        // the attempt. The protected settings reader awaits #2645.
        let revoked = |sender: &str, seq| {
            change == "revocation"
                && !first.load(Ordering::Relaxed)
                && sender == "bridge.host-a"
                && seq <= 6
        };
        gate.revoked = &revoked;
        let position = async || {
            if !first.swap(false, Ordering::Relaxed) {
                match change {
                    "tail" => return Ok(10),
                    "freeze" => {
                        rules
                            .doc_update("doc.rules.rules", frozen_rules()?, rev)
                            .await?;
                    }
                    "rules" => {
                        rules
                            .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, rev)
                            .await?;
                    }
                    "settings" => std::fs::write(peers.settings.path(), "")?,
                    "takeover" => clock.advance(TTL),
                    // The exclusion alone refuses, whatever the tail says.
                    "revocation" => {}
                    _ => {
                        let key = "doc.builder.build.20261220-070100-ab0005";
                        let builder = hub.connect("builder");
                        let mut doc = builder.doc_get(key).await?.unwrap();
                        doc.value["status"] = json!("failed");
                        builder.doc_update(key, doc.value, doc.revision).await?;
                    }
                }
            }
            Ok(9)
        };
        let result = journal
            .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
            .await;
        let refusal = result.unwrap_err().to_string();
        if change == "freeze" {
            let updated = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
            assert_eq!(refusal, format!("repository frozen at rules r{updated}"));
        }
        if change == "revocation" {
            for detail in [
                "first missing",
                "seq 6",
                "revoked bridge identity bridge.host-a",
            ] {
                assert!(refusal.contains(detail), "{refusal}");
            }
        }
        if change == "rules" {
            let updated = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
            assert!(
                refusal.contains(&format!("policy r{updated}"))
                    && refusal.contains("final missing"),
                "{refusal}"
            );
            let retry = journal
                .attempt(
                    &r.remote,
                    r.staged.clone(),
                    r.mark.clone(),
                    &peers.gate(),
                    async || Ok(9),
                )
                .await
                .unwrap_err();
            assert!(retry.to_string().contains("queue front changed"), "{retry}");
        }
        assert!(journal.record().is_some(), "{change}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        clock.advance(TTL);
        let mut next = Journal::acquire(h, "demo", "second", TTL).await?;
        assert!(next.recover(&r.restart().await?).await?.is_none());
        assert!(!next.queue().asks()[0].under_way);
    }
    Ok(())
}

#[path = "live/independence.rs"]
mod independence;

#[path = "live/waiver.rs"]
mod waiver;

#[tokio::test]
async fn only_a_current_zero_from_forge_clears_blocking_threads() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let zero = peers.events.pop().unwrap();
    peers.events[3].body["unresolved"] = json!(0);
    let refuse = async |peers: &Peers, journal: &mut Journal, why: &str| -> Result<()> {
        let err = dispatch(journal, &r, peers, peers.events.len() as u64)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        Ok(())
    };
    refuse(&peers, &mut journal, "missing blocking").await?;
    let mut blocked = Message::decode(
        include_bytes!("../../../contracts/forge/evt.forge.review.v1.examples/ok/changes.json"),
        Place::new("EVT", 10),
    )
    .unwrap();
    blocked.env.about = zero.env.about.clone();
    let mut replay = zero.clone();
    replay.place.seq = 11;
    peers.events.extend([zero.clone(), blocked.clone(), replay]);
    peers.events.reverse();
    refuse(&peers, &mut journal, "2 blocking").await?;
    for field in ["sender", "repo", "pr", "head"] {
        let mut other = blocked.clone();
        other.env.id = format!("other-{field}");
        other.place.seq = peers.events.len() as u64 + 1;
        other.body["blocking"] = json!(0);
        let about = other.env.about.as_mut().unwrap();
        match field {
            "sender" => other.env.sender = "tester".into(),
            "repo" => about.repo = Some("other".into()),
            "pr" => about.pr = Some(35),
            _ => about.head = Some("b".repeat(40)),
        }
        peers.events.push(other);
        refuse(&peers, &mut journal, "2 blocking").await?;
    }
    let mut unknown = zero.clone();
    unknown.env.id = "unknown".into();
    unknown.place.seq = peers.events.len() as u64 + 1;
    unknown.body["blocking"] = Value::Null;
    peers.events.push(unknown);
    refuse(&peers, &mut journal, "unknown blocking").await?;
    for field in ["version", "count", "closed", "other-visit"] {
        let mut bad = zero.clone();
        bad.place.seq = peers.events.len() as u64 + 1;
        bad.env.id = format!("bad-{field}");
        match field {
            "version" => bad.env.v = 2,
            "count" => bad.body["blocking"] = json!(-1),
            "closed" => {
                bad.env.kind = "evt.forge.pr".into();
                bad.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
            }
            _ => bad.env.about.as_mut().unwrap().head = Some("c".repeat(40)),
        }
        peers.events.push(bad);
        let why = if matches!(field, "version" | "count") {
            "invalid blocking"
        } else {
            "missing blocking"
        };
        refuse(&peers, &mut journal, why).await?;
        peers.events.pop();
    }
    let mut clear = blocked;
    clear.env.id = "fresh-review".into();
    clear.place.seq = peers.events.len() as u64 + 1;
    clear.body["review"] = json!(57);
    clear.body["verdict"] = json!("commented");
    clear.body["blocking"] = json!(0);
    peers.events.push(clear);
    dispatch(&mut journal, &r, &peers, peers.events.len() as u64).await?;
    journal.finish(&r.remote).await?;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
    Ok(())
}

#[tokio::test]
async fn only_independent_signoffs_can_request_git_reads_at_dispatch() -> Result<()> {
    for self_signoff in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        hub.connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

        let writer = &mut peers.events[4].body;
        writer["family"] = json!("claude");
        if self_signoff {
            writer["seat"] = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
            writer["role"] = json!("architect");
        }
        let mut signoff = Message::decode(
            include_bytes!(
                "../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
            ),
            Place::new("EVT", 10),
        )
        .unwrap();
        signoff.env.seat = Some("architect".into());
        signoff.env.sender = "bridge.host-b".into();
        let about = signoff.env.about.as_mut().unwrap();
        about.head = Some(r.staged.head.clone());
        about.pr = Some(34);
        signoff.body["pr"] = json!(34);
        signoff.body["head"] = json!(r.staged.head);
        signoff.body["main"] = json!(r.staged.main);
        signoff.body["review_base"] = json!(r.staged.tree);
        peers.events.push(signoff);
        let result = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(10),
            )
            .await;
        if self_signoff {
            result?;
            let id = journal.record().unwrap().landed_id();
            journal.finish(&r.remote).await?;
            let landed = h.fetch(&id).await?.unwrap();
            assert_eq!(landed.body["review"]["stages"][0]["seq"], 6);
        } else {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("could not verify Git commit"),
                "{err}"
            );
            // With a required architect bar, neither the excluded original
            // nor its new-ID copy may trigger ancestry checks or supply credit.
            let file = peers.settings.path();
            let settings = std::fs::read_to_string(file)?;
            std::fs::write(
                file,
                settings.replace("tier3_paths=[]", "tier3_paths=[]\nowner_bar=true"),
            )?;
            let mut copy = peers.events.last().unwrap().clone();
            copy.env.id = "copied-signoff".into();
            copy.place.seq = 11;
            peers.events.push(copy);
            let mut gate = peers.gate();
            gate.revoked = &|sender, seq| sender == "bridge.host-b" && seq <= 10;
            let err = journal
                .attempt(
                    &r.remote,
                    r.staged.clone(),
                    r.mark.clone(),
                    &gate,
                    async || Ok(11),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("missing architect signoff at EVT 10"), "{err}");
            assert!(
                err.contains("revoked bridge identity bridge.host-b"),
                "{err}"
            );
            assert!(journal.record().is_none());
            assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
            assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        }
    }
    Ok(())
}

#[tokio::test]
async fn revoked_review_cannot_request_git_reads_at_dispatch() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

    let mut copy = peers.events[5].clone();
    copy.env.id = "other-review".into();
    copy.env.sender = "bridge.host-b".into();
    copy.place.seq = 10;
    copy.body["receipt_checkout"]["request"] = json!(21);
    copy.body["review_base"] = json!(r.staged.tree);
    peers.events.push(copy);

    // An eligible delta still propagates Git errors, even with a good review.
    let mut gate = peers.gate();
    gate.revoked = &|sender, seq| sender == "bridge.host-b" && seq <= 9;
    let err = journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &gate,
            async || Ok(10),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("could not verify Git commit"),
        "{err}"
    );
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);

    gate.revoked = &|sender, seq| sender == "bridge.host-b" && seq <= 10;
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &gate,
            async || Ok(10),
        )
        .await?;
    let id = journal.record().unwrap().landed_id();
    journal.finish(&r.remote).await?;
    let landed = h.fetch(&id).await?.unwrap();
    assert_eq!(landed.body["review"]["stages"][0]["seq"], 6);
    Ok(())
}

#[path = "live/fences.rs"]
mod fences;

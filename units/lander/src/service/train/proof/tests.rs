//! Scripted work records of a train of `bravo`, on Linux, then `alpha`, on both platforms.
use super::*;
use crate::plan::Told;
use crate::service::train::formation::tests::{gated, member, whole};
use hgl_ai_kit::{Place, hub::memory::MemoryHub};
use std::slice::from_ref;

const PLAN: &str = "[[step]]\nname='unit'\n";

/// The statements and the records of one pair. `more` is work behind a reuse.
struct Pair {
    built: Value,
    verdict: Value,
    build: Value,
    run: Value,
    more: Vec<(&'static str, Value)>,
    earlier: Vec<Value>,
    /// How many of the two events were stated.
    said: usize,
}

fn drop_key(d: &mut Value, key: &str) {
    d.as_object_mut().unwrap().remove(key);
}

impl Pair {
    /// What the builder and the tester record and state for this request.
    fn of(tree: &str, revision: u64, job: &Draft) -> Self {
        let body = &job.body;
        let id = body["id"].as_str().unwrap();
        let about = json!(job.about);
        let mut built = fixture!("builder/evt.builder.built.v2.examples/ok/gate");
        for key in ["id", "repo", "head", "unit", "platform", "arch"] {
            built["body"][key] = body[key].clone();
        }
        built["body"]["base_sha"] = body["base"].clone();
        built["body"]["tree"] = json!(tree);
        built["env"]["id"] = json!(format!("built-{id}"));
        built["env"]["about"] = about.clone();
        built["env"]["sender"] = json!("builder.build-a");
        let mut request = fixture!("builder/req.builder.run.v2.examples/ok/gate");
        request["env"]["id"] = json!(job.id);
        request["env"]["about"] = about.clone();
        request["body"] = body.clone();
        let mut run = fixture!("tester/doc.tester.run.v2.examples/ok/gate");
        for key in [
            "repo", "head", "unit", "platform", "arch", "base_sha", "tree",
        ] {
            run[key] = built["body"][key].clone();
        }
        run["id"] = json!(format!("{}-{}", &id[..15], &id[16..]).replace("-0", "-1"));
        run["build"] = json!(id);
        run["recipe_rev"] = json!(revision);
        run["asked"]["event"]["build"] = json!(id);
        run["asked"]["event"]["id"] = built["env"]["id"].clone();
        run["asked"]["event"]["unit"] = body["unit"].clone();
        if body["unit"] == plan::REPOSITORY {
            built["body"]["compared"] = body["base"].clone();
            built["body"]["test_plan"] = json!([{"name":"unit"}]);
            run["test_plan"] = built["body"]["test_plan"].clone();
        }
        let mut build = built["body"].clone();
        build["asked"] = json!({"request": request});
        build["fingerprint"] = json!("build-inputs");
        build["work_key"] = json!("work");
        let mut verdict = built.clone();
        verdict["env"]["id"] = json!(format!("verdict-{id}"));
        verdict["env"]["sender"] = json!("tester.test-a");
        verdict["env"]["kind"] = json!("evt.tester.verdict");
        verdict["env"]["v"] = json!(1);
        verdict["body"] = run.clone();
        drop_key(&mut verdict["body"], "asked");
        drop_key(&mut verdict["body"], "test_plan");
        verdict["body"]["word"] = json!("pass");
        run["fingerprint"] = json!("test-inputs");
        Self {
            built,
            verdict,
            build,
            run,
            more: Vec::new(),
            earlier: Vec::new(),
            said: 2,
        }
    }

    fn builds(&mut self, key: &str, value: Value) {
        self.built["body"][key] = value.clone();
        self.build[key] = value;
    }

    fn runs(&mut self, key: &str, value: Value) {
        self.verdict["body"][key] = value.clone();
        self.run[key] = value;
    }

    /// The same work as this, done by an earlier gate of the same tip that ended.
    fn reused(&mut self) {
        let (mut maker, mut tested) = (self.build.clone(), self.run.clone());
        let (first, second) = ("20261219-120000-a10001", "20261219-130000-c00002");
        maker["id"] = json!(first);
        maker["asked"]["request"]["env"]["id"] = json!("gate-of-an-earlier-train");
        maker["asked"]["request"]["body"]["id"] = json!(first);
        tested["id"] = json!(second);
        tested["build"] = json!(first);
        tested["asked"]["event"]["build"] = json!(first);
        tested["asked"]["event"]["id"] = json!("built-earlier");
        self.builds(
            "reused",
            json!({"from":first,"host":maker["host"],"how":"pass"}),
        );
        self.runs(
            "reused",
            json!({"from":second,"host":tested["host"],"how":"pass"}),
        );
        self.more = vec![("builder", maker), ("tester", tested)];
    }
}

struct Scene {
    gate: TrainGate,
    planned: Vec<UnitPair>,
    jobs: crate::journal::TrainJobs,
    asked: plan::Asked,
    pairs: Vec<Pair>,
    /// The wait after work that was not run.
    elapsed: chrono::Duration,
    again: chrono::Duration,
}

fn job(draft: &Draft) -> crate::journal::TrainJob {
    crate::journal::TrainJob {
        unit: Some(draft.body["unit"].as_str().unwrap().into()),
        build: draft.body["id"].as_str().unwrap().into(),
        platform: crate::builds::platform(&draft.body),
        until: Time::UNIX_EPOCH,
    }
}

impl Scene {
    fn tip(units: &[&str]) -> Result<(Tip, TrainGate)> {
        let (train, mut tip, mut gate) = gated(units)?;
        gate.restart = Some("this-gate".into());
        if units.last() == Some(&plan::REPOSITORY) {
            let (next, earlier) = train.member_paths.split_last().context("no member")?;
            let change = Change::unit_train(PLAN, earlier, next, &next.merged)?;
            tip.root = Some((change, plan::recipe_rev(PLAN.as_bytes())));
        }
        Ok((tip, gate))
    }

    async fn of(units: &[&str]) -> Result<Self> {
        let (tip, gate) = Self::tip(units)?;
        let read = async |files: &[String]| Ok(vec![Some(PLAN.to_owned()); files.len()]);
        let (_, planned) = tip.unit_plan(&gate, read).await?;
        let jobs = planned
            .iter()
            .map(|pair| (pair.draft.id.clone().unwrap(), job(&pair.draft)))
            .collect();
        let tree = &gate.tip().tree;
        let pairs = planned
            .iter()
            .map(|pair| Pair::of(tree, pair.revision, &pair.draft))
            .collect();
        Ok(Self {
            gate,
            planned,
            jobs,
            asked: plan::Asked::new(),
            pairs,
            elapsed: chrono::Duration::zero(),
            again: chrono::Duration::zero(),
        })
    }

    async fn new() -> Result<Self> {
        Self::of(&["bravo", "alpha"]).await
    }

    async fn prove(&self) -> Result<Proof> {
        let (hub, clock) = MemoryHub::scripted();
        clock.advance(self.elapsed);
        self.prove_on(&hub).await
    }

    async fn prove_on(&self, hub: &MemoryHub) -> Result<Proof> {
        let units: Vec<_> = self
            .gate
            .members
            .iter()
            .map(|m| &*m.targets[0].unit)
            .collect();
        let (tip, _) = Self::tip(&units)?;
        let mut events = Vec::new();
        for pair in &self.pairs {
            let own = [
                ("builder", pair.build.clone()),
                ("tester", pair.run.clone()),
            ];
            for (owner, doc) in own.iter().chain(&pair.more) {
                let kind = if *owner == "builder" { "build" } else { "run" };
                let key = format!("doc.{owner}.{kind}.{}", doc["id"].as_str().unwrap());
                hub.connect(owner).doc_create(&key, doc.clone()).await?;
            }
            for event in pair
                .earlier
                .iter()
                .chain([&pair.built, &pair.verdict].into_iter().take(pair.said))
            {
                let place = Place::new("EVT", 101 + events.len() as u64);
                let event = Message::decode(&serde_json::to_vec(event)?, place);
                events.push(event.map_err(anyhow::Error::msg)?);
            }
        }
        let originals: Vec<_> = events.iter().collect();
        let lander = hub.connect("lander");
        let saved = (&self.jobs, &self.asked);
        tip.prove(
            (&lander, &cancel::Work::default()),
            &self.gate,
            &self.planned,
            saved,
            &originals,
            self.again,
        )
        .await
    }

    async fn passes(&self) -> Vec<DispatchPass> {
        match self.prove().await.unwrap() {
            Proof::Passed(passes) => passes,
            Proof::Waiting(waits) => panic!("{:?}", waits.why),
        }
    }

    async fn refused(&self, expected: &str) {
        let why = self.waits().await.why;
        let why = why.unwrap_or_else(|| panic!("no reason, not {expected}"));
        assert!(why.contains(expected), "{why}, not {expected}");
    }

    async fn waits(&self) -> Waits {
        match self.prove().await.unwrap() {
            Proof::Waiting(waits) => waits,
            Proof::Passed(_) => panic!("passed"),
        }
    }

    /// The builder and the tester did nothing, and the builder's replies are these.
    fn unanswered(mut self, told: &[Told]) -> Result<Self> {
        self.pairs.clear();
        let owner = self.gate.request()?;
        let ids = self
            .planned
            .iter()
            .map(|pair| pair.draft.id.clone().unwrap());
        let replies = told.iter().map(|told| (owner.clone(), told.clone()));
        self.asked = ids.zip(replies).collect();
        Ok(self)
    }
}

#[tokio::test(start_paused = true)]
async fn an_oversized_late_arrival_leaves_an_independent_green_gate_intact() -> Result<()> {
    use crate::journal::ReviewWait;
    use crate::service::train::review::Scan;

    let scene = Scene::of(&["bravo"]).await?;
    let pinned = member(1, "bravo").0;
    let root = member(2, "alpha").0;
    let oversized = member(3, "alpha").0;
    let later = member(4, "alpha").0;
    let queued = [&pinned, &root, &oversized, &later];
    let mut merges = BTreeMap::new();
    for ask in queued {
        merges.insert(
            ask.request.clone(),
            Merges {
                main: scene.gate.tip().main.clone(),
                head: ask.head.clone(),
                tree: format!("{:040x}", ask.pr + 200),
                staged: None,
                paths: None,
            },
        );
    }
    let mut wait = ReviewWait::default();
    wait.exclude(BTreeSet::from([root.request.clone()]));
    let mut cache = BTreeMap::new();
    let mut scan = Scan::new(&mut cache, &queued);
    let failures = scan
        .paths(&mut merges, &|| async { Ok(()) }, async |merge: &Merges| {
            if merge.head == oversized.head {
                return Err(crate::standing::fails(
                    1,
                    "path list exceeds the byte limit",
                ));
            }
            let path = if merge.head == pinned.head {
                "bravo"
            } else {
                "alpha"
            };
            Ok(BTreeSet::from([path.into()]))
        })
        .await?;
    assert_eq!(failures.len(), 1);
    assert!(failures[&oversized.request].1.is::<Unmet>());
    wait.extend(
        &queued,
        &scene.gate.members,
        &[],
        &mut scan,
        || async { Ok(()) },
        async |_: &str, _: &str, _: bool| Ok(false),
    )
    .await?;
    assert!(wait.excluded.contains_key(&later.request));
    let eligible: Vec<_> = queued
        .iter()
        .filter(|ask| {
            !failures.contains_key(&ask.request) && !wait.excluded.contains_key(&ask.request)
        })
        .map(|ask| &ask.request)
        .collect();
    assert_eq!(eligible, [&scene.gate.members[0].request]);
    assert!(!scene.passes().await.is_empty());
    wait.release(&root.request);
    assert!(wait.excluded.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn two_units_on_one_platform_and_one_on_two_are_each_proved_in_order() -> Result<()> {
    let mut scene = Scene::new().await?;
    let passes = scene.passes().await;
    let places: Vec<_> = passes.iter().map(|p| (p.build, p.verdict)).collect();
    assert_eq!(places, [(101, 102), (103, 104), (105, 106)]);
    for (pass, pair) in passes.iter().zip(&scene.pairs) {
        let [build, run] = [&pair.build, &pair.run].map(|d| d["id"].as_str().unwrap());
        let keys: Vec<_> = pass.records.keys().cloned().collect();
        let expected = [
            format!("doc.builder.build.{build}"),
            format!("doc.tester.run.{run}"),
        ];
        assert_eq!(keys, expected);
    }
    let (first, rest) = scene.pairs.split_at_mut(1);
    std::mem::swap(&mut first[0].verdict, &mut rest[0].verdict);
    scene.waits().await;
    let (first, rest) = scene.pairs.split_at_mut(1);
    std::mem::swap(&mut first[0].verdict, &mut rest[0].verdict);
    // One pair is missing, and nothing says why.
    scene.pairs.pop();
    assert_eq!(scene.waits().await.why, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_latest_refusal_follows_events_and_a_valid_pass_still_counts() -> Result<()> {
    let mut scene = Scene::new().await?;
    let (mut tip, _) = Scene::tip(&["bravo", "alpha"])?;
    tip.ask.request = scene.gate.request()?;
    let UnitPair {
        revision,
        draft: first,
        ..
    } = scene.planned[1].clone();
    let mut second = plan::builder_request(
        &tip.ask,
        (scene.gate.after(), None),
        &tip.staged.main,
        "alpha",
        "linux-x86_64",
        first.body["id"].as_str().unwrap(),
        true,
    )?;
    let suffix = &second.body["id"].as_str().unwrap()[16..];
    second.body["id"] = json!(format!("19691231-235959-{suffix}"));
    assert!(second.body["id"].as_str() < first.body["id"].as_str());
    for draft in [&first, &second] {
        scene.jobs.insert(draft.id.clone().unwrap(), job(draft));
    }
    assert_ne!(first.id, second.id);
    let tree = &scene.gate.tip().tree;
    let mut older = Pair::of(tree, revision, &first);
    drop_key(&mut older.built["body"], "recipe_rev");
    let mut newer = Pair::of(tree, revision, &second);
    newer.build["checkout_sha"] = newer.build["head"].clone();
    scene.pairs.splice(1..2, [older, newer]);
    // Another platform's newest statement also fails, but its earlier pass still counts.
    let mac = &mut scene.pairs[3];
    mac.earlier.push(mac.built.clone());
    mac.built["env"]["id"] = json!("macos-without-recipe");
    drop_key(&mut mac.built["body"], "recipe_rev");
    let refused = |job: &Draft, reason: &str| {
        let id = job.body["id"].as_str().unwrap();
        format!("alpha linux-x86_64: the pass {id} does not prove this gate: {reason}")
    };
    let waits = scene.waits().await;
    assert!(!waits.running && waits.failures.is_empty() && waits.requests.is_empty());
    assert_eq!(
        waits.why,
        Some(refused(&second, "event differs from record"))
    );
    scene.pairs.swap(1, 2);
    assert_eq!(
        scene.waits().await.why,
        Some(refused(&first, "its build names no recipe"))
    );
    // The same build now has an older, different refusal. Its latest one stays.
    let mut earlier = scene.pairs[2].built.clone();
    earlier["env"]["id"] = json!("earlier-statement");
    earlier["body"]["recipe_rev"] = scene.pairs[2].build["recipe_rev"].clone();
    scene.pairs[2].earlier.push(earlier);
    assert_eq!(
        scene.waits().await.why,
        Some(refused(&first, "its build names no recipe"))
    );
    // A fresh valid statement of the second build proves the pair.
    scene.pairs[1]
        .build
        .as_object_mut()
        .unwrap()
        .remove("checkout_sha");
    scene.passes().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_pair_reads_its_build_once() -> Result<()> {
    for owned in [None, Some(true), Some(false)] {
        let mut scene = Scene::new().await?.unanswered(&[])?;
        if let Some(owned) = owned {
            let UnitPair {
                revision, draft, ..
            } = &scene.planned[1];
            let mut pair = Pair::of(&scene.gate.tip().tree, *revision, draft);
            pair.said = 0;
            if !owned {
                pair.build["asked"]["request"]["env"]["id"] = json!("another-request");
            }
            scene.pairs.push(pair);
        }
        let (hub, _) = MemoryHub::scripted();
        let gates: Vec<_> = scene
            .planned
            .iter()
            .map(|pair| {
                let draft = &pair.draft;
                let id = draft.body["id"].as_str().unwrap();
                let point = format!("get:doc.builder.build.{id}");
                (hub.gate(&point), hub.gate(&point))
            })
            .collect();
        let proof = scene.prove_on(&hub);
        tokio::pin!(proof);
        for (first, _) in &gates {
            assert!(futures::poll!(proof.as_mut()).is_pending());
            assert!(futures::poll!(std::pin::pin!(first.reached())).is_ready());
            first.open();
        }
        let std::task::Poll::Ready(proof) = futures::poll!(proof.as_mut()) else {
            panic!("proof tried another build document read");
        };
        let Proof::Waiting(waits) = proof? else {
            panic!("a pair without events passed");
        };
        assert_eq!(waits.requests.len(), 3);
    }
    Ok(())
}

/// The gate of two members without units, and its request on Linux.
fn repository_gate() -> Result<(TrainGate, Draft)> {
    let gate = whole(2)?;
    let (mut ask, _) = crate::plan::tests::staged_ask()?;
    ask.request = gate.request()?;
    ask.head = gate.tip().merge.clone();
    ask.pr = gate.tip().pr;
    let draft = plan::builder_request(
        &ask,
        (gate.after(), None),
        &gate.members[0].staged.main,
        plan::REPOSITORY,
        "linux-x86_64",
        "",
        true,
    )?;
    Ok((gate, draft))
}

#[tokio::test(start_paused = true)]
async fn a_collision_drains_the_owning_job_and_its_release_run() -> Result<()> {
    let (gate, draft) = repository_gate()?;
    let owner = draft.id.as_ref().unwrap();
    let last = if owner.ends_with('0') { '1' } else { '0' };
    let loser = format!("{}{last}", &owner[..owner.len() - 1]);
    let mut saved = job(&draft);
    saved.unit = None;
    let mut other = saved.clone();
    other.platform = "macos-arm64".into();
    let jobs = TrainJobs::from([(owner.clone(), saved), (loser, other)]);
    let mut pair = Pair::of(&gate.tip().tree, 7, &draft);
    let (hub, _) = MemoryHub::scripted();
    let builder = hub.connect("builder");
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let work = cancel::Work::default();
    let answers = plan::Asked::new();
    let build = format!("doc.builder.build.{}", pair.build["id"].as_str().unwrap());
    pair.build["status"] = json!("running");
    let rev = builder.doc_create(&build, pair.build.clone()).await?;
    assert!(
        work.train_ended(&lander, "demo", &gate, &jobs, &answers, None)
            .await?
            .is_none()
    );

    pair.build["status"] = json!("pass");
    builder.doc_update(&build, pair.build, rev).await?;
    assert!(
        work.train_ended(&lander, "demo", &gate, &jobs, &answers, None)
            .await?
            .is_none()
    );

    let run = format!("doc.tester.run.{}", pair.run["id"].as_str().unwrap());
    hub.connect("tester").doc_create(&run, pair.run).await?;
    assert_eq!(
        work.train_ended(&lander, "demo", &gate, &jobs, &answers, None)
            .await?,
        Some(BTreeSet::new())
    );
    Ok(())
}

/// Its first run has ended, and the tester repeats it by itself.
#[tokio::test(start_paused = true)]
async fn an_automatic_repeat_of_a_test_holds_the_gate_until_it_has_its_stop() -> Result<()> {
    let (gate, draft) = repository_gate()?;
    let mut saved = job(&draft);
    saved.unit = None;
    let jobs = TrainJobs::from([(draft.id.clone().unwrap(), saved)]);
    let mut pair = Pair::of(&gate.tip().tree, 7, &draft);
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let build = pair.build["id"].as_str().unwrap().to_owned();
    let key = format!("doc.builder.build.{build}");
    hub.connect("builder").doc_create(&key, pair.build).await?;
    pair.run["status"] = json!("not-run");
    let mut again = pair.run.clone();
    again["id"] = json!("20261218-235959-ffffff");
    again["retry_of"] = pair.run["id"].clone();
    again["automatic_retry"] = json!(true);
    again["status"] = json!("running");
    for run in [pair.run, again] {
        let key = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
        hub.connect("tester").doc_create(&key, run).await?;
    }
    let work = cancel::Work::default();
    let answers = plan::Asked::new();
    let look = || work.train_ended(&lander, "demo", &gate, &jobs, &answers, None);
    assert_eq!(look().await?, None);
    let reason = format!("ended: replaced by {}", "e".repeat(40));
    cancel::mark(lander.as_ref(), &build, &reason).await?;
    assert_eq!(look().await?, Some(BTreeSet::new()));
    Ok(())
}

/// hgl-ai#8493: no answer and no end of it is waited for, also at a later look.
#[tokio::test(start_paused = true)]
async fn a_stopped_job_holds_no_gate_while_its_host_is_silent() -> Result<()> {
    let (gate, draft) = repository_gate()?;
    let mut saved = job(&draft);
    saved.unit = None;
    let jobs = TrainJobs::from([(draft.id.clone().unwrap(), saved)]);
    let answers = plan::Asked::new();
    for testing in [false, true] {
        let mut pair = Pair::of(&gate.tip().tree, 7, &draft);
        let (hub, _) = MemoryHub::scripted();
        let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let build = pair.build["id"].as_str().unwrap().to_owned();
        if testing {
            pair.run["status"] = json!("running");
            let run = format!("doc.tester.run.{}", pair.run["id"].as_str().unwrap());
            hub.connect("tester").doc_create(&run, pair.run).await?;
        } else {
            pair.build["status"] = json!("running");
        }
        let key = format!("doc.builder.build.{build}");
        hub.connect("builder").doc_create(&key, pair.build).await?;
        let work = cancel::Work::default();
        let look = async |stop| {
            work.train_ended(&lander, "demo", &gate, &jobs, &answers, stop)
                .await
        };
        assert_eq!(look(None).await?, None);
        let reason = format!("ended: replaced by {}", "e".repeat(40));
        let ended = Some(BTreeSet::new());
        assert_eq!(look(Some((&reason, seconds(30)))).await?, ended);
        assert!(cancel::is_stopped(lander.as_ref(), &build).await?);
        assert_eq!(look(None).await?, ended);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_long_not_run_reason_leaves_the_id_on_line_five() -> Result<()> {
    for terminal in [false, true] {
        for tests in [false, true] {
            let mut scene = Scene::new().await?;
            scene.again = chrono::Duration::days(100_000);
            let pair = &mut scene.pairs[1];
            let (event, kind) = if tests {
                (&mut pair.verdict, "evt.tester.not_run")
            } else {
                pair.said = 1;
                (&mut pair.built, "evt.builder.not_run")
            };
            event["env"]["kind"] = json!(kind);
            event["env"]["v"] = json!(1);
            event["env"]["time"] = json!("19700101T000000Z");
            event["body"]["reason"] = json!("x".repeat(600));
            if terminal {
                event["body"]["not_run_cause"] = json!("invalid-request");
            }
            let id = event["body"]["id"].as_str().unwrap().to_owned();
            let waits = scene.waits().await;
            assert_eq!(waits.stuck, terminal);
            assert!(waits.requests.is_empty());
            let (tip, _) = Scene::tip(&["bravo", "alpha"])?;
            let mut standing = crate::standing::Standing::default();
            standing.replace(5, on(5, waits.why.unwrap()));
            let status = standing.status(&tip.ask, Some(&tip.staged.main), &[], (1, 2));
            let line = status["lines"][4]["record"].as_str().unwrap();
            assert!(
                line.starts_with(&format!("alpha linux-x86_64: {id}: ")),
                "{line}"
            );
            assert_eq!(line.len(), crate::standing::LINE);
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_incomplete_or_reordered_unit_plan_cannot_prove_the_gate() -> Result<()> {
    let mut scene = Scene::new().await?;
    scene.planned.swap(0, 1);
    assert!(scene.prove().await.is_err());
    scene.planned.swap(0, 1);
    scene.planned.pop();
    assert!(scene.prove().await.is_err());
    Ok(())
}

fn ids(jobs: &[Draft]) -> Vec<&str> {
    jobs.iter().map(|job| job.id.as_deref().unwrap()).collect()
}

#[tokio::test(start_paused = true)]
async fn each_pair_is_sent_once_and_again_under_its_own_id_until_it_is_answered() -> Result<()> {
    let mut scene = Scene::new().await?.unanswered(&[])?;
    let planned: Vec<_> = scene
        .planned
        .iter()
        .map(|pair| pair.draft.clone())
        .collect();
    // The jobs are saved before they leave. A stop between the two changes no request.
    let jobs = std::mem::take(&mut scene.jobs);
    let first = scene.waits().await;
    assert_eq!((ids(&first.requests), first.why), (ids(&planned), None));
    scene.jobs = jobs;
    let resent = scene.waits().await;
    assert_eq!(ids(&resent.requests), ids(&planned));
    for (one, other) in resent.requests.iter().zip(&planned) {
        assert_eq!(one.body, other.body);
    }

    // Also with the root, whose own gate leaves out steps by path. So does each retry.
    let units = ["bravo", plan::REPOSITORY];
    let scene = Scene::of(&units).await?.unanswered(&[])?;
    let sent = scene.waits().await.requests;
    assert_eq!(sent.len(), scene.planned.len());
    for (one, pair) in sent.iter().zip(&scene.planned) {
        let other = &pair.draft;
        assert_eq!((&one.id, &one.body), (&other.id, &other.body));
    }
    let late = Told::Late {
        again: Time::UNIX_EPOCH,
    };
    let scene = scene.unanswered(&vec![late; sent.len()])?;
    let retries = scene.waits().await.requests;
    assert_eq!(retries.len(), sent.len());
    for (retry, pair) in retries.iter().zip(&scene.planned) {
        let first = &pair.draft;
        let mut expected = first.body.clone();
        assert_ne!(retry.body["id"], expected["id"]);
        expected["id"] = retry.body["id"].clone();
        assert_eq!(retry.body, expected);
    }

    // The builder recorded the last one, and its reply was lost.
    let mut scene = Scene::new()
        .await?
        .unanswered(&[Told::Accepted, Told::Accepted])?;
    let UnitPair {
        revision,
        draft: last,
        ..
    } = scene.planned[2].clone();
    let mut pair = Pair::of(&scene.gate.tip().tree, revision, &last);
    pair.build["status"] = json!("running");
    pair.said = 0;
    scene.pairs.push(pair);
    assert_eq!(ids(&scene.waits().await.requests), ids(&planned[2..]));
    let all = [Told::Accepted, Told::Accepted, Told::Accepted];
    let scene = Scene::new().await?.unanswered(&all)?;
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty() && waits.why.is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_request_not_taken_is_sent_again_under_an_id_that_the_gate_owns() -> Result<()> {
    let now = MemoryHub::scripted().0.connect("lander").clock().now();
    let refused = |again| Told::Refused {
        why: "no room".into(),
        again,
    };
    let later = now + chrono::Duration::seconds(60);
    let scene = Scene::new().await?;
    let scene = scene.unanswered(&[Told::Accepted, refused(later), Told::Accepted])?;
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty());
    assert_eq!(waits.why.as_deref(), Some("alpha linux-x86_64: no room"));

    let scene = Scene::new().await?;
    let mut scene = scene.unanswered(&[Told::Accepted, refused(now), Told::Accepted])?;
    let waits = scene.waits().await;
    let [retry] = &waits.requests[..] else {
        panic!("{} requests", waits.requests.len());
    };
    assert_eq!(retry.body["unit"], "alpha");
    assert_ne!(retry.id, scene.planned[1].draft.id);
    scene.jobs.insert(retry.id.clone().unwrap(), job(retry));
    scene.gate.check_jobs(&scene.jobs)?;
    // Refused twice, it is about the request.
    let owner = scene.gate.request()?;
    let id = retry.id.clone().unwrap();
    scene.asked.insert(id, (owner, refused(now)));
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty());
    let why = waits.why.unwrap();
    assert_eq!(why, "alpha linux-x86_64: build not run: no room");
    Ok(())
}

/// A refusal that the record contradicts asks for no second build. A build of another
/// request that has the ID does not stop the retry.
#[tokio::test(start_paused = true)]
async fn a_refused_reply_counts_only_while_the_gate_has_no_build_of_it() -> Result<()> {
    let refused = Told::Refused {
        why: "no room".into(),
        again: Time::UNIX_EPOCH,
    };
    let scene = Scene::new().await?;
    let mut scene = scene.unanswered(&[Told::Accepted, refused, Told::Accepted])?;
    let UnitPair {
        revision,
        draft: own,
        ..
    } = scene.planned[1].clone();
    let mut pair = Pair::of(&scene.gate.tip().tree, revision, &own);
    pair.build["status"] = json!("running");
    pair.said = 0;
    scene.pairs.push(pair);
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty() && waits.why.is_none());

    // It even ended, and its failure is not this gate's.
    let pair = &mut scene.pairs[0];
    pair.build["asked"]["request"]["env"]["id"] = json!("gate-of-another");
    pair.builds("status", json!("fail"));
    pair.said = 1;
    let retry = scene.waits().await.requests;
    assert_eq!(retry.len(), 1);
    assert_ne!(retry[0].id, own.id);

    // Nor is it while the reply is lost, whichever way that build ended. The same request
    // gets the reply again, and then the retry goes out.
    let reply = scene.asked.remove(own.id.as_ref().unwrap()).unwrap();
    for (kind, v) in [("evt.builder.built", 2), ("evt.builder.not_run", 1)] {
        let pair = &mut scene.pairs[0];
        pair.built["env"]["kind"] = json!(kind);
        pair.built["env"]["v"] = json!(v);
        pair.built["body"]["reason"] = json!("no builder for this platform");
        let waits = scene.waits().await;
        assert_eq!(
            (ids(&waits.requests), waits.why),
            (ids(from_ref(&own)), None)
        );
    }
    // An event whose build has no record says nothing of whose it was.
    let id = scene.pairs[0].build["id"].take();
    scene.pairs[0].build["id"] = json!("20261220-080000-ab0009");
    let waits = scene.waits().await;
    assert_eq!(ids(&waits.requests), ids(from_ref(&own)));
    assert_eq!(waits.why, None);
    scene.pairs[0].build["id"] = id;
    scene.asked.insert(own.id.clone().unwrap(), reply);
    assert_eq!(ids(&scene.waits().await.requests), ids(&retry));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_pair_is_named_and_one_that_was_not_run_is_asked_for_again() -> Result<()> {
    let mut scene = Scene::new().await?;
    let failed = &mut scene.pairs[0];
    failed.builds("status", json!("fail"));
    failed.said = 1;
    let build = failed.build["id"].as_str().unwrap().to_owned();
    let tests = &mut scene.pairs[2];
    for body in [&mut tests.verdict["body"], &mut tests.run] {
        body["status"] = json!("fail");
    }
    tests.verdict["body"]["word"] = json!("fail");
    let run = tests.run["id"].as_str().unwrap().to_owned();
    let tests_build = tests.build["id"].as_str().unwrap().to_owned();
    // The request of the middle one is still to be sent.
    scene.pairs.remove(1);
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty());
    let of = tests_build;
    let why = format!(
        "bravo linux-x86_64: build failed: {build}; \
         alpha macos-arm64: tests failed: {run} (build {of})"
    );
    assert_eq!(waits.why, Some(why));
    let failed: Vec<_> = waits.failures.iter().map(|f| f.failed_id()).collect();
    assert_eq!(failed, [&*build, &*run]);

    let mut scene = Scene::new().await?;
    let pair = &mut scene.pairs[1];
    pair.said = 1;
    pair.built["env"]["kind"] = json!("evt.builder.not_run");
    pair.built["env"]["v"] = json!(1);
    pair.built["env"]["time"] = json!("19700101T000000Z");
    pair.built["body"]["reason"] = json!("no builder for this platform");
    // Nobody failed. The next request follows the one that was not run, once its wait is over.
    let UnitPair {
        revision,
        draft: own,
        ..
    } = scene.planned[1].clone();
    let waits = scene.waits().await;
    assert_eq!(waits.requests.len(), 1);
    assert!(waits.failures.is_empty() && waits.why.is_none());
    assert_ne!(waits.requests[0].id, own.id);
    let again = waits.requests[0].clone();
    scene.jobs.insert(again.id.clone().unwrap(), job(&again));
    scene.again = chrono::Duration::days(100_000);
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty());
    let id = scene.pairs[1].built["body"]["id"].as_str().unwrap();
    let why = format!("alpha linux-x86_64: {id}: not run: no builder for this platform");
    assert_eq!(waits.why, Some(why));
    // The second try proves the pair.
    let first = std::mem::replace(
        &mut scene.pairs[1],
        Pair::of(&scene.gate.tip().tree, revision, &again),
    );
    scene.passes().await;

    // A request that is itself at fault would not run a second time either.
    scene.pairs[1] = first;
    scene.again = chrono::Duration::zero();
    scene.pairs[1].built["body"]["not_run_cause"] = json!("invalid-request");
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty() && waits.failures.is_empty());
    let id = scene.pairs[1].built["body"]["id"].as_str().unwrap();
    let why = format!("alpha linux-x86_64: {id}: build not run: no builder for this platform");
    assert_eq!(waits.why, Some(why));
    assert!(waits.stuck);
    Ok(())
}

/// A failure beside one that needs a person says nothing for sure, and does not hide it.
#[tokio::test(start_paused = true)]
async fn a_request_at_fault_or_a_contradiction_comes_before_a_failure() -> Result<()> {
    type Change = fn(&mut Pair);
    let each: [(&str, Change); 2] = [
        ("build not run: no such recipe", |pair| {
            pair.said = 1;
            pair.built["env"]["kind"] = json!("evt.builder.not_run");
            pair.built["env"]["v"] = json!(1);
            pair.built["env"]["time"] = json!("19700101T000000Z");
            pair.built["body"]["reason"] = json!("no such recipe");
            pair.built["body"]["not_run_cause"] = json!("invalid-request");
        }),
        ("does not prove this gate", |pair| {
            pair.builds("tree", json!("d".repeat(40)))
        }),
    ];
    for (why, change) in each {
        for failed in [0, 2] {
            let mut scene = Scene::new().await?;
            change(&mut scene.pairs[1]);
            scene.pairs[failed].builds("status", json!("fail"));
            scene.pairs[failed].said = 1;
            let waits = scene.waits().await;
            assert!(waits.stuck, "{why}");
            assert!(waits.requests.is_empty() && waits.failures.is_empty());
            let said = waits.why.unwrap();
            let (first, then) = said.split_once("; ").unwrap();
            assert!(first.contains(why), "{said}");
            assert!(then.contains(": build failed: "), "{said}");
        }
    }
    Ok(())
}

/// The passes so far can contradict each other before the gate has them all.
#[tokio::test(start_paused = true)]
async fn passes_that_contradict_each_other_come_before_a_failure() -> Result<()> {
    let mut scene = Scene::new().await?;
    scene.pairs[2].builds("recipe_rev", json!(40));
    scene.pairs[0].builds("status", json!("fail"));
    scene.pairs[0].said = 1;
    let waits = scene.waits().await;
    assert!(waits.stuck);
    assert!(waits.requests.is_empty() && waits.failures.is_empty());
    let why = waits.why.unwrap();
    let (first, then) = why.split_once("; ").unwrap();
    assert!(first.starts_with("alpha: different build recipes"), "{why}");
    assert!(
        then.starts_with("bravo linux-x86_64: build failed: "),
        "{why}"
    );
    Ok(())
}

/// A role can have asked for tests of its own on the build of the gate.
#[tokio::test(start_paused = true)]
async fn only_the_tests_of_the_gate_itself_are_asked_for_again() -> Result<()> {
    let own = |scene: &mut Scene, kind: &str| {
        let pair = &mut scene.pairs[1];
        pair.verdict["env"]["kind"] = json!("evt.tester.not_run");
        pair.verdict["env"]["time"] = json!("19700101T000000Z");
        for (key, value) in [("status", "stopped"), ("reason", "ended"), ("kind", kind)] {
            pair.verdict["body"][key] = json!(value);
        }
        pair.run["status"] = json!("running");
    };
    let mut scene = Scene::new().await?;
    own(&mut scene, "release");
    assert_eq!(scene.waits().await.requests.len(), 1);

    let verdict = &mut scene.pairs[1].verdict["body"];
    verdict["reason"] = json!("no tester");
    verdict["not_run_cause"] = json!("invalid-request");
    let id = verdict["id"].as_str().unwrap();
    let why = format!("alpha linux-x86_64: {id}: tests not run: no tester");
    let waits = scene.waits().await;
    assert_eq!(waits.why, Some(why));
    assert!(waits.stuck && waits.requests.is_empty());
    drop_key(&mut scene.pairs[1].verdict["body"], "not_run_cause");

    // Its record says what it was, whatever the event is of.
    let asked = scene.pairs[1].run["asked"].clone();
    scene.pairs[1].run["asked"] = json!({"request":{"env":{"id":"custom-1"}}});
    scene.pairs[1].run["kind"] = json!("custom");
    let waits = scene.waits().await;
    assert!(waits.requests.is_empty() && waits.why.is_none());

    // Of a peer's run there is no record here.
    scene.pairs[1].run["asked"] = asked;
    scene.pairs[1].run["id"] = json!("20261219-120000-d10001");
    for (kind, requests) in [("custom", 0), ("rehearsal", 0), ("release", 1)] {
        own(&mut scene, kind);
        assert_eq!(scene.waits().await.requests.len(), requests, "{kind}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_exhausted_train_reports_the_hold_without_sending() -> Result<()> {
    let mut scene = Scene::of(&["bravo"]).await?;
    let UnitPair { draft, .. } = scene.planned[0].clone();
    scene.pairs.remove(0);
    scene.jobs.remove(draft.id.as_ref().unwrap());
    let waits = scene.waits().await;
    let mut train = Train::default();
    let spent = Cost::of(&scene.jobs, &scene.asked, true);
    let pending = waits.requests;
    assert_eq!(ids(&pending), ids(from_ref(&draft)));
    assert!(
        train
            .affordable(&scene.gate, &spent, (1, 1), pending, waits.running)
            .is_empty()
    );
    let why = train.alarm.unwrap();
    assert!(
        why.contains("1 extra builds on main")
            && why.contains("next step takes 1 more")
            && why.contains("figures.red_builds is 1")
            && why.contains("hgl-ai rules set lander.figures.red_builds 2 --reason TEXT"),
        "{why}"
    );
    assert_eq!(train.held, Some(Held::new(1, 1, 1)));
    Ok(())
}

fn still_running(waits: Waits) {
    assert!(waits.running && !waits.stuck, "{:?}", waits.why);
    assert!(waits.requests.is_empty() && waits.failures.is_empty());
    assert_eq!(waits.why, None);
}

#[tokio::test(start_paused = true)]
async fn unrelated_release_events_neither_stop_nor_repeat_gate_tests() -> Result<()> {
    for (status, cause, reason) in [
        ("not-run", "invalid-request", "invalid request"),
        ("stopped", "ended", "ended"),
    ] {
        for marker in [
            None,
            Some(("purpose", json!("nightly"))),
            Some(("notify", json!("operator"))),
            Some((
                "notify_parts",
                json!({"kind":"worker","role":"impl","repo":"demo","issue":7}),
            )),
            Some(("replaces", json!("20261229-010000-000001"))),
        ] {
            let mut scene = Scene::new().await?;
            scene.again = seconds(30);
            scene.elapsed = seconds(31);
            let pair = &mut scene.pairs[1];
            pair.run["status"] = json!("running");
            pair.run["id"] = json!("20261219-120000-d10001");
            pair.verdict["env"]["kind"] = json!("evt.tester.not_run");
            pair.verdict["env"]["time"] = json!("19700101T000000Z");
            let body = &mut pair.verdict["body"];
            drop_key(body, "word");
            drop_key(body, "purpose");
            body["status"] = json!(status);
            body["not_run_cause"] = json!(cause);
            body["reason"] = json!(reason);
            if let Some((key, value)) = marker {
                body[key] = value;
                let mut local = body.clone();
                local["asked"] = pair.run["asked"].clone();
                still_running(scene.waits().await);
                scene.pairs[1].more.push(("tester", local));
                still_running(scene.waits().await);
            } else {
                let waits = scene.waits().await;
                assert_eq!(waits.stuck, cause == "invalid-request");
                assert_eq!(waits.requests.len(), usize::from(!waits.stuck));
                assert_eq!(
                    Cost::of(&scene.jobs, &scene.asked, false).more(&waits.requests),
                    waits.requests.len()
                );
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn follow_the_automatic_attempt_of_an_unrun_job() -> Result<()> {
    let mut scene = Scene::new().await?;
    scene.again = seconds(30);
    scene.elapsed = seconds(31);
    let first = &mut scene.pairs[0];
    first.said = 1;
    first.built["env"]["kind"] = json!("evt.builder.not_run");
    first.built["env"]["v"] = json!(1);
    first.built["env"]["time"] = json!("19700101T000000Z");
    first.builds("status", json!("not-run"));
    first.builds("reason", json!("no builder for this platform"));
    first.run["id"] = json!("20261219-120000-d10001");
    let original = first.build["id"].clone();
    let retry = scene.waits().await.requests;
    assert_eq!(retry.len(), 1);
    assert_eq!(Cost::of(&scene.jobs, &scene.asked, false).more(&retry), 1);

    let UnitPair {
        revision,
        draft: job,
        ..
    } = &scene.planned[0];
    let mut attempt = Pair::of(&scene.gate.tip().tree, *revision, job);
    let id = "20261220-080000-ab0009";
    attempt.builds("id", json!(id));
    attempt.build["automatic_retry"] = json!(true);
    attempt.built["env"]["id"] = json!("built-retry");
    attempt.runs("build", json!(id));
    attempt.run["asked"]["event"]["build"] = json!(id);
    attempt.run["asked"]["event"]["id"] = json!("built-retry");
    attempt.said = 0;
    attempt.build["status"] = json!("running");
    attempt.run["status"] = json!("running");
    scene.pairs.insert(1, attempt);
    scene.pairs[1].build["asked"]["request"]["env"]["id"] = json!("another-request");
    assert_eq!(ids(&scene.waits().await.requests), ids(&retry));
    scene.pairs[1].build["asked"]["request"]["env"]["id"] = json!(job.id);
    still_running(scene.waits().await);
    scene.pairs[1].builds("status", json!("fail"));
    scene.pairs[1].said = 1;
    let waits = scene.waits().await;
    assert_eq!(waits.failures[0].failed_id(), id);
    assert!(waits.requests.is_empty());
    scene.pairs[1].builds("status", json!("pass"));
    still_running(scene.waits().await);
    scene.pairs[1].said = 2;
    scene.pairs[1].runs("status", json!("fail"));
    scene.pairs[1].verdict["body"]["word"] = json!("fail");
    let waits = scene.waits().await;
    assert_eq!(waits.failures[0].failed_id(), scene.pairs[1].run["id"]);
    assert_eq!(waits.failures[0].build, id);
    scene.pairs[1].runs("status", json!("pass"));
    scene.pairs[1].verdict["body"]["word"] = json!("pass");
    scene.passes().await;

    scene.pairs[1].build["asked"]["request"]["env"]["id"] = json!("another-request");
    scene.refused("gate request of another train").await;
    scene.pairs[1].build["asked"]["request"]["env"]["id"] = json!(job.id);
    scene.pairs[0].build["replaced"] = json!({"by":id});
    scene.pairs[1].build["replaces"] = original;
    drop_key(&mut scene.pairs[1].build, "automatic_retry");
    assert!(cancel::train_retry(&scene.pairs[1].build, "demo", &scene.gate, &scene.jobs).is_none());
    scene.refused("gate request of another train").await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_what_this_gate_sent_proves_it() -> Result<()> {
    // The retry of a request that came too late, and then its pass.
    let mut scene = Scene::new().await?;
    let UnitPair {
        revision,
        draft: first,
        ..
    } = scene.planned[0].clone();
    let mut ask = member(2, "alpha").0;
    ask.head = scene.gate.tip().merge.clone();
    ask.request = scene.gate.request()?;
    let base = &scene.gate.members[0].staged.main;
    let retry = plan::builder_request(
        &ask,
        (scene.gate.after(), None),
        base,
        "bravo",
        "linux-x86_64",
        first.body["id"].as_str().unwrap(),
        true,
    )?;
    scene.pairs[0] = Pair::of(&scene.gate.tip().tree, revision, &retry);
    scene.refused("gate request of another train").await;
    scene.jobs.insert(retry.id.clone().unwrap(), job(&retry));
    scene.passes().await;

    // The coordinator's own retry keeps the request and has another build ID.
    let mut scene = Scene::new().await?;
    let id = json!("20261220-080000-ab0009");
    let pair = &mut scene.pairs[0];
    pair.builds("id", id.clone());
    pair.build["automatic_retry"] = json!(true);
    pair.runs("build", id.clone());
    pair.run["asked"]["event"]["build"] = id;
    scene.passes().await;
    drop_key(&mut scene.pairs[0].build, "automatic_retry");
    scene.refused("gate request of another train").await;
    // A saved request ID with another body.
    let mut scene = Scene::new().await?;
    let body = &mut scene.pairs[0].build["asked"]["request"]["body"];
    body["id"] = json!("20261220-080000-ab0009");
    scene.refused("gate request of another train").await;

    // The same members, visits and tip in another gate have another request.
    let mut scene = Scene::new().await?;
    let mut other = Scene::new().await?;
    other.gate.restart = Some("another-gate".into());
    let read = async |files: &[String]| Ok(vec![Some(PLAN.to_owned()); files.len()]);
    let (tip, _) = Scene::tip(&["bravo", "alpha"])?;
    let (_, planned) = tip.unit_plan(&other.gate, read).await?;
    scene.pairs[0] = Pair::of(
        &scene.gate.tip().tree,
        planned[0].revision,
        &planned[0].draft,
    );
    scene.refused("gate request of another train").await;
    // Nor can a job of one pair answer for another.
    let mut scene = Scene::new().await?;
    let of_alpha = scene.pairs[1].build["asked"]["request"]["env"]["id"].clone();
    scene.pairs[0].build["asked"]["request"]["env"]["id"] = of_alpha;
    scene.refused("gate request of another train").await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn partial_or_misplaced_work_does_not_prove_a_pair() -> Result<()> {
    type Change = fn(&mut Pair);
    let cases: &[(&str, Change)] = &[
        ("no gate of this train's tip", |p| {
            p.builds("superseded_by", json!("20261220-090000-ab0010"))
        }),
        ("no gate of this train's tip", |p| {
            p.builds("checkout_sha", json!("c".repeat(40)))
        }),
        ("no gate of this train's tip", |p| {
            drop_key(&mut p.run, "tree");
            drop_key(&mut p.verdict["body"], "tree");
        }),
        ("wrong build scope", |p| {
            p.build["asked"]["request"]["body"]["full"] = json!(false)
        }),
        ("the plan of another target", |p| {
            let main = p.build["base_sha"].clone();
            p.builds("compared", main)
        }),
        ("unexpected build target", |p| {
            p.build["asked"]["request"]["env"]["seat"] = Value::Null
        }),
        ("unexpected build target", |p| {
            p.build["asked"]["request"]["env"]["seat_parts"] = Value::Null
        }),
        ("unexpected build target", |p| {
            p.build["asked"]["request"]["env"]["about"]["ask"] = Value::Null
        }),
        ("asked for by another gate", |p| {
            p.build["asked"]["request"]["body"]["requester"] = json!("operator")
        }),
        // What only the statement says, and not its record.
        ("no gate of this train's tip", |p| {
            p.built["body"]["superseded_by"] = json!("20261220-090000-ab0010")
        }),
        // Forge wants the key to be absent. A null is not that.
        ("no gate of this train's tip", |p| {
            p.built["body"]["superseded_by"] = Value::Null
        }),
        ("no gate of this train's tip", |p| {
            p.verdict["body"]["superseded_by"] = Value::Null
        }),
        ("no gate of this train's tip", |p| {
            p.built["body"]["replaced"] = Value::Null
        }),
        ("no gate of this train's tip", |p| {
            p.verdict["body"]["replaced"] = Value::Null
        }),
        ("no gate of this train's tip", |p| {
            p.verdict["body"]["without"] = Value::Null
        }),
        ("no gate of this train's tip", |p| {
            p.run["without"] = Value::Null
        }),
        ("a verdict states no plan", |p| {
            p.verdict["body"]["test_plan"] = Value::Null
        }),
        ("no full release run", |p| p.run["compared"] = Value::Null),
        // doc.tester.run.v2 requires an array when test_plan is present.
        ("invalid run document", |p| p.run["test_plan"] = Value::Null),
        ("no gate of this train's tip", |p| {
            p.built["body"]["checkout_sha"] = json!("c".repeat(40))
        }),
        ("no gate of this train's tip", |p| {
            p.verdict["body"]["checkout_sha"] = json!("c".repeat(40))
        }),
        ("event differs from record", |p| {
            p.build["checkout_sha"] = p.build["head"].clone();
            drop_key(&mut p.built["body"], "checkout_sha");
        }),
        ("event differs from record", |p| {
            p.built["body"]["test"]["later"] = json!(true)
        }),
        ("not built as its request asked", |p| {
            p.build["asked"]["request"]["body"]["host"] = json!("build-b")
        }),
        ("invalid request envelope", |p| {
            p.build["asked"]["request"]["env"]["time"] = json!("20261301T000000Z")
        }),
        ("no full release run", |p| {
            let main = p.build["base_sha"].clone();
            p.runs("compared", main)
        }),
        ("no full release run", |p| {
            p.verdict["body"].as_object_mut().unwrap().remove("tests");
            p.run.as_object_mut().unwrap().remove("tests");
        }),
        ("no full release run", |p| {
            p.verdict["body"].as_object_mut().unwrap().remove("builder");
            p.run.as_object_mut().unwrap().remove("builder");
        }),
        ("incomplete or replaced", |p| {
            p.build["replaced"] = json!({"by":"20261220-090000-ab0010"})
        }),
        // A bus identity that is not the service's own, on the host that it states.
        ("missing build", |p| {
            p.built["env"]["sender"] = json!("builder.build-b")
        }),
        ("missing verdict", |p| {
            p.verdict["env"]["sender"] = json!("tester.test-b")
        }),
    ];
    for (why, change) in cases {
        for pair in 0..3 {
            let mut scene = Scene::new().await?;
            change(&mut scene.pairs[pair]);
            scene.refused(why).await;
        }
    }
    // Of the first PR, not the last one, which routes the gate.
    let mut scene = Scene::new().await?;
    let pair = &mut scene.pairs[0];
    for event in [&mut pair.built, &mut pair.verdict] {
        event["env"]["about"]["pr"] = json!(1);
    }
    scene.refused("missing build").await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn reused_work_counts_only_from_a_gate_of_the_same_tip() -> Result<()> {
    let mut scene = Scene::new().await?;
    scene.pairs[0].reused();
    // A requested host is the one that built, and the tests can state their work key.
    let pair = &mut scene.pairs[0];
    pair.build["asked"]["request"]["body"]["host"] = pair.build["host"].clone();
    for doc in [&mut pair.run, &mut pair.more[1].1] {
        doc["work_key"] = json!("tests");
    }
    let passes = scene.passes().await;
    assert_eq!(passes[0].records.len(), 4);

    type Change = fn(&mut Pair);
    let mut scene = Scene::new().await?;
    scene.pairs[0].reused();
    // A prefix of the train, or an earlier train, whose tree is the same.
    for (_, doc) in &mut scene.pairs[0].more {
        doc["head"] = json!("d".repeat(40));
    }
    let request = &mut scene.pairs[0].more[0].1["asked"]["request"];
    request["body"]["head"] = json!("d".repeat(40));
    request["env"]["about"]["head"] = json!("d".repeat(40));
    scene.refused("no gate of this train's tip").await;

    let cases: &[(&str, Change)] = &[
        ("incomplete or replaced", |p| {
            p.more[0].1["replaced"] = json!({"by":"20261220-090000-ab0010"})
        }),
        ("incomplete or replaced", |p| {
            p.more[1].1["replaced"] = json!({"by":"20261220-090000-cd0010"})
        }),
        ("different work under reuse", |p| {
            p.more[0].1["fingerprint"] = json!("other-inputs")
        }),
        ("different work under reuse", |p| {
            p.more[0].1["work_key"] = json!("other")
        }),
        ("different work under reuse", |p| {
            drop_key(&mut p.build, "work_key");
            drop_key(&mut p.more[0].1, "work_key");
        }),
        ("different work under reuse", |p| {
            p.more[1].1["fingerprint"] = json!("other-inputs")
        }),
        ("different work under reuse", |p| {
            for doc in [&mut p.build, &mut p.more[0].1] {
                drop_key(doc, "fingerprint");
            }
        }),
        ("different work under reuse", |p| {
            p.run["work_key"] = json!("tests");
            p.more[1].1["work_key"] = json!("other-tests");
        }),
        ("no full release run", |p| {
            p.more[1].1["compared"] = Value::Null
        }),
        ("invalid run document", |p| {
            p.more[1].1["test_plan"] = Value::Null
        }),
        ("not built as its request asked", |p| {
            p.more[0].1["asked"]["request"]["body"]["host"] = json!("build-b")
        }),
        // The present build event cannot have started the tests of an earlier build.
        ("one event names different builds", |p| {
            p.more[1].1["asked"]["event"]["id"] = p.built["env"]["id"].clone()
        }),
        ("no gate of this train's tip", |p| {
            for (_, doc) in &mut p.more {
                doc["base_sha"] = json!("e".repeat(40));
            }
            p.more[0].1["asked"]["request"]["body"]["base"] = json!("e".repeat(40));
        }),
        ("asked for by another gate", |p| {
            let request = &mut p.more[0].1["asked"]["request"];
            request["env"]["about"]["pr"] = json!(1);
            request["body"]["issue"] = json!(1);
        }),
        ("asked for by another gate", |p| {
            p.more[0].1["asked"]["request"]["env"]["about"]["issue"] = json!(9)
        }),
        ("does not cover the whole gate", |p| {
            drop_key(&mut p.more[0].1, "test")
        }),
    ];
    for (why, change) in cases {
        let mut scene = Scene::new().await?;
        scene.pairs[0].reused();
        change(&mut scene.pairs[0]);
        scene.refused(why).await;
    }
    Ok(())
}

/// Tests restated for the same build have to answer the statement that is counted.
#[tokio::test(start_paused = true)]
async fn restated_tests_keep_the_build_event_that_they_answered() -> Result<()> {
    for (event, passes) in [(None, true), (Some("built-before"), false)] {
        let mut scene = Scene::new().await?;
        let pair = &mut scene.pairs[0];
        let mut first = pair.run.clone();
        first["id"] = json!("20261219-130000-c00002");
        if let Some(event) = event {
            first["asked"]["event"]["id"] = json!(event);
        }
        pair.runs(
            "reused",
            json!({"from":first["id"],"host":first["host"],"how":"pass"}),
        );
        pair.more = vec![("tester", first)];
        if passes {
            scene.passes().await;
        } else {
            scene.refused("another build event").await;
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_distinct_prior_build_keeps_its_own_train_checks() -> Result<()> {
    let mut scene = Scene::new().await?;
    let pair = &mut scene.pairs[0];
    pair.reused();
    let id = "20261219-120100-b00003";
    let mut prior = pair.build.clone();
    prior["id"] = json!(id);
    prior["asked"]["request"]["env"]["id"] = json!("another-gate-of-the-same-tip");
    prior["asked"]["request"]["body"]["id"] = json!(id);
    let tested = &mut pair.more[1].1;
    tested["build"] = json!(id);
    tested["asked"]["event"]["build"] = json!(id);
    pair.more.push(("builder", prior));
    let pass = scene.passes().await;
    assert!(
        pass[0]
            .records
            .contains_key(&format!("doc.builder.build.{id}"))
    );

    scene.pairs[0].more[2].1["checkout_sha"] = json!("c".repeat(40));
    scene.refused("no gate of this train's tip").await;
    drop_key(&mut scene.pairs[0].more[2].1, "checkout_sha");
    scene.pairs[0].more[2].1["asked"]["request"]["body"]["host"] = json!("build-b");
    scene.refused("not built as its request asked").await;
    Ok(())
}

/// The ordinary gate takes this work, by the same tree.
#[tokio::test(start_paused = true)]
async fn ready_work_of_the_same_tree_is_no_producer() -> Result<()> {
    let mut scene = Scene::new().await?;
    let pair = &mut scene.pairs[0];
    let mut maker = fixture!("builder/doc.builder.build.v2.examples/ok/ready-worker");
    let mut tested = fixture!("tester/doc.tester.run.v2.examples/ok/ready-worker");
    for doc in [&mut maker, &mut tested] {
        doc["unit"] = json!("bravo");
        doc["tree"] = pair.build["tree"].clone();
    }
    maker["asked"]["request"]["body"]["unit"] = json!("bravo");
    tested["asked"]["event"]["unit"] = json!("bravo");
    for key in ["steps", "recipe_rev", "fingerprint", "work_key"] {
        maker[key] = pair.build[key].clone();
    }
    for key in ["steps", "tests", "recipe_rev", "fingerprint"] {
        tested[key] = pair.run[key].clone();
    }
    pair.builds(
        "reused",
        json!({"from":maker["id"],"host":maker["host"],"how":"pass"}),
    );
    pair.runs(
        "reused",
        json!({"from":tested["id"],"host":tested["host"],"how":"pass"}),
    );
    pair.more = vec![("builder", maker), ("tester", tested)];
    scene.refused("no gate of this train's tip").await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_unit_has_one_build_recipe_and_no_evidence_counts_twice() -> Result<()> {
    let mut scene = Scene::new().await?;
    // Each unit has its own.
    scene.pairs[0].builds("recipe_rev", json!(40));
    scene.passes().await;
    scene.pairs[2].builds("recipe_rev", json!(40));
    scene.refused("alpha: different build recipes").await;

    let work = |build| Work {
        build,
        verdict: build + 1,
        build_recipe: 1,
        test_recipe: 1,
        packed: BTreeMap::new(),
        base: None,
    };
    let pass = |build, record: &str| DispatchPass {
        build,
        verdict: build + 1,
        records: BTreeMap::from([(record.to_owned(), hub::Revision(1))]),
        ..Default::default()
    };
    let (alpha, bravo) = ("alpha".to_owned(), "bravo".to_owned());
    let check = |second| distinct(&[(&alpha, (work(1), pass(1, "a"))), (&bravo, second)]);
    check((work(3), pass(3, "b")))?;
    for second in [pass(1, "b"), pass(2, "b"), pass(3, "a")] {
        assert!(check((work(3), second)).is_err());
    }
    let started = |mut pass: DispatchPass, build: &str| {
        pass.triggers = BTreeMap::from([("built-earlier".to_owned(), build.to_owned())]);
        pass
    };
    let check = |build| {
        let first = (work(1), started(pass(1, "a"), "one"));
        let second = (work(3), started(pass(3, "b"), build));
        distinct(&[(&alpha, first), (&bravo, second)])
    };
    check("one")?;
    assert!(check("two").is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_root_needs_its_whole_plan_against_published_main() -> Result<()> {
    let units = ["bravo", plan::REPOSITORY];
    let scene = Scene::of(&units).await?;
    assert_eq!(scene.passes().await.len(), 2);
    let mut scene = Scene::of(&units).await?;
    scene.pairs[1].builds("compared", json!("c".repeat(40)));
    scene.refused("against published main").await;
    // The ordinary gate takes both: such a request may leave out steps by path.
    let mut scene = Scene::of(&units).await?;
    scene.pairs[1].build["asked"]["request"]["body"]["full"] = json!(false);
    scene.refused("does not cover the whole gate").await;
    let mut scene = Scene::of(&units).await?;
    let pair = &mut scene.pairs[1];
    drop_key(&mut pair.build, "test_plan");
    drop_key(&mut pair.built["body"], "test_plan");
    drop_key(&mut pair.run, "test_plan");
    scene.refused("the plan of another target").await;
    // By its request it had to leave out nothing.
    let mut scene = Scene::of(&units).await?;
    let pair = &mut scene.pairs[1];
    let steps = json!([
        {"name":"compile","status":"pass"},
        {"name":"docs","status":"skipped","selection":"unrelated"}
    ]);
    pair.builds("steps", steps);
    scene.refused("does not cover the whole gate").await;
    Ok(())
}

/// A probe that an earlier lander asked for on both platforms waits for both.
#[test]
fn a_probe_without_units_proves_the_failed_platform_and_what_was_asked_for() -> Result<()> {
    let mut gate = whole(4)?;
    let failure = json!({
        "platform":"macos-arm64", "request":"gate-1", "build":"20261220-080000-ab0001",
        "build_revision":3, "run":null
    });
    let search = json!({"good":0,"bad":4,"failure":failure,"siblings":[],"passed":{}});
    gate.search = Some(serde_json::from_value(search)?);
    let mut jobs = TrainJobs::new();
    let of = |platform: &str| (plan::REPOSITORY.to_owned(), platform.to_owned(), 1);
    assert_eq!(
        repository_pairs(&gate, &jobs, Some(1))?,
        [of("macos-arm64")]
    );
    for platform in ["macos-arm64", "linux-x86_64"] {
        let job = crate::journal::TrainJob {
            unit: None,
            build: "20261220-090000-ab0002".into(),
            platform: platform.into(),
            until: Time::UNIX_EPOCH,
        };
        jobs.insert(format!("gate-{platform}"), job);
    }
    assert_eq!(
        repository_pairs(&gate, &jobs, Some(1))?,
        [of("linux-x86_64"), of("macos-arm64")]
    );
    Ok(())
}

/// #7313: nobody waits for a search that is given up. Its stop is there also for a build that
/// the builder is still admitting, and where the builder never answers.
#[tokio::test(start_paused = true)]
async fn work_that_is_given_up_has_its_stop_without_an_answer() -> Result<()> {
    for recorded in [false, true] {
        let (gate, draft) = repository_gate()?;
        let mut saved = job(&draft);
        saved.unit = None;
        let build = saved.build.clone();
        let jobs = TrainJobs::from([(draft.id.clone().unwrap(), saved)]);
        // Its clock stands still, so a wait for the answer would never end.
        let (hub, _) = MemoryHub::scripted();
        let rights = include_str!("../../../../../../contracts/builder/hub.toml");
        hub.rights(&toml::from_str(rights)?);
        let builder = hub.connect("builder.build-a");
        let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        if recorded {
            let mut record = Pair::of(&gate.tip().tree, 7, &draft).build;
            record["host"] = json!("build-a");
            record["status"] = json!("running");
            let key = format!("doc.builder.build.{build}");
            builder.doc_create(&key, record).await?;
        }
        let work = cancel::Work::default();
        let reason = format!("ended: replaced by {}", "e".repeat(40));
        work.give_up(&lander, "demo", &gate, &jobs, (&reason, seconds(30)))
            .await?;
        let mark = format!("doc.lander.cancel.{build}");
        let found = lander.doc_get(&mark).await?.unwrap();
        assert_eq!(found.value["reason"], reason);
        if recorded {
            let mut requests = builder.requests("builder").await?;
            let asked = requests.next().await.unwrap()?.message.clone().unwrap();
            assert_eq!(asked.env.kind, "req.builder.cancel");
            assert_eq!(asked.body, json!({"id":build,"reason":reason}));
        }
    }
    Ok(())
}

use super::*;
use crate::ahead::{Book, Job, Status};
use hgl_ai_kit::clock::{Clock, ScriptedClock};

fn restart(book: &Book) -> Result<Book> {
    Ok(serde_json::from_value(json!(book))?)
}

#[test]
fn long_compile_note_keeps_gate_and_refusal_count_on_line_nine() -> Result<()> {
    let (active, mut active_judged) = formation::tests::member(1, "bravo");
    let (next, mut next_judged) = formation::tests::member(2, "bravo");
    let gate = "test run-1 build gate-1";
    let note = format!("{gate}, compiled: {}", "build-20261230, ".repeat(50));
    let train = Train {
        members: formation::tests::whole(2)?.members,
        active: 1,
        refusals: 2,
        notes: BTreeMap::from([(active.pr, note.clone()), (next.pr, note)]),
        ..Default::default()
    };

    train.describe(active.pr, &mut active_judged);
    let status = active_judged.standing.status(&active, None, &[], (1, 2));
    let record = status["lines"][8]["record"].as_str().unwrap();
    assert_eq!(record.len(), crate::standing::LINE);
    assert!(
        record.contains(&format!("refused attempts: 2, {gate}")),
        "{record}"
    );

    train.describe(next.pr, &mut next_judged);
    let status = next_judged.standing.status(&next, None, &[], (2, 2));
    let record = status["lines"][8]["record"].as_str().unwrap();
    assert!(record.contains(gate), "{record}");
    assert!(!record.contains("refused attempts:"), "{record}");
    Ok(())
}

#[test]
fn middle_failure_and_head_move_keep_the_good_prefix() -> Result<()> {
    let gate = formation::tests::whole(3)?;
    let mut book = Book::default();
    book.align(&gate.members[..1], false);
    let first = book.rows[0].clone();
    book.align(&gate.members, false);
    assert!(book.rows.iter().all(|p| p.stack == first.stack));
    book.rows[1].jobs.push(job());
    let mut moved = gate.members.clone();
    moved[1].staged.head = "f".repeat(40);
    let mut other = restart(&book)?;
    other.align(&moved, false);
    assert_eq!(other.rows[0], first);
    assert_ne!(other.rows[1].stack, first.stack);
    assert_eq!(other.rows[1].stack, other.rows[2].stack);
    assert_eq!(other.retired.len(), 1);
    let mut survivors = gate.members;
    survivors.remove(1);
    survivors[1]
        .staged
        .main
        .clone_from(&first.member.staged.merge);
    book.align(&survivors, false);
    assert_eq!(book.rows[0], first);
    assert_ne!(book.rows[1].stack, first.stack);
    assert_eq!(restart(&book)?.retired, vec![job()]);
    Ok(())
}

#[test]
fn landing_the_prediction_preserves_the_next_build_only_on_that_base() -> Result<()> {
    let gate = formation::tests::whole(3)?;
    let mut book = Book::default();
    book.align(&gate.members, false);
    book.rows[0].jobs.push(job());
    book.rows[1].jobs.push(job());
    let tail = book.rows[1..].to_vec();
    book.landed(&gate.members[0].staged.merge);
    let mut book = restart(&book)?;
    book.align(&gate.members[1..], false);
    assert_eq!(book.rows, tail);
    assert_eq!(book.retired.len(), 1);
    let mut changed = gate.members[1..].to_vec();
    changed[0].staged.main = "e".repeat(40);
    book.align(&changed, false);
    assert_ne!(book.rows[0].stack, tail[0].stack);
    assert_eq!(book.retired.len(), 2);
    Ok(())
}

fn job() -> Job {
    Job {
        id: "compile-1".into(),
        about: Default::default(),
        body: json!({"id":"20261218-164114-a70105","compile_only":{"keep":{"stack":"one"}}}),
        until: Time::UNIX_EPOCH + seconds(60),
        sent: Time::UNIX_EPOCH,
        retry: None,
        retry_run: None,
        gate: None,
        accepted: false,
        declined: false,
        refusal: None,
        hold: None,
    }
}

#[test]
fn no_pack_or_missing_builder_is_no_author_failure() -> Result<()> {
    let mut j = job();
    let clock = ScriptedClock::new(j.sent);
    assert_eq!(j.status(None, clock.now(), 30), Status::Send);
    j.accepted = true;
    assert_eq!(j.status(None, clock.now(), 30), Status::Wait);
    clock.advance(seconds(29));
    assert_eq!(j.status(None, clock.now(), 30), Status::Wait);
    clock.advance(seconds(1));
    assert_eq!(j.status(None, clock.now(), 30), Status::Retry);
    let bad = json!({"status":"fail","reservation_failed":true});
    assert_eq!(j.status(Some(&bad), clock.now(), 30), Status::Retry);
    assert_eq!(
        j.status(Some(&json!({"status":"fail"})), clock.now(), 30),
        Status::Failed
    );
    let compiled = json!({"status":"pass"});
    assert_eq!(j.status(Some(&compiled), clock.now(), 30), Status::Compiled);
    clock.advance(seconds(30));
    assert_eq!(j.status(Some(&compiled), clock.now(), 30), Status::Retry);
    let admitted = json!({"status":"pass","gate":{"run":"one"},"reservation_ended":{}});
    assert_eq!(j.status(Some(&admitted), clock.now(), 30), Status::Admitted);
    let mut book = Book::default();
    book.align(&formation::tests::whole(1)?.members, false);
    for phase in 0..3 {
        j.accepted = phase > 0;
        if phase == 2 {
            j.gate = Some(crate::ahead::Handoff {
                id: "gate-1".into(),
                host: "lab1".into(),
                body: json!({"build":j.body["id"]}),
            });
        }
        book.rows[0].jobs = vec![j.clone()];
        assert_eq!(restart(&book)?, book);
    }
    Ok(())
}

#[test]
fn only_an_enabled_merge_conflict_ends_the_ask() {
    let merge = PrefixConflict::Merge(BlockingMember {
        pr: 1,
        head: "a".repeat(40),
        request: "ask-1".into(),
    });
    for (enabled, reason, ends) in [
        (true, &merge, true),
        (false, &merge, false),
        (true, &PrefixConflict::Included, false),
        (false, &PrefixConflict::Included, false),
    ] {
        let mut judged = Judged::default();
        conflict(&mut judged, enabled, reason);
        assert!(judged.prefix_conflict);
        assert_eq!(judged.standing.end().is_some(), ends);
        assert_eq!(judged.blocking_member.is_some(), ends);
    }
}

#[test]
fn whole_plan_keeps_trigger_skips_and_checks() -> Result<()> {
    let build = r#"[[step]]
name="compile"
run="cargo build"
[[step]]
name="fmt"
run="cargo fmt"
[[step]]
name="publish"
on=["main"]
run="publish""#;
    let tests = r#"[[step]]
name="unit"
run="unit"
[[step]]
name="night"
run="night"
on=["nightly"]"#;
    let plan = RecipePlan::read(build, tests, "linux-x86_64", true, false, true)?;
    let triggers = r#"[[step]]
name="train"
run="train"
on=["train"]
[[step]]
name="publish"
run="publish"
on=["main","release"]"#;
    let pull = RecipePlan::read(build, triggers, "linux-x86_64", true, false, false)?;
    assert_eq!(
        pull.tests,
        json!([{"name":"train"},{"name":"publish","trigger_skip":"main-release-only"}])
    );
    let night = RecipePlan::read(build, triggers, "linux-x86_64", true, true, false)?;
    assert_eq!(night.tests[0]["trigger_skip"], "trigger-mismatch");
    let unit = RecipePlan::read(build, tests, "linux-x86_64", false, false, false)?;
    assert_eq!(unit.tests, json!([{"name":"unit"}]));
    assert_eq!(plan.quick.len(), 5);
    assert!(plan.quick.contains(&"fmt".to_owned()));
    assert_eq!(
        plan.tests,
        json!([{"name":"unit"},{"name":"night","trigger_skip":"trigger-mismatch"}])
    );
    // Built-in `checks = true` cannot combine with recipe-defined `checks-*` steps,
    // which would duplicate entries in `quick_steps`.
    let with_checks =
        format!("{build}\n[[step]]\nname=\"checks-change\"\nrun=\"sh c.sh\"\ncompile=\"check\"\n");
    assert!(RecipePlan::read(&with_checks, tests, "linux-x86_64", true, false, true).is_err());
    let without_builtin =
        RecipePlan::read(&with_checks, tests, "linux-x86_64", true, false, false)?;
    assert_eq!(
        without_builtin.quick,
        vec!["fmt".to_owned(), "checks-change".to_owned()]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_the_admitted_run_can_prove_the_gate_after_restart() -> Result<()> {
    use hgl_ai_kit::{Doc, hub::memory::MemoryHub};
    let (hub, clock) = MemoryHub::scripted();
    let h = hub.connect("lander");
    for (build, built, run, verdict) in [
        (
            fixture!("builder/doc.builder.build.v4.examples/ok/gate-accepted"),
            fixture!("builder/evt.builder.built.v3.examples/ok/compiled-kept"),
            fixture!("tester/doc.tester.run.v2.examples/ok/kept-gate"),
            fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-gate"),
        ),
        (
            fixture!("builder/doc.builder.build.v4.examples/ok/kept-repository"),
            fixture!("builder/evt.builder.built.v3.examples/ok/kept-repository"),
            fixture!("tester/doc.tester.run.v2.examples/ok/kept-repository"),
            fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-repository"),
        ),
    ] {
        let mut j = job();
        let ask = &build["asked"]["request"];
        j.id = ask["env"]["id"].as_str().unwrap().to_owned();
        j.about = serde_json::from_value(ask["env"]["about"].clone())?;
        j.body = ask["body"].clone();
        j.gate = Some(Handoff {
            id: build["gate"]["request"]["env"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
            host: build["host"].as_str().unwrap().into(),
            body: build["gate"]["request"]["body"].clone(),
        });
        let restored: Job = serde_json::from_value(json!(j))?;
        assert_eq!(j.request(), restored.request());
        let tree = build["tree"].as_str().unwrap();
        assert!(kept::compiled(&j, &build, tree));
        assert!(!kept::compiled(&j, &build, &"f".repeat(40)));
        let event = |v: Value, n| {
            Message::decode(v.to_string().as_bytes(), Place::new("EVT", n))
                .map_err(anyhow::Error::msg)
        };
        let b = event(built, 10)?;
        let v = event(verdict, 11)?;
        let doc = |value: Value, rev| Doc {
            name: String::new(),
            value,
            revision: Revision(rev),
            created: clock.now(),
        };
        let d = doc(build, 20);
        let mut r = doc(run, 21);
        let rows = d.value["steps"].as_array().unwrap();
        assert!(kept::verdict(&h, &j, &d, &r, &[&b], rows).await.is_err());
        let pass = kept::verdict(&h, &j, &d, &r, &[&b, &v], rows).await?;
        assert_eq!((pass.build, pass.verdict, pass.records.len()), (10, 11, 2));
        assert!(pass.kept);
        r.value["id"] = "20261218-164510-c00000".into();
        assert!(
            kept::verdict(&h, &j, &d, &r, &[&b, &v], rows)
                .await
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn concurrent_positions_and_the_next_stack_survive_replay() -> Result<()> {
    let members = formation::tests::whole(4)?.members;
    let mut book = Book::default();
    book.arrange(&members, 2, false);
    assert_eq!(book.rows[0].stack, book.rows[1].stack);
    assert_ne!(book.rows[1].stack, book.rows[2].stack);
    assert_eq!(book.rows[2].stack, book.rows[3].stack);
    for (i, row) in book.rows.iter_mut().enumerate() {
        let mut j = job();
        j.body["base"] = json!(members[(i / 2) * 2].staged.main);
        row.jobs.push(j.clone());
        row.jobs.push(j);
        row.compiled = i < 2;
    }
    assert_eq!(book.running(), 2);
    let mut restored = restart(&book)?;
    restored.arrange(&members[..2], 2, true);
    assert_eq!(restored, book);
    restored.landed(&members[1].staged.merge);
    restored.arrange(&members[2..], 2, false);
    assert_eq!(restored.rows, book.rows[2..]);
    assert_eq!(restored.retired.len(), 4);
    restored.rows[0].compiled = true;
    assert_eq!(restored.running(), 1);
    restored.align(&[], false);
    assert_eq!(restored.retired.len(), 8);
    assert!(restored.rows.is_empty());
    Ok(())
}

struct StagedSource;

impl CompileSource for StagedSource {
    async fn reserve_tip(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn recipe(
        &self,
        _: &str,
        _: &TrainGate,
        _: &str,
        _: &str,
        _: bool,
        _: bool,
    ) -> Result<RecipePlan> {
        Ok(RecipePlan {
            quick: vec![],
            tests: json!([{"name":"unit"}]),
            builds: vec![json!({"name":"compile"}), json!({"name":"pack"})],
            test_rev: 12,
        })
    }
    async fn verify(&self, main: &str, rows: &[crate::ahead::Position]) -> Result<()> {
        assert_eq!(main, rows[0].member.staged.main);
        assert!(
            rows.windows(2)
                .all(|p| p[0].member.staged.merge == p[1].member.staged.main)
        );
        Ok(())
    }
}

async fn record_compile(
    h: &dyn Hub,
    row: &crate::ahead::Position,
    failed: bool,
) -> Result<Message> {
    record_job(h, row, &row.jobs[0], failed).await
}

async fn record_job(
    h: &dyn Hub,
    row: &crate::ahead::Position,
    job: &Job,
    failed: bool,
) -> Result<Message> {
    let mut doc = fixture!("builder/doc.builder.build.v4.examples/ok/compiled-kept");
    if failed {
        doc.as_object_mut().unwrap().remove("proof");
        doc["status"] = json!("fail");
        doc["steps"] = json!([{"name":"compile","status":"fail"}]);
    }
    for key in ["id", "unit", "head", "compile_only", "platform", "arch"] {
        doc[key] = job.body[key].clone();
    }
    doc["tree"] = json!(row.member.staged.tree);
    doc["base_sha"] = job.body["base"].clone();
    let mut event = fixture!("builder/evt.builder.built.v3.examples/ok/compiled-kept");
    event["env"]["about"] = json!(job.about);
    event["body"] = doc.clone();
    event["body"].as_object_mut().unwrap().remove("asked");
    doc["asked"]["request"]["env"]["about"] = json!(job.about);
    doc["asked"]["request"]["env"]["id"] = json!(job.id);
    doc["asked"]["request"]["body"] = job.body.clone();
    let msg = Message::decode(
        event.to_string().as_bytes(),
        Place::new("EVT", 101 + row.member.staged.pr),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(kept::outcome(job, &doc, &msg));
    h.doc_create(&format!("doc.builder.build.{}", job.build()), doc)
        .await?;
    Ok(msg)
}

struct Peer {
    memory: hub::memory::MemoryHub,
    clock: ScriptedClock,
    lander: Arc<Lander>,
    settings: Settings,
    _files: [tempfile::NamedTempFile; 2],
}

impl Peer {
    async fn open() -> Result<Self> {
        use hgl_ai_kit::hub::memory::MemoryHub;
        let (memory, clock) = MemoryHub::scripted();
        memory.only("req.>", &["lander"]);
        memory.unit("builder", "builder", true);
        memory.unit("tester", "tester", true);
        let h: Arc<dyn Hub> = Arc::new(memory.connect("lander"));
        let file = tempfile::NamedTempFile::new()?;
        let rules = tempfile::NamedTempFile::new()?;
        std::fs::write(
            rules.path(),
            toml::to_string(&fixture!(
                "lander/file.lander.landing.v1.examples/ok/repository-only"
            ))?,
        )?;
        std::fs::write(
            file.path(),
            format!(
                "[lander]\nlanding='{}'\nfull_name='Acme/{{repo}}'\nhub={{url='nats://hub',credential='seed'}}\nforge={{url='https://forge/{{repo}}.git'}}\nmirror={{url='https://second/{{repo}}.git'}}\ntrain_repositories=['demo']\n[lander.compile_ahead.demo]\nat_once=3\n",
                rules.path().display()
            ),
        )?;
        let lander = Lander::open(h, Box::new(Hosts), Live::open(file.path())?).await?;
        let mut settings = lander.settings.current();
        settings.figures.ask_seconds = 0;

        Ok(Self {
            memory,
            clock,
            lander,
            settings,
            _files: [file, rules],
        })
    }

    async fn take(&self, holder: &str) -> Result<Journal> {
        Journal::acquire(self.lander.hub.clone(), "demo", holder, seconds(60)).await
    }

    async fn step(
        &self,
        j: &mut Journal,
        later: bool,
        proof: &BTreeMap<String, Message>,
        events: &[&Message],
    ) -> Result<Progress> {
        self.drive(j, &mut Train::default(), later, proof, events)
            .await
    }
    async fn drive(
        &self,
        j: &mut Journal,
        train: &mut Train,
        later: bool,
        proof: &BTreeMap<String, Message>,
        events: &[&Message],
    ) -> Result<Progress> {
        let gate = j.train_gate().unwrap().clone();
        let mut look = self.look(&gate, proof, events);
        look.later = later;
        if later {
            look.successor = j.train().len() - gate.members.len();
        }
        Box::pin(
            self.lander
                .ahead(j, look, train, &mut review::Check::default()),
        )
        .await
    }

    fn look<'a>(
        &'a self,
        gate: &'a TrainGate,
        proof: &'a BTreeMap<String, Message>,
        events: &'a [&'a Message],
    ) -> Look<'a, StagedSource> {
        Look {
            config: self.settings.compile_ahead["demo"],
            settings: &self.settings,
            remote: &StagedSource,
            gate,
            later: false,
            successor: 0,
            pinned: true,
            batch: Batch::Rules(3),
            events,
            compiled_events: proof,
        }
    }

    fn sent(&self, kind: &str) -> usize {
        self.memory
            .sent_calls()
            .iter()
            .filter(|(subject, _)| subject.ends_with(kind))
            .count()
    }
}

async fn enqueue(j: &mut Journal, m: &Admission, seq: u64, clock: &ScriptedClock) -> Result<()> {
    let mut value = fixture!("lander/req.lander.land.v1.examples/ok/reopened-task");
    value["env"]["id"] = json!(m.request);
    value["env"]["about"] =
        json!({"pr":m.staged.pr,"issue":100+m.staged.pr,"repo":"demo","head":m.staged.head});
    let msg = Message::decode(
        value.to_string().as_bytes(),
        Place::new(hub::memory::REQUESTS, seq),
    )
    .map_err(anyhow::Error::msg)?;
    j.enqueue(&msg, clock.now()).await?;

    Ok(())
}

#[tokio::test(start_paused = true)]
async fn takeover_during_successor_failure_and_release() -> Result<()> {
    let peer = Peer::open().await?;
    let memory = &peer.memory;
    let lander = &peer.lander;
    let settings = &peer.settings;
    let clock = &peer.clock;
    let take = |holder| peer.take(holder);
    let mut j = take("first").await?;
    let (_, _, mut gate) = formation::tests::gated(&["bravo"; 3])?;
    let all = gate.members.clone();
    for m in &all {
        enqueue(&mut j, m, m.staged.pr, clock).await?;
    }
    gate.members.truncate(1);
    j.save_train(all.clone(), Some(gate.clone()), Default::default())
        .await?;
    let mut train = Train::default();
    let mut events = BTreeMap::new();
    let drive = async |journal: &mut Journal,
                       t: &mut Train,
                       later: bool,
                       proof: &BTreeMap<String, Message>| {
        peer.drive(journal, t, later, proof, &[]).await
    };
    let count = || peer.sent("req.builder.run");
    drive(&mut j, &mut train, false, &events).await?;
    drive(&mut j, &mut train, true, &events).await?;
    assert_eq!(count(), 3);
    let rows = j.ahead().rows.clone();
    let builder = memory.connect("builder.lab1");
    events.insert(
        rows[1].jobs[0].build().to_owned(),
        record_compile(&builder, &rows[1], true).await?,
    );
    j.release().await?;
    let mut j = take("second").await?;
    drive(&mut j, &mut train, true, &events).await?;
    assert!(train.failed_compile.is_none());
    assert_eq!(count(), 3);
    events.insert(
        rows[0].jobs[0].build().to_owned(),
        record_compile(&builder, &rows[0], false).await?,
    );
    drive(&mut j, &mut train, false, &events).await?;
    assert!(j.ahead().rows[0].jobs[0].gate.is_some());
    drive(&mut j, &mut train, true, &events).await?;
    let (index, failure) = train.failed_compile.take().context("missing failure")?;
    assert_eq!(index, 1);
    assert_eq!(failure.build, rows[1].jobs[0].build());
    let ask = j.queue().asks()[index].clone();
    let aside = aside::set_aside(
        &ask,
        &all[index].visit,
        (105, clock.now()),
        "failed compile",
    )?;
    j.refuse_compile(
        &ask,
        refused(
            &ask,
            isolate::FAILED,
            "failed compile",
            Some(&all[0].staged.main),
        ),
        aside,
    )
    .await?;
    assert_eq!(
        j.queue().asks().iter().map(|a| a.pr).collect::<Vec<_>>(),
        [1, 3]
    );
    j.save_train(gate.members.clone(), Some(gate.clone()), Default::default())
        .await?;
    drive(&mut j, &mut train, true, &events).await?;
    assert_eq!(j.ahead().retired.len(), 2);
    j.release().await?;
    let mut j = take("third").await?;
    lander.clean_ahead(&mut j, &settings.figures, false).await?;
    assert_eq!(j.ahead().retired.len(), 1);
    drive(&mut j, &mut train, true, &events).await?;
    assert_eq!(j.ahead().retired.len(), 1);
    assert_eq!(j.ahead().rows[0].jobs[0].id, rows[0].jobs[0].id);
    assert_eq!(count(), 3);
    // The builder took its lock just before expiry. No release answer
    // arrived, and the old admission becomes visible only after takeover.
    let tip = j.ahead().rows[0].jobs[0].clone();
    j.release().await?;
    clock.set(tip.until);
    let left = lander.left_before_retry(&tip, &settings.figures).await?;
    assert!(left == Left::Gate);
    let key = format!("doc.builder.build.{}", tip.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    let mut admission =
        fixture!("builder/doc.builder.build.v4.examples/ok/gate-accepted")["gate"].clone();
    admission["request"]["body"] = tip.gate.as_ref().unwrap().body.clone();
    admission["request"]["env"]["about"] = json!(tip.about);
    admission["request"]["env"]["id"] = json!(tip.gate.as_ref().unwrap().id);
    doc.value["gate"] = admission;
    builder.doc_update(&key, doc.value, doc.revision).await?;
    let mut j = take("fourth").await?;
    drive(&mut j, &mut train, false, &events).await?;
    assert_eq!(j.ahead().rows[0].jobs[0].id, tip.id);
    assert!(train.notes[&1].starts_with("test "));
    assert_eq!(count(), 3);

    // The third member moves onto the first. A missing builder, then a
    // full pack store, each costs one repeat across journal recovery.
    lander.clean_ahead(&mut j, &settings.figures, false).await?;
    let mut last = all[2].clone();
    last.staged.main.clone_from(&gate.tip().merge);
    last.staged.merge = "f".repeat(40);
    last.overlaps = vec![1];
    j.save_train(
        vec![all[0].clone(), last],
        Some(gate.clone()),
        Default::default(),
    )
    .await?;
    drive(&mut j, &mut train, true, &events).await?;
    assert_eq!(count(), 4);
    assert_ne!(j.ahead().rows[1].jobs[0].id, rows[2].jobs[0].id);
    for (step, holder) in ["fifth", "sixth"].into_iter().enumerate() {
        let old = j.ahead().rows[1].jobs[0].clone();
        if step == 1 {
            builder.doc_create(&format!("doc.builder.build.{}",old.build()),json!({
                "id":old.build(),"status":"fail","reservation_failed":true,
                "reservation_ended":{"reason":"release"},"asked":{"request":{"env":{"id":old.id}}}
            })).await?;
        }
        j.release().await?;
        clock.advance(seconds(settings.compile_ahead["demo"].timeout_seconds));
        j = take(holder).await?;
        drive(&mut j, &mut train, true, &events).await?;
        assert_ne!(j.ahead().rows[1].jobs[0].id, old.id);
        assert_eq!(j.ahead().rows[0].jobs[0].id, tip.id);
        assert_eq!(j.train_spent().0, step + 2);
        assert_eq!(count(), 5 + step);
        assert!(train.failed_compile.is_none());
    }

    // The refusal and both repeats are three. At that figure the next failure sends nobody back.
    let row = j.ahead().rows[1].clone();
    events.insert(
        row.jobs[0].build().to_owned(),
        record_compile(&builder, &row, true).await?,
    );
    let mut figures = peer.settings.clone();
    for most in [0, 3, 4] {
        figures.figures.red_builds = most;
        let mut look = peer.look(&gate, &events, &[]);
        (look.later, look.successor, look.settings) = (true, 1, &figures);
        let mut train = Train::default();
        let check = &mut review::Check::default();
        Box::pin(lander.ahead(&mut j, look, &mut train, check)).await?;
        let held = (most < 4).then(|| Held::new(3, 1, most));
        assert_eq!(train.failed_compile.is_some(), held.is_none());
        assert_eq!(train.held, held);
    }
    Ok(())
}

#[test]
fn changing_platform_or_checks_retires_once_and_keeps_the_release_fence() -> Result<()> {
    let gate = formation::tests::whole(1)?;
    for change_platform in [false, true] {
        let mut book = Book::default();
        let platforms = vec!["linux-x86_64".to_owned()];
        book.reconcile(&gate.members, 1, false, &platforms, false);
        let mut j = job();
        j.body["platform"] = json!("linux");
        j.body["arch"] = json!("x86_64");
        j.body["base"] = json!(gate.members[0].staged.main);
        j.body["compile_only"]["quick_steps"] = json!([]);
        book.rows[0].jobs.push(j);
        book.reconcile(&gate.members, 1, false, &platforms, false);
        let generation = book.rows[0].stack.clone();
        let next = if change_platform {
            &gate.platforms
        } else {
            &platforms
        };
        for _ in 0..3 {
            book = restart(&book)?;
            book.reconcile(&gate.members, 1, false, next, !change_platform);
            assert_eq!(book.retired.len(), 1);
            assert!(book.rows.is_empty());
        }
        book.retired.clear();
        book.fences.clear();
        book.reconcile(&gate.members, 1, false, next, !change_platform);
        assert_ne!(book.rows[0].stack, generation);
    }
    Ok(())
}

async fn staged_pair(peer: &Peer) -> Result<(Journal, TrainGate)> {
    let mut j = peer.take("initial").await?;
    let (_, _, all) = formation::tests::gated(&["bravo"; 2])?;
    for m in &all.members {
        enqueue(&mut j, m, m.staged.pr, &peer.clock).await?;
    }
    let mut first = all.clone();
    first.members.truncate(1);
    j.save_train(all.members.clone(), Some(first), Default::default())
        .await?;
    for later in [false, true] {
        peer.step(&mut j, later, &BTreeMap::new(), &[]).await?;
    }
    assert_eq!(peer.sent("req.builder.run"), 2);
    Ok((j, all))
}

async fn finish_run(peer: &Peer, job: &Job) -> Result<Message> {
    let run = fixture!("tester/doc.tester.run.v2.examples/ok/kept-gate");
    end_run(peer, job, run["id"].as_str().unwrap(), "pass").await
}

async fn end_run(peer: &Peer, job: &Job, id: &str, status: &str) -> Result<Message> {
    let builder = peer.memory.connect("builder.lab1");
    let key = format!("doc.builder.build.{}", job.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    let mut admission =
        fixture!("builder/doc.builder.build.v4.examples/ok/gate-accepted")["gate"].clone();
    let gate = job.gate.as_ref().unwrap();
    admission["request"]["body"] = gate.body.clone();
    admission["request"]["env"]["id"] = json!(gate.id);
    admission["request"]["env"]["about"] = json!(job.about);
    admission["run"] = json!(id);
    doc.value["gate"] = admission;
    let mut run = fixture!("tester/doc.tester.run.v2.examples/ok/kept-gate");
    run["id"] = json!(id);
    run["status"] = json!(status);
    if status == "fail" {
        run["tests"]["failed"] = json!(1);
    }
    for key in ["unit", "head", "base_sha", "tree", "platform", "arch"] {
        run[key] = doc.value[key].clone();
    }
    run["asked"]["event"]["unit"] = job.body["unit"].clone();
    run["asked"]["event"]["build"] = json!(job.build());
    run["build"] = json!(job.build());
    run["steps"] = json!([{"name":"unit","status":status}]);
    run["recipe_rev"] = gate.body["test_rev"].clone();
    builder.doc_update(&key, doc.value, doc.revision).await?;
    let mut event = fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-gate");
    event["env"]["about"] = json!(job.about);
    event["body"] = run.clone();
    event["body"].as_object_mut().unwrap().remove("asked");
    event["body"]["word"] = json!(status);
    peer.memory
        .connect("tester.test-a")
        .doc_create(&format!("doc.tester.run.{id}"), run)
        .await?;
    Message::decode(event.to_string().as_bytes(), Place::new("EVT", 120))
        .map_err(anyhow::Error::msg)
}

#[tokio::test(start_paused = true)]
async fn landing_promotes_only_the_predicted_base_and_takeover_recovers_the_gate() -> Result<()> {
    for matches in [true, false] {
        let peer = Peer::open().await?;
        let (mut j, mut next) = staged_pair(&peer).await?;
        let front = next.members.remove(0);
        let mut proofs = BTreeMap::new();
        let row = &j.ahead().rows[1];
        let id = row.jobs[0].build().to_owned();
        let built = record_compile(&peer.memory.connect("builder.lab1"), row, false).await?;
        proofs.insert(id.clone(), built.clone());
        peer.step(&mut j, true, &proofs, &[]).await?;
        assert!(j.ahead().rows[1].compiled);
        let ask = j.queue().asks()[0].clone();
        let landed = if matches {
            front.staged.merge
        } else {
            "a".repeat(40)
        };
        j.confirmed_tip(&landed, &ask).await?;
        j.release().await?;
        let mut j = peer.take("after-landing").await?;
        next.members[0].overlaps.clear();
        if !matches {
            next.members[0].staged.main = landed;
            next.members[0].staged.merge = "b".repeat(40);
            next.members[0].staged.tree = "c".repeat(40);
        }
        j.save_train(next.members.clone(), Some(next), Default::default())
            .await?;
        peer.step(&mut j, false, &proofs, &[&built]).await?;
        if !matches {
            assert!(j.ahead().rows.is_empty());
            assert_eq!(peer.sent("ask.gate"), 0);
            let builder = peer.memory.connect("builder.lab1");
            let key = format!("doc.builder.build.{id}");
            let mut old = builder.doc_get(&key).await?.unwrap();
            old.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
            builder.doc_update(&key, old.value, old.revision).await?;
            peer.lander
                .clean_ahead(&mut j, &peer.settings.figures, false)
                .await?;
            peer.step(&mut j, false, &proofs, &[]).await?;
            assert_eq!(peer.sent("req.builder.run"), 3);
            assert_ne!(j.ahead().rows[0].jobs[0].build(), id);
            continue;
        }
        assert_eq!(peer.sent("ask.gate"), 1);
        let verdict = finish_run(&peer, &j.ahead().rows[0].jobs[0]).await?;
        j.release().await?;
        let mut j = peer.take("after-verdict").await?;
        let progress = peer
            .step(&mut j, false, &proofs, &[&built, &verdict])
            .await?;
        assert!(matches!(progress, Progress::Passed(_)));
        assert_eq!(peer.sent("req.builder.run"), 2);
        assert_eq!(peer.sent("ask.gate"), 1);
    }
    Ok(())
}

/// One member on two platforms. Its gate has failed on one. Where the figure is spent nobody goes
/// back, that is said with the command, and the other run is stopped all the same. Else the search
/// begins at once, while that run still goes on (hgl-ai#8493).
#[tokio::test(start_paused = true)]
async fn a_failed_kept_gate_is_held_at_the_figure_or_searched_and_its_other_run_is_stopped()
-> Result<()> {
    for (most, stops) in [(0, true), (3, true), (24, true), (24, false)] {
        let spent = most.min(3);
        let peer = Peer::open().await?;
        let mut settings = peer.settings.clone();
        settings.figures.red_builds = most;
        settings.gate.stop_on_failure = stops;
        let mut j = peer.take("one").await?;
        let (_, _, gate) = formation::tests::gated(&["alpha"])?;
        enqueue(&mut j, &gate.members[0], 1, &peer.clock).await?;
        j.save_train(gate.members.clone(), Some(gate.clone()), Default::default())
            .await?;
        peer.step(&mut j, false, &BTreeMap::new(), &[]).await?;
        let row = j.ahead().rows[0].clone();
        assert_eq!(row.jobs.len(), 2);
        let builder = peer.memory.connect("builder.lab1");
        let mut proofs = BTreeMap::new();
        for job in &row.jobs {
            let built = record_job(&builder, &row, job, false).await?;
            proofs.insert(job.build().to_owned(), built);
        }
        peer.step(&mut j, false, &proofs, &[]).await?;
        let jobs = j.ahead().rows[0].jobs.clone();
        let verdict = end_run(&peer, &jobs[0], "20261218-164510-a70108", "fail").await?;
        end_run(&peer, &jobs[1], "20261218-164510-a70109", "running").await?;
        let book = j.ahead().clone();
        j.pin_ahead(&book, &gate, spent as usize).await?;

        let events = [&proofs[jobs[0].build()], &verdict];
        let mut look = peer.look(&gate, &proofs, &events);
        look.settings = &settings;
        let mut train = Train::default();
        let check = &mut review::Check::default();
        let progress = Box::pin(peer.lander.ahead(&mut j, look, &mut train, check)).await?;
        let h = peer.lander.hub.as_ref();
        assert_eq!(cancel::is_stopped(h, jobs[1].build()).await?, stops);
        if most == spent {
            assert!(matches!(progress, Progress::Waiting));
            assert_eq!(train.held, Some(Held::new(most as usize, 1, most)));
            assert!(train.alarm.unwrap().contains("red_builds"));
        } else if stops {
            assert!(matches!(progress, Progress::Narrow(_)));
        } else {
            assert!(matches!(progress, Progress::Waiting));
            continue;
        }
        let asked = next_request(&peer.memory.connect("tester.test-a"), "tester").await?;
        assert_eq!(asked.env.kind, "req.tester.cancel");
        assert_eq!(peer.sent("ask.cancel"), 1);
    }
    Ok(())
}

async fn move_successor(peer: &Peer, j: &mut Journal, mut all: TrainGate) -> Result<()> {
    let moved = &mut all.members[1];
    moved.request = "ask-moved".into();
    moved.visit = "visit-moved".into();
    moved.staged.head = "f".repeat(40);
    moved.staged.merge = "e".repeat(40);
    enqueue(j, moved, 3, &peer.clock).await?;
    let gate = j.train_gate().cloned();
    j.save_train(all.members, gate, Default::default()).await
}

async fn passed_pair(peer: &Peer) -> Result<(Journal, TrainGate, Message, Message)> {
    let (mut j, all) = staged_pair(peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    let built = record_compile(&builder, &j.ahead().rows[0], false).await?;
    let proofs = BTreeMap::from([(j.ahead().rows[0].jobs[0].build().to_owned(), built.clone())]);
    peer.step(&mut j, false, &proofs, &[]).await?;
    let verdict = finish_run(peer, &j.ahead().rows[0].jobs[0]).await?;
    Ok((j, all, built, verdict))
}

fn missing_review(gate: &TrainGate) -> review::Check {
    review::Check {
        held: true,
        minutes: 1,
        missing: BTreeSet::from([gate.members[0].request.clone()]),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn persistent_successor_error_cannot_delay_review_expiry() -> Result<()> {
    let peer = Peer::open().await?;
    let (j, _, built, verdict) = passed_pair(&peer).await?;
    let gate = j.train_gate().unwrap().clone();
    let builder = peer.memory.connect("builder.lab1");
    let mut bad = record_compile(&builder, &j.ahead().rows[1], false).await?;
    bad.body["tree"] = json!("0".repeat(40));
    let proofs = BTreeMap::from([
        (j.ahead().rows[0].jobs[0].build().to_owned(), built.clone()),
        (j.ahead().rows[1].jobs[0].build().to_owned(), bad),
    ]);
    let events = [&built, &verdict];
    j.release().await?;
    let start = peer.clock.now();
    for elapsed in [0, 59, 60] {
        peer.clock.set(start + seconds(elapsed));
        let mut j = peer.take(&format!("review-{elapsed}")).await?;
        let mut look = peer.look(&gate, &proofs, &events);
        look.successor = 1;
        let mut train = Train::default();
        let mut review = missing_review(&gate);
        let result = Box::pin(peer.lander.ahead(&mut j, look, &mut train, &mut review)).await;
        assert_eq!(j.review_wait().since, Some(start));
        if elapsed < 60 {
            let Err(error) = result else {
                panic!("successor proof error was hidden");
            };
            assert_eq!(error.to_string(), "wrong kept proof");
            assert_eq!(review.due, Some(start + seconds(60)));
            assert!(j.review_wait().excluded.is_empty());
        } else {
            assert!(matches!(result?, Progress::Passed(_)));
            assert!(train.again && review.expired);
        }
        j.release().await?;
    }
    let j = peer.take("after-expiry").await?;
    let request = &gate.members[0].request;
    assert_eq!(
        j.review_wait().excluded[request],
        BTreeSet::from([request.clone()])
    );
    assert_eq!(peer.sent("ask.gate"), 1);
    assert_eq!(peer.sent("req.builder.run"), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn passed_front_waiting_for_review_restacks_a_moved_successor() -> Result<()> {
    let peer = Peer::open().await?;
    let (mut j, all, built, verdict) = passed_pair(&peer).await?;
    let proofs = BTreeMap::from([(j.ahead().rows[0].jobs[0].build().to_owned(), built.clone())]);
    let gate = j.train_gate().unwrap().clone();
    let old = j.ahead().rows[1].jobs[0].clone();
    let events = [&built, &verdict];
    for phase in 0..3 {
        match phase {
            1 => move_successor(&peer, &mut j, all.clone()).await?,
            2 => {
                peer.lander
                    .clean_ahead(&mut j, &peer.settings.figures, false)
                    .await?
            }
            _ => (),
        }
        let mut look = peer.look(&gate, &proofs, &events);
        look.successor = 1;
        let progress = Box::pin(peer.lander.ahead(
            &mut j,
            look,
            &mut Train::default(),
            &mut missing_review(&gate),
        ))
        .await?;
        assert!(matches!(progress, Progress::Passed(_)));
        assert_eq!(peer.sent("ask.gate"), 1);
        if phase == 1 {
            assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));
        }
    }
    assert_ne!(j.ahead().rows[1].jobs[0].build(), old.build());
    assert_eq!(peer.sent("req.builder.run"), 3);
    Ok(())
}

/// hgl-ai#8493: the host of the old compile never answers, and the clock stands still.
#[tokio::test(start_paused = true)]
async fn a_moved_head_is_compiled_while_the_old_host_is_silent() -> Result<()> {
    for (status, handed, tested) in [
        ("running", false, false),
        ("pass", false, false),
        ("pass", true, false),
        ("pass", true, true),
    ] {
        let peer = Peer::open().await?;
        let (mut j, all) = staged_pair(&peer).await?;
        let builder = peer.memory.connect("builder.lab1");
        record_compile(&builder, &j.ahead().rows[1], false).await?;
        let mut book = j.ahead().clone();
        let old = &mut book.rows[1].jobs[0];
        let key = format!("doc.builder.build.{}", old.build());
        let mut doc = builder.doc_get(&key).await?.unwrap();
        doc.value["status"] = json!(status);
        builder.doc_update(&key, doc.value, doc.revision).await?;
        old.gate = handed.then(|| Handoff {
            id: "gate".into(),
            host: "lab1".into(),
            body: json!({}),
        });
        let old = old.clone();
        j.save_ahead(&book).await?;
        let run = "20261218-164510-a70107";
        if tested {
            end_run(&peer, &old, run, "running").await?;
        }
        move_successor(&peer, &mut j, all).await?;
        peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
        assert_eq!(j.ahead().rows.len(), 1);

        let mut figures = peer.settings.figures.clone();
        figures.ask_seconds = 30;
        peer.lander.clean_ahead(&mut j, &figures, false).await?;
        // Its pack is still to be given back. Nothing of it can begin any more.
        assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));
        let stopped = cancel::is_stopped(peer.lander.hub.as_ref(), old.build()).await?;
        assert_eq!(stopped, status == "running" || handed);
        peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
        assert_eq!(peer.sent("req.builder.run"), 3, "{status} {handed}");
        assert_ne!(j.ahead().rows[1].jobs[0].build(), old.build());
        if tested {
            let tester = peer.memory.connect("tester.test-a");
            let (hub, work) = (&peer.lander.hub, &peer.lander.cancellations);
            cancel::tests::asked_again_once_back(hub, work, &tester, "tester", run, &peer.clock)
                .await?;
        }
        let all = peer.memory.stored().into_iter();
        let all = all.filter_map(|m| m.decode().ok());
        let cancels = all.filter(|m| m.env.kind == "req.tester.cancel").count();
        assert_eq!(cancels, 2 * usize::from(tested));
    }
    Ok(())
}

/// hgl-ai#8630: the sweep of the builder ends the pack alone, and the compile goes on.
#[tokio::test(start_paused = true)]
async fn a_compile_that_outlives_its_pack_is_stopped_once_its_head_moved() -> Result<()> {
    let peer = Peer::open().await?;
    let (mut j, all) = staged_pair(&peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    record_compile(&builder, &j.ahead().rows[1], false).await?;
    let mut book = j.ahead().clone();
    let old = &mut book.rows[1].jobs[0];
    old.until = peer.clock.now();
    let old = old.clone();
    j.save_ahead(&book).await?;
    let key = format!("doc.builder.build.{}", old.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["status"] = json!("running");
    doc.value["reservation_ended"] = json!({"reason":"deadline","at":"20261218T164530Z"});
    builder.doc_update(&key, doc.value, doc.revision).await?;
    move_successor(&peer, &mut j, all).await?;
    peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
    assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));

    let mut figures = peer.settings.figures.clone();
    figures.ask_seconds = 30;
    peer.lander.clean_ahead(&mut j, &figures, false).await?;
    // The pack is gone already, so the stop is all that is left to do.
    assert!(j.ahead().retired.is_empty() && j.ahead().fences.is_empty());
    assert!(cancel::is_stopped(peer.lander.hub.as_ref(), old.build()).await?);
    peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
    assert_eq!(peer.sent("req.builder.run"), 3);
    assert_ne!(j.ahead().rows[1].jobs[0].build(), old.build());
    let asked = request_of(&builder, "req.builder.cancel").await?;
    assert_eq!(asked.body["id"], old.build());
    assert_eq!(peer.sent("req.builder.release-pack"), 0);
    Ok(())
}

/// hgl-ai#8493: a compile that took too long gets a replacement at once. Its builder loses the
/// request to give the pack back, and a later lander asks for it again.
#[tokio::test(start_paused = true)]
async fn a_replaced_compile_is_asked_for_its_pack_until_it_is_given_back() -> Result<()> {
    let peer = Peer::open().await?;
    let (j, _) = staged_pair(&peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    let old = j.ahead().rows[0].jobs[0].clone();
    record_compile(&builder, &j.ahead().rows[0], false).await?;
    let key = format!("doc.builder.build.{}", old.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["status"] = json!("running");
    builder.doc_update(&key, doc.value, doc.revision).await?;
    j.release().await?;
    let late = peer.settings.compile_ahead["demo"].timeout_seconds;
    peer.clock.advance(seconds(late));

    let release = "req.builder.release-pack";
    let mut j = peer.take("late").await?;
    peer.step(&mut j, false, &BTreeMap::new(), &[]).await?;
    assert_ne!(j.ahead().rows[0].jobs[0].build(), old.build());
    assert_eq!(peer.sent("req.builder.run"), 3);
    assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));
    assert!(j.ahead().fences.is_empty());
    j.release().await?;
    // It is lost with the lander that sent it.
    let lost = request_of(&builder, release).await?;

    let settings = Live::open(peer._files[0].path())?;
    let next = Lander::open(peer.lander.hub.clone(), Box::new(Hosts), settings).await?;
    let mut j = peer.take("restarted").await?;
    let mut figures = peer.settings.figures.clone();
    figures.ask_seconds = 30;
    next.clean_ahead(&mut j, &figures, false).await?;
    assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));
    let asked = request_of(&builder, release).await?;
    assert_ne!(asked.env.id, lost.env.id);
    assert_eq!(asked.body, lost.body);
    assert_eq!(asked.body["build"], old.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
    builder.doc_update(&key, doc.value, doc.revision).await?;
    next.clean_ahead(&mut j, &figures, false).await?;
    assert!(j.ahead().retired.is_empty());
    assert_eq!(j.ahead().rows.len(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn moved_head_fences_only_the_suffix_and_a_conflict_ends_only_its_ask() -> Result<()> {
    let peer = Peer::open().await?;
    let (mut j, all) = staged_pair(&peer).await?;
    let first = j.ahead().rows[0].clone();
    let old = j.ahead().rows[1].jobs[0].clone();
    move_successor(&peer, &mut j, all).await?;
    peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
    assert_eq!(j.ahead().retired, [old]);
    j.release().await?;
    let mut j = peer.take("restack").await?;
    peer.lander
        .clean_ahead(&mut j, &peer.settings.figures, false)
        .await?;
    peer.step(&mut j, true, &BTreeMap::new(), &[]).await?;
    assert_eq!(peer.sent("req.builder.run"), 3);
    assert_eq!(j.ahead().rows[0], first);
    let ask = j.queue().asks()[1].clone();
    j.release().await?;
    let repo = peer.lander.repo("demo");
    let mut judged = Judged {
        main: Some(first.member.staged.main.clone()),
        ..Default::default()
    };
    conflict(
        &mut judged,
        true,
        &PrefixConflict::Merge(BlockingMember {
            pr: first.member.staged.pr,
            head: first.member.staged.head.clone(),
            request: first.member.request.clone(),
        }),
    );
    let (end, why) = judged.standing.end().context("missing conflict decision")?;
    peer.lander
        .terminal(&repo, &peer.settings, &ask, &judged, end, &why)
        .await?;
    let mut slot = repo.slot.lock().await;
    peer.lander.let_go("demo", &mut slot).await;
    drop(slot);
    let j = peer.take("after-conflict").await?;
    assert_eq!(j.queue().asks().len(), 1);
    assert_eq!(j.queue().asks()[0].pr, 1);
    assert_eq!(peer.sent("evt.lander.refused"), 1);
    let refusal = peer
        .lander
        .hub
        .fetch(&crate::standing::refused_id(&ask.request))
        .await?
        .context("missing conflict refusal")?;
    assert_eq!(refusal.body["request"], ask.request);
    assert_eq!(
        refusal.body["blocking_member"],
        json!({
            "pr": first.member.staged.pr,
            "head": first.member.staged.head,
            "request": first.member.request,
        })
    );
    assert_eq!(peer.sent("req.builder.run"), 3);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stopped_test_waits_through_takeover_before_retrying() -> Result<()> {
    let peer = Peer::open().await?;
    let (mut j, _) = staged_pair(&peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    let built = record_compile(&builder, &j.ahead().rows[0], false).await?;
    let id = j.ahead().rows[0].jobs[0].build().to_owned();
    let proofs = BTreeMap::from([(id.clone(), built)]);
    peer.step(&mut j, false, &proofs, &[]).await?;
    let verdict = finish_run(&peer, &j.ahead().rows[0].jobs[0]).await?;
    let tester = peer.memory.connect("tester.test-a");
    let key = format!("doc.tester.run.{}", verdict.body["id"].as_str().unwrap());
    let mut doc = tester.doc_get(&key).await?.unwrap();
    doc.value["status"] = json!("stopped");
    tester.doc_update(&key, doc.value, doc.revision).await?;
    let key = format!("doc.builder.build.{id}");
    let mut build = builder.doc_get(&key).await?.unwrap();
    build.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
    builder
        .doc_update(&key, build.value, build.revision)
        .await?;
    peer.step(&mut j, false, &proofs, &[]).await?;
    let deadline = peer.clock.now() + seconds(peer.settings.figures.retry_seconds);
    assert_eq!(j.ahead().rows[0].jobs[0].retry_run, Some(deadline));
    j.release().await?;
    let mut j = peer.take("before-retry").await?;
    peer.clock.set(deadline - seconds(1));
    peer.step(&mut j, false, &proofs, &[]).await?;
    assert_eq!(peer.sent("req.builder.run"), 2);
    peer.clock.set(deadline);
    peer.step(&mut j, false, &proofs, &[]).await?;
    assert_eq!(peer.sent("req.builder.run"), 3);
    Ok(())
}

async fn next_request(h: &dyn Hub, unit: &str) -> Result<Message> {
    let delivery = h.requests(unit).await?.next().await.unwrap()?;
    let m = delivery.message.clone().unwrap();
    delivery.ack().await?;
    Ok(m)
}

/// The next request of this kind to the builder, past those for a compile.
async fn request_of(builder: &dyn Hub, kind: &str) -> Result<Message> {
    loop {
        let asked = next_request(builder, "builder").await?;
        if asked.env.kind == kind {
            return Ok(asked);
        }
        assert_ne!(asked.env.kind, "req.builder.gate");
    }
}

/// hgl-ai#8493: the round goes on, and the reply of the builder wakes the next one.
#[tokio::test(start_paused = true)]
async fn a_pack_is_given_back_without_a_wait_for_its_builder() -> Result<()> {
    let peer = Peer::open().await?;
    let (mut j, _) = staged_pair(&peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    record_compile(&builder, &j.ahead().rows[0], false).await?;
    let old = j.ahead().rows[0].jobs[0].clone();
    let mut figures = peer.settings.figures.clone();
    figures.ask_seconds = 30;
    let repo = old.body["repo"].as_str().unwrap();
    let mut news = peer.lander.repo(repo).news.subscribe();
    // The clock stands still, so a wait for the answer would never end.
    peer.lander.clean_ahead(&mut j, &figures, true).await?;
    assert_eq!(j.ahead().retired.as_slice(), std::slice::from_ref(&old));

    let release = "req.builder.release-pack";
    let asked = request_of(&builder, release).await?;
    assert_eq!(asked.body["build"], old.build());
    let key = format!("doc.builder.build.{}", old.build());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
    builder.doc_update(&key, doc.value, doc.revision).await?;
    builder
        .answer(&asked, Reply::done().body(&asked.env.id))
        .await?;
    news.changed().await?;
    peer.lander.clean_ahead(&mut j, &figures, true).await?;
    assert!(j.ahead().retired.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancellation_marks_a_claim_in_flight_and_uses_the_first_reason() -> Result<()> {
    let peer = Peer::open().await?;
    let h = peer.lander.hub.as_ref();
    let mut first = job();
    first.gate = Some(Handoff {
        id: "gate".into(),
        host: "lab1".into(),
        body: json!({}),
    });
    let mut second = first.clone();
    second.body["id"] = json!("20261218-164114-a70107");
    let prior = "ended: the gate failed on linux-x86_64";
    cancel::mark(h, first.build(), prior).await?;
    let run = json!({"build":first.build(),"id":"20261218-164510-a70106","host":"test-a"});
    let jobs = [first, second];
    let reason = "ended: the gate failed on macos-arm64";
    // No tester replies, and nobody waits for that. The durable marks cover both builds.
    let by = (&peer.lander.hub, &peer.lander.cancellations);
    stop_siblings(by, &jobs, &[run], &[], reason, seconds(30)).await?;
    assert!(cancel::is_stopped(h, jobs[1].build()).await?);
    let sent = next_request(&peer.memory.connect("tester.test-a"), "tester").await?;
    assert_eq!(sent.env.kind, "req.tester.cancel");
    assert_eq!(sent.body["reason"], prior);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn expiry_cannot_take_a_slot_already_used_by_the_successor() -> Result<()> {
    for refused in [false, true] {
        retry_after_successor_finishes(refused).await?;
    }
    Ok(())
}

async fn retry_after_successor_finishes(refused: bool) -> Result<()> {
    let mut peer = Peer::open().await?;
    let (mut j, _) = staged_pair(&peer).await?;
    let builder = peer.memory.connect("builder.lab1");
    let built = record_compile(&builder, &j.ahead().rows[0], false).await?;
    let id = j.ahead().rows[0].jobs[0].build().to_owned();
    let proofs = BTreeMap::from([(id.clone(), built)]);
    peer.step(&mut j, false, &proofs, &[]).await?;
    let key = format!("doc.builder.build.{id}");
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
    builder.doc_update(&key, doc.value, doc.revision).await?;
    let path = peer._files[0].path();
    std::fs::write(
        path,
        std::fs::read_to_string(path)?.replace("at_once=3", "at_once=1"),
    )?;
    peer.settings = peer.lander.settings.current();
    peer.settings.figures.ask_seconds = 0;
    j.release().await?;
    peer.clock
        .advance(seconds(peer.settings.figures.retry_seconds));
    for holder in ["expired", "waiting"] {
        let mut j = peer.take(holder).await?;
        peer.step(&mut j, false, &proofs, &[]).await?;
        assert_eq!(j.ahead().running(), 1);
        assert!(j.ahead().rows[0].waiting_slot);
        assert_eq!(peer.sent("req.builder.run"), 2);
        j.release().await?;
    }
    let mut j = peer.take("successor-failed").await?;
    let mut proofs = proofs;
    if refused {
        let mut book = j.ahead().clone();
        let job = &mut book.rows[1].jobs[0];
        job.refusal = Some("no builder".into());
        job.hold = Some("refused twice: no builder".into());
        j.save_ahead(&book).await?;
    } else {
        let row = &j.ahead().rows[1];
        let red = record_compile(&builder, row, true).await?;
        proofs.insert(row.jobs[0].build().to_owned(), red);
    }
    let mut train = Train::default();
    peer.drive(&mut j, &mut train, true, &proofs, &[]).await?;
    assert!(train.failed_compile.is_none());
    assert_eq!(j.ahead().running(), 0);
    if refused {
        assert!(train.alarm.as_deref().unwrap().contains("refused twice"));
    }
    j.release().await?;
    let mut j = peer.take("retry-prefix").await?;
    peer.step(&mut j, false, &proofs, &[]).await?;
    assert_eq!(j.ahead().running(), 1);
    assert_ne!(j.ahead().rows[0].jobs[0].build(), id);
    assert_eq!(peer.sent("req.builder.run"), 3);
    // The failed compile kept no pack.
    let key = format!("doc.builder.build.{}", j.ahead().rows[1].jobs[0].build());
    if let Some(mut doc) = builder.doc_get(&key).await? {
        doc.value["reservation_ended"] = json!({"reason":"release","at":"20261218T164530Z"});
        builder.doc_update(&key, doc.value, doc.revision).await?;
    }
    peer.lander
        .clean_ahead(&mut j, &peer.settings.figures, true)
        .await?;
    assert_eq!(j.ahead(), &Book::default());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_plan_stops_compiling_ahead_until_the_entry_changes() -> Result<()> {
    // As the builder writes it, and as one wrote it before it had the cause.
    let bare = json!({"reason":"no test executable producer"});
    let caused = json!({
        "reason":"recipe: no test executable producer", "not_run_cause":"invalid-request"
    });
    for said in [bare, caused] {
        let peer = Peer::open().await?;
        let (mut j, _) = staged_pair(&peer).await?;
        let builder = peer.memory.connect("builder.lab1");
        let job = &j.ahead().rows[0].jobs[0];
        let id = job.build().to_owned();
        let mut doc = json!({
            "id":id, "asked":{"request":{"env":{"id":job.id},"body":job.body}},
            "status":"not-run"
        });
        for (key, value) in said.as_object().unwrap() {
            doc[key] = value.clone();
        }
        let key = format!("doc.builder.build.{id}");
        builder.doc_create(&key, doc).await?;
        let mut train = Train::default();
        peer.drive(&mut j, &mut train, false, &BTreeMap::new(), &[])
            .await?;
        assert!(train.again && train.alarm.is_none());
        j.release().await?;
        peer.clock
            .advance(seconds(peer.settings.figures.retry_seconds));

        let mut j = peer.take("replacement").await?;
        let entry = peer.settings.compile_ahead["demo"];
        let alarm = j.ahead().stop(Some(&entry)).unwrap().alarm();
        assert!(alarm.contains(&id) && alarm.contains(NO_PRODUCER));
        for later in [false, true] {
            peer.step(&mut j, later, &BTreeMap::new(), &[]).await?;
            assert_eq!(peer.sent("req.builder.run"), 2);
        }
        // What was compiled ahead ends, and the stop outlives it.
        peer.lander
            .clean_ahead(&mut j, &peer.settings.figures, true)
            .await?;
        assert!(j.ahead().rows.is_empty() && j.ahead().stop(Some(&entry)).is_some());
        assert!(j.ahead().stop(None).is_none());
        let changed = CompileAhead {
            at_once: 1,
            ..entry
        };
        assert!(j.ahead().stop(Some(&changed)).is_none());
    }
    Ok(())
}

use super::*;
use crate::plan::tests::{empty_tree_gate, staged_ask};
use hgl_ai_kit::{
    About,
    clock::{Clock, ScriptedClock},
    hub::memory::MemoryHub,
};

fn settings(stop_on_failure: bool) -> Settings {
    serde_json::from_value(json!({
        "hub":{"url":"nats://hub","credential":"seed"},"landing":"landing.toml",
        "full_name":"acme/{repo}","forge":{"url":"forge/{repo}"},"mirror":{"url":"mirror/{repo}"},
        "gate":{"stop_on_failure":stop_on_failure}
    }))
    .unwrap()
}

fn client(bus: &MemoryHub) -> Arc<dyn Hub> {
    Arc::new(bus.connect("lander"))
}

fn fleet() -> MemoryHub {
    fleet_and_clock().0
}

fn fleet_and_clock() -> (MemoryHub, ScriptedClock) {
    let (bus, clock) = MemoryHub::scripted();
    for rights in [
        include_str!("../../../../../contracts/builder/hub.toml"),
        include_str!("../../../../../contracts/tester/hub.toml"),
    ] {
        bus.rights(&toml::from_str(rights).unwrap());
    }
    (bus, clock)
}

async fn receive(h: &dyn Hub, unit: &str) -> Result<Message> {
    let mut requests = h.requests(unit).await?;
    let delivery = requests.next().await.unwrap()?;
    let m = delivery.message.clone().unwrap();
    assert_eq!(m.env.sender, "lander");
    assert_eq!(m.env.kind, format!("req.{unit}.cancel"));
    assert_eq!(m.env.host.as_deref(), h.host());
    h.answer(&m, Reply::accepted().body(&m.env.id)).await?;
    delivery.ack().await?;
    Ok(m)
}

#[tokio::test(start_paused = true)]
async fn failure_before_the_sibling_passes_stops_its_handoff_unless_disabled() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    let asked = plan::Asked::new();
    for stop in [true, false] {
        let bus = fleet();
        let lander = client(&bus);
        let builder = bus.connect("builder.build-a");
        let replacement = bus.connect("builder.build-b");
        let settings = settings(stop);
        let work = Work::default();
        let mut gate = empty_tree_gate(&ask, &staged, &asked);
        let mut builds = Vec::new();
        for (platform, status) in [("macos-arm64", "fail"), ("linux-x86_64", "running")] {
            let State::Open(draft) = gate.state(lander.as_ref(), platform).await? else {
                panic!()
            };
            let (env, body) = draft.stamp("lander", lander.clock().as_ref());
            let mut b = body.clone();
            b["host"] = "build-a".into();
            b["asked"] = json!({"request":{"env":env,"body":body}});
            b["status"] = status.into();
            let name = format!("doc.builder.build.{}", b["id"].as_str().unwrap());
            let rev = builder.doc_create(&name, b.clone()).await?;
            builds.push((name, rev, b));
        }
        let (name, rev, mut late) = builds.pop().unwrap();
        late["host"] = json!("build-b");
        late["moved"] = json!([{"from":"build-a","at":"20261218T000100Z"}]);
        let rev = replacement.doc_update(&name, late.clone(), rev).await?;
        let State::Unheard(recovered) = gate.state(lander.as_ref(), "linux-x86_64").await? else {
            panic!("the gate did not recover the sibling build after handoff");
        };
        assert_eq!(recovered.body, late["asked"]["request"]["body"]);

        let sent = builder
            .publish(Draft::new("evt.builder.built", builds.pop().unwrap().2))
            .await?;
        let failure = lander.read_at(&sent.place).await?.unwrap();
        let originals = [&failure];
        gate.originals = &originals;
        let error = gate
            .state(lander.as_ref(), "macos-arm64")
            .await
            .err()
            .unwrap();
        assert!(error.downcast_ref::<Unmet>().unwrap().gate_failed());
        let cancel = work.failed(&lander, (&gate, &[]), "macos-arm64", &settings, false);
        let reason = "ended: the gate failed on macos-arm64";
        if stop {
            let (stopped, m) = tokio::try_join!(cancel, receive(&replacement, "builder"))?;
            assert!(stopped);
            assert_eq!(m.body, json!({"id":late["id"],"reason":reason}));
        } else {
            assert!(!cancel.await?);
        }
        // The completion write can still win. A tester seeing it reads the
        // durable stop, even after the lander has left this ask.
        late["status"] = "pass".into();
        replacement.doc_update(&name, late.clone(), rev).await?;
        replacement
            .publish(Draft::new("evt.builder.built", late.clone()))
            .await?;
        let marker = format!("doc.lander.cancel.{}", late["id"].as_str().unwrap());
        let found = bus.connect("tester.test-a").doc_get(&marker).await?;
        assert_eq!(
            found.map(|d| d.value["reason"].clone()),
            stop.then(|| json!(reason))
        );
    }
    Ok(())
}

/// The builds of each ask come from the held copy, which goes on with what is written later.
#[tokio::test(start_paused = true)]
async fn the_recorded_builds_of_each_ask_need_no_listing() -> Result<()> {
    let (ask, _) = staged_ask()?;
    let later = LandAsk {
        asked_at: ask.asked_at + chrono::Duration::seconds(1),
        ..ask.clone()
    };
    let bus = fleet();
    let lander = client(&bus);
    let builder = bus.connect("builder.build-a");
    let record = async |id: &str| {
        let key = format!("doc.builder.build.{id}");
        builder.doc_create(&key, json!({"id":id})).await
    };
    let listings =
        ["000000", "000001"].map(|at| bus.gate(&format!("keys:doc.builder.build.20261218-{at}-")));
    let work = Work::default();
    let look = async {
        let [one, two, three] =
            ["000000-00000a", "000001-00000b", "000001-00000c"].map(|id| format!("20261218-{id}"));
        record("20261217-235959-ffffff").await?;
        record(&one).await?;
        record(&two).await?;
        let of = |ask| work.recorded_for(lander.as_ref(), ask);
        assert_eq!(of(&ask).await?, BTreeSet::from([one.clone()]));
        assert_eq!(of(&later).await?, BTreeSet::from([two.clone()]));
        record(&three).await?;
        assert_eq!(of(&later).await?, BTreeSet::from([two, three]));
        assert_eq!(of(&ask).await?, BTreeSet::from([one]));
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        () = listings[0].reached() => panic!("a listing for the first ask"),
        () = listings[1].reached() => panic!("a listing for the later ask"),
        ended = look => ended,
    }
}

/// hgl-ai#5194: gates of an earlier life are of the same entry and visit. The builder has yet
/// to record some of them.
#[tokio::test(start_paused = true)]
async fn a_failure_stops_the_siblings_that_each_life_asked_for() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    let above = Staged {
        main: "e".repeat(40),
        ..staged.clone()
    };
    let other = LandAsk {
        request: "land-2".into(),
        ..ask.clone()
    };
    let asked = plan::Asked::new();
    let settings = settings(true);
    for (stacked, recorded) in [(false, false), (false, true), (true, false), (true, true)] {
        let bus = fleet();
        let lander = client(&bus);
        let builder = bus.connect("builder.build-a");
        let mut builds = Vec::new();
        let mut sent = Vec::new();
        for (ask, staged, life, after, stops) in [
            (&ask, &staged, None, 0, true),
            (&ask, &staged, Some(42), 0, true),
            (&ask, &staged, Some(57), 0, true),
            // On another base, of another visit and of another entry.
            (&ask, &above, Some(42), 0, !stacked),
            (&ask, &staged, Some(42), 9, false),
            (&other, &staged, Some(42), 0, false),
        ] {
            let gate = plan::Gate {
                life,
                after,
                ..empty_tree_gate(ask, staged, &asked)
            };
            let State::Open(draft) = gate.state(lander.as_ref(), "linux-x86_64").await? else {
                panic!("{life:?} {after}");
            };
            sent.push(SentGate::of(ask, &draft)?);
            let (env, body) = draft.stamp("lander", lander.clock().as_ref());
            let id = body["id"].as_str().unwrap().to_owned();
            if recorded {
                let mut b = body.clone();
                b["host"] = "build-a".into();
                b["status"] = "pass".into();
                b["asked"] = json!({"request":{"env":env,"body":body}});
                let key = format!("doc.builder.build.{id}");
                builder.doc_create(&key, b).await?;
            }
            builds.push((id, stops));
        }
        let gate = plan::Gate {
            life: Some(57),
            ..empty_tree_gate(&ask, &staged, &asked)
        };
        let work = Work::default();
        assert!(
            work.failed(&lander, (&gate, &sent), "macos-arm64", &settings, stacked)
                .await?
        );
        for (n, (id, stops)) in builds.into_iter().enumerate() {
            let stopped = is_stopped(lander.as_ref(), &id).await?;
            assert_eq!(stopped, stops, "{n} stacked={stacked} recorded={recorded}");
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn another_head_interrupts_the_old_gate_and_ready_but_leaves_manual_work() -> Result<()> {
    let bus = fleet();
    let lander = client(&bus);
    let builder = bus.connect("builder.build-a");
    let tester = bus.connect("tester.test-a");
    let (old, new, tip) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let about = About {
        repo: Some("demo".into()),
        pr: Some(34),
        issue: Some(12),
        head: Some(old.clone()),
        ..Default::default()
    };
    let event = Draft::new("evt.forge.pr", json!({"kind":"pull-request-opened"})).about(about);
    let sent = bus.connect("forge").publish(event).await?;
    let facts = [lander.read_at(&sent.place).await?.unwrap()];
    for (n, purpose, sender, status, head) in [
        (1, "gate", "lander", "pass", &old),
        (2, "ready", "bridge.host-a", "queued", &old),
        (3, "ready", "operator", "running", &old),
        (4, "gate", "lander", "queued", &new),
        (5, "ready", "bridge.host-a", "queued", &new),
        // The routing PR can still point to its own head during a train.
        (6, "gate", "lander", "queued", &tip),
    ] {
        let id = format!("20261218-000000-00000{n}");
        let about = if purpose == "gate" {
            json!({"pr":34})
        } else {
            json!({"issue":12})
        };
        let body = json!({"id":id,"purpose":purpose,"repo":"demo","head":head});
        let mut b = body.clone();
        b["asked"] = json!({"request":{"body":body,"env":{"sender":sender,"kind":"req.builder.run","about":about}}});
        b["host"] = "build-a".into();
        b["status"] = status.into();
        builder
            .doc_create(&format!("doc.builder.build.{id}"), b)
            .await?;
    }
    let build = "20261218-000000-000001";
    for (n, retry) in [(1, None), (2, Some("20261218-010000-000001"))] {
        let id = format!("20261218-010000-00000{n}");
        let run = json!({"id":id,"purpose":"gate","repo":"demo","head":old,"host":"test-a",
            "build":build,"status":"running","retry_of":retry,"asked":{"event":{"kind":"evt.builder.built","build":build}}});
        tester
            .doc_create(&format!("doc.tester.run.{id}"), run)
            .await?;
    }
    // hgl-ai#5798: the builder has yet to record all but the first of these.
    let sent = [(1, 34, &old), (7, 34, &old), (8, 34, &new), (9, 35, &old)].map(|(n, pr, head)| {
        SentGate {
            build: format!("20261218-000000-00000{n}"),
            request: format!("gate-{n}"),
            pr,
            head: head.clone(),
            base: "d".repeat(40),
            life: None,
        }
    });
    let work = Work::default();
    let figures = Figures::default();
    let own = (new.as_str(), Some(tip.as_str()), &sent[..]);
    let cancel = work.replaced(&lander, "demo", 34, own, &facts, &figures);
    let (_, b, t) = tokio::try_join!(
        cancel,
        receive(&builder, "builder"),
        receive(&tester, "tester")
    )?;
    let reason = format!("ended: replaced by {new}");
    assert_eq!(
        b.body,
        json!({"id":"20261218-000000-000002","reason":reason})
    );
    assert_eq!(
        t.body,
        json!({"id":"20261218-010000-000001","reason":reason})
    );
    assert_eq!(lander.doc_keys("doc.lander.cancel.").await?.len(), 3);
    // The tester finds this one, however late the builder records and passes the build.
    let late = "doc.lander.cancel.20261218-000000-000007";
    let stop = tester.doc_get(late).await?.unwrap();
    assert_eq!(stop.value["reason"], json!(reason));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_landed_stack_stops_the_queued_prefix_test_and_late_build() -> Result<()> {
    let bus = fleet();
    let lander = client(&bus);
    let builder = bus.connect("builder.build-a");
    let tester = bus.connect("tester.test-a");
    let (ask, staged) = staged_ask()?;
    let asked = plan::Asked::new();
    let gate = empty_tree_gate(&ask, &staged, &asked);
    let mut sent = Vec::new();
    for platform in ["linux-x86_64", "macos-arm64"] {
        let State::Open(draft) = gate.state(lander.as_ref(), platform).await? else {
            panic!()
        };
        sent.push(SentGate::of(&ask, &draft)?);
        if platform == "linux-x86_64" {
            let (env, body) = draft.stamp("lander", lander.clock().as_ref());
            let mut b = body.clone();
            b["asked"] = json!({"request":{"env":env,"body":body}});
            b["status"] = json!("pass");
            let key = format!("doc.builder.build.{}", sent[0].build);
            builder.doc_create(&key, b).await?;
        }
    }
    let build = &sent[0].build;
    let id = "20261218-010000-000001";
    let run = json!({"id":id,"purpose":"gate","repo":ask.repo,"head":ask.head,"host":"test-a",
        "build":build,"status":"queued","asked":{"event":{"kind":"evt.builder.built","build":build}}});
    let key = format!("doc.tester.run.{id}");
    tester.doc_create(&key, run).await?;
    let work = Work::default();
    let prefix = [&ask];
    let tip = "e".repeat(40);
    let cancel = work.covered(&lander, &prefix, &tip, &sent, seconds(30));
    let (_, request) = tokio::try_join!(cancel, receive(&tester, "tester"))?;
    let reason = format!("ended: replaced by {tip}");
    assert_eq!(request.body["id"], id);
    assert_eq!(request.body["reason"], reason);
    for row in sent {
        let key = format!("doc.lander.cancel.{}", row.build);
        let stop = lander.doc_get(&key).await?.unwrap();
        assert_eq!(stop.value["reason"], reason);
    }
    Ok(())
}

/// This host loses the request to interrupt the work `id`, sent with a wait of at most 30 s.
/// At its sign of life `work` sends it another, which it answers.
pub(in crate::service) async fn asked_again_once_back(
    lander: &Arc<dyn Hub>,
    work: &Work,
    host: &dyn Hub,
    unit: &str,
    id: &str,
    clock: &ScriptedClock,
) -> Result<()> {
    let name = host.host().context("missing host")?;
    let mut requests = host.requests(unit).await?;
    let lost = requests.next().await.unwrap()?;
    clock.advance(seconds(31));
    lost.ack().await?;
    let lost = lost.message.clone().unwrap();
    assert!(lost.env.until.unwrap() < clock.now());
    let back = async {
        let sign = json!({"unit":unit,"host":name});
        let alive = format!("doc.{unit}.alive.{name}");
        host.doc_create(&alive, sign).await?;
        let again = requests.next().await.unwrap()?;
        let m = again.message.clone().unwrap();
        assert_ne!(m.env.id, lost.env.id);
        assert_eq!(m.env.kind, format!("req.{unit}.cancel"));
        assert_eq!(m.env.host.as_deref(), Some(name));
        assert_eq!(m.body, lost.body);
        assert_eq!(m.body["id"], id);
        assert!(m.env.until.unwrap() > clock.now());
        again.ack().await?;
        host.answer(&m, Reply::accepted().body(&m.env.id)).await?;
        Ok(())
    };
    tokio::select! {
        ended = work.redeliver(lander, Figures::default) => panic!("{ended:?}"),
        done = back => done,
    }
}

/// hgl-ai#8493: its work holds no gate, also where its request expired before the host was
/// back, and where another lander runs by then.
#[tokio::test(start_paused = true)]
async fn a_host_that_does_not_answer_holds_nothing_and_is_asked_again_once_it_is_back() -> Result<()>
{
    let (ask, staged) = staged_ask()?;
    let asked = plan::Asked::new();
    let tip = "e".repeat(40);
    for (unit, restarted) in [
        ("builder", false),
        ("builder", true),
        ("tester", false),
        ("tester", true),
    ] {
        let (bus, clock) = fleet_and_clock();
        let lander = client(&bus);
        let builder = bus.connect("builder.build-a");
        let tester = bus.connect("tester.build-a");
        let gate = empty_tree_gate(&ask, &staged, &asked);
        let State::Open(draft) = gate.state(lander.as_ref(), "linux-x86_64").await? else {
            panic!()
        };
        let (env, body) = draft.stamp("lander", lander.clock().as_ref());
        let mut b = body.clone();
        b["asked"] = json!({"request":{"env":env,"body":body}});
        b["host"] = json!("build-a");
        b["status"] = json!("running");
        let build = b["id"].as_str().unwrap().to_owned();
        let mut id = build.clone();
        if unit == "tester" {
            (b["status"], b["test"]) = (json!("pass"), json!({}));
            id = "20261218-010000-000001".into();
            let run = json!({"id":id,"purpose":"gate","repo":ask.repo,"head":ask.head,
                "host":"build-a","build":build,"kind":"release","status":"running",
                "asked":{"event":{"kind":"evt.builder.built","build":build}}});
            tester.doc_create(&record_name(unit, &id), run).await?;
        }
        builder
            .doc_create(&record_name("builder", &build), b)
            .await?;

        let mut work = Work::default();
        assert!(work.gate_wait(lander.as_ref(), &ask.repo).await?.is_some());
        // Its clock stands still, so a wait for the answer would never end.
        work.covered(&lander, &[&ask], &tip, &[], seconds(30))
            .await?;
        assert_eq!(work.gate_wait(lander.as_ref(), &ask.repo).await?, None);

        let host: &dyn Hub = if unit == "tester" { &tester } else { &builder };
        if restarted {
            work = Work::default();
        }
        // The sign of another host brings no request.
        let other = bus.connect(&format!("{unit}.build-b"));
        let sign = json!({"unit":unit,"host":"build-b"});
        let name = format!("doc.{unit}.alive.build-b");
        other.doc_create(&name, sign).await?;
        asked_again_once_back(&lander, &work, host, unit, &id, &clock).await?;
        let all = bus.stored().into_iter().filter_map(|m| m.decode().ok());
        let cancels = all.filter(|m| m.env.kind.ends_with(".cancel"));
        assert_eq!(cancels.count(), 2, "{unit} {restarted}");
    }
    Ok(())
}

/// Only a whole record of another asker says that a job of this train never ran.
#[test]
fn a_build_is_foreign_only_if_its_record_says_whose_it_is() -> Result<()> {
    let id = "20261218-000000-ab0001";
    let job = crate::journal::TrainJob {
        unit: None,
        build: id.into(),
        platform: "linux-x86_64".into(),
        until: Time::UNIX_EPOCH,
    };
    let jobs = TrainJobs::from([("gate-1".to_owned(), job)]);
    let asked =
        |text: &str| -> Result<Value> { Ok(serde_json::from_str::<Value>(text)?["asked"].take()) };
    let request = asked(include_str!(
        "../../../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-test-plan.json"
    ))?;
    let event = asked(include_str!(
        "../../../../../contracts/builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed.json"
    ))?;
    let by = |id: Value| {
        let mut asked = request.clone();
        asked["request"]["env"]["id"] = id;
        asked
    };
    let without = |part: &str| {
        let mut asked = request.clone();
        asked["request"].as_object_mut().unwrap().remove(part);
        asked
    };
    let both = |mut asked: Value| {
        asked["event"] = event["event"].clone();
        asked
    };
    let is = |asked: &Value| foreign(&json!({"id":id, "asked":asked}), id, &jobs);
    for other in [&request, &event, &by(json!("another-request"))] {
        assert!(is(other), "{other}");
    }
    for unproved in [
        by(json!("gate-1")),
        by(json!("")),
        by(json!(" ")),
        by(json!(7)),
        by(json!(null)),
        without("env"),
        without("body"),
        both(request.clone()),
        both(by(json!(7))),
        json!({"request":null, "event":event["event"]}),
        json!({"event":{"id":"landed-1"}}),
        json!({}),
        json!(null),
    ] {
        assert!(!is(&unproved), "{unproved}");
    }
    assert!(!foreign(&json!({"asked":event}), id, &jobs));
    let later = "20261218-000000-ab0002";
    assert!(!foreign(&json!({"id":id, "asked":event}), later, &jobs));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_unclaimed_gate_survives_restart_until_its_automatic_test_ends() -> Result<()> {
    let bus = fleet();
    let lander = client(&bus);
    let builder = bus.connect("builder.build-a");
    let tester = bus.connect("tester.test-a");
    let build = json!({"id":"old","status":"pass","test":{},"asked":{"request":{
        "env":{"kind":"req.builder.run","sender":"lander"},
        "body":{"repo":"demo","purpose":"gate","id":"old"}
    }}});
    builder.doc_create("doc.builder.build.old", build).await?;
    let missing = Work::default().gate_wait(lander.as_ref(), "demo").await?;
    assert!(
        missing
            .as_deref()
            .unwrap()
            .contains("no automatic test claimed for old")
    );
    let work = Work::default();
    assert_eq!(work.gate_wait(lander.as_ref(), "demo").await?, missing);
    let mut run = json!({"repo":"demo","purpose":"gate","build":"old","kind":"release",
        "asked":{"event":{"kind":"evt.builder.built","build":"old"}},"status":"running"});
    let key = "doc.tester.run.release";
    let rev = tester.doc_create(key, run.clone()).await?;
    assert!(
        work.gate_wait(lander.as_ref(), "demo")
            .await?
            .unwrap()
            .contains("queued or running for old")
    );
    run["status"] = json!("pass");
    tester.doc_update(key, run, rev).await?;
    // It is over, so nothing is read for it alone: there can be many such gates.
    let read = bus.gate("get:doc.lander.cancel.old");
    tokio::select! {
        biased;
        () = read.reached() => panic!("a read for a gate that is over"),
        wait = work.gate_wait(lander.as_ref(), "demo") => assert_eq!(wait?, None),
    }
    Ok(())
}

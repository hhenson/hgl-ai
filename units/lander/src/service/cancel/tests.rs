use super::*;
use hgl_ai_kit::{About, hub::memory::MemoryHub};

fn fleet() -> MemoryHub {
    let (bus, _) = MemoryHub::scripted();
    for rights in [
        include_str!("../../../../../contracts/builder/hub.toml"),
        include_str!("../../../../../contracts/tester/hub.toml"),
    ] {
        bus.rights(&toml::from_str(rights).unwrap());
    }
    bus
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
    let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
        "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1","revision":1}))?;
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    for stop in [true, false] {
        let bus = fleet();
        let lander = bus.connect("lander");
        let builder = bus.connect("builder.build-a");
        let replacement = bus.connect("builder.build-b");
        let settings: Settings = serde_json::from_value(json!({
            "hub":{"url":"nats://hub","credential":"seed"},"landing":"landing.toml",
            "full_name":"acme/{repo}","forge":{"url":"forge/{repo}"},"mirror":{"url":"mirror/{repo}"},
            "gate":{"stop_on_failure":stop}
        }))?;
        let work = Work::default();
        let mut gate = plan::Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: 0,
            asked: &plan::Asked::new(),
            past: None,
            recorded: None,
        };
        let mut builds = Vec::new();
        for (platform, status) in [("macos-arm64", "fail"), ("linux-x86_64", "running")] {
            let State::Open(draft) = gate.state(&lander, platform).await? else {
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
        let State::Unheard(recovered) = gate.state(&lander, "linux-x86_64").await? else {
            panic!("the gate did not recover the sibling build after handoff");
        };
        assert_eq!(recovered.body, late["asked"]["request"]["body"]);

        let sent = builder
            .publish(Draft::new("evt.builder.built", builds.pop().unwrap().2))
            .await?;
        let failure = lander.read_at(&sent.place).await?.unwrap();
        let originals = [&failure];
        gate.originals = &originals;
        let error = gate.state(&lander, "macos-arm64").await.err().unwrap();
        assert!(error.downcast_ref::<Unmet>().unwrap().gate_failed());
        let cancel = work.failed(&lander, &gate, "macos-arm64", &settings, false);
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

/// hgl-ai#5194: gates of an earlier life are of the same entry and visit.
#[tokio::test(start_paused = true)]
async fn a_failure_stops_the_siblings_that_each_life_asked_for() -> Result<()> {
    let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
        "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1","revision":1}))?;
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    let settings: Settings = serde_json::from_value(json!({
        "hub":{"url":"nats://hub","credential":"seed"},"landing":"landing.toml",
        "full_name":"acme/{repo}","forge":{"url":"forge/{repo}"},"mirror":{"url":"mirror/{repo}"},
        "gate":{"stop_on_failure":true}
    }))?;
    let asked = plan::Asked::new();
    let gate = |life, after| plan::Gate {
        ask: &ask,
        life,
        staged: &staged,
        unit: "tree",
        test_recipe: 1,
        change: None,
        originals: &[],
        after,
        asked: &asked,
        past: None,
        recorded: None,
    };
    let bus = fleet();
    let lander = bus.connect("lander");
    let builder = bus.connect("builder.build-a");
    let mut builds = Vec::new();
    for (life, after, stops) in [
        (None, 0, true),
        (Some(42), 0, true),
        (Some(57), 0, true),
        // Of another visit.
        (Some(42), 9, false),
    ] {
        let State::Open(draft) = gate(life, after).state(&lander, "linux-x86_64").await? else {
            panic!("{life:?} {after}");
        };
        let (env, body) = draft.stamp("lander", lander.clock().as_ref());
        let id = body["id"].as_str().unwrap().to_owned();
        let mut b = body.clone();
        b["host"] = "build-a".into();
        b["status"] = "pass".into();
        b["asked"] = json!({"request":{"env":env,"body":body}});
        builder
            .doc_create(&format!("doc.builder.build.{id}"), b)
            .await?;
        builds.push((id, stops));
    }
    let work = Work::default();
    let gate = gate(Some(57), 0);
    assert!(
        work.failed(&lander, &gate, "macos-arm64", &settings, false)
            .await?
    );
    for (id, stops) in builds {
        assert_eq!(is_stopped(&lander, &id).await?, stops, "{id}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn another_head_interrupts_the_old_gate_and_ready_but_leaves_manual_work() -> Result<()> {
    let bus = fleet();
    let lander = bus.connect("lander");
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

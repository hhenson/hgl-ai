//! Approved order across Ready, legacy train, gate projection and Land.
use super::super::super::at_ready::look_at_ready;
use super::*;
use crate::train::{OrderEdit, edit_order};

#[tokio::test]
async fn ready_defers_a_managed_follower_but_admits_an_outsider() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    bus.state_put("train.order.demo", "8 7").await.unwrap();
    t.review(7, &t.r.head, Verdict::Clean).await;
    t.review(8, &t.b, Verdict::Clean).await;
    let fx = t.queue_forge(false);
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    let jobs = t.jobs().await;
    assert_eq!(jobs[1].issue, 7);
    assert_ne!(jobs[1].base.as_deref(), Some(t.main.as_str()));
    look_at_ready(&fx, bus, Some((7, &t.r.head))).await;
    assert_eq!(t.jobs().await.len(), 2);
    // Recover even if the coordinator stopped before its checkpoint.
    bus.state_del("coord.ahead.demo").await.unwrap();
    let ready = crate::builds::GateBuilds::at_ready(t.s.coord_seat.clone(), "ready");
    let (_, _, states) = fx
        .run(crate::builds::gate(
            &fx.gh,
            &fx.s,
            bus,
            &ready,
            "demo",
            7,
            Some(&t.r.head),
        ))
        .await
        .unwrap();
    assert!(states.is_empty());
    look_at_ready(&fx, bus, Some((9, &t.c))).await;
    let jobs = t.jobs().await;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].issue, 9);
    assert_eq!(jobs[2].base.as_deref(), Some(t.main.as_str()));
    t.r.stop().await;
}

#[tokio::test]
async fn displaced_order_writer_cannot_commit_after_successor_admission() {
    let t = Rig::start(false).await;
    let bus = &t.r.b;
    let fx = t.queue_forge(false);
    let key = "train.order.demo";
    for lease in ["lock.gate.ahead.demo", "lock.land.demo"] {
        // Exercise both a never-written key and a prior preference.
        let before = crate::train::preferred_order(bus, "demo").await.unwrap();
        let pause = bus.pause_write_fixture(key, 0);
        let mut edit = Box::pin(edit_order(
            &fx.gh,
            &fx.s,
            bus,
            "demo",
            OrderEdit::Set(vec![8, 7]),
        ));
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut edit => panic!("order write missed barrier {result:?}"),
        }
        assert!(
            bus.lock_snapshot(lease)
                .await
                .unwrap()
                .unwrap()
                .release_unchanged()
                .await
                .unwrap()
        );
        let successor = bus.lock_acquire(lease, "successor").await.unwrap();
        let observed = bus.state_last(key).await.unwrap().1;
        let (result, _) = tokio::join!(edit, pause.wait());
        assert!(result.is_err());
        assert_eq!(observed, bus.state_last(key).await.unwrap().1);
        assert_eq!(
            crate::train::preferred_order(bus, "demo").await.unwrap(),
            before
        );
        successor.release().await.unwrap();
        edit_order(&fx.gh, &fx.s, bus, "demo", OrderEdit::Set(vec![7, 8]))
            .await
            .unwrap();
    }
    // A crash after commit but before clearing the marker must leave the
    // committed value and its revision intact.
    let (_, revision) = bus.state_last(key).await.unwrap();
    bus.begin_order_edit("demo", revision).await.unwrap();
    let committed = bus.state_replace(key, "9", revision).await.unwrap();
    let successor = bus
        .lock_acquire("lock.gate.ahead.demo", "restart")
        .await
        .unwrap();
    assert_eq!(bus.state_last(key).await.unwrap().1, committed);
    assert_eq!(
        crate::train::preferred_order(bus, "demo").await.unwrap(),
        [9]
    );
    successor.release().await.unwrap();
    t.r.stop().await;
}

#[tokio::test]
async fn passing_train_front_and_explicit_drop_survive_projection_restart() {
    let mut t = Rig::start(false).await;
    t.s.gates.get_mut("demo").unwrap().train = true;
    let fx = t.queue_forge(false);
    assert!(fx.s.train_allowed("demo"));
    let bus = &t.r.b;
    let mut cars = Vec::new();
    for (pr, head) in [(7, &t.r.head), (8, &t.b)] {
        t.review(pr, head, Verdict::Clean).await;
        cars.push(json!({"pr":pr, "head":head, "own":head, "ready_at":"20261212T100000Z"}));
    }
    bus.state_put("train.demo", &json!({"cars":cars,"left":[]}).to_string())
        .await
        .unwrap();
    let tree = git(
        &t.r.seed,
        &["merge-tree", "--write-tree", &t.main, &t.r.head],
    );
    t.pass(7, t.r.name, &t.r.head, &t.main, &tree).await;
    fx.run(edit_order(
        &fx.gh,
        &fx.s,
        bus,
        "demo",
        OrderEdit::Set(vec![8, 7]),
    ))
    .await
    .unwrap();
    assert_eq!(
        crate::train::read(bus, "demo").await.unwrap().train.cars[0].pr,
        7
    );
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    let before = t.snapshot().await;
    assert_eq!(before["targets"][0]["pr"], 7);
    assert_eq!(before["targets"][1]["pr"], 8);
    assert_eq!(t.jobs().await.len(), 1);
    assert!(
        fx.run(crate::train::drop_car(
            &fx.gh, &fx.s, bus, "demo", 8, &t.git.url, false
        ))
        .await
        .unwrap()
    );
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    assert_eq!(
        t.snapshot().await["targets"],
        json!([{"pr":7,"expected":t.r.head}])
    );
    assert!(t.ask("8").await.stopped.unwrap().contains("dropped"));
    look_at_ready(&fx, bus, Some((8, &t.b))).await;
    assert_eq!(t.jobs().await.len(), 1);
    t.b = commit_on(&t.r.seed, "b", &t.b, "updated", "updated");
    t.review(8, &t.b, Verdict::Clean).await;
    t.reconcile(&mut Coordinator::default(), false)
        .await
        .unwrap();
    assert_eq!(t.snapshot().await["targets"][1]["expected"], t.b);
    t.r.stop().await;
}

#[tokio::test]
async fn divergence_keeps_approved_priority_across_a_real_ancestor_landing() {
    let mut t = Rig::start(false).await;
    let shared = t.b.clone();
    t.b = commit_on(&t.r.seed, "b", &shared, "parent", "parent");
    t.r.head = commit_on(&t.r.seed, "feature", &t.b, "child", "child");
    t.c = commit_on(&t.r.seed, "c", &shared, "sibling", "sibling");
    let disjoint = commit_on(&t.r.seed, "independent", &t.r.m1, "other", "other");
    t.r.b
        .state_put("train.order.demo", "8 7 9 10")
        .await
        .unwrap();
    for (pr, head) in [(7, &t.r.head), (8, &t.b), (9, &t.c), (10, &disjoint)] {
        t.review(pr, head, Verdict::Clean).await;
    }
    let fx = t.queue_forge(false);
    fx.api.set(|r| {
        r.pull(10, &disjoint);
        r.commit(&disjoint, &t.r.m1);
        r.commit(&t.main, &t.r.m1);
        r.commit(&t.r.head, &t.b);
        r.commit(&t.b, &shared);
        r.commit(&t.c, &shared);
        r.commit(&shared, &t.r.m1);
        r.set_labels(8, &["hold"]);
    });
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    assert_eq!(
        t.snapshot().await["targets"],
        json!([{"pr":10,"expected":disjoint}])
    );
    fx.api.set(|r| r.set_labels(8, &[]));
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    let order = |snapshot: &Value| {
        snapshot["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["pr"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let before = t.snapshot().await;
    assert_eq!(order(&before), [8, 7, 9, 10]);
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let preference = crate::gate::order::Preference::read(&t.r.b, "demo")
            .await
            .unwrap();
        // A speculative base containing #8 satisfies the only predecessor of #7.
        assert_eq!(
            crate::gate::stack::predecessor(
                &forge,
                "demo",
                7,
                &t.r.head,
                &t.main,
                Some(&t.b),
                &preference
            )
            .await
            .unwrap(),
            None
        );
    })
    .await;
    let prior = t.main.clone();
    t.main = t.land(&prior, &t.b);
    fx.api.set(|r| {
        r.pulls.get_mut(&8).unwrap().merged = Some(t.main.clone());
        r.main.clone_from(&t.main);
        r.parents.insert(t.main.clone(), vec![prior, t.b.clone()]);
    });
    t.look(&mut Coordinator::default(), &fx).await.unwrap();
    let after = t.snapshot().await;
    assert_eq!(order(&after), [7, 9, 10]);
    for i in 0..2 {
        assert!(before["positions"][i + 1]["tree"].is_string());
        assert_eq!(
            before["positions"][i + 1]["tree"],
            after["positions"][i]["tree"]
        );
    }
    t.r.stop().await;
}

#[tokio::test]
async fn land_retries_if_the_order_changes_between_target_and_peer() {
    let mut t = Rig::start(false).await;
    let shared = t.b.clone();
    t.r.head = commit_on(&t.r.seed, "feature", &shared, "target", "target");
    t.b = commit_on(&t.r.seed, "b", &shared, "peer", "peer");
    let fx = t.queue_forge(false);
    let bus = &t.r.b;
    bus.state_put("train.order.demo", "7 8").await.unwrap();
    fx.api.set(|r| {
        r.pulls.remove(&9);
        r.commit(&t.main, &t.r.m1);
        r.commit(&t.r.head, &shared);
        r.commit(&t.b, &shared);
        r.commit(&shared, &t.r.m1);
    });
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    fx.api
        .on(Method::Get, "pulls/8", 1, Hook::Hold(arrived, wait));
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let mut check = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            bus,
            "demo",
            7,
            Some(&t.r.head),
        ));
        tokio::select! {
            result = &mut check => panic!("missed peer read: {:?}", result.err()),
            arrived = held => arrived.unwrap(),
        }
        bus.state_put("train.order.demo", "8 7").await.unwrap();
        resume.send(()).unwrap();
        let report = check.await.unwrap();
        let gate = &report.lines[4].record;
        assert!(gate.contains("stacked on #8"), "{gate}");
    })
    .await;
    let calls = fx.api.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.url.contains("pulls?state=open"))
            .count(),
        6
    );
    t.r.stop().await;
}

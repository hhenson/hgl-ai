//! hgl-ai#6162: a peer takes over the builds of a builder that is away for too long. All of
//! it is by the scripted hub's time.
use super::{
    away::{doc, holds, landing, live, stop},
    faulty::{Fault, Faulty},
    full_hub::with_time,
    placement::role_request,
    *,
};
use crate::waits::Waits;
use hgl_ai_kit::Clock as _;

/// How long a builder can be away after its last sign.
pub(super) fn patience() -> chrono::Duration {
    holds() + chrono::Duration::from_std(Waits::default().absent_for).unwrap()
}

/// The build that `ask` made on host-a, as an attempt there left it.
fn left(ask: &Message, status: &str) -> Value {
    let mut row = record(FIRST, status);
    row["asked"] = json!({"request":ask.to_json()});
    for k in ["head", "issue", "purpose"] {
        row[k] = ask.body[k].clone();
    }
    if status == "running" {
        row["owner"] = 7.into();
        row["phase"] = "steps".into();
        row["taking_tree"] = true.into();
        row["steps"] = json!([{"name":"lint","status":"running","wall_ms":0}]);
        row["checked_base"] = "c".repeat(40).into();
        row["recipe_rev"] = 5.into();
    }
    row
}

/// Where `site` has the recipe at the main that a running build of [`left`] has chosen.
fn placed(site: &Site) -> std::path::PathBuf {
    let dir = site.worker.lane.cfg.root.join("placement");
    dir.join("c".repeat(40)).join("demo")
}

/// A worker of `site` on Linux that takes over builds, and never starts one of them: its
/// only place is taken. A pause of the places would hold up its cleanup too.
pub(super) async fn rescuer(site: &Site) -> (Worker, queue::Hold) {
    let recipe = placed(site);
    fs::create_dir_all(recipe.parent().unwrap()).unwrap();
    fs::write(recipe, RECIPE).unwrap();
    let worker = live(site).await;
    worker.admit();
    let busy = worker.slots.acquire().await.unwrap();
    assert_eq!(worker.slots.available_permits(), 0);
    (worker, busy)
}

/// Time goes on, and the builder of `site` alone gives a sign.
pub(super) async fn later(clock: &ScriptedClock, site: &Site, by: chrono::Duration) {
    clock.advance(by);
    sign(site.h.as_ref(), site.h.host().unwrap()).await;
}

pub(super) async fn look(worker: &Worker, h: &Bus) {
    worker
        .look_absent(h, &mut Default::default())
        .await
        .unwrap();
}

fn has(worker: &Worker, id: &str) -> bool {
    worker.active.lock().unwrap().contains_key(id)
}

pub(super) fn events(memory: &MemoryHub, kind: &str) -> Vec<Value> {
    let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
    stored
        .filter(|m| m.env.kind == kind)
        .map(|m| m.body)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_build_moves_only_after_the_grace_and_its_former_attempt_counts_no_more() {
    for status in ["queued", "running"] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let owner = placement::pair(&a, "x86_64").await;
        let (peer, _busy) = rescuer(&b).await;
        let ask = role_request(FIRST);
        let before = left(&ask, status);
        a.h.doc_create(&key(FIRST), before.clone()).await.unwrap();
        let old = get(a.h.as_ref(), FIRST).await.unwrap();

        // A short absence changes nothing.
        let second = chrono::Duration::seconds(1);
        later(&clock, &b, patience() - second).await;
        look(&peer, &b.h).await;
        let now = get(b.h.as_ref(), FIRST).await.unwrap();
        assert_eq!(now.revision, old.revision);
        assert!(!has(&peer, FIRST));

        later(&clock, &b, second).await;
        look(&peer, &b.h).await;
        let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"], &row["id"]),
            (&json!(MAC), &json!("queued"), &json!(FIRST))
        );
        for k in ["asked", "head", "issue", "purpose", "started_at", "arch"] {
            assert_eq!(row[k], before[k], "{k}");
        }
        assert_eq!(row["moved"][0]["from"], LINUX);
        for k in ["taking_tree", "phase", "fingerprint", "checked_base"] {
            assert!(row[k].is_null(), "{k}: {row}");
        }
        // What the former attempt had chosen from main goes with the build.
        let resolved = match status {
            "running" => json!({"main":"c".repeat(40),"recipe_rev":5}),
            _ => Value::Null,
        };
        assert_eq!(row["resolved"], resolved);
        assert_eq!(row["steps"], json!([]));
        assert!(has(&peer, FIRST));

        // The laptop wakes with its attempt still running.
        let cancel = Cancel::default();
        let running = (FIRST.to_owned(), cancel.clone());
        owner.active.lock().unwrap().extend([running]);
        let wake = owner::late_doc(LINUX);
        assert!(a.h.doc_get(&wake).await.unwrap().is_some());
        owner.stop_moved(a.h.as_ref()).await.unwrap();
        assert!(cancel.is_cancelled());
        assert!(owner.lost(a.h.as_ref(), FIRST).await);
        // Its result comes too late, and is told to nobody.
        let mut late = old;
        late.value["status"] = "pass".into();
        assert!(owner.conclude(a.h.as_ref(), late, None).await.is_err());
        assert!(events(&memory, "evt.builder.built").is_empty());
        owner.active.lock().unwrap().clear();
        // Nor does a start there take the build back, and the same request is no new one.
        owner.reconcile_runs(a.h.clone()).await.unwrap();
        let reply = owner.request(a.h.clone(), &ask).await.unwrap();
        assert!(reply.repeated);
        assert!(!has(&owner, FIRST));
        assert_eq!(get(a.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
        stop(&peer).await;
    }
}

/// The recipe of main can have other needs since the former attempt chose its own.
#[tokio::test(start_paused = true)]
async fn a_build_moves_by_the_needs_of_the_recipe_that_it_keeps() {
    let needy = format!("{RECIPE}needs=['sdk:absent']\n");
    let recipe = crate::Recipe::parse(RECIPE).unwrap();
    let same = crate::lane::digest(&serde_json::to_vec(&recipe).unwrap());
    // The one that it keeps, if the peer has it, the installed one, and whether it moves.
    let cases = [
        (Some(needy.as_str()), RECIPE, 5, false),
        (Some(RECIPE), needy.as_str(), 5, true),
        (None, RECIPE, 5, false),
        (None, RECIPE, same, true),
    ];
    for (kept, installed, rev, moves) in cases {
        // On its first move, and on one before a second attempt chose anything.
        for status in ["running", "queued"] {
            let (memory, clock) = fleet();
            let a = Site::new(&memory, LINUX).await;
            let b = Site::new(&memory, MAC).await;
            let (peer, _busy) = rescuer(&b).await;
            match kept {
                Some(text) => fs::write(placed(&b), text).unwrap(),
                None => fs::remove_file(placed(&b)).unwrap(),
            }
            let recipes = b.worker.lane.cfg.installed_recipes("demo");
            fs::write(recipes.join("demo"), installed).unwrap();
            let resolved = json!({"main":"c".repeat(40),"recipe_rev":rev});
            let mut row = left(&role_request(FIRST), status);
            if status == "running" {
                row["recipe_rev"] = rev.into();
            } else {
                row["resolved"] = resolved.clone();
            }
            a.h.doc_create(&key(FIRST), row).await.unwrap();
            later(&clock, &b, patience()).await;
            look(&peer, &b.h).await;
            let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
            assert_eq!(row["host"] == MAC, moves, "{kept:?} {rev} {row}");
            if moves {
                assert_eq!(row["resolved"], resolved);
            }
            stop(&peer).await;
        }
    }
}

/// The builder tries to save its result again, and a peer has saved one meanwhile.
#[tokio::test(start_paused = true)]
async fn a_late_try_to_save_a_result_does_not_tell_that_of_a_peer() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let row = left(&role_request(FIRST), "running");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    let mut late = get(a.h.as_ref(), FIRST).await.unwrap();
    let mut other = late.clone();
    late.value["status"] = "pass".into();
    let lossy = Faulty::at(&a.h, "put", &key(FIRST), Fault::Away, 1);
    let saved = a.worker.conclude(lossy.as_ref(), late, None);
    tokio::pin!(saved);
    assert!(saved.as_mut().now_or_never().is_none());
    other.value["host"] = MAC.into();
    other.value["status"] = "pass".into();
    let peer = memory.connect("builder.host-b");
    peer.doc_update(&other.name, other.value, other.revision)
        .await
        .unwrap();
    assert!(with_time(&clock, saved).await.is_err());
    assert!(events(&memory, "evt.builder.built").is_empty());
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert!(row["published"].is_null());
}

#[tokio::test(start_paused = true)]
async fn one_of_two_rescuers_gets_the_build() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let c = Site::new(&memory, "host-c").await;
    let (first, _busy) = rescuer(&b).await;
    let (second, _taken) = rescuer(&c).await;
    let row = left(&role_request(FIRST), "running");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    sign(c.h.as_ref(), "host-c").await;
    // Both have found the builder away and the build their own to take.
    let writing = memory.gate(&format!("put:{}", key(FIRST)));
    let race = async {
        writing.reached().await;
        look(&second, &c.h).await;
        writing.open();
    };
    tokio::join!(look(&first, &b.h), race);
    look(&first, &b.h).await;
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["host"], "host-c");
    assert_eq!(row["moved"].as_array().unwrap().len(), 1);
    assert!(has(&second, FIRST) && !has(&first, FIRST));
    stop(&second).await;
}

#[tokio::test(start_paused = true)]
async fn stale_first_takeover_cannot_delete_a_directly_transferred_pack() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = placement::split_worker(&a, "pr", "night", false).await;
    let peer = placement::split_worker(&b, "night", "pr", false).await;
    peer.admit();
    let h = a.h.as_ref();
    let mut ask = placement::split_ask(h);
    ask.body["compile_only"]["keep"]["until"] =
        utc_stamp(clock.now() + patience() + chrono::Duration::minutes(5)).into();
    let mut row = owner.initial(h, FIRST, json!({"request":ask.to_json()}));
    row["status"] = "running".into();
    h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;

    // The scan first chooses a peer, then checks this host's eligibility.
    // Pause the second inventory read after it ruled out an active attempt.
    let control = format!("get:doc.builder.control.{LINUX}");
    let election = memory.gate(&control);
    let final_check = memory.gate(&control);
    let pack = peer
        .lane
        .cfg
        .root
        .join("artifacts")
        .join(FIRST)
        .join("pack");
    let transfer = async {
        election.reached().await;
        election.open();
        final_check.reached().await;
        sign(h, LINUX).await;
        let mut d = get(h, FIRST).await.unwrap();
        owner
            .queue_compile_on(h, &mut d, MAC, &Cancel::default())
            .await
            .unwrap();
        let mut moved = get(b.h.as_ref(), FIRST).await.unwrap();
        assert_eq!(moved.value["host"], MAC);
        fs::create_dir_all(&pack).unwrap();
        fs::write(pack.join("tests.toml"), "demo").unwrap();
        moved.value["tree"] = "1".repeat(40).into();
        moved.value["base_sha"] = ask.body["base"].clone();
        moved.value["status"] = "pass".into();
        moved.value["steps"] =
            json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/tests.toml"]}]);
        peer.store_result(b.h.as_ref(), &mut moved).await.unwrap();
        assert_eq!(moved.value["pack_bytes"], 4);
        final_check.open();
    };
    tokio::join!(look(&peer, &b.h), transfer);
    let saved = get(b.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(saved.value["proof"], "compiled");
    peer.verify_pack(b.h.as_ref(), &saved.value).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_builder_that_is_back_in_time_keeps_its_build() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let row = left(&role_request(FIRST), "running");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    // Its sign comes after the peer has found it away, and before the peer looks again.
    let marking = memory.gate(&format!("get:{}", key(FIRST)));
    let back = async {
        marking.reached().await;
        sign(a.h.as_ref(), LINUX).await;
        marking.open();
    };
    tokio::join!(look(&peer, &b.h), back);
    assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().value["host"], LINUX);

    // Or its next progress comes just before the peer's write.
    later(&clock, &b, patience()).await;
    let writing = memory.gate(&format!("put:{}", key(FIRST)));
    let back = async {
        writing.reached().await;
        let mut d = get(a.h.as_ref(), FIRST).await.unwrap();
        d.value["phase"] = "pack".into();
        a.h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        sign(a.h.as_ref(), LINUX).await;
        writing.open();
    };
    tokio::join!(look(&peer, &b.h), back);
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["phase"]),
        (&json!(LINUX), &json!("pack"))
    );
    assert!(!has(&peer, FIRST));

    // The record decides. A sign alone, after the last look at it, is too late.
    later(&clock, &b, patience()).await;
    let writing = memory.gate(&format!("put:{}", key(FIRST)));
    let back = async {
        writing.reached().await;
        sign(a.h.as_ref(), LINUX).await;
        writing.open();
    };
    tokio::join!(look(&peer, &b.h), back);
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"]),
        (&json!(MAC), &json!("queued"))
    );
    assert!(has(&peer, FIRST));
    let wake = owner::late_doc(LINUX);
    assert!(a.h.doc_get(&wake).await.unwrap().is_some());
    stop(&peer).await;
}

/// A peer that took over a build can go away before its next sign.
#[tokio::test(start_paused = true)]
async fn a_build_that_an_absent_builder_gets_after_its_last_sign_is_found() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    later(&clock, &b, patience()).await;
    let mut known = Default::default();
    peer.look_absent(&b.h, &mut known).await.unwrap();
    let row = left(&role_request(FIRST), "queued");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    peer.look_absent(&b.h, &mut known).await.unwrap();
    assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
    assert!(has(&peer, FIRST));
    stop(&peer).await;
}

/// The lander takes a pass only from the builder on the host that it names.
#[tokio::test(start_paused = true)]
async fn a_saved_pass_waits_for_the_builder_that_made_it() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = placement::pair(&a, "x86_64").await;
    let (peer, _busy) = rescuer(&b).await;
    let mut row = left(&role_request(FIRST), "pass");
    row["purpose"] = "gate".into();
    let revision = a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    look(&peer, &b.h).await;
    assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().revision, revision);
    assert!(events(&memory, "evt.builder.built").is_empty());

    sign(a.h.as_ref(), LINUX).await;
    owner.reconcile_runs(a.h.clone()).await.unwrap();
    let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
    let told: Vec<_> = stored
        .filter(|m| m.env.kind == "evt.builder.built")
        .collect();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].env.sender, "builder.host-a");
    assert_eq!(told[0].body["host"], LINUX);
}

#[tokio::test(start_paused = true)]
async fn a_release_moves_only_to_a_peer_that_is_known_to_have_its_packages() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let h = b.h.as_ref();
    let version = "d".repeat(40);
    let mut ask = role_request(FIRST);
    ask.body["unit"] = "release".into();
    ask.body["purpose"] = "release".into();
    let mut row = left(&ask, "queued");
    row["unit"] = "release".into();
    let head = field(&row, "head").unwrap().to_owned();
    // It had chosen its packages, which are other builds than those of the peer.
    let mut chosen = row.clone();
    chosen["packed"] = json!([{"unit":"demo","version":version,"build":THIRD}]);
    let revision = a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    let stays = async |revision: hgl_ai_kit::hub::Revision| {
        look(&peer, &b.h).await;
        assert_eq!(get(h, FIRST).await.unwrap().revision, revision);
    };
    // Nobody knows what it needs. Then the peer knows it, and lacks it.
    stays(revision).await;
    let dir = peer.lane.cfg.root.join("placement").join(&head);
    fs::create_dir_all(&dir).unwrap();
    let list = json!({"linux-x86_64":{"demo":version}});
    fs::write(dir.join("packages.json"), list.to_string()).unwrap();
    stays(revision).await;

    let mut input = record(SECOND, "pass");
    input["purpose"] = "artifact".into();
    input["version"] = version.into();
    input["host"] = MAC.into();
    input["package_present"] = true.into();
    input["published"] = true.into();
    h.doc_create(&key(SECOND), input).await.unwrap();
    fs::create_dir_all(peer.lane.cfg.root.join("artifacts").join(SECOND)).unwrap();
    let queued = get(h, FIRST).await.unwrap().value;
    let revision = a.h.doc_update(&key(FIRST), chosen, revision).await.unwrap();
    stays(revision).await;
    a.h.doc_update(&key(FIRST), queued, revision).await.unwrap();
    look(&peer, &b.h).await;
    assert_eq!(get(h, FIRST).await.unwrap().value["host"], MAC);
    stop(&peer).await;
}

/// The figures in force count, whatever the rules ask for.
#[tokio::test(start_paused = true)]
async fn a_test_build_moves_only_where_it_has_a_slot() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let mut ask = role_request(FIRST);
    ask.body["purpose"] = "iterate".into();
    let row = left(&ask, "queued");
    let revision = a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    look(&peer, &b.h).await;
    let now = get(b.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(now.revision, revision);
    peer.slots.resize(1, [("demo".to_owned(), 1)].into());
    look(&peer, &b.h).await;
    assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
    stop(&peer).await;
}

/// The cleanup of the task on the peer is over before the build is there.
#[tokio::test(start_paused = true)]
async fn a_build_whose_task_ends_while_it_moves_does_not_run() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let row = left(&role_request(FIRST), "running");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    let writing = memory.gate(&format!("put:{}", key(FIRST)));
    let cleanup = async {
        writing.reached().await;
        let place = format!("doc.builder.retire.{MAC}.demo.12");
        let mut over = ended_with(b.h.as_ref(), 9, json!([])).await;
        over["repo"] = "demo".into();
        over["issue"] = 12.into();
        over["done"] = true.into();
        b.h.doc_create(&place, over).await.unwrap();
        writing.open();
    };
    tokio::join!(look(&peer, &b.h), cleanup);
    peer.drained().await;
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"], &row["not_run_cause"]),
        (&json!(MAC), &json!("not-run"), &json!("ended"))
    );
    assert_eq!(row["reason"], "its task has ended");
}

#[tokio::test(start_paused = true)]
async fn a_build_that_was_taken_over_starts_after_a_lost_answer_or_a_restart() {
    for restart in [false, true] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let row = left(&role_request(FIRST), "running");
        a.h.doc_create(&key(FIRST), row).await.unwrap();
        later(&clock, &b, patience()).await;
        let mut known = Default::default();
        let lossy = Faulty::at(&b.h, "put", &key(FIRST), Fault::Lost, 1);
        assert!(peer.look_absent(&lossy, &mut known).await.is_err());
        assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
        assert!(!has(&peer, FIRST));
        if restart {
            let (next, _busy) = rescuer(&b).await;
            next.reconcile_runs(b.h.clone()).await.unwrap();
            assert!(has(&next, FIRST));
            stop(&next).await;
        } else {
            // Even if the former builder is back by then.
            sign(a.h.as_ref(), LINUX).await;
            peer.look_absent(&b.h, &mut known).await.unwrap();
            assert!(has(&peer, FIRST));
            stop(&peer).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_build_waits_for_its_builder_where_no_peer_may_run_it() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let mut pinned = role_request(FIRST);
    pinned.body["host"] = LINUX.into();
    let mut bare = role_request(FIRST);
    for k in ["platform", "arch"] {
        bare.body.as_object_mut().unwrap().remove(k);
    }
    let created = a.h.doc_create(&key(FIRST), json!({})).await.unwrap();
    let mut revision = created;
    // The asker named the host, or it is the one beside the worker that asked.
    for ask in [&pinned, &bare] {
        let row = left(ask, "queued");
        revision = a.h.doc_update(&key(FIRST), row, revision).await.unwrap();
        later(&clock, &b, patience()).await;
        look(&peer, &b.h).await;
        assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().revision, revision);
    }

    // The only other builder has another platform.
    let row = left(&role_request(FIRST), "queued");
    let revision = a.h.doc_update(&key(FIRST), row, revision).await.unwrap();
    b.worker.admit();
    let mut known = Default::default();
    for _ in 0..3 {
        b.worker.look_absent(&b.h, &mut known).await.unwrap();
    }
    let row = get(b.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(row.revision, revision);
    assert!(events(&memory, "evt.builder.not_run").is_empty());
    // One that starts later takes the build after all.
    peer.look_absent(&b.h, &mut known).await.unwrap();
    assert_eq!(get(b.h.as_ref(), FIRST).await.unwrap().value["host"], MAC);
    stop(&peer).await;
}

#[tokio::test(start_paused = true)]
async fn a_build_that_was_cancelled_or_whose_task_is_over_does_not_run_on_the_peer() {
    for cancelled in [true, false] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let row = left(&role_request(FIRST), "running");
        a.h.doc_create(&key(FIRST), row).await.unwrap();
        let reason = if cancelled {
            // The lander could not tell the builder that is away.
            let reason = "ended: the gate failed on macos-arm64";
            let stop = json!({"id":FIRST,"reason":reason});
            let name = format!("doc.lander.cancel.{FIRST}");
            let lander = memory.connect("lander");
            lander.doc_create(&name, stop).await.unwrap();
            reason
        } else {
            let place = format!("doc.builder.retire.{MAC}.demo.12");
            let mut over = ended(b.h.as_ref(), 9).await;
            over["repo"] = "demo".into();
            over["issue"] = 12.into();
            b.h.doc_create(&place, over).await.unwrap();
            "its task has ended"
        };
        later(&clock, &b, patience()).await;
        look(&peer, &b.h).await;
        peer.drained().await;
        let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"], &row["not_run_cause"]),
            (&json!(MAC), &json!("not-run"), &json!("ended"))
        );
        assert_eq!(
            (&row["reason"], &row["published"]),
            (&json!(reason), &json!(true))
        );
        let told = events(&memory, "evt.builder.not_run");
        assert_eq!(told.len(), 1);
        assert!(told[0]["moved"].is_null());
    }
}

#[tokio::test(start_paused = true)]
async fn a_result_that_an_absent_builder_did_not_tell_is_told() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let mut row = left(&role_request(FIRST), "not-run");
    row["reason"] = "builder host fault".into();
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    look(&peer, &b.h).await;
    look(&peer, &b.h).await;
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["published"]),
        (&json!(LINUX), &json!(true))
    );
    assert_eq!(events(&memory, "evt.builder.not_run").len(), 1);
}

/// Before or after its builder made the build of a landed artifact that it had submitted.
#[tokio::test(start_paused = true)]
async fn a_submitted_artifact_moves_and_its_claim_still_fits() {
    for created in [true, false] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let owner = placement::pair(&a, "x86_64").await;
        let (peer, _busy) = rescuer(&b).await;
        a.control("draining").await;
        b.control("draining").await;
        let (event, id, claim) = landing();
        peer.handle(b.h.clone(), &event).await.unwrap();
        if !created {
            memory.cut(&key(&id), 0);
        }
        let handled = owner.handle(a.h.clone(), &event).await;
        assert_eq!(handled.is_ok(), created);
        stop(&owner).await;
        assert_eq!(doc(b.h.as_ref(), &claim).await["submission"]["host"], LINUX);

        b.control("active").await;
        later(&clock, &b, patience()).await;
        look(&peer, &b.h).await;
        let row = get(b.h.as_ref(), &id).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"]),
            (&json!(MAC), &json!("queued"))
        );
        assert!(row["landing"].is_number());
        assert!(has(&peer, &id));
        // Both builders look at the claim again at their next start. The peer still has it
        // to look at from its election of the other one.
        peer.unsubmitted.lock().unwrap().clear();
        let back = placement::pair(&a, "x86_64").await;
        for (worker, h) in [(&back, &a.h), (&peer, &b.h)] {
            worker.resume_artifacts(h.clone(), true).await.unwrap();
            assert!(worker.unsubmitted.lock().unwrap().is_empty());
        }
        assert!(!has(&back, &id));
        stop(&peer).await;
    }
}

fn longer() -> Waits {
    Waits {
        alive_every: std::time::Duration::from_secs(300),
        alive_for: std::time::Duration::from_secs(600),
        ..Waits::default()
    }
}

/// The builder finds both at once, in either order: that it stops, and that it has longer
/// waits. The withdrawn sign was made for the shorter ones.
#[tokio::test(start_paused = true)]
async fn waits_that_change_right_after_the_withdrawal_leave_no_gap() {
    // Which of the two it sees first is random.
    for _ in 0..16 {
        let (memory, clock) = fleet();
        let site = Site::new(&memory, LINUX).await;
        let worker = &site.worker;
        let peer = memory.connect("builder.host-b");
        // This task never yields to the runtime, which would hold up the beats then.
        let beats = tokio::task::unconstrained(worker.beats(site.h.as_ref()));
        tokio::pin!(beats);
        worker.admit();
        assert!(beats.as_mut().now_or_never().is_none());
        let running = (FIRST.to_owned(), Cancel::default());
        worker.active.lock().unwrap().extend([running]);
        worker.withdraw(site.h.as_ref()).await.unwrap();
        worker.lane.cfg.waits.set(longer());
        let grace = std::time::Duration::from_secs(5);
        for _ in 0..30 {
            assert!(beats.as_mut().now_or_never().is_none());
            let gone = alive::is_absent(&peer, MAC, LINUX, grace).await;
            assert!(!gone.unwrap(), "{}", clock.now());
            clock.advance(chrono::Duration::seconds(5));
        }
    }
}

/// An orderly stop withdraws the sign, and the builds that run can take hours.
#[tokio::test(start_paused = true)]
async fn a_builder_that_ends_its_last_builds_is_not_absent() {
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    let mut signs = h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    let beats = worker.beats(h);
    tokio::pin!(beats);
    worker.admit();
    assert!(beats.as_mut().now_or_never().is_none());
    let running = (FIRST.to_owned(), Cancel::default());
    worker.active.lock().unwrap().extend([running]);
    worker.withdraw(h).await.unwrap();
    assert!(beats.as_mut().now_or_never().is_none());
    while signs.next().now_or_never().is_some() {}
    let every = chrono::Duration::from_std(Waits::default().alive_every).unwrap();
    let second = chrono::Duration::seconds(1);
    // A peer with a much shorter grace, which looks right before the next sign.
    let peer = memory.connect("builder.host-b");
    let grace = std::time::Duration::from_secs(5);
    let gone = async || alive::is_absent(&peer, MAC, LINUX, grace).await.unwrap();
    for _ in 0..2 {
        clock.advance(every - second);
        assert!(!gone().await);
        clock.advance(second);
        assert!(beats.as_mut().now_or_never().is_none());
        let sign = signs.next().await.unwrap().unwrap();
        assert_eq!(
            (sign.created, &sign.value["holds_secs"]),
            (clock.now(), &json!(0))
        );
    }
    // Longer waits come into force. The last sign would not last until the next one by them.
    let waits = &worker.lane.cfg.waits;
    waits.set(longer());
    assert!(beats.as_mut().now_or_never().is_none());
    let sign = signs.next().now_or_never().unwrap().unwrap().unwrap();
    assert_eq!(sign.value["keeps_secs"], 600);
    clock.advance(holds() + chrono::Duration::from_std(grace).unwrap());
    assert!(beats.as_mut().now_or_never().is_none());
    assert!(!gone().await);
    waits.set(Waits::default());
    assert!(beats.as_mut().now_or_never().is_none());
    let sign = signs.next().now_or_never().unwrap().unwrap().unwrap();
    assert_eq!(sign.value["keeps_secs"], 120);
    worker.active.lock().unwrap().clear();
    clock.advance(every);
    assert!(beats.as_mut().now_or_never().is_none());
    assert!(signs.next().now_or_never().is_none());
    // One that is lost while it ends its builds is away in the end.
    clock.advance(holds());
    assert!(gone().await);
}

const SIGN: &str = "doc.builder.sign.host-a";

/// A builder that has handed over and still runs FIRST. Its last sign is one interval old.
async fn handed_over(memory: &MemoryHub, clock: &ScriptedClock) -> Site {
    let site = Site::new(memory, LINUX).await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    assert!(worker.live.take(FIRST).unwrap());
    let running = (FIRST.to_owned(), Cancel::default());
    worker.active.lock().unwrap().extend([running]);
    worker.withdraw(h).await.unwrap();
    let mut task = tokio::spawn(std::future::pending());
    assert!(worker.hand_over(h, &mut task).await);
    clock.advance(every());
    site
}

fn every() -> chrono::Duration {
    chrono::Duration::from_std(Waits::default().alive_every).unwrap()
}

/// The same once `builder.lock` is free: the task that gave the signs has ended.
#[tokio::test(start_paused = true)]
async fn a_builder_that_ends_its_last_builds_after_a_handover_is_not_absent() {
    let (memory, clock) = fleet();
    let site = handed_over(&memory, &clock).await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    let sign = async || h.doc_get(SIGN).await.unwrap().unwrap();
    let finish = worker.finish_held(h);
    tokio::pin!(finish);
    // At once, and then each time.
    for _ in 0..2 {
        assert!(finish.as_mut().now_or_never().is_none());
        let sign = sign().await;
        assert_eq!(sign.created, clock.now());
        assert_eq!(sign.value["keeps_secs"], 120);
        clock.advance(every());
    }

    // The next builder gives a sign of its own and is killed. That one stays while it holds.
    let beat = async || {
        let holds = Waits::default().alive_for;
        alive::beat(h, LINUX, 1, holds, true).await.unwrap();
        sign().await.revision
    };
    let next = beat().await;
    for _ in 0..4 {
        assert!(finish.as_mut().now_or_never().is_none());
        assert_eq!(sign().await.revision, next);
        clock.advance(every());
    }
    assert!(finish.as_mut().now_or_never().is_none());
    let last = sign().await;
    assert_eq!(last.created, clock.now());
    let kept = json!({"host":LINUX,"owner":1,"holds_secs":0,"runs":false,"keeps_secs":120});
    assert_eq!(last.value, kept);

    // Another sign comes just before the write that would replace an expired one.
    beat().await;
    assert!(finish.as_mut().now_or_never().is_none());
    let put = memory.gate(&format!("put:{SIGN}"));
    clock.advance(holds());
    assert!(finish.as_mut().now_or_never().is_none());
    assert!(put.reached().now_or_never().is_some());
    let fresh = beat().await;
    put.open();
    assert!(finish.as_mut().now_or_never().is_none());
    assert_eq!(sign().await.revision, fresh);

    worker.active.lock().unwrap().clear();
    worker.finished.send_replace(());
    finish.await;
}

/// The old one has just seen the sign of the next, and looks again after a whole interval.
#[tokio::test(start_paused = true)]
async fn a_next_builder_that_stops_leaves_no_gap_for_the_builds_of_the_old_one() {
    let (memory, clock) = fleet();
    let site = handed_over(&memory, &clock).await;
    let h = site.h.as_ref();
    let lane = Lane::for_shell(site.worker.lane.cfg.clone()).await.unwrap();
    let next = Worker::new(lane);
    next.signs.lock().await.owner = 1;
    let _beside = next.look_beside(h).await.unwrap();
    assert!(next.held_beside(FIRST));
    next.admit();
    next.beat(h).await.unwrap();
    let finish = site.worker.finish_held(h);
    tokio::pin!(finish);
    assert!(finish.as_mut().now_or_never().is_none());
    next.withdraw(h).await.unwrap();

    let peer = memory.connect("builder.host-b");
    let grace = std::time::Duration::from_secs(5);
    for _ in 0..30 {
        clock.advance(chrono::Duration::seconds(10));
        let gone = alive::is_absent(&peer, MAC, LINUX, grace).await;
        assert!(!gone.unwrap(), "{}", clock.now());
        assert!(finish.as_mut().now_or_never().is_none());
    }
}

/// The next builder reads shorter waits just after the old one has looked, which knows nothing
/// of them. Then it is killed, or it stops. The old one's watch of the signs can have failed.
#[tokio::test(start_paused = true)]
async fn a_shorter_sign_of_the_next_builder_leaves_no_gap_for_the_builds_of_the_old_one() {
    let faults = [Fault::No, Fault::Away, Fault::Lost];
    for (stops, fault) in [false, true]
        .into_iter()
        .flat_map(|s| faults.map(|f| (s, f)))
    {
        let (memory, clock) = fleet();
        let site = handed_over(&memory, &clock).await;
        let h = site.h.as_ref();
        let mut cfg = site.worker.lane.cfg.clone();
        cfg.waits = Default::default();
        let next = Worker::new(Lane::for_shell(cfg).await.unwrap());
        next.signs.lock().await.owner = 1;
        let _beside = next.look_beside(h).await.unwrap();
        next.admit();
        next.beat(h).await.unwrap();
        let faulty = Faulty::at(&site.h, "watch", SIGN, fault, 1);
        let finish = site.worker.finish_held(faulty.as_ref());
        tokio::pin!(finish);
        assert!(finish.as_mut().now_or_never().is_none());

        let second = chrono::Duration::seconds(1);
        clock.advance(second);
        next.lane.cfg.waits.set(Waits {
            alive_every: std::time::Duration::from_secs(1),
            alive_for: std::time::Duration::from_secs(2),
            ..Waits::default()
        });
        next.beat(h).await.unwrap();
        if stops {
            next.withdraw(h).await.unwrap();
        }
        let peer = memory.connect("builder.host-b");
        let grace = std::time::Duration::from_secs(5);
        for _ in 0..12 {
            assert!(finish.as_mut().now_or_never().is_none());
            clock.advance(second);
            let gone = alive::is_absent(&peer, MAC, LINUX, grace).await;
            assert!(!gone.unwrap(), "{stops} {}", clock.now());
        }
        let sign = doc(h, SIGN).await;
        assert_eq!(
            (&sign["owner"], &sign["keeps_secs"]),
            (&json!(1), &json!(120))
        );
    }
}

/// The builds here must still be ended and waited for meanwhile.
#[tokio::test(start_paused = true)]
async fn a_first_sign_after_a_handover_that_fails_is_given_after_an_interval() {
    let (memory, clock) = fleet();
    let site = handed_over(&memory, &clock).await;
    let sign = async || site.h.doc_get(SIGN).await.unwrap().unwrap();
    let before = sign().await.revision;
    let away = Faulty::at(&site.h, "get", SIGN, Fault::Away, 2);
    let finish = site.worker.finish_held(away.as_ref());
    tokio::pin!(finish);
    for _ in 0..2 {
        assert!(finish.as_mut().now_or_never().is_none());
        assert_eq!(sign().await.revision, before);
        clock.advance(every());
    }
    assert!(finish.as_mut().now_or_never().is_none());
    assert_eq!(sign().await.created, clock.now());
}

/// The host is one of the inputs, so a build that moved away does other work from then on.
#[tokio::test(start_paused = true)]
async fn a_build_follows_no_leader_that_has_moved_away() {
    let (memory, _) = fleet();
    let h = memory.connect("builder.host-a");
    let leader = record(FIRST, "running");
    let mut away = record(FIRST, "queued");
    away["host"] = MAC.into();
    away["fingerprint"] = Value::Null;
    away["moved"] = json!([{"from":LINUX,"at":"20261218T173000Z"}]);
    let own = record(SECOND, "running");
    let revision = h.doc_create(&key(FIRST), leader).await.unwrap();
    h.doc_create(CLAIM, json!({"id":FIRST})).await.unwrap();
    // It moves while the other build waits for its result.
    let end = Cancel::default();
    let waits = admit_work(&h, &own, CLAIM, &end);
    tokio::pin!(waits);
    assert!(waits.as_mut().now_or_never().is_none());
    h.doc_update(&key(FIRST), away, revision).await.unwrap();
    assert!(waits.await.unwrap().is_none());
    assert_eq!(doc(&h, CLAIM).await["id"], SECOND);

    // Or it had moved before.
    owner::replace(&h, CLAIM, json!({"id":FIRST}))
        .await
        .unwrap();
    assert!(admit_work(&h, &own, CLAIM, &end).await.unwrap().is_none());
    assert_eq!(doc(&h, CLAIM).await["id"], SECOND);
}

/// Nobody does anything: the running builder finds the build by itself.
#[tokio::test(start_paused = true)]
async fn a_running_builder_takes_over_without_being_asked() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    let row = left(&role_request(FIRST), "running");
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    let start = clock.now();
    let mut rows = b.h.doc_watch(&key(FIRST)).await.unwrap();
    let moved = with_time(&clock, async {
        loop {
            let row = rows.next().await.unwrap().unwrap();
            if row.value["host"] == MAC {
                return row.created;
            }
        }
    });
    let at = tokio::select! {
        at = moved => at,
        () = peer.beats(b.h.as_ref()) => unreachable!(),
        () = peer.follow_absent(&b.h) => unreachable!(),
    };
    assert!(at - start >= patience(), "{}", at - start);
    stop(&peer).await;
}

#[tokio::test(start_paused = true)]
async fn a_main_build_keeps_its_batch_ask_and_main_head_on_takeover() {
    let example: Value = serde_json::from_str(include_str!(
        "../../../../../../contracts/builder/doc.builder.build.v5.examples/ok/main.json"
    ))
    .unwrap();
    let id = field(&example, "id").unwrap().to_owned();
    let examples = crate::examples::Examples::new();
    let mut contracts = Contracts::open(&examples.roots()).unwrap();
    for status in ["queued", "running"] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let mut before = example.clone();
        before["host"] = LINUX.into();
        before["status"] = status.into();
        before["main_place"] = json!({"line":"line-1","head":5,"main_head":5});
        if status == "running" {
            before["owner"] = 7.into();
            before["phase"] = "steps".into();
            before["taking_tree"] = true.into();
            before["checked_base"] = before["head"].clone();
            before["recipe_rev"] = 5.into();
        }
        a.h.doc_create(&key(&id), before.clone()).await.unwrap();
        later(&clock, &b, patience()).await;
        look(&peer, &b.h).await;
        let doc = get(b.h.as_ref(), &id).await.unwrap();
        let row = &doc.value;
        assert_eq!(
            (&row["host"], &row["status"], &row["moved"][0]["from"]),
            (&json!(MAC), &json!("queued"), &json!(LINUX))
        );
        for k in ["batch", "main_head", "main_place", "ask"] {
            assert_eq!(row[k], before[k], "{status} {k}: {row}");
        }
        fixed::check_record(row).unwrap();
        assert_eq!(
            contracts.check("doc.builder.build.v5", row),
            Vec::<String>::new(),
            "{row}"
        );
        // The peer can finish and publish the moved main build as not-run v2.
        peer.finish(b.h.as_ref(), doc, Some("ended")).await.unwrap();
        let ended = get(b.h.as_ref(), &id).await.unwrap().value;
        assert_eq!(
            (&ended["status"], &ended["published"]),
            (&json!("not-run"), &json!(true))
        );
        let stored: Vec<_> = memory
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "evt.builder.not_run")
            .collect();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].env.v, 2);
        assert_eq!(stored[0].body["batch"], before["batch"]);
        assert_eq!(stored[0].body["ask"], before["ask"]);
        assert_eq!(stored[0].body["main_head"], before["main_head"]);
        assert_eq!(stored[0].body["main_place"], before["main_place"]);
        stop(&peer).await;
    }
}

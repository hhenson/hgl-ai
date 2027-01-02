//! Ready routing through the kit with a scripted coordinator reply.
use super::*;
use crate::service::{accepted::is_unplaced, ready::For, tests::full_hub::with_time};
use crate::waits::Waits;
use hgl_ai_kit::Clock as _;

pub(super) fn setup() -> (MemoryHub, ScriptedClock) {
    let (memory, clock) = fleet();
    memory.rights(
        &toml::from_str(include_str!(
            "../../../../../../contracts/coordinator/hub.toml"
        ))
        .unwrap(),
    );
    memory.unit("tester", "tester", true);
    (memory, clock)
}

pub(super) async fn offer(memory: &MemoryHub, host: &str, repos: Value, waiting: u32) {
    let recipes = repos.as_array().unwrap().iter();
    let listed: serde_json::Map<_, _> = recipes
        .map(|repo| (repo.as_str().unwrap().into(), json!({"demo":RECIPE})))
        .collect();
    installs(memory, host, &listed.into()).await;
    let b = memory.connect(&format!("builder.{host}"));
    let t = memory.connect(&format!("tester.{host}"));
    let sign =
        json!({"host":host,"owner":0,"holds_secs":120,"runs":true,"buildable_repositories":repos});
    owner::replace(&b, &format!("doc.builder.sign.{host}"), sign)
        .await
        .unwrap();
    owner::replace(
        &t,
        &format!("doc.tester.alive.{host}"),
        tester_sign(host, utc_stamp(t.clock().now())),
    )
    .await
    .unwrap();
    for (hub, unit, slots) in [(&b, "builder", 4), (&t, "tester", 6)] {
        let name = format!("doc.{unit}.resources.{host}");
        // What the rules have set there stays.
        let set = hub
            .doc_get(&name)
            .await
            .unwrap()
            .map(|d| d.value["in_force"]["set"].clone());
        owner::replace(hub,&name,
            json!({"host":host,"owner":0,"in_force":{"figures":{"slots":slots},"set":set},"used":if waiting>0{slots}else{0},"waiting":waiting})).await.unwrap();
    }
}

fn tester_sign(host: &str, at: String) -> Value {
    json!({"unit":"tester","host":host,"version":"0.1.0","id":"start-1","started_at":at,
        "at":at,"every_s":30})
}

/// What the builder of `host` tells of its recipes: each text by repository and unit.
pub(super) async fn installs(memory: &MemoryHub, host: &str, recipes: &Value) {
    let h = memory.connect(&format!("builder.{host}"));
    let mut listed = json!({});
    for (repo, units) in recipes.as_object().unwrap() {
        for (unit, text) in units.as_object().unwrap() {
            let digest = format!("{host}-{repo}-{unit}");
            let name = format!("doc.builder.recipe-text.{digest}");
            owner::replace(&h, &name, json!({"recipe":text}))
                .await
                .unwrap();
            listed[repo][unit] = digest.into();
        }
    }
    let value = json!({"host":host,"owner":0,"repositories":listed});
    owner::replace(&h, &format!("doc.builder.recipes.{host}"), value)
        .await
        .unwrap();
}

/// The kit's record that the request `m` is given to `host`.
pub(super) async fn give(h: &dyn Hub, m: &Message, host: &str, passed: bool, moves: u32) {
    let name = format!("doc.builder.request-host.{}.{}", m.env.kind, m.env.id);
    let route = json!({"host":host,"passed":passed,"taken":true,"moves":moves});
    owner::replace(h, &name, route).await.unwrap();
}

fn hosts(m: &Message) -> Vec<&str> {
    let rows = m.body["candidates"].as_array().unwrap().iter();
    let mut hosts: Vec<_> = rows.map(|r| r["host"].as_str().unwrap()).collect();
    hosts.sort_unstable();
    hosts
}

pub(super) async fn answer(memory: &MemoryHub, host: &str) -> Message {
    answer_by(
        memory,
        |_| json!({"host":host,"reason":"room for both queues"}),
    )
    .await
}

/// Take the next question for a host and answer it with what `choose` makes of it.
pub(super) async fn answer_by(
    memory: &MemoryHub,
    choose: impl FnOnce(&Message) -> Value,
) -> Message {
    let coordinator = memory.connect("coordinator");
    let mut stream = coordinator.requests("coordinator").await.unwrap();
    let got = stream.next().await.unwrap().unwrap();
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.kind, "req.coordinator.ready-placement");
    coordinator
        .answer(&m, Reply::value(choose(&m)).body(&m.env.id))
        .await
        .unwrap();
    got.ack().await.unwrap();
    m
}

pub(super) fn enable(site: &Site) {
    site.worker.lane.cfg.waits.set(Waits {
        ready_placement: true,
        ..Waits::default()
    });
}

pub(super) fn either() -> Message {
    let mut ask = placement::role_request(FIRST);
    ask.body["test"] = json!({"release":true});
    ask.body["ready_alternatives"] = json!([{"platform":"macos","arch":"aarch64"}]);
    ask
}

/// The hosts of the pairs that `site` sees for `ask`.
pub(super) async fn pairs(site: &Site, ask: &Message, wanted: For) -> Vec<String> {
    let (h, request) = (site.h.as_ref(), ask.to_json());
    let found = (site.worker)
        .candidates(h, &request, &Value::Null, wanted, None)
        .await;
    let mut hosts: Vec<_> = (found.unwrap().iter())
        .map(|pair| pair["host"].as_str().unwrap().to_owned())
        .collect();
    hosts.sort_unstable();
    hosts
}

/// One look of `site` at the accepted request for the build `id`.
pub(super) async fn look(site: &Site, id: &str) -> Result<bool> {
    site.worker.place_accepted(&site.h, &key(id)).await
}

pub(super) async fn accept(site: &Site, ask: &Message) -> Result<String> {
    let reply = site.worker.request(site.h.clone(), ask).await?;
    Ok(reply.value.unwrap()["id"].as_str().unwrap().to_owned())
}

#[tokio::test(start_paused = true)]
async fn ready_placement_keeps_the_original_scope_and_rechecks_the_chosen_mac() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let ask = either();
    let route = async || a.worker.route(a.h.as_ref(), &ask).await.unwrap();
    assert_eq!(route().await.as_deref(), Some(LINUX));
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    assert_eq!(route().await, None);
    assert_eq!(accept(&a, &ask).await.unwrap(), FIRST);
    let (got, snapshot) = tokio::join!(look(&a, FIRST), answer(&memory, MAC));
    assert!(!got.unwrap());
    assert_eq!(snapshot.env.about, ask.env.about);
    assert_eq!(snapshot.body["author"], LINUX);
    assert_eq!(hosts(&snapshot), [LINUX, MAC]);
    b.worker.admit();
    let _busy = b.worker.slots.acquire().await.unwrap();
    // It is eligible no more, and the one that accepted the ask chooses.
    offer(&memory, MAC, json!([]), 0).await;
    assert!(!look(&b, FIRST).await.unwrap());
    assert!(is_unplaced(&get(b.h.as_ref(), FIRST).await.unwrap().value));
    offer(&memory, MAC, json!(["demo"]), 0).await;
    assert!(look(&b, FIRST).await.unwrap());
    assert!(look(&a, FIRST).await.unwrap());
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["asked"]["request"], ask.to_json());
    assert_eq!(row["ready_placement"], "room for both queues");
    assert_eq!(
        (&row["host"], &row["platform"], &row["arch"]),
        (&json!(MAC), &json!("macos"), &json!("aarch64"))
    );
    // The same request again, at any builder and with the switch off.
    for site in [&a, &b] {
        let reply = site.worker.request(site.h.clone(), &ask).await.unwrap();
        assert!(reply.repeated);
    }
    assert_eq!(b.h.doc_keys(PREFIX).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn ready_placement_rejects_an_unlisted_answer_and_preserves_pins() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let mut ask = placement::role_request(FIRST);
    accept(&a, &ask).await.unwrap();
    let (got, snapshot) = tokio::join!(look(&a, FIRST), answer(&memory, MAC));
    assert!(got.is_err());
    assert_eq!(snapshot.body["platform"], "linux");
    assert_eq!(snapshot.body["candidates"].as_array().unwrap().len(), 1);
    let h = a.h.as_ref();
    ask = placement::role_request(SECOND);
    ask.body["host"] = LINUX.into();
    assert!(
        a.worker
            .accept_ready(h, &ask, None)
            .await
            .unwrap()
            .is_none()
    );
    let host = a.worker.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
}

/// The contract gives a Ready no checkout, so the service refuses one before it is routed. The
/// key is a good one of the ask's own task: nothing else is wrong with it.
#[tokio::test(start_paused = true)]
async fn the_service_refuses_a_ready_that_names_a_checkout() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let service = a.serve().await;
    let bridge = memory.connect("bridge.host-a");
    for (id, tree, state) in [
        (SECOND, json!(format!("{LINUX}=demo=12=test")), "refused"),
        (THIRD, Value::Null, "accepted"),
    ] {
        let mut ask = ready(id);
        ask.id = Some(format!("ask-{id}"));
        ask.body["test"] = json!({"release":true});
        if tree.is_string() {
            ask.body["tree"] = tree;
        }
        let until = clock.now() + seconds(60);
        let said = reply(bridge.request(ask, until).await);
        assert_eq!(said.body["state"], state, "{}", said.body);
        let made = a.h.doc_get(&key(id)).await.unwrap();
        assert_eq!(made.is_some(), state == "accepted");
    }
    service.stop().await.unwrap();
}

fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

async fn drain(memory: &MemoryHub, host: &str, state: &str) {
    let h = memory.connect(&format!("builder.{host}"));
    let name = format!("doc.builder.control.{host}");
    owner::replace(&h, &name, json!({"state":state}))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_placement_ask_ends_with_the_live_wait() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    a.worker.lane.cfg.waits.set(Waits {
        ready_placement: true,
        ready_ask: std::time::Duration::from_secs(12),
        ..Waits::default()
    });
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    accept(&a, &either()).await.unwrap();
    let (_, asked) = tokio::join!(look(&a, FIRST), answer(&memory, LINUX));
    assert_eq!(asked.env.until.unwrap() - clock.now(), seconds(12));
}

#[tokio::test(start_paused = true)]
async fn a_tester_lives_as_long_as_its_own_sign_says() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    let tester = memory.connect("tester.host-a");
    let name = format!("doc.tester.alive.{LINUX}");
    for (change, age, lives) in [
        (json!({}), 90, true),
        (json!({}), 91, false),
        (json!({"silent_after":1}), 60, false),
        (json!({"silent_after":5}), 120, true),
        (json!({"silent_after":0}), 0, false),
        (json!({"unit":"builder"}), 0, false),
        (json!({"host":MAC}), 0, false),
        (json!({"id":null}), 0, false),
        (json!({"id":""}), 0, false),
        (json!({"version":""}), 0, false),
        (json!({"at":"now"}), 0, false),
        (json!({"started_at":"2026-12-18"}), 0, false),
    ] {
        let mut sign = tester_sign(LINUX, utc_stamp(clock.now()));
        for (k, v) in change.as_object().unwrap() {
            sign[k] = v.clone();
        }
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        owner::replace(&tester, &name, sign).await.unwrap();
        clock.advance(seconds(age));
        super::sign(a.h.as_ref(), LINUX).await;
        let builder = json!({"host":LINUX,"owner":0,"holds_secs":120,"runs":true,
            "buildable_repositories":["demo"]});
        let own = format!("doc.builder.sign.{LINUX}");
        owner::replace(a.h.as_ref(), &own, builder).await.unwrap();
        let found = pairs(&a, &either(), For::Ask).await;
        assert_eq!(!found.is_empty(), lives, "{change} {age}");
    }
}

/// Either half of a pair can drain.
#[tokio::test(start_paused = true)]
async fn a_draining_pair_is_only_the_fallback_and_is_looked_at_again_on_delivery() {
    for (n, half) in ["builder", "tester"].into_iter().enumerate() {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        offer(&memory, MAC, json!(["demo"]), 8).await;
        let drains = async |host: &str, on: bool| match half {
            "builder" => drain(&memory, host, if on { "draining" } else { "active" }).await,
            _ => {
                let t = memory.connect(&format!("tester.{host}"));
                let name = format!("doc.tester.resources.{host}");
                let mut r = t.doc_get(&name).await.unwrap().unwrap().value;
                r["draining"] = on.into();
                owner::replace(&t, &name, r).await.unwrap();
            }
        };
        let ask = either();
        drains(LINUX, true).await;
        assert_eq!(pairs(&a, &ask, For::Ask).await, [MAC], "{half}");
        assert_eq!(pairs(&a, &ask, For::Recovery).await, [MAC], "{half}");
        // With no active pair both count, and the one that was chosen takes it.
        drains(MAC, true).await;
        assert_eq!(pairs(&a, &ask, For::Ask).await, [LINUX, MAC], "{half}");
        assert!(pairs(&a, &ask, For::Recovery).await.is_empty(), "{half}");
        a.worker.admit();
        let _busy = a.worker.slots.acquire().await.unwrap();
        accept(&a, &ask).await.unwrap();
        if n == 0 {
            let (got, _) = tokio::join!(look(&a, FIRST), answer(&memory, LINUX));
            assert!(got.unwrap());
            assert_eq!(get(a.h.as_ref(), FIRST).await.unwrap().value["host"], LINUX);
            continue;
        }
        // The other one is back right after the choice.
        let gate = memory.gate(&format!("put:{}", key(FIRST)));
        let back = async {
            answer(&memory, LINUX).await;
            gate.reached().await;
            drains(MAC, false).await;
            gate.open();
        };
        let (got, ()) = tokio::join!(look(&a, FIRST), back);
        assert!(got.is_err());
        assert!(is_unplaced(&get(a.h.as_ref(), FIRST).await.unwrap().value));
        let (got, _) = tokio::join!(look(&a, FIRST), answer(&memory, MAC));
        assert!(!got.unwrap());
    }
}

/// A tester on Windows cannot read the files of a placed build yet.
#[tokio::test(start_paused = true)]
async fn no_ready_is_placed_on_windows() {
    let (memory, _) = setup();
    let mut a = Site::new(&memory, LINUX).await;
    let mut cfg = a.worker.lane.cfg.clone();
    let peer = json!({"platform":"windows","arch":"x86_64"});
    cfg.peers
        .insert(MAC.into(), serde_json::from_value(peer).unwrap());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = a.worker.lane.exec.clone();
    lane.arch = a.worker.lane.arch.clone();
    a.worker = Worker::new(lane);
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let mut ask = either();
    ask.body["ready_alternatives"] = json!([{"platform":"windows","arch":"x86_64"}]);
    for wanted in [For::Ask, For::Recovery] {
        assert_eq!(pairs(&a, &ask, wanted).await, [LINUX]);
    }
    // One for Windows alone keeps its former way.
    ask.body["platform"] = "windows".into();
    let h = a.h.as_ref();
    assert!(
        a.worker
            .accept_ready(h, &ask, None)
            .await
            .unwrap()
            .is_none()
    );
}

/// The sign names a repository for any of its units.
#[tokio::test(start_paused = true)]
async fn a_pair_needs_the_unit_itself_on_its_own_host() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let other = RECIPE.replace("unit='demo'", "unit='other'");
    let found = async || pairs(&a, &either(), For::Ask).await;
    assert_eq!(found().await, [LINUX, MAC]);
    // Just that unit goes there.
    installs(&memory, MAC, &json!({"demo":{"other":other}})).await;
    assert_eq!(found().await, [LINUX]);
    // The unit has no step for that host.
    let linux = format!("{RECIPE}arch=['x86_64']\n");
    installs(&memory, MAC, &json!({"demo":{"demo":linux}})).await;
    assert_eq!(found().await, [LINUX]);
    // The one who asks needs no recipe of its own.
    installs(&memory, MAC, &json!({"demo":{"demo":RECIPE}})).await;
    let own = a.worker.lane.cfg.installed_recipes("demo").join("demo");
    fs::remove_file(own).unwrap();
    assert_eq!(found().await, [MAC]);
}

#[tokio::test(start_paused = true)]
async fn a_builder_tells_which_units_it_has() {
    let (memory, _) = setup();
    let b = Site::new(&memory, MAC).await;
    let dir = b.worker.lane.cfg.installed_recipes("demo");
    let other = RECIPE.replace("unit='demo'", "unit='other'");
    fs::write(dir.join("other"), other).unwrap();
    fs::write(
        dir.join("linux"),
        RECIPE.replace("unit='demo'", "unit='linux'") + "arch=['x86_64']\n",
    )
    .unwrap();
    b.worker.admit();
    let units = async || {
        b.worker.share_placements(b.h.as_ref(), None).await.unwrap();
        let name = format!("doc.builder.recipes.{MAC}");
        let listed = b.h.doc_get(&name).await.unwrap().unwrap().value;
        let units = listed["repositories"]["demo"].as_object().unwrap().clone();
        for digest in units.values() {
            let text = format!("doc.builder.recipe-text.{}", digest.as_str().unwrap());
            assert!(b.h.doc_get(&text).await.unwrap().is_some());
        }
        units.keys().cloned().collect::<Vec<_>>()
    };
    assert_eq!(units().await, ["demo", "other"]);
    fs::remove_file(dir.join("demo")).unwrap();
    assert_eq!(units().await, ["other"]);
}

/// A step of the unit that has the name of a generated check fails in the checkout.
#[tokio::test(start_paused = true)]
async fn a_reserved_name_counts_over_all_offered_pairs() {
    let (memory, _) = setup();
    let mut a = Site::new(&memory, LINUX).await;
    a.set_judge(Some("hgl-ai")).await;
    let recipe = RECIPE.replace("repo='demo'", "repo='hgl-ai'")
        + "[[step]]\nname='checks-units'\narch=['x86_64']\nrun='true'\n";
    let dir = a.worker.lane.cfg.installed_recipes("hgl-ai");
    fs::write(dir.join("demo"), &recipe).unwrap();
    for host in [LINUX, MAC] {
        offer(&memory, host, json!(["hgl-ai"]), 0).await;
        installs(&memory, host, &json!({"hgl-ai":{"demo":recipe}})).await;
    }
    let mut ask = either();
    ask.body["repo"] = "hgl-ai".into();
    ask.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
    assert_eq!(pairs(&a, &ask, For::Ask).await, [MAC]);
    // Alone it stays, and the checkout names the step.
    ask.body
        .as_object_mut()
        .unwrap()
        .remove("ready_alternatives");
    assert_eq!(pairs(&a, &ask, For::Ask).await, [LINUX]);
}

#[tokio::test(start_paused = true)]
async fn a_configured_second_judge_repository_screens_reserved_names_in_ready_placement() {
    let (memory, _) = setup();
    let mut a = Site::new(&memory, LINUX).await;
    a.set_judge(Some("second")).await;
    let make_recipe = |repo: &str| {
        RECIPE.replace("repo='demo'", &format!("repo='{repo}'"))
            + "[[step]]\nname='checks-units'\narch=['x86_64']\nrun='true'\n"
    };
    let second_recipe = make_recipe("second");
    let home_recipe = make_recipe("hgl-ai");
    for (repo, text) in [("second", &second_recipe), ("hgl-ai", &home_recipe)] {
        let dir = a.worker.lane.cfg.installed_recipes(repo);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("demo"), text).unwrap();
    }
    for host in [LINUX, MAC] {
        offer(&memory, host, json!(["second", "hgl-ai"]), 0).await;
        installs(
            &memory,
            host,
            &json!({"second":{"demo":second_recipe},"hgl-ai":{"demo":home_recipe}}),
        )
        .await;
    }
    let ask_for = |repo: &str| {
        let mut ask = either();
        ask.body["repo"] = repo.into();
        ask.env.about.as_mut().unwrap().repo = Some(repo.into());
        ask
    };
    // The configured judge screens out LINUX's reserved checks-units step.
    assert_eq!(pairs(&a, &ask_for("second"), For::Ask).await, [MAC]);
    // Unjudged hgl-ai keeps both hosts.
    assert_eq!(pairs(&a, &ask_for("hgl-ai"), For::Ask).await, [LINUX, MAC]);
    // Clearing judge_repository leaves both hosts available for second as well.
    a.set_judge(None).await;
    assert_eq!(pairs(&a, &ask_for("second"), For::Ask).await, [LINUX, MAC]);
}

/// Two builders look at one request, and see its pairs at different times.
#[tokio::test(start_paused = true)]
async fn one_saved_choice_places_a_ready_and_another_replaces_it_only_as_a_whole() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let ask = either();
    accept(&a, &ask).await.unwrap();
    // The one that accepted it is away, so both of them choose. The first save counts.
    clock.advance(seconds(120));
    offer(&memory, MAC, json!(["demo"]), 0).await;
    a.worker.admit();
    b.worker.admit();
    let _busy = (
        a.worker.slots.acquire().await.unwrap(),
        b.worker.slots.acquire().await.unwrap(),
    );
    let gate = memory.gate(&format!("put:{}", key(FIRST)));
    let first = async {
        answer(&memory, MAC).await;
        gate.reached().await;
        // The pair of the first choice is out of sight, and back once another one is saved.
        offer(&memory, MAC, json!([]), 0).await;
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let (got, _) = tokio::join!(look(&a, FIRST), answer(&memory, LINUX));
        assert!(got.unwrap());
        offer(&memory, MAC, json!(["demo"]), 0).await;
        gate.open();
    };
    let (got, ()) = tokio::join!(look(&b, FIRST), first);
    assert!(!got.unwrap());
    assert!(look(&b, FIRST).await.unwrap());
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["host"], LINUX);
    assert_eq!(a.h.doc_keys(PREFIX).await.unwrap().len(), 1);
}

/// The other way round: both hosts begin by a choice that named them.
#[tokio::test(start_paused = true)]
async fn a_choice_that_is_replaced_during_its_delivery_makes_one_build() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    accept(&a, &either()).await.unwrap();
    for site in [&a, &b] {
        site.worker.admit();
    }
    let _busy = (
        a.worker.slots.acquire().await.unwrap(),
        b.worker.slots.acquire().await.unwrap(),
    );
    let (got, _) = tokio::join!(look(&a, FIRST), answer(&memory, MAC));
    assert!(!got.unwrap());
    let gate = memory.gate(&format!("put:{}", key(FIRST)));
    let other = async {
        gate.reached().await;
        offer(&memory, MAC, json!([]), 0).await;
        let (got, _) = tokio::join!(look(&a, FIRST), answer(&memory, LINUX));
        assert!(got.unwrap());
        offer(&memory, MAC, json!(["demo"]), 0).await;
        gate.open();
    };
    let (got, ()) = tokio::join!(look(&b, FIRST), other);
    assert!(!got.unwrap());
    assert!(look(&b, FIRST).await.unwrap());
    assert_eq!(get(a.h.as_ref(), FIRST).await.unwrap().value["host"], LINUX);
    assert!(b.worker.active.lock().unwrap().is_empty());
}

fn retry(of: &str, sender: &str) -> Message {
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.env.id = format!("again-{of}");
    again.env.sender = sender.into();
    again.body = json!({"id":of});
    again
}

/// The ended build `id` of `host` for `ask`, which did not run.
async fn unrun(site: &Site, id: &str, ask: &Message) -> Value {
    let mut row = site
        .worker
        .initial(site.h.as_ref(), id, json!({"request":ask.to_json()}));
    row["status"] = "not-run".into();
    row["ended_at"] = row["started_at"].clone();
    row["published"] = true.into();
    owner::replace(site.h.as_ref(), &key(id), row.clone())
        .await
        .unwrap();
    row
}

/// The switch is read again at any time, also between the acceptance and the build.
#[tokio::test(start_paused = true)]
async fn an_accepted_retry_stands_after_the_switch_is_off_there() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    b.worker.admit();
    let _busy = b.worker.slots.acquire().await.unwrap();
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let old = unrun(&a, FIRST, &either()).await;
    let again = retry(FIRST, "bridge.host-a");
    assert_eq!(a.worker.route(a.h.as_ref(), &again).await.unwrap(), None);
    let id = accept(&a, &again).await.unwrap();
    a.worker.lane.cfg.waits.set(Waits::default());
    let (got, _) = tokio::join!(look(&a, &id), answer(&memory, MAC));
    assert!(!got.unwrap());
    // Eligibility is looked at again all the same.
    offer(&memory, MAC, json!([]), 0).await;
    assert!(!look(&b, &id).await.unwrap());
    offer(&memory, MAC, json!(["demo"]), 0).await;
    assert!(look(&b, &id).await.unwrap());
    let next = get(b.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(next["host"], MAC);
    assert_eq!(next["ready_placement"], "room for both queues");
    assert_eq!(next["asked"], old["asked"]);
    assert_eq!(next["again_of"], FIRST);
}

#[tokio::test(start_paused = true)]
async fn a_retry_keeps_the_pin_of_the_first_ask_but_not_a_pass_of_the_kit() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let mut ask = either();
    ask.env.host = Some(LINUX.into());
    let old = unrun(&a, FIRST, &ask).await;
    let (h, again) = (a.h.as_ref(), retry(FIRST, "bridge.host-a"));
    let accepted = async || a.worker.accept_ready(h, &again, Some(&old)).await.unwrap();
    assert!(accepted().await.is_none());
    let pinned = a.worker.route(h, &again).await.unwrap();
    assert_eq!(pinned.as_deref(), Some(LINUX));
    // The same record, but the kit passed the ask there while placement was off.
    give(h, &ask, LINUX, true, 0).await;
    assert_eq!(a.worker.route(h, &again).await.unwrap(), None);
    assert!(accepted().await.is_some());
}

/// The coordinator's service: one loop for its own work and for what others ask of it.
struct Coordinator {
    old: String,
    said: tokio::sync::mpsc::UnboundedSender<Message>,
}

#[async_trait]
impl hgl_ai_kit::Unit for Coordinator {
    async fn request(&self, ctx: &hgl_ai_kit::Ctx, m: &Message) -> Reply {
        if m.env.kind == "req.coordinator.ready-placement" {
            let host = &m.body["candidates"][0]["host"];
            return Reply::value(json!({"host":host,"reason":"the only pair"}));
        }
        // As its dispatch asks for a build that was not run, and waits for the answer.
        let again = Draft::new("req.builder.again", json!({"id":self.old}))
            .v(2)
            .id(format!("again-{}", self.old));
        let until = ctx.hub.clock().now() + seconds(45);
        self.said
            .send(*reply(ctx.hub.request(again, until).await))
            .unwrap();
        Reply::accepted()
    }
}

/// Both services by the kit's own loops. Nobody moves the time, so a circle would never end.
/// A new Ready comes at the same time as the retry that the coordinator asks for.
#[tokio::test(start_paused = true)]
async fn an_automatic_retry_and_a_new_ready_are_placed_while_the_coordinator_waits_for_its_answer()
{
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let old = unrun(&a, FIRST, &either()).await;
    a.worker.admit();
    let _busy = a.worker.slots.acquire().await.unwrap();
    let (said, mut answers) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = hgl_ai_kit::Service::new(
        "coordinator",
        "0.1.0",
        Arc::new(memory.connect("coordinator")),
    )
    .boot(clock.now(), None)
    .started(clock.now())
    .start(Coordinator {
        old: FIRST.into(),
        said,
    })
    .await
    .unwrap();
    let builder = a.serve().await;
    let controller = memory.connect("bridge.host-a");
    let tick = Draft::new("req.coordinator.again", json!({})).from_seat("controller", "controller");
    let mut ask = ready(SECOND);
    ask.body["test"] = json!({"release":true});
    let work = async {
        let until = clock.now() + seconds(60);
        let (done, new) = tokio::join!(
            controller.request(tick, until),
            controller.request(ask, until)
        );
        reply(done);
        let new = reply(new);
        assert_eq!(new.body["state"], "accepted", "{}", new.body);
        let mut rows = a.h.doc_watch(&key(SECOND)).await.unwrap();
        let mut row = Value::Null;
        while !row["ready_placement"].is_string() {
            row = rows.next().await.unwrap().unwrap().value;
        }
        assert_eq!(row["ready_placement"], "the only pair");
        let answer = answers.recv().await.unwrap();
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        let id = answer.body["value"]["id"].as_str().unwrap().to_owned();
        let mut rows = a.h.doc_watch(&key(&id)).await.unwrap();
        loop {
            let row = rows.next().await.unwrap().unwrap().value;
            if !is_unplaced(&row) {
                break row;
            }
        }
    };
    let next = tokio::select! {
        next = work => next,
        () = a.worker.follow_fences(&a.h) => unreachable!(),
    };
    assert_eq!(next["asked"], old["asked"]);
    assert_eq!(next["ready_placement"], "the only pair");
    assert_eq!(next["automatic_retry"], true);
    assert_eq!(a.h.doc_keys(PREFIX).await.unwrap().len(), 3);
    builder.stop().await.unwrap();
    coordinator.stop().await.unwrap();
}

/// Refused at once without a pair, and accepted only once. A stop between the record and its
/// start, or a peer that looks first, loses nothing.
#[tokio::test(start_paused = true)]
async fn an_accepted_retry_is_kept_until_its_build_starts() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    unrun(&a, FIRST, &either()).await;
    let again = retry(FIRST, "coordinator");
    drain(&memory, LINUX, "draining").await;
    assert!(a.worker.request(a.h.clone(), &again).await.is_err());
    drain(&memory, LINUX, "active").await;
    let mut ids = BTreeSet::new();
    for _ in 0..2 {
        let reply = a.worker.request(a.h.clone(), &again).await.unwrap();
        ids.insert(reply.value.unwrap()["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(ids.len(), 1);
    let id = ids.pop_first().unwrap();
    let read = async || get(a.h.as_ref(), &id).await.unwrap().value;
    assert!(is_unplaced(&read().await));
    // Nothing but its placement starts it, also at a start or a handover.
    for site in [&a, &b] {
        site.worker.admit();
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        site.worker.adopt(&site.h).await.unwrap();
        site.worker.start_queued(site.h.clone(), &id).await.unwrap();
        site.worker.drained().await;
        assert!(is_unplaced(&read().await));
    }
    assert!(!look(&b, &id).await.unwrap());
    let mut row = read().await;
    row.as_object_mut().unwrap().remove("placing");
    row["ready_placement"] = "room".into();
    owner::replace(a.h.as_ref(), &key(&id), row).await.unwrap();
    assert!(look(&b, &id).await.unwrap());
    let _busy = a.worker.slots.acquire().await.unwrap();
    assert!(look(&a, &id).await.unwrap());
    assert!(a.worker.active.lock().unwrap().contains_key(&id));
    // The same request again finds that build.
    let reply = a.worker.request(a.h.clone(), &again).await.unwrap();
    assert_eq!(reply.value.unwrap()["id"], id);
    assert!(!is_unplaced(&read().await));
}

/// The ID of an accepted request is its own before there is a build. One that got a record at
/// the same time never starts, and the request is still placed.
#[tokio::test(start_paused = true)]
async fn no_other_build_gets_the_id_of_an_accepted_request() {
    for retried in [false, true] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        a.worker.admit();
        let _busy = a.worker.slots.acquire().await.unwrap();
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let old = unrun(&a, FIRST, &either()).await;
        let mut ask = match retried {
            true => retry(FIRST, "coordinator"),
            false => placement::role_request(SECOND),
        };
        let id = match retried {
            true => next_id(&ask, "again"),
            false => SECOND.to_owned(),
        };
        let mut other = either();
        other.env.id = "other".into();
        other.body["id"] = id.clone().into();
        let h = a.h.as_ref();
        let row = a.worker.initial(h, &id, json!({"request":other.to_json()}));
        // One that is submitted between the note and the record.
        let gate = memory.gate(&format!("create:{}", key(&id)));
        let submission = async {
            gate.reached().await;
            owner::replace(h, &key(&id), row.clone()).await.unwrap();
            gate.open();
        };
        let (got, ()) = tokio::join!(accept(&a, &ask), submission);
        assert_eq!(got.unwrap(), id);
        for status in ["queued", "not-run"] {
            let mut row = row.clone();
            row["status"] = status.into();
            assert!(a.worker.submit(a.h.clone(), row).await.is_err());
            assert!(is_unplaced(&get(h, &id).await.unwrap().value));
        }
        assert!(absent::events(&memory, "evt.builder.not_run").is_empty());
        // Nor is another request answered by this one.
        assert!(accept(&a, &other).await.is_err());
        if !retried {
            ask.body["issue"] = 73.into();
            assert!(accept(&a, &ask).await.is_err());
        }
        let (got, _) = tokio::join!(look(&a, &id), answer(&memory, LINUX));
        assert!(got.unwrap());
        let made = get(h, &id).await.unwrap().value;
        assert_eq!(made["status"], "queued");
        assert_eq!(
            made["again_of"],
            if retried { json!(FIRST) } else { Value::Null }
        );
        if retried {
            assert_eq!(made["asked"], old["asked"]);
        }
    }
}

/// Its asker waits for a record, also where there is nothing left to build.
#[tokio::test(start_paused = true)]
async fn an_accepted_ready_that_is_stopped_ends_with_a_record() {
    for how in ["cancel", "closed", "end"] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        a.worker.admit();
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let mut ask = either();
        ask.body["issue"] = 72.into();
        ask.env.about.as_mut().unwrap().issue = Some(72);
        if how == "closed" {
            // Its second life, as only an end after another one counts without a landing.
            ended_once((&memory, a.h.as_ref()), ("demo", 72)).await;
            ask.body["life"] = 2.into();
        }
        accept(&a, &ask).await.unwrap();
        // The pair is gone since.
        offer(&memory, LINUX, json!([]), 0).await;
        assert!(look(&a, FIRST).await.is_err());
        match how {
            "cancel" => {
                let lander = memory.connect("lander");
                let mark =
                    json!({"id":FIRST,"reason":format!("ended: replaced by {}", "a".repeat(40))});
                lander
                    .doc_create(&format!("doc.lander.cancel.{FIRST}"), mark)
                    .await
                    .unwrap();
            }
            "closed" => {
                let at = (&memory, a.h.as_ref());
                let closed = decided(at, "closed", ("demo", 72), 50).await;
                a.worker.handle(a.h.clone(), &closed).await.unwrap();
            }
            _ => {
                let ov = json!({"way":"end","reason":"not needed","item":{"id":FIRST}});
                let mut m = placement::gate();
                m.body = ov.clone();
                let ov = serde_json::from_value(ov).unwrap();
                a.worker.way(a.h.clone(), &m, &ov).await.unwrap();
            }
        }
        assert!(look(&a, FIRST).await.unwrap(), "{how}");
        let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "not-run", "{how}");
        assert_eq!(row["published"], true, "{how}");
        assert_eq!(
            absent::events(&memory, "evt.builder.not_run").len(),
            1,
            "{how}"
        );
    }
}

async fn mark(memory: &MemoryHub, id: &str) -> Value {
    let mark = json!({"id":id,"reason":format!("ended: replaced by {}", "a".repeat(40))});
    let lander = memory.connect("lander");
    lander
        .doc_create(&format!("doc.lander.cancel.{id}"), mark.clone())
        .await
        .unwrap();
    mark
}

/// The lander's scan reads the builds alone, and marks what it finds there. So an accepted
/// Ready is one before its asker has the answer, and a stop holds once a pair is back.
#[tokio::test(start_paused = true)]
async fn a_newer_push_stops_a_ready_that_waits_for_a_pair() {
    for retried in [false, true] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        a.worker.admit();
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let ask = match retried {
            true => {
                unrun(&a, FIRST, &either()).await;
                retry(FIRST, "coordinator")
            }
            false => either(),
        };
        let id = accept(&a, &ask).await.unwrap();
        let row = get(a.h.as_ref(), &id).await.unwrap().value;
        let mut contracts = Contracts::built().unwrap();
        let errors = contracts.check_value("doc.builder.build.v2", &row);
        assert!(errors.is_empty(), "{errors:?}");
        // What `automatic` and `replaced` of the lander go by.
        let body = &row["asked"]["request"]["body"];
        assert_eq!((&row["id"], &row["status"]), (&json!(id), &json!("queued")));
        assert!(
            ["repo", "head", "purpose"]
                .iter()
                .all(|k| row[k] == body[k])
        );
        assert!(row["retry_of"].is_null() && row["replaces"].is_null());
        assert_eq!(row["automatic_retry"] == true, retried);
        // The only pair is gone, and the next push comes.
        offer(&memory, LINUX, json!([]), 0).await;
        assert!(look(&a, &id).await.is_err());
        let mark = mark(&memory, &id).await;
        let mut stop = either();
        stop.env.kind = "req.builder.cancel".into();
        stop.env.v = 1;
        stop.env.sender = "lander".into();
        stop.env.seat = None;
        stop.env.seat_parts = None;
        stop.body = mark.clone();
        a.worker.request(a.h.clone(), &stop).await.unwrap();
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        assert!(look(&a, &id).await.unwrap());
        let row = get(a.h.as_ref(), &id).await.unwrap().value;
        assert_eq!(
            (&row["status"], &row["reason"]),
            (&json!("not-run"), &mark["reason"])
        );
        assert!(a.worker.active.lock().unwrap().is_empty());
    }
}

/// A stop of the former build ends the coordinator's retry, and none that an operator wants.
#[tokio::test(start_paused = true)]
async fn an_operators_retry_of_a_stopped_ready_is_placed() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    a.worker.admit();
    let _busy = a.worker.slots.acquire().await.unwrap();
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let mut ask = either();
    ask.body["issue"] = 72.into();
    ask.env.about.as_mut().unwrap().issue = Some(72);
    // Its second life, as only an end after another one counts without a landing.
    ended_once((&memory, a.h.as_ref()), ("demo", 72)).await;
    ask.body["life"] = 2.into();
    unrun(&a, FIRST, &ask).await;
    let why = mark(&memory, FIRST).await["reason"].clone();
    let refused = accept(&a, &retry(FIRST, "coordinator")).await.unwrap_err();
    assert_eq!(refused.to_string(), why.as_str().unwrap());
    let id = accept(&a, &retry(FIRST, "operator")).await.unwrap();
    let (got, _) = tokio::join!(look(&a, &id), answer(&memory, LINUX));
    assert!(got.unwrap());
    let row = get(a.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["status"], "queued");
    assert!(
        a.worker
            .stopped(a.h.as_ref(), &mut row.clone())
            .await
            .unwrap()
            .is_none()
    );
    // The end of its task still counts.
    let closed = decided((&memory, a.h.as_ref()), "closed", ("demo", 72), 50).await;
    a.worker.handle(a.h.clone(), &closed).await.unwrap();
    assert!(a.worker.over(a.h.as_ref(), &row).await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_ready_without_a_life_is_placed_after_cleanup() {
    let (memory, _) = setup();
    let site = Site::scripted(&memory, LINUX).await;
    let h = site.h.as_ref();
    enable(&site);
    site.worker.admit();
    let _busy = site.worker.slots.acquire().await.unwrap();
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    had_place(h, LINUX, "demo", 12).await;
    let end = decided((&memory, h), "landed", ("demo", 12), 5).await;
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    let evt = h.stream_state(landing::EVT).await.unwrap();
    let part = json!({"builds":[],"landed_seq":5,"landed_evt":evt.created});
    let landed = site.worker.record_landing(h, "demo", 12, part);
    landed.await.unwrap();
    let name = landing::landing(h, "demo", 12);
    let saved = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(saved.value["done"], true);
    pass_place(&memory);

    let ask = placement::role_request(SECOND);
    assert!(ask.body.get("life").is_none());
    assert_eq!(accept(&site, &ask).await.unwrap(), SECOND);
    let placement = look(&site, SECOND);
    tokio::pin!(placement);
    let placed = tokio::select! {
        result = &mut placement => result,
        _ = answer(&memory, LINUX) => placement.await,
    };
    assert!(placed.unwrap());
    let row = get(h, SECOND).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    assert_eq!(row["ready_placement"], "room for both queues");
    assert!(row["not_run_cause"].is_null(), "{row}");
}

/// Only a new build has to know how far EVT is.
#[tokio::test(start_paused = true)]
async fn a_request_that_was_accepted_is_answered_again_without_a_look_at_evt() {
    for placed in [false, true] {
        let (memory, _) = setup();
        let mut a = Site::new(&memory, LINUX).await;
        if placed {
            enable(&a);
        }
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let ask = either();
        if placed {
            accept(&a, &ask).await.unwrap();
        } else {
            unrun(&a, FIRST, &ask).await;
        }
        let kept = get(a.h.as_ref(), FIRST).await.unwrap().value;
        let hub = a.h.clone();
        a.h = Faulty::picked(&hub, |call, _, _| match call {
            "stream" => Fault::Away,
            _ => Fault::No,
        });
        assert_eq!(accept(&a, &ask).await.unwrap(), FIRST, "{placed}");
        let now = get(hub.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(now["admitted"], kept["admitted"], "{placed}");
        assert_eq!(now["admitted"].is_object(), placed);
    }
}

/// The kit gives a request again with a later time if its answer was lost.
#[tokio::test(start_paused = true)]
async fn a_retry_that_is_delivered_again_later_keeps_its_id() {
    for sender in ["coordinator", "operator"] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        unrun(&a, FIRST, &either()).await;
        let mut again = retry(FIRST, sender);
        let id = accept(&a, &again).await.unwrap();
        again.env.time += seconds(3600);
        assert_eq!(a.worker.route(a.h.as_ref(), &again).await.unwrap(), None);
        assert_eq!(accept(&a, &again).await.unwrap(), id, "{sender}");
        assert_eq!(a.h.doc_keys(PREFIX).await.unwrap().len(), 2, "{sender}");
    }
}

/// Neither of two retries of the coordinator waits for the other. The one that is not needed
/// any more keeps its record, and nobody is told that the ask was not run.
#[tokio::test(start_paused = true)]
async fn of_two_accepted_retries_of_the_coordinator_the_first_is_placed() {
    // An operator can ask for the first one. Its end without a result answers nobody.
    for (sender, ends) in [
        ("coordinator", "pass"),
        ("coordinator", "not-run"),
        ("operator", "not-run"),
    ] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        enable(&a);
        a.worker.admit();
        let _busy = a.worker.slots.acquire().await.unwrap();
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        unrun(&a, FIRST, &either()).await;
        let mut ids = BTreeSet::new();
        for n in 0..2 {
            let mut again = retry(FIRST, "coordinator");
            again.env.id = format!("again-{n}");
            ids.insert(accept(&a, &again).await.unwrap());
        }
        let (first, second) = (ids.pop_first().unwrap(), ids.pop_first().unwrap());
        assert!(!look(&a, &second).await.unwrap());
        if sender == "operator" {
            let mut made = get(a.h.as_ref(), &first).await.unwrap().value;
            made.as_object_mut().unwrap().remove("automatic_retry");
            owner::replace(a.h.as_ref(), &key(&first), made)
                .await
                .unwrap();
        }
        let (got, _) = tokio::join!(look(&a, &first), answer(&memory, LINUX));
        assert!(got.unwrap());
        assert!(!look(&a, &second).await.unwrap());
        let mut made = get(a.h.as_ref(), &first).await.unwrap().value;
        made["status"] = ends.into();
        made["published"] = true.into();
        owner::replace(a.h.as_ref(), &key(&first), made)
            .await
            .unwrap();
        if ends == "pass" {
            assert!(look(&a, &second).await.unwrap());
        } else {
            let choice = async {
                answer(&memory, LINUX).await;
                std::future::pending::<()>().await;
            };
            let got = tokio::select! {
                got = look(&a, &second) => got,
                () = choice => unreachable!(),
            };
            assert!(got.unwrap());
        }
        let row = get(a.h.as_ref(), &second).await.unwrap().value;
        let ended = (&json!("not-run"), &json!(true));
        let goes_on = (&json!("queued"), &Value::Null);
        let wanted = if ends == "pass" { ended } else { goes_on };
        assert_eq!((&row["status"], &row["published"]), wanted, "{sender}");
        assert_eq!(row["ready_placement"].is_string(), ends != "pass");
        assert!(absent::events(&memory, "evt.builder.not_run").is_empty());
    }
}

/// Any builder can place the record once it is there, so an acceptance whose write has no
/// answer is not told as a refusal.
#[tokio::test(start_paused = true)]
async fn an_acceptance_whose_write_has_no_answer_is_no_refusal() {
    for fault in [Fault::Lost, Fault::Away] {
        for again in [false, true] {
            let (memory, clock) = setup();
            let a = Site::new(&memory, LINUX).await;
            enable(&a);
            a.worker.admit();
            let _busy = a.worker.slots.acquire().await.unwrap();
            offer(&memory, LINUX, json!(["demo"]), 0).await;
            let ask = if again {
                unrun(&a, FIRST, &either()).await;
                retry(FIRST, "coordinator")
            } else {
                either()
            };
            let id = if again {
                next_id(&ask, "again")
            } else {
                FIRST.into()
            };
            let lossy = Faulty::at(&a.h, "create", &key(&id), fault, 1);
            let accepts = a.worker.request(lossy, &ask);
            tokio::pin!(accepts);
            // It is known only once the hub answers again.
            assert!(accepts.as_mut().now_or_never().is_none());
            let reply = with_time(&clock, accepts).await.unwrap();
            assert_eq!(reply.value.unwrap()["id"], id.as_str());
            assert_eq!(accept(&a, &ask).await.unwrap(), id);
            let (got, _) = tokio::join!(look(&a, &id), answer(&memory, LINUX));
            assert!(got.unwrap());
            let row = get(a.h.as_ref(), &id).await.unwrap().value;
            assert!(row["ready_placement"].is_string());
        }
    }
}

/// The record of the end is written, and its event fails. Its own builder lives, so no peer
/// takes care of it.
#[tokio::test(start_paused = true)]
async fn the_end_of_an_unplaced_ready_is_told_after_a_failure() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    a.worker.admit();
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    accept(&a, &either()).await.unwrap();
    mark(&memory, FIRST).await;
    memory.cut("evt.builder.not_run", 0);
    assert!(look(&a, FIRST).await.is_err());
    let row = async || get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row().await["status"], "not-run");
    assert_ne!(row().await["published"], true);
    assert!(absent::events(&memory, "evt.builder.not_run").is_empty());
    assert!(look(&a, FIRST).await.unwrap());
    assert_eq!(row().await["published"], true);
    assert_eq!(absent::events(&memory, "evt.builder.not_run").len(), 1);
}

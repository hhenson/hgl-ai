//! Ready routing through the kit with a scripted coordinator reply.
use super::*;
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
        owner::replace(hub,&format!("doc.{unit}.resources.{host}"),
            json!({"host":host,"owner":0,"in_force":{"figures":{"slots":slots}},"used":if waiting>0{slots}else{0},"waiting":waiting})).await.unwrap();
    }
}

fn tester_sign(host: &str, at: String) -> Value {
    json!({"unit":"tester","host":host,"version":"0.1.0","id":"start-1","started_at":at,
        "at":at,"every_s":30})
}

/// What the builder of `host` tells of its recipes: each text by repository and unit.
async fn installs(memory: &MemoryHub, host: &str, recipes: &Value) {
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
    let coordinator = memory.connect("coordinator");
    let mut stream = coordinator.requests("coordinator").await.unwrap();
    let got = stream.next().await.unwrap().unwrap();
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.kind, "req.coordinator.ready-placement");
    let choice = json!({"host":host,"reason":"room for both queues"});
    coordinator
        .answer(&m, Reply::value(choice).body(&m.env.id))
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

#[tokio::test(start_paused = true)]
async fn ready_placement_keeps_the_original_scope_and_rechecks_the_chosen_mac() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let ask = either();
    let route = || a.worker.route(a.h.as_ref(), &ask);
    assert_eq!(route().await.unwrap().as_deref(), Some(LINUX));
    enable(&a);
    enable(&b);
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (got, snapshot) = tokio::join!(route(), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
    assert_eq!(snapshot.env.about, ask.env.about);
    assert_eq!(snapshot.body["author"], LINUX);
    assert_eq!(snapshot.body["candidates"].as_array().unwrap().len(), 2);
    let original = ask.to_json();
    give(b.h.as_ref(), &ask, MAC, true, 0).await;
    let mut ask = ask;
    ask.env.host = Some(MAC.into());
    let mut row = b
        .worker
        .initial(b.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    offer(&memory, MAC, json!([]), 0).await;
    assert!(
        b.worker
            .admit_request(b.h.as_ref(), &ask, &mut row)
            .await
            .is_err()
    );
    offer(&memory, MAC, json!(["demo"]), 0).await;
    b.worker
        .admit_request(b.h.as_ref(), &ask, &mut row)
        .await
        .unwrap();
    assert_eq!(row["asked"]["request"], original);
    assert_eq!(row["ready_placement"], "room for both queues");
    assert_eq!(row["platform"], "macos");
    assert_eq!(row["arch"], "aarch64");
}

#[tokio::test(start_paused = true)]
async fn ready_placement_rejects_an_unlisted_answer_and_preserves_pins() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let mut ask = placement::role_request(FIRST);
    let (got, snapshot) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, MAC));
    assert!(got.is_err());
    assert_eq!(snapshot.body["platform"], "linux");
    assert_eq!(snapshot.body["candidates"].as_array().unwrap().len(), 1);
    ask.body["host"] = LINUX.into();
    assert_eq!(
        a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(LINUX)
    );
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

/// The live wait counts, and never outlasts the one who waits for this builder.
#[tokio::test(start_paused = true)]
async fn the_placement_ask_ends_with_the_live_wait_or_the_asker() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    a.worker.lane.cfg.waits.set(Waits {
        ready_placement: true,
        ready_ask: std::time::Duration::from_secs(12),
        ..Waits::default()
    });
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    for (left, expected) in [(None, 12), (Some(60), 12), (Some(5), 5)] {
        let mut ask = either();
        ask.env.id = format!("ask-{left:?}").replace(['(', ')'], "-");
        ask.env.until = left.map(|n| clock.now() + seconds(n));
        let (got, asked) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, LINUX));
        assert_eq!(got.unwrap().as_deref(), Some(LINUX));
        let until = asked.env.until.unwrap() - clock.now();
        assert_eq!(until, seconds(expected), "{left:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_tester_lives_as_long_as_its_own_sign_says() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    let tester = memory.connect("tester.host-a");
    let name = format!("doc.tester.alive.{LINUX}");
    for (n, (change, age, lives)) in [
        (json!({}), 90, true),
        (json!({}), 91, false),
        (json!({"silent_after":1}), 60, false),
        (json!({"silent_after":5}), 120, true),
        (json!({"silent_after":0}), 0, false),
        (json!({"unit":"builder"}), 0, false),
        (json!({"host":MAC}), 0, false),
        (json!({"id":null}), 0, false),
    ]
    .into_iter()
    .enumerate()
    {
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
        let mut ask = either();
        ask.env.id = format!("ask-{n}");
        let route = a.worker.route(a.h.as_ref(), &ask);
        if lives {
            let (got, _) = tokio::join!(route, answer(&memory, LINUX));
            assert_eq!(got.unwrap().as_deref(), Some(LINUX), "{change} {age}");
        } else {
            let route = tokio::select! {
                got = route => got,
                _ = answer(&memory, LINUX) => panic!("a silent tester: {change} {age}"),
            };
            assert!(route.is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_draining_pair_is_only_the_fallback_and_is_looked_at_again_on_delivery() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 8).await;
    drain(&memory, LINUX, "draining").await;
    let mut ask = either();
    let (got, asked) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
    assert_eq!(hosts(&asked), [MAC]);

    // With no active pair both count, and the one that was chosen takes it.
    drain(&memory, MAC, "draining").await;
    ask.env.id = "all-drain".into();
    let (got, asked) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, LINUX));
    assert_eq!(got.unwrap().as_deref(), Some(LINUX));
    assert_eq!(hosts(&asked).len(), 2);
    give(a.h.as_ref(), &ask, LINUX, false, 0).await;
    let row = || {
        a.worker
            .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}))
    };
    let admit = async || a.worker.admit_request(a.h.as_ref(), &ask, &mut row()).await;
    admit().await.unwrap();
    drain(&memory, MAC, "active").await;
    assert!(admit().await.is_err());
}

/// The sign names a repository for any of its units.
#[tokio::test(start_paused = true)]
async fn a_pair_needs_the_unit_itself_on_its_own_host() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let other = RECIPE.replace("unit='demo'", "unit='other'");
    let asked = async |id: &str, host: &'static str| {
        let mut ask = either();
        ask.env.id = id.into();
        let route = a.worker.route(a.h.as_ref(), &ask);
        let (got, asked) = tokio::join!(route, answer(&memory, host));
        assert_eq!(got.unwrap().as_deref(), Some(host));
        hosts(&asked)
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(asked("both", MAC).await, [LINUX, MAC]);
    // Just that unit goes there.
    installs(&memory, MAC, &json!({"demo":{"other":other}})).await;
    assert_eq!(asked("left", LINUX).await, [LINUX]);
    // The unit has no step for that host.
    let linux = format!("{RECIPE}arch=['x86_64']\n");
    installs(&memory, MAC, &json!({"demo":{"demo":linux}})).await;
    assert_eq!(asked("target", LINUX).await, [LINUX]);
    // The one who asks needs no recipe of its own.
    installs(&memory, MAC, &json!({"demo":{"demo":RECIPE}})).await;
    let own = a.worker.lane.cfg.installed_recipes("demo").join("demo");
    fs::remove_file(own).unwrap();
    assert_eq!(asked("router", MAC).await, [MAC]);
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
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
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
    let (got, asked) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
    assert_eq!(hosts(&asked), [MAC]);
    // Alone it stays, and the checkout names the step.
    ask.env.id = "alone".into();
    ask.body
        .as_object_mut()
        .unwrap()
        .remove("ready_alternatives");
    let (got, _) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, LINUX));
    assert_eq!(got.unwrap().as_deref(), Some(LINUX));
}

/// The kit commits a host after `request_host` returned.
#[tokio::test(start_paused = true)]
async fn only_the_choice_of_the_winning_route_admits_a_ready() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    enable(&b);
    let ask = either();
    let row = || {
        a.worker
            .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}))
    };
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (got, _) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, LINUX));
    assert_eq!(got.unwrap().as_deref(), Some(LINUX));
    // A second chooser before the claim takes over that choice and its reason.
    let other = tokio::select! {
        got = b.worker.route(b.h.as_ref(), &ask) => got.unwrap(),
        _ = answer(&memory, MAC) => panic!("a second choice for one route"),
    };
    assert_eq!(other.as_deref(), Some(LINUX));

    // The first one stopped before its claim. Then nobody can serve it, and the kit leaves the
    // refusal to this builder. The choice from before is none by now.
    let tester = memory.connect("tester.host-a");
    let name = format!("doc.tester.alive.{LINUX}");
    let sign = tester.doc_get(&name).await.unwrap().unwrap();
    tester.doc_delete(&name, sign.revision).await.unwrap();
    offer(&memory, MAC, json!([]), 0).await;
    assert!(a.worker.route(a.h.as_ref(), &ask).await.is_err());
    give(a.h.as_ref(), &ask, LINUX, false, 0).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let refused = a.worker.admit_request(a.h.as_ref(), &ask, &mut row()).await;
    assert!(refused.is_err());

    // The kit moves the request: that is another choice, for the same host too.
    offer(&memory, MAC, json!(["demo"]), 0).await;
    give(a.h.as_ref(), &ask, MAC, true, 0).await;
    let (got, _) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, LINUX));
    assert_eq!(got.unwrap().as_deref(), Some(LINUX));
    give(a.h.as_ref(), &ask, LINUX, false, 1).await;
    let mut admitted = row();
    a.worker
        .admit_request(a.h.as_ref(), &ask, &mut admitted)
        .await
        .unwrap();
    assert_eq!(admitted["ready_placement"], "room for both queues");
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

/// The switch is read again at any time, also between the choice and the delivery.
#[tokio::test(start_paused = true)]
async fn a_committed_retry_stands_after_the_switch_is_off_there() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    b.worker.admit();
    let _busy = b.worker.slots.acquire().await.unwrap();
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let old = unrun(&a, FIRST, &either()).await;
    let mut again = retry(FIRST, "bridge.host-a");
    let (got, _) = tokio::join!(a.worker.route(a.h.as_ref(), &again), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
    give(b.h.as_ref(), &again, MAC, true, 0).await;
    again.env.host = Some(MAC.into());
    // Eligibility is looked at again all the same.
    offer(&memory, MAC, json!([]), 0).await;
    assert!(b.worker.request(b.h.clone(), &again).await.is_err());
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let reply = b.worker.request(b.h.clone(), &again).await.unwrap();
    let id = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
    let next = get(b.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(next["host"], MAC);
    assert_eq!(next["ready_placement"], "room for both queues");
    assert_eq!(next["asked"], old["asked"]);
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
    unrun(&a, FIRST, &ask).await;
    let mut again = retry(FIRST, "bridge.host-a");
    let pinned = tokio::select! {
        got = a.worker.route(a.h.as_ref(), &again) => got.unwrap(),
        _ = answer(&memory, MAC) => panic!("a choice for a pinned ask"),
    };
    assert_eq!(pinned.as_deref(), Some(LINUX));

    // The same record, but the kit passed the ask there while placement was off.
    give(a.h.as_ref(), &ask, LINUX, true, 0).await;
    again.env.id = "again-passed".into();
    let (got, _) = tokio::join!(a.worker.route(a.h.as_ref(), &again), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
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
#[tokio::test(start_paused = true)]
async fn an_automatic_retry_is_placed_while_the_coordinator_waits_for_its_answer() {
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
    let work = async {
        let until = clock.now() + seconds(60);
        let done = controller.request(tick, until);
        reply(done.await);
        let answer = answers.recv().await.unwrap();
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        let id = answer.body["value"]["id"].as_str().unwrap().to_owned();
        let mut rows = a.h.doc_watch(&key(&id)).await.unwrap();
        rows.next().await.unwrap().unwrap().value
    };
    let next = tokio::select! {
        next = work => next,
        () = a.worker.follow_fences(&a.h) => unreachable!(),
    };
    assert_eq!(next["asked"], old["asked"]);
    assert_eq!(next["ready_placement"], "the only pair");
    assert_eq!(next["automatic_retry"], true);
    assert_eq!(a.h.doc_keys(PREFIX).await.unwrap().len(), 2);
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
    let name = format!("doc.builder.ready-again.{id}");
    let kept = async || a.h.doc_get(&name).await.unwrap().is_some();
    let place = async |site: &Site| site.worker.place_accepted(&site.h, &name).await;

    let mut row = a.worker.initial(
        a.h.as_ref(),
        &id,
        json!({"request":either().to_json()}),
    );
    row["again_of"] = FIRST.into();
    owner::replace(a.h.as_ref(), &key(&id), row).await.unwrap();
    b.worker.admit();
    assert!(!place(&b).await.unwrap());
    assert!(kept().await);
    a.worker.admit();
    let _busy = a.worker.slots.acquire().await.unwrap();
    assert!(place(&a).await.unwrap());
    assert!(!kept().await);
    assert!(a.worker.active.lock().unwrap().contains_key(&id));
    // The same request again finds that build.
    let reply = a.worker.request(a.h.clone(), &again).await.unwrap();
    assert_eq!(reply.value.unwrap()["id"], id);
    assert!(!kept().await);
}

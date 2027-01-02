use super::*;

pub(super) fn gate() -> Message {
    Message::decode(
        include_bytes!(
            "../../../../../../contracts/builder/req.builder.run.v2.examples/ok/gate-task.json"
        ),
        hgl_ai_kit::Place::new("REQ", 1),
    )
    .unwrap()
}

pub(super) fn role_request(id: &str) -> Message {
    let mut ask = Message::decode(
        include_bytes!(
            "../../../../../../contracts/builder/req.builder.run.v2.examples/ok/ready.json"
        ),
        hgl_ai_kit::Place::new("REQ", 1),
    )
    .unwrap();
    ask.body = ready(id).body;
    ask.env.about.as_mut().unwrap().head = Some("a".repeat(40));
    ask
}

pub(super) async fn pair(site: &Site, arch: &str) -> Worker {
    let mut cfg = site.worker.lane.cfg.clone();
    let peer = cfg.peers.get_mut(MAC).unwrap();
    peer.platform = Platform::Linux;
    peer.arch = arch.into();
    peer.sdks.insert("compiler".into());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = site.worker.lane.exec.clone();
    lane.arch = "x86_64".into();
    Worker::new(lane)
}

fn mac_iterate() -> Message {
    let mut ask = role_request(FIRST);
    ask.env.sender = format!("bridge.{MAC}");
    ask.body["purpose"] = "iterate".into();
    ask.body["worktree_trigger"] = "manual".into();
    for key in ["platform", "arch"] {
        ask.body.as_object_mut().unwrap().remove(key);
    }
    ask
}

fn linux_recipe(site: &Site) {
    let root = &site.worker.lane.cfg.root;
    let dir = root.join("placement").join("a".repeat(40));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("demo"), format!("{RECIPE}platforms=['linux']\n")).unwrap();
}

async fn pass_to_linux(mac: &Site, linux: &Site, ask: &Message) -> Message {
    let chosen = mac.worker.route(mac.h.as_ref(), ask).await.unwrap();
    assert_eq!(chosen.as_deref(), Some(LINUX));
    let mut deliveries = linux.h.addressed_requests("builder").await.unwrap();
    mac.h.pass(ask, LINUX).await.unwrap();
    deliveries
        .next()
        .await
        .unwrap()
        .unwrap()
        .message
        .clone()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn only_a_recorded_pass_overrides_affinity_without_a_local_recipe() {
    for with_reply in [true, false] {
        check_passed_iterate(with_reply).await;
    }
}

async fn check_passed_iterate(with_reply: bool) {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux_recipe(&mac);
    let mut ask = mac_iterate();
    if !with_reply {
        ask.env.reply = None;
    }
    let passed = pass_to_linux(&mac, &linux, &ask).await;
    ask.env.host = Some(LINUX.into());
    let h = linux.h.as_ref();
    let route = format!("doc.builder.request-host.{}.{}", ask.env.kind, ask.env.id);
    let asked = json!({"request":ask.to_json()});
    for record in [
        Value::Null,
        json!({"host":LINUX,"passed":false}),
        json!({"host":MAC,"passed":true}),
    ] {
        if !record.is_null() {
            owner::replace(h, &route, record).await.unwrap();
        }
        let mut row = linux.worker.initial(h, FIRST, asked.clone());
        assert!(
            linux
                .worker
                .admit_request(h, &passed, &mut row)
                .await
                .is_err()
        );
    }
    owner::replace(h, &route, json!({"host":LINUX,"passed":true}))
        .await
        .unwrap();
    let mut row = linux.worker.initial(h, FIRST, asked.clone());
    let error = linux
        .worker
        .admit_request(h, &ask, &mut row)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no longer eligible"), "{error}");
    linux
        .worker
        .admit_request(h, &passed, &mut row)
        .await
        .unwrap();
    assert_eq!(row["status"], "queued");
    linux
        .worker
        .validate_local(h, &asked, None, None)
        .await
        .unwrap();

    // Once the destination knows both qualify, sibling preference applies again.
    let snapshot = format!("doc.builder.placement.{}.demo", "a".repeat(40));
    owner::replace(h, &snapshot, json!({"recipe":RECIPE}))
        .await
        .unwrap();
    assert!(
        linux
            .worker
            .admit_request(h, &passed, &mut row)
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn a_pass_on_again_counts_only_when_the_retry_elects_a_builder() {
    for anew in [true, false] {
        let (memory, _) = fleet();
        let linux = Site::new(&memory, LINUX).await;
        let mac = Site::new(&memory, MAC).await;
        for host in [LINUX, MAC] {
            super::own::limits(
                &memory,
                &[&linux.worker, &mac.worker],
                host,
                &json!({"test_slots":1}),
            )
            .await;
        }
        linux_recipe(&mac);
        let h = linux.h.as_ref();
        let ask = mac_iterate();
        if anew {
            linux.control("handover").await;
            mac.worker.request(mac.h.clone(), &ask).await.unwrap();
            assert_eq!(get(h, FIRST).await.unwrap().value["away"], LINUX);
        } else {
            let asked = json!({"request":ask.to_json()});
            let mut old = linux.worker.initial(h, FIRST, asked);
            old["status"] = "not-run".into();
            h.doc_create(&key(FIRST), old).await.unwrap();
        }
        linux.control("draining").await;
        let retry = pass_to_linux(&mac, &linux, &away::again(FIRST)).await;
        let route = format!(
            "doc.builder.request-host.{}.{}",
            retry.env.kind, retry.env.id
        );
        h.doc_create(&route, json!({"host":LINUX,"passed":true}))
            .await
            .unwrap();
        let result = linux.worker.request(linux.h.clone(), &retry).await;
        let id = next_id(&retry, "again");
        if anew {
            result.unwrap();
            let row = get(h, &id).await.unwrap().value;
            assert_eq!(row["status"], "queued");
            assert_eq!(row["host"], LINUX);
            assert_eq!(row["asked"]["request"], ask.to_json());
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("no longer eligible"), "{error}");
            assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
        }
        away::stop(&linux.worker).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_live_but_ineligible_peer_does_not_hide_handover_on_retry() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux_recipe(&linux);
    linux_recipe(&mac);
    linux.control("handover").await;
    let mut ask = mac_iterate();
    for sender in [format!("bridge.{MAC}"), "operator".into()] {
        ask.env.sender = sender;
        let asked = json!({"request":ask.to_json()});
        let err = linux
            .worker
            .validate_local(linux.h.as_ref(), &asked, None, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("builder {LINUX} is away: it hands over to its successor")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn worker_affinity_requires_a_builder_that_can_serve_the_recipe() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let h = linux.h.as_ref();
    let mut ask = mac_iterate();
    let snapshot = format!("doc.builder.placement.{}.demo", "a".repeat(40));
    for (suffix, expected) in [
        ("platforms=['linux']\n", Some(LINUX)),
        ("", Some(MAC)),
        ("platforms=['linux']\nneeds=['sdk:absent']\n", None),
    ] {
        owner::replace(h, &snapshot, json!({"recipe":format!("{RECIPE}{suffix}")}))
            .await
            .unwrap();
        for site in [&linux, &mac] {
            assert_eq!(
                site.worker
                    .route(site.h.as_ref(), &ask)
                    .await
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
    }
    owner::replace(
        h,
        &snapshot,
        json!({"recipe":format!("{RECIPE}platforms=['linux']\n")}),
    )
    .await
    .unwrap();
    let asked = json!({"request":ask.to_json()});
    linux
        .worker
        .validate_local(h, &asked, None, None)
        .await
        .unwrap();
    let row = json!({"asked":asked,"host":MAC,"platform":"macos","arch":"aarch64"});
    assert_eq!(
        linux
            .worker
            .takeover(h, &row, None)
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    assert_eq!(
        linux
            .worker
            .takeover(h, &row, Some(LINUX))
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    for (key, value) in [
        ("platform", "macos"),
        ("arch", "aarch64"),
        ("host", MAC),
        ("tree", "host-b=demo=12=debug"),
    ] {
        ask.body[key] = value.into();
        assert!(
            linux.worker.route(h, &ask).await.unwrap().is_none(),
            "{key}"
        );
        ask.body.as_object_mut().unwrap().remove(key);
    }
}

/// A live builder at `host` with the limits `set` in force.
async fn in_force(memory: &MemoryHub, workers: &[&Worker], host: &str, set: Value) {
    super::ready_placement::offer(memory, host, json!(["demo"]), 0).await;
    super::own::limits(memory, workers, host, &set).await;
}

/// The builder of `host` lives, and does not tell its limits yet.
async fn tells_nothing(memory: &MemoryHub, host: &str) {
    let h = memory.connect(&format!("builder.{host}"));
    let name = format!("doc.builder.resources.{host}");
    let mut shown = h.doc_get(&name).await.unwrap().unwrap().value;
    shown["owner"] = 1.into();
    owner::replace(&h, &name, shown).await.unwrap();
}

/// An implementor's ask beside `host` that names a step.
fn names_lint(host: &str) -> Message {
    let mut ask = mac_iterate();
    ask.env.sender = format!("bridge.{host}");
    ask.env.role = Some("implementor".into());
    ask.body["steps"] = json!(["lint"]);
    ask
}

/// The limits of a host, by what it has beside one TEST slot.
fn with(figure: &str, value: Value) -> Value {
    json!({"test_slots":1, figure:value})
}

/// hgl-ai#8509: the builder beside an author does not come first for steps that it refuses or
/// never starts, where a peer takes them.
#[tokio::test(start_paused = true)]
async fn an_author_goes_past_its_sibling_where_the_rules_bar_the_named_steps() {
    let (memory, _) = super::ready_placement::setup();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let workers = [&linux.worker, &mac.worker];
    let ask = names_lint(MAC);
    let snapshot = format!("doc.builder.placement.{}.demo", "a".repeat(40));
    owner::replace(linux.h.as_ref(), &snapshot, json!({"recipe":RECIPE}))
        .await
        .unwrap();
    let routed = async |ask: &Message| {
        let host = linux.worker.route(linux.h.as_ref(), ask).await.unwrap();
        let other = mac.worker.route(mac.h.as_ref(), ask).await.unwrap();
        assert_eq!(other, host, "each builder chooses the same");
        host.unwrap()
    };
    let free = json!({"test_slots":1});
    for host in [LINUX, MAC] {
        in_force(&memory, &workers, host, free.clone()).await;
    }
    assert_eq!(routed(&ask).await, MAC);
    let limits = [
        with("author_steps", json!([])),
        with("author_step_slots", json!(0)),
    ];
    for limit in limits {
        in_force(&memory, &workers, LINUX, free.clone()).await;
        in_force(&memory, &workers, MAC, limit.clone()).await;
        assert_eq!(routed(&ask).await, LINUX, "{limit}");
        // The chosen peer takes it.
        let asked = json!({"request":ask.to_json()});
        let h = linux.h.as_ref();
        let taken = linux.worker.validate_local(h, &asked, None, None);
        taken.await.unwrap();
        // They are an implementor's limits, and a named host stays.
        let mut debugger = ask.clone();
        debugger.env.role = Some("debugger".into());
        assert_eq!(routed(&debugger).await, MAC);
        let mut named = ask.clone();
        named.body["host"] = MAC.into();
        assert_eq!(routed(&named).await, MAC);
        // Where no peer does better by what it has in force, it stays beside the author.
        in_force(&memory, &workers, LINUX, limit.clone()).await;
        assert_eq!(routed(&ask).await, MAC);
        let asked = json!({"builder":{"test_slots":{LINUX:{"demo":1}},
            "author_steps":{LINUX:{"demo":["lint"]}}}});
        owner::replace(&memory.connect("rules"), "doc.rules.rules", asked)
            .await
            .unwrap();
        assert_eq!(routed(&ask).await, MAC, "{limit}");
    }
}

/// hgl-ai#8509: a peer that would be left out is no reason to go past the sibling.
#[tokio::test(start_paused = true)]
async fn an_author_keeps_its_sibling_where_the_peer_makes_no_checkout() {
    let (memory, _) = super::ready_placement::setup();
    let linux = Site::new(&memory, LINUX).await;
    let worker = pair(&linux, "x86_64").await;
    let h = linux.h.as_ref();
    let snapshot = format!("doc.builder.placement.{}.demo", "a".repeat(40));
    owner::replace(h, &snapshot, json!({"recipe":RECIPE}))
        .await
        .unwrap();
    let barred = with("author_steps", json!([]));
    // For the first the peer has its own platform, and for the other one another.
    let both = [&worker, &linux.worker];
    in_force(&memory, &both, LINUX, barred.clone()).await;
    in_force(&memory, &both, MAC, json!({"test_slots":1})).await;
    let ask = names_lint(LINUX);
    let by = async |worker: &Worker, ask: &Message| worker.route(h, ask).await.unwrap().unwrap();
    let chosen = async |ask: &Message| by(&worker, ask).await;
    for worker in both {
        assert_eq!(by(worker, &ask).await, MAC);
    }
    let (peer, sign) = (
        memory.connect("builder.host-b"),
        format!("doc.builder.sign.{MAC}"),
    );
    let mut refuses = peer.doc_get(&sign).await.unwrap().unwrap().value;
    refuses["refuses"] = true.into();
    owner::replace(&peer, &sign, refuses).await.unwrap();
    for worker in both {
        assert_eq!(by(worker, &ask).await, LINUX);
    }

    // Among hosts of a named platform the same limits rank, for an author alone.
    let mut named = ask.clone();
    named.body["platform"] = "linux".into();
    named.body["arch"] = "x86_64".into();
    let mut debugger = named.clone();
    debugger.env.role = Some("debugger".into());
    let usual = chosen(&debugger).await;
    for (host, other) in [(LINUX, MAC), (MAC, LINUX)] {
        in_force(&memory, &[&worker], host, json!({"test_slots":1})).await;
        in_force(&memory, &[&worker], other, barred.clone()).await;
        assert_eq!(chosen(&named).await, host);
        assert_eq!(chosen(&debugger).await, usual);
    }
    // One that tells nothing may take it, where the other one surely refuses. It comes after
    // one where the build waits.
    tells_nothing(&memory, MAC).await;
    for (limits, host) in [
        (barred, MAC),
        (with("author_step_slots", json!(0)), LINUX),
        (json!({"test_slots":1}), LINUX),
    ] {
        in_force(&memory, &[&worker], LINUX, limits.clone()).await;
        assert_eq!(chosen(&named).await, host, "{limits}");
    }
}

/// hgl-ai#8509: with no slot for named steps a build waits, here if no other builder is better.
#[tokio::test(start_paused = true)]
async fn a_build_moves_to_a_host_without_slots_for_named_steps_only_as_the_last_one() {
    let (memory, _) = super::ready_placement::setup();
    let linux = Site::new(&memory, LINUX).await;
    let worker = pair(&linux, "x86_64").await;
    let mut ask = names_lint("host-c");
    ask.body["platform"] = "linux".into();
    ask.body["arch"] = "x86_64".into();
    let row = json!({"asked":{"request":ask.to_json()},"host":"host-c","repo":"demo",
        "purpose":"iterate","platform":"linux","arch":"x86_64"});
    let shut = with("author_step_slots", json!(0));
    in_force(&memory, &[&worker], LINUX, shut).await;
    let takes = async |row: &Value| {
        let fit = worker.takeover(linux.h.as_ref(), row, Some(LINUX));
        fit.await.unwrap().is_some()
    };
    let here = async || takes(&row).await;
    in_force(&memory, &[&worker], MAC, json!({"test_slots":1})).await;
    assert!(!here().await);
    // The other one could not run it before.
    let mut back = row.clone();
    back["moved"] = json!([{"from":MAC,"sdk_mismatch":true}]);
    assert!(takes(&back).await);
    let barred = with("author_steps", json!([]));
    in_force(&memory, &[&worker], MAC, barred.clone()).await;
    assert!(here().await);
    // Without a TEST slot, or perhaps without one, the other one may never take it. This one
    // does, also where its rules bar the steps by now.
    let shut = with("author_step_slots", json!(0));
    let mut both = shut.clone();
    both["author_steps"] = json!([]);
    for limits in [shut, both] {
        in_force(&memory, &[&worker], LINUX, limits.clone()).await;
        in_force(&memory, &[&worker], MAC, json!({"test_slots":0})).await;
        assert!(here().await, "{limits}");
        tells_nothing(&memory, MAC).await;
        assert!(here().await, "{limits}");
    }
    in_force(&memory, &[&worker], LINUX, json!({"test_slots":0})).await;
    assert!(!here().await);

    // One with a TEST slot that cannot serve the recipe hides no other one that may take it.
    let snapshot = format!("doc.builder.placement.{}.demo", "a".repeat(40));
    let recipe = json!({"recipe":format!("{RECIPE}needs=['sdk:compiler']\n")});
    let h = linux.h.as_ref();
    owner::replace(h, &snapshot, recipe).await.unwrap();
    in_force(&memory, &[&worker], LINUX, json!({"test_slots":1})).await;
    tells_nothing(&memory, MAC).await;
    let best = worker.takeover(h, &row, None).await.unwrap();
    assert_eq!(best.as_deref(), Some(MAC));
}

#[tokio::test(start_paused = true)]
async fn fallback_takeover_keeps_its_platform_and_cpu_without_a_cached_recipe() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut ask = role_request(FIRST);
    ask.env.sender = format!("bridge.{MAC}");
    ask.body["purpose"] = "iterate".into();
    for key in ["platform", "arch"] {
        ask.body.as_object_mut().unwrap().remove(key);
    }
    // The previous Linux host is outside this inventory. The remaining Linux
    // builder can take over even while the requesting worker's Mac is active.
    let row = json!({
        "asked":{"request":ask.to_json()},"host":"host-c","platform":"linux","arch":"x86_64"
    });
    assert_eq!(
        linux
            .worker
            .takeover(linux.h.as_ref(), &row, Some(LINUX))
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    assert!(
        mac.worker
            .takeover(mac.h.as_ref(), &row, Some(MAC))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn retired_sibling_leaves_an_uncached_recipe_to_an_active_builder() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    mac.control("retired").await;
    let mut ask = role_request(FIRST);
    ask.env.sender = format!("bridge.{MAC}");
    ask.body["purpose"] = "iterate".into();
    for key in ["platform", "arch"] {
        ask.body.as_object_mut().unwrap().remove(key);
    }
    assert_eq!(
        linux
            .worker
            .route(linux.h.as_ref(), &ask)
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
}

#[tokio::test(start_paused = true)]
async fn unsupported_arm_step_has_the_same_result_at_either_consumer() {
    unsupported_manual(
        "demo",
        &format!("{RECIPE}arch=['aarch64']\nneeds=['sdk:absent']\n"),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_reserved_check_cannot_mask_a_missing_sdk_at_either_consumer() {
    let recipe = format!(
        "{}needs=['sdk:absent']\n[[step]]\nname='checks-units'\narch=['x86_64']\nrun='false'\n",
        RECIPE.replace("repo='demo'", "repo='hgl-ai'")
    );
    unsupported_manual("hgl-ai", &recipe).await;
}

async fn unsupported_manual(repo: &str, recipe: &str) {
    for arm_first in [false, true] {
        let (memory, _) = fleet();
        let mut a = Site::new(&memory, LINUX).await;
        let mut b = Site::new(&memory, MAC).await;
        if repo == crate::unit::HOME {
            a.set_judge(Some(repo)).await;
            b.set_judge(Some(repo)).await;
        }
        let x86 = pair(&a, "aarch64").await;
        let mut lane = Lane::for_shell(b.worker.lane.cfg.clone()).await.unwrap();
        lane.arch = "aarch64".into();
        lane.exec = a.worker.lane.exec.clone();
        let arm = Worker::new(lane);
        let (worker, site) = if arm_first { (&arm, &b) } else { (&x86, &a) };
        for host in [&x86, &arm] {
            let dir = host.lane.cfg.root.join("placement").join("a".repeat(40));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("demo"), recipe).unwrap();
        }
        let mut ask = role_request(FIRST);
        ask.body["repo"] = repo.into();
        ask.env.about.as_mut().unwrap().repo = Some(repo.into());
        ask.body.as_object_mut().unwrap().remove("arch");
        ask.body["purpose"] = "iterate".into();
        ask.body["worktree_trigger"] = "manual".into();
        ask.body["steps"] = json!(["lint"]);
        let h = site.h.as_ref();
        let mut pinned = ask.clone();
        pinned.body["host"] = LINUX.into();
        assert!(
            worker
                .select(h, &pinned.body, None, None)
                .await
                .unwrap()
                .is_none()
        );
        let asked = json!({"request":pinned.to_json()});
        assert!(
            x86.validate_local(a.h.as_ref(), &asked, None, None)
                .await
                .is_err()
        );
        assert!(worker.route(h, &ask).await.unwrap().is_none());
        ask.env.host = Some(worker.lane.cfg.host.clone());
        assert!(worker.request(site.h.clone(), &ask).await.is_err());
        assert!(h.doc_get(&key(FIRST)).await.unwrap().is_none());
        ask.env.host = None;
        worker.request(site.h.clone(), &ask).await.unwrap();
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["not_run_cause"], "no-builder");
        assert_eq!(row["published"], true);
        assert!(
            memory
                .writes()
                .iter()
                .all(|w| w.name != key(FIRST) || w.value["status"] == "not-run")
        );

        // A retry should find the ARM peer once it advertises the SDK.
        let mut cfg = x86.lane.cfg.clone();
        cfg.peers.get_mut(MAC).unwrap().sdks.insert("absent".into());
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = x86.lane.exec.clone();
        lane.arch = x86.lane.arch.clone();
        ask.env.kind = "req.builder.again".into();
        ask.body = json!({"id":FIRST});
        let updated = Worker::new(lane);
        assert_eq!(
            updated.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
            Some(MAC)
        );
        ask.env.host = Some(LINUX.into());
        assert!(updated.request(a.h.clone(), &ask).await.is_err());
        assert!(
            h.doc_get(&key(&next_id(&ask, "again")))
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn gate_affinity_follows_the_task_in_both_envelopes() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "x86_64").await;
    let h = site.h.as_ref();
    let mut request = gate();
    request.body["unit"] = "demo".into();
    let mut warm = record(FIRST, "pass");
    warm["head"] = "a".repeat(40).into();
    warm["host"] = MAC.into();
    warm["issue"] = 12.into();
    h.doc_create(&key(FIRST), warm.clone()).await.unwrap();
    assert_eq!(
        worker.route(h, &request).await.unwrap().as_deref(),
        Some(MAC)
    );
    warm["purpose"] = "gate".into();
    warm["issue"] = 34.into();
    warm["asked"] = json!({"request":request.to_json()});
    owner::replace(h, &key(FIRST), warm).await.unwrap();
    request.body = ready(SECOND).body;
    assert_eq!(
        worker.route(h, &request).await.unwrap().as_deref(),
        Some(MAC)
    );
}

#[tokio::test(start_paused = true)]
async fn local_choice_survives_a_load_change_before_admission() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let other = Site::new(&memory, MAC).await;
    let worker = pair(&site, "x86_64").await;
    site.control("draining").await;
    other.control("draining").await;
    let mut request = gate();
    request.body["unit"] = "demo".into();
    let h = site.h.as_ref();
    assert_eq!(
        worker.route(h, &request).await.unwrap().as_deref(),
        Some(LINUX)
    );
    other.control("active").await;
    assert_eq!(
        worker.route(h, &request).await.unwrap().as_deref(),
        Some(MAC)
    );
    worker.request(site.h.clone(), &request).await.unwrap();
    let row = get(h, field(&request.body, "id").unwrap())
        .await
        .unwrap()
        .value;
    assert_eq!(row["host"], LINUX);
    assert_eq!(row["status"], "queued");
    worker.quiesce();
    worker.drained().await;
}

fn reserved_check_request(dir: &std::path::Path, repo: &str) -> Message {
    fs::write(
        dir.join("demo"),
        format!(
            "{}[[step]]\nname='checks-units'\narch=['x86_64']\nrun='false'\n",
            RECIPE.replace("repo='demo'", &format!("repo='{repo}'"))
        ),
    )
    .unwrap();
    let mut ask = role_request(FIRST);
    ask.body["repo"] = repo.into();
    ask.env.about.as_mut().unwrap().repo = Some(repo.into());
    ask.body["purpose"] = "iterate".into();
    ask.body["worktree_trigger"] = "manual".into();
    ask.body["steps"] = json!(["checks-units"]);
    ask.body.as_object_mut().unwrap().remove("arch");
    ask
}

#[tokio::test(start_paused = true)]
async fn a_shared_request_prefers_the_cpu_without_a_reserved_check_conflict() {
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    site.set_judge(Some("hgl-ai")).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "aarch64").await;
    let dir = worker.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    let mut ask = reserved_check_request(&dir, "hgl-ai");
    assert_eq!(
        worker
            .route(site.h.as_ref(), &ask)
            .await
            .unwrap()
            .as_deref(),
        Some(MAC)
    );
    let mut stale = ask.clone();
    stale.env.host = Some(LINUX.into());
    assert!(worker.request(site.h.clone(), &stale).await.is_err());
    assert!(site.h.doc_get(&key(FIRST)).await.unwrap().is_none());
    let asked = json!({"request":ask.to_json()});
    assert!(
        worker
            .validate_local(site.h.as_ref(), &asked, None, None)
            .await
            .is_err()
    );
    // A request pin defines the candidate set, unlike a delivery address.
    ask.body["host"] = LINUX.into();
    let h = site.h.as_ref();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
    assert_eq!(
        worker
            .select(h, &ask.body, None, Some(LINUX))
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    assert!(
        worker
            .select(h, &ask.body, None, Some(MAC))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn an_explicit_artifact_check_uses_the_declared_sdk() {
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    site.set_judge(Some("hgl-ai")).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "aarch64").await;
    let h = site.h.as_ref();
    let dir = worker.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    let mut body = ready(FIRST).body;
    body["repo"] = "hgl-ai".into();
    body["purpose"] = "artifact".into();
    body.as_object_mut().unwrap().remove("arch");
    fs::write(
        dir.join("demo"),
        RECIPE.replace("repo='demo'", "repo='hgl-ai'"),
    )
    .unwrap();
    body["steps"] = json!(["checks-change"]);
    assert!(worker.select(h, &body, None, None).await.unwrap().is_none());
    for name in ["checks-change", "checks-lint", "checks-units"] {
        let recipe = format!(
            "repo='hgl-ai'\nunit='demo'\n[[step]]\nname='{name}'\nrun='false'\nneeds=['sdk:compiler']\n"
        );
        fs::write(dir.join("demo"), recipe).unwrap();
        body["steps"] = json!([name]);
        assert_eq!(
            worker
                .select(h, &body, None, None)
                .await
                .unwrap()
                .as_deref(),
            Some(MAC),
            "{name}"
        );
        assert!(
            worker
                .select(h, &body, None, Some(LINUX))
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn explicit_names_include_generated_checks_and_require_every_cpu_match() {
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    site.set_judge(Some("hgl-ai")).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "aarch64").await;
    let h = site.h.as_ref();
    let dir = worker.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("demo"),
        format!(
            "{}[[step]]\nname='compile'\narch=['aarch64']\nrun='true'\n",
            RECIPE.replace("repo='demo'", "repo='hgl-ai'")
        ),
    )
    .unwrap();
    let mut b = ready(FIRST).body;
    b["repo"] = "hgl-ai".into();
    b["purpose"] = "iterate".into();
    b["worktree_trigger"] = "manual".into();
    b["steps"] = json!(["checks-units"]);
    assert_eq!(
        worker.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(LINUX)
    );
    b["steps"] = json!(["checks-unknown"]);
    assert!(worker.select(h, &b, None, None).await.unwrap().is_none());
    b["steps"] = json!(["lint", "compile"]);
    assert!(worker.select(h, &b, None, None).await.unwrap().is_none());
    b.as_object_mut().unwrap().remove("arch");
    assert_eq!(
        worker.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(MAC)
    );
}

#[tokio::test(start_paused = true)]
async fn a_configured_second_judge_repository_gets_generated_checks_and_reserved_name_routing() {
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    site.set_judge(Some("second")).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "aarch64").await;
    let h = site.h.as_ref();
    let head = "a".repeat(40);
    let dir = worker.lane.cfg.root.join("placement").join(&head);
    fs::create_dir(&dir).unwrap();

    // Explicit generated check names and compile-only quick checks follow judge_repository.
    for (repo, expect_judge) in [("second", true), ("hgl-ai", false)] {
        let recipe = format!(
            "repo='{repo}'\nunit='demo'\n[[step]]\nname='compile'\nrun='cargo test --no-run --message-format=json'\nparser='cargo'\n"
        );
        fs::write(dir.join("demo"), &recipe).unwrap();

        let mut manual = ready(FIRST).body;
        manual["repo"] = repo.into();
        manual["purpose"] = "iterate".into();
        manual["worktree_trigger"] = "manual".into();
        manual["steps"] = json!(["checks-units"]);
        assert_eq!(
            worker
                .select(h, &manual, None, None)
                .await
                .unwrap()
                .as_deref(),
            expect_judge.then_some(LINUX),
            "manual generated check for {repo}"
        );

        let mut compile = gate().body;
        compile["repo"] = repo.into();
        compile["unit"] = "demo".into();
        compile["base"] = head.clone().into();
        compile["head"] = head.clone().into();
        compile["platform"] = "linux".into();
        compile["arch"] = "x86_64".into();
        compile["compile_only"] = json!({"quick_steps":["checks-change","checks-units"]});
        assert_eq!(
            worker
                .select(h, &compile, None, None)
                .await
                .unwrap()
                .as_deref(),
            expect_judge.then_some(LINUX),
            "compile-only quick checks for {repo}"
        );

        // Reserved check name conflict screening applies only to the configured judge.
        let ask = reserved_check_request(&dir, repo);
        assert_eq!(
            worker.route(h, &ask).await.unwrap().as_deref(),
            Some(if expect_judge { MAC } else { LINUX }),
            "reserved name conflict routing for {repo}"
        );
    }

    // Without judge_repository configured, neither repository receives generated checks.
    site.set_judge(None).await;
    let h = site.h.as_ref();
    let unjudged = pair(&site, "aarch64").await;
    for repo in ["second", "hgl-ai"] {
        fs::write(
            dir.join("demo"),
            RECIPE.replace("repo='demo'", &format!("repo='{repo}'")),
        )
        .unwrap();
        let mut manual = ready(FIRST).body;
        manual["repo"] = repo.into();
        manual["purpose"] = "iterate".into();
        manual["worktree_trigger"] = "manual".into();
        manual["steps"] = json!(["checks-units"]);
        assert!(
            unjudged
                .select(h, &manual, None, None)
                .await
                .unwrap()
                .is_none()
        );
    }
}

const SPLIT: &str = r#"
repo="demo"
unit="repository"
[[step]]
name="compile"
run="cargo test --no-run --message-format=json"
parser="cargo"
[[step]]
name="pr"
run="cargo build"
parser="cargo"
on=["pull-request"]
needs=["sdk:pr"]
[[step]]
name="cut"
run="cargo build"
parser="cargo"
on=["nightly"]
needs=["sdk:night"]
"#;

/// Two Linux builders, the one at hand on x86_64, and what placement knows of a commit.
struct Pool<'a> {
    unit: &'a str,
    head: String,
    recipe: &'static str,
    /// Without it there is no copy of the repository here.
    tests: Option<&'static str>,
    /// The SDKs here, and of the peer.
    sdks: [&'a [&'a str]; 2],
    /// The CPU of the peer.
    arch: &'a str,
}

impl Pool<'_> {
    async fn worker(&self, site: &Site) -> Worker {
        let mut cfg = site.worker.lane.cfg.clone();
        let peer = cfg.peers.values_mut().next().unwrap();
        peer.platform = Platform::Linux;
        peer.arch = self.arch.into();
        let [here, there] = self.sdks.map(|sdks| sdks.iter().map(|s| s.to_string()));
        peer.sdks.extend(there);
        let dir = cfg.root.join("placement").join(&self.head);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(self.unit), self.recipe).unwrap();
        if self.tests.is_some() {
            cfg.placement_sources.insert("demo".into(), "source".into());
        }
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = Arc::new(crate::selection::tests::FakeExec {
            sdks: here.collect(),
            placement: self.tests.map(|tests| (self.recipe, tests)),
            tree: Some(vec!["releases/new"]),
            ..Default::default()
        });
        lane.arch = "x86_64".into();
        Worker::new(lane)
    }
}

pub(super) async fn split_worker(site: &Site, here: &str, there: &str, comparison: bool) -> Worker {
    const TESTS: &str = r#"repo="demo"
unit="repository"
[[step]]
name="suite"
run="true"
on=["nightly","release"]
[release]
paths=["releases"]
steps=["suite"]
"#;
    let pool = Pool {
        unit: "repository",
        head: "b".repeat(40),
        recipe: SPLIT,
        tests: comparison.then_some(TESTS),
        sdks: [&[here], &[there]],
        arch: "x86_64",
    };
    pool.worker(site).await
}

pub(super) fn split_ask(h: &dyn Hub) -> Message {
    let base = "b".repeat(40);
    let mut ask = gate();
    ask.env.v = 3;
    ask.body = json!({"id":FIRST,"purpose":"gate","repo":"demo","unit":"repository",
        "base":base,"head":ask.env.about.as_ref().unwrap().head,"issue":34,"requester":"lander",
        "platform":"linux","arch":"x86_64","full":true,
        "compile_only":{"keep":{"stack":FIRST,"until":utc_stamp(h.clock().now() + chrono::Duration::minutes(5))},"quick_steps":[]}});
    ask
}

/// hgl-ai#7846
#[tokio::test(start_paused = true)]
async fn a_named_test_is_placed_by_the_step_that_makes_its_file_or_refused() {
    const BUILD: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n\
        [[step]]\nname='programs'\nrun='true'\non=['main']\nneeds=['sdk:maker']\nartifacts=['t.tar']\n";
    const TESTS: &str = "repo='demo'\nunit='demo'\n\
        [[step]]\nname='unit'\nrun='tar -xf artifacts/programs/t.tar && tests/unit'\n\
        [[step]]\nname='lost'\nrun='tar -xf artifacts/gone/u.tar && tests/unit'\n";
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let _peer = Site::new(&memory, MAC).await;
    let pool = Pool {
        unit: "demo",
        head: "a".repeat(40),
        recipe: BUILD,
        tests: Some(TESTS),
        sdks: [&[], &["maker"]],
        arch: "x86_64",
    };
    let worker = pool.worker(&site).await;
    let h = site.h.as_ref();
    let ask = |more: Value| {
        let mut ask = role_request(FIRST);
        ask.body["purpose"] = "iterate".into();
        ask.body["platform"] = "linux".into();
        ask.body["arch"] = "x86_64".into();
        for (key, value) in more.as_object().unwrap() {
            ask.body[key] = value.clone();
        }
        ask
    };
    let steps = json!({"steps":["programs"],"worktree_trigger":"manual"});
    for named in [json!({"test":{"steps":["unit"]}}), steps] {
        let host = worker.route(h, &ask(named)).await.unwrap();
        assert_eq!(host.as_deref(), Some(MAC));
    }

    let lost = ask(json!({"test":{"steps":["lost"]}}));
    let mut row = worker.initial(h, FIRST, json!({"request":lost.to_json()}));
    worker.admit_request(h, &lost, &mut row).await.unwrap();
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request");
    let why = row["reason"].as_str().unwrap();
    assert!(
        why.contains("test step lost") && why.contains("artifacts/gone/u.tar"),
        "{why}"
    );
}

/// hgl-ai#7846: the checkout finds the step, which main alone runs, so a builder that can
/// run it comes first, on each CPU.
#[tokio::test(start_paused = true)]
async fn a_named_test_that_cannot_be_read_here_still_gets_a_builder() {
    const BUILD: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='programs'\nrun='true'\n\
        on=['main']\nneeds=['sdk:maker']\nartifacts=['t.tar']\n\
        [[step]]\nname='lint'\nrun='true'\non=['main']\n";
    for tests in [None, Some("no plan")] {
        for arch in ["x86_64", "aarch64"] {
            for (sdks, best) in [([&["maker"][..], &[]], LINUX), ([&[], &["maker"][..]], MAC)] {
                let (memory, _) = fleet();
                let site = Site::new(&memory, LINUX).await;
                let _peer = Site::new(&memory, MAC).await;
                let pool = Pool {
                    unit: "demo",
                    head: "a".repeat(40),
                    recipe: BUILD,
                    tests,
                    sdks,
                    arch,
                };
                let worker = pool.worker(&site).await;
                let mut ask = role_request(FIRST);
                ask.body["purpose"] = "iterate".into();
                ask.body["platform"] = "linux".into();
                ask.body["test"] = json!({"steps":["unit"]});
                ask.body.as_object_mut().unwrap().remove("arch");
                let h = site.h.as_ref();
                let host = worker.route(h, &ask).await.unwrap();
                assert_eq!(host.as_deref(), Some(best), "{arch} {tests:?}");
                // Later choices do not know the sender.
                let host = worker.select(h, &ask.body, None, None).await.unwrap();
                assert_eq!(host.as_deref(), Some(best), "{arch} {tests:?}");
                // The step is not among those that the author names.
                let mut named = ask.clone();
                named.body["steps"] = json!(["lint"]);
                named.body["worktree_trigger"] = "manual".into();
                let host = worker.select(h, &named.body, None, None).await.unwrap();
                assert_eq!(host.as_deref(), Some(best), "{arch} {tests:?}");
                // Without the test the change has nothing to run.
                ask.body.as_object_mut().unwrap().remove("test");
                assert!(
                    worker
                        .select(h, &ask.body, None, None)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}

fn split_steps(
    recipe: &crate::Recipe,
    trigger: &crate::build::Trigger,
) -> BTreeMap<String, crate::selection::StepPlan> {
    crate::selection::plan_for(
        recipe.steps.iter().collect(),
        trigger,
        crate::selection::Purpose::Gate,
        |_| crate::build::StepSelection::Matched,
    )
    .into_iter()
    .map(|(step, plan)| (step.name.clone(), plan))
    .collect()
}

#[tokio::test(start_paused = true)]
async fn provisional_delivery_can_learn_of_a_release_cut() {
    let (memory, _) = fleet();
    let mut a = Site::new(&memory, LINUX).await;
    let mut b = Site::new(&memory, MAC).await;
    a.worker = split_worker(&a, "pr", "night", true).await;
    b.worker = split_worker(&b, "night", "pr", false).await;
    let h = a.h.as_ref();
    let ask = split_ask(h);
    let passed = pass_to_linux(&b, &a, &ask).await;
    assert_eq!(a.worker.route(h, &ask).await.unwrap().as_deref(), Some(MAC));
    let route = format!("doc.builder.request-host.{}.{}", ask.env.kind, ask.env.id);
    owner::replace(h, &route, json!({"host":LINUX,"passed":true}))
        .await
        .unwrap();
    let mut row = a
        .worker
        .initial(h, FIRST, json!({"request":passed.to_json()}));
    a.worker.admit_request(h, &passed, &mut row).await.unwrap();
    let recipe = crate::Recipe::parse(SPLIT).unwrap();
    let steps = split_steps(&recipe, &crate::build::Trigger::Nightly);
    assert_eq!(
        a.worker
            .checked_compile_host(h, &row, &recipe, &steps)
            .await
            .unwrap()
            .as_deref(),
        Some(MAC)
    );
    assert_eq!(row["status"], "queued");
}

#[tokio::test(start_paused = true)]
async fn a_recovered_host_can_take_a_compile_back_after_its_old_attempt_stops() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let original = split_worker(&a, "pr", "night", false).await;
    let peer = split_worker(&b, "night", "pr", false).await;
    let h = b.h.as_ref();
    let ask = split_ask(h);
    let mut row = peer.initial(h, FIRST, json!({"request":ask.to_json()}));
    row["status"] = "running".into();
    row["moved"] = json!([{"from":LINUX,"at":utc_stamp(h.clock().now())}]);
    h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    let recipe = crate::Recipe::parse(SPLIT).unwrap();
    let steps = split_steps(&recipe, &request::trigger(&ask.body));
    let host = peer
        .checked_compile_host(h, &row, &recipe, &steps)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host, LINUX);
    let mut d = get(h, FIRST).await.unwrap();
    let mut wake = a.h.doc_watch(&owner::late_doc(LINUX)).await.unwrap();
    let receive = async {
        wake.next().await.unwrap().unwrap();
        let offer = get(h, FIRST).await.unwrap();
        assert_eq!(offer.value["host"], MAC);
        original
            .active
            .lock()
            .unwrap()
            .insert(FIRST.into(), Cancel::default());
        assert!(
            !original
                .accept_compile_return(a.h.as_ref(), &offer)
                .await
                .unwrap()
        );
        original.active.lock().unwrap().remove(FIRST);
        peer.end_pack(h, FIRST, Some(FIRST)).await.unwrap();
        assert!(
            !original
                .accept_compile_return(a.h.as_ref(), &offer)
                .await
                .unwrap()
        );
        let offer = get(h, FIRST).await.unwrap();
        assert!(
            original
                .accept_compile_return(a.h.as_ref(), &offer)
                .await
                .unwrap()
        );
    };
    let cancel = Cancel::default();
    let (sent, ()) = tokio::join!(peer.queue_compile_on(h, &mut d, &host, &cancel), receive);
    sent.unwrap();
    let returned = get(h, FIRST).await.unwrap().value;
    assert_eq!(returned["host"], LINUX);
    assert_eq!(returned["status"], "queued");
    assert_eq!(returned["asked"], row["asked"]);
    assert_eq!(returned["reservation_ended"]["reason"], "release");
    assert!(returned["compile_return"].is_null());
    assert_eq!(returned["moved"][1]["sdk_mismatch"], true);
    // Even if a peer advertises stale inventory, a confirmed mismatch
    // for this build cannot lead to another round trip.
    row["moved"][0]["sdk_mismatch"] = true.into();
    assert!(
        peer.checked_compile_host(h, &row, &recipe, &steps)
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn split_gate_sdks_follow_the_plan_even_when_the_other_host_is_idle() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = split_worker(&site, "pr", "night", false).await;
    let h = site.h.as_ref();
    let ask = split_ask(h);
    let base = "b".repeat(40);
    let busy = worker.slots.acquire().await.unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
    drop(busy);

    // Checkout alone sees the candidate tests.toml. The filtered recipe
    // still includes skipped rows for the gate receipt.
    let mut r = worker.initial(h, FIRST, json!({"request":ask.to_json()}));
    let recipe = crate::Recipe::parse(SPLIT).unwrap();
    for (trigger, expected) in [
        (request::trigger(&ask.body), None),
        (crate::build::Trigger::Nightly, Some(MAC)),
    ] {
        let steps = split_steps(&recipe, &trigger);
        let host = worker
            .checked_compile_host(h, &r, &recipe, &steps)
            .await
            .unwrap();
        assert_eq!(host.as_deref(), expected);
        if let Some(host) = host {
            let mut pinned = r.clone();
            pinned["asked"]["request"]["body"]["host"] = LINUX.into();
            assert!(
                worker
                    .checked_compile_host(h, &pinned, &recipe, &steps)
                    .await
                    .is_err()
            );
            let mut addressed = r.clone();
            addressed["asked"]["request"]["env"]["host"] = LINUX.into();
            assert!(
                worker
                    .checked_compile_host(h, &addressed, &recipe, &steps)
                    .await
                    .is_err()
            );
            r["status"] = "running".into();
            r["checked_base"] = base.clone().into();
            r["recipe_rev"] = 42.into();
            h.doc_create(&key(FIRST), r.clone()).await.unwrap();
            let mut d = get(h, FIRST).await.unwrap();
            worker.end_pack(h, FIRST, Some(FIRST)).await.unwrap();
            worker
                .queue_compile_on(h, &mut d, &host, &Cancel::default())
                .await
                .unwrap();
            let moved = get(h, FIRST).await.unwrap().value;
            assert_eq!(moved["host"], MAC);
            assert_eq!(moved["status"], "queued");
            assert_eq!(moved["asked"], r["asked"]);
            assert_eq!(moved["resolved"], json!({"main":base,"recipe_rev":42}));
            assert_eq!(moved["reservation_ended"]["reason"], "release");
            assert!(had(&moved, LINUX));
            assert!(h.doc_get(&owner::late_doc(MAC)).await.unwrap().is_some());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn only_confirmed_omissions_drop_the_sdk_and_path_filters_do_not() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "x86_64").await;
    let h = site.h.as_ref();
    let dir = worker.lane.cfg.installed_recipes("demo");
    let exact = worker.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&exact).unwrap();
    let mut busy = record(SECOND, "running");
    busy["host"] = MAC.into();
    h.doc_create(&key(SECOND), busy).await.unwrap();
    let b = ready(FIRST).body;
    let needs = format!("{RECIPE}paths=['src/**']\nneeds=['sdk:compiler']\n");
    let release = format!(
        "{needs}on=['pull-request']\n[[step]]\nname='full'\non=['nightly']\nrun='true'\n\
         [release]\npaths=['docs']\nsteps=['full']\n"
    );
    fs::write(dir.join("demo"), release).unwrap();
    assert_eq!(
        worker.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(MAC)
    );
    fs::write(dir.join("demo"), &needs).unwrap();
    assert_eq!(
        worker.select(h, &b, None, None).await.unwrap().as_deref(),
        Some(MAC)
    );
    for what in ["target", "package"] {
        let approved = format!(
            "{needs}{what}='binary'\n[[left_out]]\nwhat='{what}'\n{what}='binary'\nplatform='linux'\narch='x86_64'\nby='owner'\nwhy='unavailable'\non='2026-12-01'\n"
        );
        fs::write(dir.join("demo"), &approved).unwrap();
        fs::write(exact.join("demo"), &needs).unwrap();
        assert_eq!(
            worker.select(h, &b, None, None).await.unwrap().as_deref(),
            Some(MAC)
        );
        fs::write(exact.join("demo"), &approved).unwrap();
        assert_eq!(
            worker.select(h, &b, None, None).await.unwrap().as_deref(),
            Some(LINUX)
        );
    }
}

fn target_recipes() -> (String, String) {
    let needs = format!("{RECIPE}target='binary'\nneeds=['sdk:compiler']\n");
    let approved = format!(
        "{needs}[[left_out]]\nwhat='target'\ntarget='binary'\nplatform='linux'\n\
         arch='x86_64'\nby='owner'\nwhy='unavailable'\non='2026-12-01'\n"
    );
    (needs, approved)
}

#[tokio::test(start_paused = true)]
async fn ready_defers_an_unconfirmed_omission_but_rejects_a_known_mismatch() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.control("draining").await;
    let worker = &site.worker;
    let h = site.h.as_ref();
    let dir = worker.lane.cfg.root.join("placement");
    let (needs, approved) = target_recipes();
    fs::write(
        worker.lane.cfg.installed_recipes("demo").join("demo"),
        approved,
    )
    .unwrap();
    let mut ask = gate();
    ask.body = ready(FIRST).body;
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
    worker.request(site.h.clone(), &ask).await.unwrap();
    assert_eq!(get(h, FIRST).await.unwrap().value["status"], "queued");
    let exact = dir.join("a".repeat(40));
    fs::create_dir(&exact).unwrap();
    fs::write(exact.join("demo"), needs).unwrap();
    ask.body = ready(SECOND).body;
    assert!(worker.route(h, &ask).await.unwrap().is_none());
    worker.request(site.h.clone(), &ask).await.unwrap();
    assert_eq!(
        get(h, SECOND).await.unwrap().value["not_run_cause"],
        "no-builder"
    );
    worker.quiesce();
    worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn stale_package_evidence_is_corrected_only_at_the_owner_after_routing() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = pair(&a, "x86_64").await;
    let other = second_linux(&b, &a).await;
    let h = b.h.as_ref();
    let version = "b".repeat(40);
    for (worker, id) in [(&owner, FIRST), (&other, SECOND)] {
        let exact = worker.lane.cfg.root.join("placement").join("a".repeat(40));
        fs::create_dir(&exact).unwrap();
        fs::write(
            exact.join("packages.json"),
            json!({"linux-x86_64":{"demo":version}}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(id)).unwrap();
        let mut row = record(id, "pass");
        row["host"] = worker.lane.cfg.host.clone().into();
        row["purpose"] = "artifact".into();
        row["version"] = version.clone().into();
        row["package_present"] = true.into();
        h.doc_create(&key(id), row).await.unwrap();
    }
    let mut ask = gate();
    ask.body = json!({"repo":"demo","unit":"release","id":THIRD,"head":"a".repeat(40),
        "purpose":"release","platform":"linux","arch":"x86_64"});
    fs::remove_dir(owner.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
    // But for the marks that give the hub's time.
    let writes = || {
        let writes = memory.writes();
        let marks = |name: &str| name.starts_with("doc.builder.mark.");
        writes.iter().filter(|w| !marks(&w.name)).count()
    };
    let before = writes();
    assert_eq!(other.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
    assert_eq!(
        owner.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(MAC)
    );
    assert_eq!(writes(), before);
    ask.env.host = Some(LINUX.into());
    assert!(owner.request(a.h.clone(), &ask).await.is_err());
    assert_eq!(get(h, FIRST).await.unwrap().value["package_present"], false);
    ask.env.host = None;
    assert_eq!(other.route(h, &ask).await.unwrap().as_deref(), Some(MAC));
    assert!(h.doc_get(&key(THIRD)).await.unwrap().is_none());
}

fn package(id: &str, host: &str, unit: &str, version: &str, status: &str) -> Value {
    let mut row = record(id, status);
    row["purpose"] = "artifact".into();
    row["host"] = host.into();
    row["unit"] = unit.into();
    row["version"] = version.into();
    row["package_present"] = (status == "pass").into();
    row
}

/// A request for the package `next` at `head`, which the kit passed to the first host.
async fn passed(h: &dyn Hub, id: &str, head: &str) -> Message {
    let route = "doc.builder.request-host.req.builder.run.passed";
    let to = json!({"host":LINUX,"passed":true});
    h.doc_create(route, to).await.unwrap();
    let mut ask = gate();
    ask.env.id = "passed".into();
    ask.env.sender = "operator".into();
    ask.env.host = Some(LINUX.into());
    ask.body = json!({"id":id,"repo":"demo","unit":"next","head":head,
        "purpose":"artifact","platform":"linux","arch":"x86_64"});
    ask
}

/// This builder has two packages from earlier commits, and the peer has finished some at
/// the requested one. The number of packages decides, not the commit they were built at.
#[tokio::test(start_paused = true)]
async fn fewer_packages_of_the_same_commit_do_not_take_a_passed_request() {
    let (old, head) = ("b".repeat(40), "a".repeat(40));
    // How many the peer has, whom a new request goes to, and whether this one is refused.
    for (peers, chosen, better) in [(1, LINUX, false), (2, MAC, false), (3, MAC, true)] {
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let _b = Site::new(&memory, MAC).await;
        let worker = pair(&a, "x86_64").await;
        // An accepted build stays queued.
        a.control("draining").await;
        let h = a.h.as_ref();
        let root = &worker.lane.cfg.root;
        let exact = root.join("placement").join(&head);
        fs::create_dir_all(&exact).unwrap();
        let list = json!({"linux-x86_64":{"demo":old,"extra":old,"one":head,"two":head,
            "three":head,"next":head}});
        fs::write(exact.join("packages.json"), list.to_string()).unwrap();
        for (id, unit) in [(FIRST, "demo"), (SECOND, "extra")] {
            fs::create_dir_all(root.join("artifacts").join(id)).unwrap();
            let mut row = package(id, LINUX, unit, &old, "pass");
            row["head"] = old.clone().into();
            h.doc_create(&key(id), row).await.unwrap();
        }
        for (n, unit) in ["one", "two", "three"].iter().enumerate().take(peers) {
            let id = format!("20261218-163500-4c2b0{n}");
            let mut row = package(&id, MAC, unit, &head, "pass");
            row["head"] = head.clone().into();
            h.doc_create(&key(&id), row).await.unwrap();
        }
        let id = "20261218-163500-4c2a22";
        let ask = passed(h, id, &head).await;
        let anew = worker.select(h, &ask.body, None, None).await.unwrap();
        assert_eq!(anew.as_deref(), Some(chosen), "{peers}");
        let answer = worker.request(a.h.clone(), &ask).await;
        assert_eq!(answer.is_err(), better, "{peers}");
        let saved = h.doc_get(&key(id)).await.unwrap();
        assert_eq!(saved.is_none(), better, "{peers}");
        worker.quiesce();
        worker.drained().await;
    }
}

/// `worker` beside a command that may still write, which keeps it from a new checkout.
async fn refusing(worker: &Worker) -> Worker {
    use crate::exec::record::{Container, Record, Records};
    let mut lane = Lane::for_shell(worker.lane.cfg.clone()).await.unwrap();
    let records = Records::new(lane.cfg.root.join("records"));
    let record = Record {
        nonce: "a".repeat(32),
        what: "fetch".into(),
        owner: 1,
        container: Container::Session {
            sid: Some(std::process::id()),
            leader: Some(1),
        },
        roots: vec!["/".into()],
        boot: crate::procs::boot_id(),
        slice: None,
    };
    drop(records.create(record).unwrap());
    let local = Local::new(
        lane.cfg.root.clone(),
        Default::default(),
        Default::default(),
    );
    lane.exec = Arc::new(local.on_platform(Platform::Linux).beside_service());
    lane.arch = "x86_64".into();
    // The look itself needs a tree (`hosts/away.rs` has one).
    lane.refuse_new();
    assert!(lane.refuses());
    Worker::new(lane)
}

/// Both have the package `demo` when the request is passed on. What the peer has or makes
/// of the package `extra` by its admission decides, with the recipe known here or not. An
/// SDK that the peer lacks keeps the request here while the recipe is not known. That this
/// builder can make no new checkout by now (hgl-ai#3219) changes nothing in that. A peer
/// that can make none is not named.
#[tokio::test(start_paused = true)]
async fn a_passed_artifact_request_goes_by_the_packages_at_its_admission() {
    let (version, extra, head) = ("b".repeat(40), "c".repeat(40), "a".repeat(40));
    for (known, sdk, refuses) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (false, false, Some(LINUX)),
        (true, false, Some(LINUX)),
        (false, false, Some(MAC)),
        (true, false, Some(MAC)),
    ] {
        for (status, made, better) in [
            (None, &extra, false),
            (Some("pass"), &extra, true),
            (Some("running"), &extra, true),
            (Some("running"), &version, false),
        ] {
            let (memory, _) = fleet();
            let a = Site::new(&memory, LINUX).await;
            let b = Site::new(&memory, MAC).await;
            let mut worker = pair(&a, "x86_64").await;
            if refuses == Some(MAC) {
                let holds = crate::waits::Waits::default().alive_for;
                alive::give(b.h.as_ref(), MAC, 0, holds, true, true)
                    .await
                    .unwrap();
            }
            if refuses == Some(LINUX) {
                worker = refusing(&worker).await;
            }
            if sdk {
                let mut lane = Lane::for_shell(worker.lane.cfg.clone()).await.unwrap();
                let sdks = [("own".into(), "sdk".into())].into();
                let local = Local::new(lane.cfg.root.clone(), sdks, Default::default());
                lane.exec = Arc::new(local.on_platform(Platform::Linux));
                lane.arch = "x86_64".into();
                worker = Worker::new(lane);
            }
            // An accepted build stays queued.
            a.control("draining").await;
            let h = a.h.as_ref();
            let exact = worker.lane.cfg.root.join("placement").join(&head);
            fs::create_dir_all(&exact).unwrap();
            let list = json!({"linux-x86_64":{"demo":version,"extra":extra,"next":head}});
            fs::write(exact.join("packages.json"), list.to_string()).unwrap();
            if known {
                let recipe = RECIPE.replace("unit='demo'", "unit='next'");
                fs::write(exact.join("next"), recipe).unwrap();
            }
            fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
            for (id, host) in [(FIRST, LINUX), (SECOND, MAC)] {
                let row = package(id, host, "demo", &version, "pass");
                h.doc_create(&key(id), row).await.unwrap();
            }
            if let Some(status) = status {
                let row = package(THIRD, MAC, "extra", made, status);
                h.doc_create(&key(THIRD), row).await.unwrap();
            }
            let id = "20261218-163500-4c2a22";
            let ask = passed(h, id, &head).await;
            let answer = worker.request(a.h.clone(), &ask).await;
            let case = format!(
                "known={known} sdk={sdk} refuses={refuses:?} status={status:?} made={made}"
            );
            if better && !sdk && refuses != Some(MAC) {
                let Err(why) = answer else {
                    panic!("{case}: accepted")
                };
                let why = why.to_string();
                assert!(why.contains("`--host host-b`"), "{case}: {why}");
                assert!(h.doc_get(&key(id)).await.unwrap().is_none(), "{case}");
            } else {
                assert!(answer.is_ok(), "{case}");
                assert_eq!(get(h, id).await.unwrap().value["host"], LINUX, "{case}");
            }
            worker.quiesce();
            worker.drained().await;
        }
    }
}

crate::integration_items!("src_service_tests_hosts_placement.rs");

#[tokio::test(start_paused = true)]
async fn placement_uses_local_grants_and_only_the_current_peer_row() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "x86_64").await;
    let h = site.h.as_ref();
    let b = ready(FIRST).body;
    let choose = || worker.select(h, &b, None, None);
    let row = |owner, used| json!({"owner":owner,"in_force":{"figures":{"slots":1}},"used":used});
    h.doc_create("doc.builder.resources.host-a", row(1, 0))
        .await
        .unwrap();
    let hold = worker.slots.acquire().await.unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some(MAC));
    drop(hold);

    let peer = memory.connect("builder.host-b");
    peer.doc_create(&owner::owner_doc(MAC), json!({"epoch":2}))
        .await
        .unwrap();
    let name = "doc.builder.resources.host-b";
    let old = peer.doc_create(name, row(1, 1)).await.unwrap();
    let bridge = memory.connect(&memory.identity_of("bridge", MAC));
    bridge
        .doc_create(
            "doc.bridge.load.host-b",
            json!({
                "at": hgl_ai_kit::clock::utc_stamp(h.clock().now()),
                "every_s":60, "now":{"load_1":1}
            }),
        )
        .await
        .unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some(MAC));
    peer.doc_update(name, row(2, 1), old).await.unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some(LINUX));

    let mut test = b.clone();
    test["purpose"] = "iterate".into();
    test["steps"] = json!(["lint"]);
    // Raw rules alone do not count until the builder puts them in force.
    let rules = memory.connect("rules");
    rules
        .doc_create(
            "doc.rules.rules",
            json!({"builder":{"test_slots":{LINUX:{"demo":2},MAC:{"demo":1}}}}),
        )
        .await
        .unwrap();
    assert_eq!(
        worker
            .select(h, &test, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some(LINUX)
    );
    let mut in_force = row(2, 1);
    in_force["in_force"]["set"] = json!({"test_slots":{"demo":1}});
    owner::replace(&peer, name, in_force).await.unwrap();
    assert_eq!(
        worker
            .select(h, &test, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some(MAC)
    );
    assert_eq!(choose().await.unwrap().as_deref(), Some(LINUX));
}

#[tokio::test(start_paused = true)]
async fn iterate_placement_uses_in_force_test_slots_ignores_unplaced_and_excludes_debugger() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "x86_64").await;
    let h = site.h.as_ref();
    let peer = memory.connect("builder.host-b");
    peer.doc_create(&owner::owner_doc(MAC), json!({"epoch":2}))
        .await
        .unwrap();
    let peer_row = |slots: u32, used: u32, test_slots: u32| {
        json!({
            "owner": 2,
            "in_force": {
                "figures": {"slots": slots},
                "set": {"test_slots": {"demo": test_slots}}
            },
            "used": used
        })
    };
    let name = "doc.builder.resources.host-b";
    peer.doc_create(name, peer_row(2, 1, 1)).await.unwrap();
    let rules = memory.connect("rules");
    // host-a refused this update and still has 0 test_slots in force.
    rules
        .doc_create(
            "doc.rules.rules",
            json!({"builder":{"test_slots":{LINUX:{"demo":2},MAC:{"demo":1}}}}),
        )
        .await
        .unwrap();

    let mut ask = role_request(FIRST);
    ask.body["purpose"] = "iterate".into();
    ask.body["steps"] = json!(["lint"]);
    // One busy iterate build of another task on host-b so host-b is (true, false) without change affinity.
    let mut busy_b = worker.initial(h, SECOND, json!({"request":ask.to_json()}));
    busy_b["host"] = MAC.into();
    busy_b["status"] = "running".into();
    busy_b["issue"] = 99.into();
    busy_b["asked"]["request"]["env"]["about"]["issue"] = 99.into();
    busy_b["asked"]["request"]["body"]["issue"] = 99.into();
    h.doc_create(&key(SECOND), busy_b).await.unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(MAC));

    // Even when host-b refuses checkouts on the same platform, 0-slot host-a does not take it.
    let sign_b = format!("doc.builder.sign.{MAC}");
    owner::replace(
        &peer,
        &sign_b,
        json!({"host":MAC,"owner":2,"holds_secs":120,"runs":true,"refuses":true}),
    )
    .await
    .unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(MAC));
    owner::replace(
        &peer,
        &sign_b,
        json!({"host":MAC,"owner":2,"holds_secs":120,"runs":true}),
    )
    .await
    .unwrap();

    // Debugger iterate builds need no TEST slot, so idle host-a wins over busy host-b.
    let mut dbg = ask.clone();
    dbg.env.role = Some("debugger".into());
    assert_eq!(worker.route(h, &dbg).await.unwrap().as_deref(), Some(LINUX));

    // Give host-a 1 test_slot in force and remove busy_b so host-b has a free test_slot.
    // With host-b's general load higher (1/2 vs 0/2), an unplaced record accepted by host-a
    // without a choice must not charge host-a (charging host-a would pick host-b instead).
    worker
        .slots
        .resize(2, BTreeMap::from([("demo".to_owned(), 1)]));
    h.doc_delete(&key(SECOND), get(h, SECOND).await.unwrap().revision)
        .await
        .unwrap();
    let mut unplaced = worker.initial(h, THIRD, json!({"request":ask.to_json()}));
    unplaced["host"] = LINUX.into();
    unplaced["placing"] = json!({});
    let rev = h.doc_create(&key(THIRD), unplaced.clone()).await.unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));

    // Now make general load favor host-b (host-b 0/2 vs host-a 1/2): without a choice,
    // both have a free test_slot so host-b wins; once the unplaced record chooses host-b,
    // host-b's test_slot is charged and routing flips to host-a.
    owner::replace(&peer, name, peer_row(2, 0, 1))
        .await
        .unwrap();
    let _busy_a = worker.slots.acquire().await.unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(MAC));
    unplaced["placing"] = json!({"choice":{"host":MAC,"reason":"room"}});
    h.doc_update(&key(THIRD), unplaced, rev).await.unwrap();
    assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
}

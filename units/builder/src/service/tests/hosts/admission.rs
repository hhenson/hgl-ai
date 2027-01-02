use super::*;

fn snapshot(site: &Site, head: &str) -> std::path::PathBuf {
    let dir = site.worker.lane.cfg.root.join("placement").join(head);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(start_paused = true)]
async fn a_later_release_waits_for_a_peer_claim_and_follows_the_finished_package() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let holder = placement::pair(&a, "x86_64").await;
    let peer = second_linux(&b, &a).await;
    let h = b.h.as_ref();
    let version = "a".repeat(40);
    let head = "b".repeat(40);
    for site in [&a, &b] {
        fs::write(
            snapshot(site, &head).join("packages.json"),
            json!({"linux-x86_64":{"demo":version}}).to_string(),
        )
        .unwrap();
    }
    let mut first = landed(&version);
    first.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let producer = next_id(&first, "demo-linux-x86_64");
    peer.handle(b.h.clone(), &first).await.unwrap();
    assert!(h.doc_get(&key(&producer)).await.unwrap().is_none());
    a.control("draining").await;
    let mut next = landed(&head);
    next.env.id = "next-landing".into();
    next.env.about.as_mut().unwrap().issue = Some(1008);
    next.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
    let release = next_id(&next, "release-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{release}");
    peer.handle(b.h.clone(), &next).await.unwrap();
    assert_eq!(h.doc_get(&claim).await.unwrap().unwrap().value["host"], MAC);
    assert!(h.doc_get(&key(&release)).await.unwrap().is_none());
    holder.handle(a.h.clone(), &first).await.unwrap();
    let mut row = get(h, &producer).await.unwrap().value;
    assert_eq!(row["status"], "queued");
    row["status"] = "running".into();
    row["version"] = version.into();
    owner::replace(a.h.as_ref(), &key(&producer), row.clone())
        .await
        .unwrap();
    peer.resume_artifacts(b.h.clone(), true).await.unwrap();
    holder.handle(a.h.clone(), &next).await.unwrap();
    assert!(h.doc_get(&key(&release)).await.unwrap().is_none());
    fs::create_dir_all(a.worker.lane.cfg.root.join("artifacts").join(&producer)).unwrap();
    row["status"] = "pass".into();
    row["package_present"] = true.into();
    owner::replace(a.h.as_ref(), &key(&producer), row)
        .await
        .unwrap();
    // Only the producer gets the completion wake. The provisional
    // release owner remains eligible but lacks this input.
    holder.resume_artifacts(a.h.clone(), false).await.unwrap();
    assert_eq!(
        h.doc_get(&claim).await.unwrap().unwrap().value["host"],
        LINUX
    );
    let build = get(h, &release).await.unwrap().value;
    assert_eq!(build["host"], LINUX);
    assert_eq!(build["status"], "queued");
    peer.resume_artifacts(b.h.clone(), false).await.unwrap();
    assert_eq!(
        memory
            .writes()
            .iter()
            .filter(|w| w.name == key(&release))
            .count(),
        1
    );
    holder.quiesce();
    holder.drained().await;
}

#[tokio::test(start_paused = true)]
async fn release_waits_only_for_a_possible_version_queued_claimed_or_saved_by_fresh() {
    for producer_is in ["claimed", "queued", "saved"] {
        for matching in [false, true] {
            let (memory, _) = fleet();
            let a = Site::new(&memory, LINUX).await;
            let b = Site::new(&memory, MAC).await;
            let worker = placement::pair(&a, "x86_64").await;
            let h = a.h.as_ref();
            a.control("draining").await;
            b.control("draining").await;
            let old = "a".repeat(40);
            let wanted = "b".repeat(40);
            let head = "c".repeat(40);
            let version = if matching { &wanted } else { &old };
            for (commit, v) in [(&old, version), (&head, &wanted)] {
                fs::write(
                    snapshot(&a, commit).join("packages.json"),
                    json!({"linux-x86_64":{"demo":v}}).to_string(),
                )
                .unwrap();
            }
            let mut failed = record(SECOND, "fail");
            failed["purpose"] = "artifact".into();
            failed["version"] = wanted.into();
            h.doc_create(&key(SECOND), failed).await.unwrap();
            let mut producer = record(FIRST, "queued");
            producer["purpose"] = "artifact".into();
            producer["host"] = MAC.into();
            producer["head"] = old.into();
            if producer_is == "queued" {
                b.h.doc_create(&key(FIRST), producer).await.unwrap();
            } else if producer_is == "saved" {
                // `fresh` marks the old build first, and then submits the new one.
                let mut replaced = producer.clone();
                replaced["status"] = "pass".into();
                producer["id"] = THIRD.into();
                replaced["replaced"] = json!({"by":THIRD});
                replaced["replacement"] = producer;
                b.h.doc_create(&key(FIRST), replaced).await.unwrap();
            } else {
                b.h.doc_create(
                    &format!("doc.builder.artifact-owner.{FIRST}"),
                    json!({"host":MAC,"asked":{"event":{"body":producer}}}),
                )
                .await
                .unwrap();
            }
            let mut event = landed(&head);
            event.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
            let id = next_id(&event, "release-linux-x86_64");
            worker.handle(a.h.clone(), &event).await.unwrap();
            let row = h.doc_get(&key(&id)).await.unwrap();
            assert_eq!(row.is_none(), matching, "{producer_is}");
            if let Some(row) = row {
                assert_eq!(row.value["status"], "queued");
            }
            worker.quiesce();
            worker.drained().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_named_role_build_keeps_its_bridge_default() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let service = linux.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let mut draft = ready(FIRST).host(LINUX);
    for key in ["arch", "platform"] {
        draft.body.as_object_mut().unwrap().remove(key);
    }
    let answer = reply(
        bridge
            .request(draft, bridge.clock().now() + chrono::Duration::seconds(30))
            .await,
    );
    assert_eq!(answer.body["state"], "refused");
    assert!(records(linux.h.as_ref()).await.unwrap().is_empty());
    service.stop().await.unwrap();
}

/// The tester would refuse the build's event, and its asker wait for good.
#[tokio::test(start_paused = true)]
async fn a_test_named_twice_is_refused_before_the_build_is_accepted() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let service = linux.serve().await;
    let bridge = memory.connect("bridge.host-b");
    for (purpose, steps, why) in [
        ("iterate", json!(["unit", "unit"]), "named twice"),
        ("custom", json!(["a", "unit", "a"]), "named twice"),
        ("iterate", json!([]), "Name at least one test"),
    ] {
        let mut draft =
            ready(FIRST).id(format!("ask-{purpose}-{}", steps.as_array().unwrap().len()));
        draft.body["purpose"] = purpose.into();
        draft.body["test"] = json!({"steps":steps});
        if purpose == "custom" {
            draft.body["for"] = SECOND.into();
        }
        let until = bridge.clock().now() + chrono::Duration::seconds(30);
        let answer = reply(bridge.request(draft, until).await);
        assert_eq!(answer.body["state"], "refused", "{steps}");
        let reason = answer.body["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert!(records(linux.h.as_ref()).await.unwrap().is_empty());
    }
    service.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pinned_kept_compile_with_no_test_producer_is_routed_and_recorded() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let ask = placement::split_ask(h);
    let dir = snapshot(&site, ask.body["base"].as_str().unwrap());
    fs::write(
        dir.join("repository"),
        RECIPE.replace("unit='demo'", "unit='repository'"),
    )
    .unwrap();
    assert_eq!(
        site.worker.route(h, &ask).await.unwrap().as_deref(),
        Some(LINUX)
    );
    site.worker.request(site.h.clone(), &ask).await.unwrap();
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
    assert_eq!(
        row["reason"], "recipe: no test executable producer",
        "{row}"
    );
    assert_eq!(row["published"], true);
    assert!(site.worker.active.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn unknown_and_wrong_platform_steps_are_request_errors() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let dir = snapshot(&site, &"a".repeat(40));
    fs::write(
        dir.join("demo"),
        format!("{RECIPE}[[step]]\nname='apple'\nplatforms=['macos']\nrun='true'\n"),
    )
    .unwrap();
    let h = site.h.as_ref();
    for (id, name) in [(FIRST, "unknown"), (SECOND, "apple")] {
        let mut ask = placement::gate();
        ask.body = ready(id).body;
        ask.body["purpose"] = "iterate".into();
        ask.body["steps"] = json!([name]);
        assert_eq!(
            site.worker.route(h, &ask).await.unwrap().as_deref(),
            Some(LINUX)
        );
        site.worker.request(site.h.clone(), &ask).await.unwrap();
        let row = get(h, id).await.unwrap().value;
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["not_run_cause"], "invalid-request");
        assert_eq!(row["published"], true);
    }
    assert!(site.worker.active.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn retry_of_no_builder_uses_the_original_ask_and_the_new_host() {
    for event in [false, true] {
        let (memory, _) = fleet();
        let linux = Site::new(&memory, LINUX).await;
        let mac = Site::new(&memory, MAC).await;
        linux.control("retired").await;
        let h = mac.h.as_ref();
        let mut ask = placement::gate();
        let id = if event {
            let mut landed = landed(&"a".repeat(40));
            landed.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
            mac.worker.handle(mac.h.clone(), &landed).await.unwrap();
            next_id(&landed, "demo-linux-x86_64")
        } else {
            ask.body = ready(FIRST).body;
            mac.worker.request(mac.h.clone(), &ask).await.unwrap();
            FIRST.to_owned()
        };
        let old = get(h, &id).await.unwrap().value;
        assert_eq!(old["not_run_cause"], "no-builder");
        assert_eq!(old["host"], MAC);
        linux.control("draining").await;
        ask.env.kind = "req.builder.again".into();
        ask.body = json!({"id":id});
        assert_eq!(
            mac.worker.route(h, &ask).await.unwrap().as_deref(),
            Some(LINUX)
        );
        ask.env.host = Some(LINUX.into());
        linux.worker.request(linux.h.clone(), &ask).await.unwrap();
        let retry = next_id(&ask, "again");
        let row = get(h, &retry).await.unwrap().value;
        assert_eq!(row["asked"], old["asked"]);
        assert_eq!(row["host"], LINUX);
        assert_eq!(row["status"], "queued");
        if event {
            assert_eq!(row["retry_of"], id);
            assert_eq!(row["landing"], old["landing"]);
        }
        linux.control("retired").await;
        assert_eq!(
            mac.worker.route(h, &ask).await.unwrap().as_deref(),
            Some(LINUX)
        );
        linux.worker.quiesce();
        linux.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn without_and_again_keep_the_only_step_as_an_omission() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.worker.slots.resize(2, [("demo".to_owned(), 1)].into());
    site.control("draining").await;
    let dir = snapshot(&site, &"a".repeat(40));
    fs::write(
        dir.join("demo"),
        format!("{RECIPE}needs=['sdk:compiler']\n"),
    )
    .unwrap();
    let h = site.h.as_ref();
    let mut body = ready(FIRST).body;
    body["purpose"] = "artifact".into();
    let mut old = site
        .worker
        .initial(h, FIRST, json!({"event":{"body":body}}));
    old["status"] = "not-run".into();
    old["planned"] = json!(["lint"]);
    h.doc_create(&key(FIRST), old.clone()).await.unwrap();
    let mut ask = placement::gate();
    ask.body = json!({"value":"lint"});
    for way in ["without", "again"] {
        site.worker
            .again(site.h.clone(), &ask, &old, way)
            .await
            .unwrap();
        old = get(h, &next_id(&ask, way)).await.unwrap().value;
        assert_eq!(old["status"], "queued");
        assert_eq!(old["without"], "lint");
        old["status"] = "not-run".into();
    }
    site.worker.quiesce();
    site.worker.drained().await;
}

struct Activation;
impl Admin for Activation {
    fn remove_place(&self, _: &str, _: &str, _: Option<u64>) -> Result<Value> {
        unreachable!()
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        assert!(matches!(
            (repo, unit),
            ("hgl-ai", "demo") | ("hgl_std", "repository")
        ));
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn the_sign_tracks_installed_recipes_at_start_and_activation() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, MAC).await;
    let worker = site.worker.with_admin(Arc::new(Activation));
    let h = site.h.as_ref();
    let cfg = &worker.lane.cfg;
    let installed = |repo: &str, unit: &str, step: &str| {
        let dir = cfg.installed_recipes(repo);
        fs::create_dir_all(&dir).unwrap();
        let text = format!("repo='{repo}'\nunit='{unit}'\n[[step]]\nname='check'\n{step}\n");
        fs::write(dir.join(unit), text).unwrap();
    };
    let home = crate::unit::HOME;
    installed(home, "demo", "run='true'\nplatforms=['linux']");
    installed("hgl_std", "repository", "run={linux='true'}");
    installed("cross", "demo", "run='true'\narch=['x86_64']");
    let root = cfg.installed_recipes(home);
    let snapshot = root.join("a".repeat(40));
    fs::create_dir(&snapshot).unwrap();
    fs::write(
        snapshot.join("demo"),
        RECIPE.replace("repo='demo'", &format!("repo='{home}'")),
    )
    .unwrap();
    fs::write(root.join("other"), RECIPE).unwrap();
    worker.reconcile_runs(site.h.clone()).await.unwrap();
    worker.admit();
    let reported = async || {
        let key = format!("doc.builder.sign.{MAC}");
        let sign = h.doc_get(&key).await.unwrap().unwrap().value;
        let errors = Contracts::built()
            .unwrap()
            .check_value("doc.builder.sign.v1", &sign);
        assert!(errors.is_empty(), "{errors:?}");
        sign["buildable_repositories"].clone()
    };
    worker.beat(h).await.unwrap();
    assert_eq!(reported().await, json!(["demo"]));

    let mut ask = placement::gate();
    ask.env.host = Some(MAC.into());
    ask.body = json!({"way":"recipe","reason":"refresh",
        "item":{"id":"repository","repo":"hgl_std","host":MAC}});
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    installed("hgl_std", "repository", "run={macos='true'}");
    worker.way(site.h.clone(), &ask, &ov).await.unwrap();
    assert_eq!(reported().await, json!(["demo", "hgl_std"]));
    worker.beat(h).await.unwrap();
    assert_eq!(reported().await, json!(["demo", "hgl_std"]));

    installed("demo", "demo", "run='true'\nplatforms=['linux']");
    installed("hgl_std", "repository", "run={linux='true'}");
    worker.way(site.h.clone(), &ask, &ov).await.unwrap();
    assert_eq!(reported().await, json!([]));

    installed(home, "demo", "run='true'");
    installed(home, "other", "run='true'");
    ask.body["item"] = json!({"id":"demo","host":MAC});
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    worker.way(site.h.clone(), &ask, &ov).await.unwrap();
    assert_eq!(reported().await, json!([home]));

    fs::write(cfg.installed_recipes("demo").join("demo"), [0xff]).unwrap();
    worker.share_placements(h, None).await.unwrap();
    assert_eq!(reported().await, Value::Null);
}

#[tokio::test(start_paused = true)]
async fn a_slow_inventory_scan_allows_beats_newer_scans_and_withdrawal() {
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let worker = &site.worker;
    let key = format!("doc.builder.sign.{LINUX}");
    let read = async || h.doc_get(&key).await.unwrap().unwrap();
    worker.admit();
    worker.beat(h).await.unwrap();
    let initial = read().await;
    let (started, scanning) = tokio::sync::oneshot::channel();
    let (resume, released) = tokio::sync::oneshot::channel();
    let slow = worker.refresh_repositories(h, async {
        started.send(()).unwrap();
        released.await.unwrap();
        let units = BTreeMap::from([("demo".to_owned(), RECIPE.to_owned())]);
        Ok(BTreeMap::from([("old".to_owned(), units)]))
    });
    let during = async {
        scanning.await.unwrap();
        assert!(worker.signs.try_lock().is_ok());
        clock.advance(chrono::Duration::seconds(1));
        worker.beat(h).await.unwrap();
        assert_ne!(read().await.revision, initial.revision);
        worker.share_placements(h, None).await.unwrap();
        assert_eq!(
            read().await.value["buildable_repositories"],
            json!(["demo"])
        );
        worker.withdraw(h).await.unwrap();
        let withdrawn = read().await;
        assert_eq!(withdrawn.value["holds_secs"], 0);
        resume.send(()).unwrap();
        withdrawn.revision
    };
    let ((), withdrawn) = tokio::join!(slow, during);
    assert_eq!(read().await.revision, withdrawn);
    worker.admit();
    worker.beat(h).await.unwrap();
    assert_eq!(
        read().await.value["buildable_repositories"],
        json!(["demo"])
    );
}

/// The hub can hold up any part of what an activation gives the peers.
#[tokio::test(start_paused = true)]
async fn a_slow_share_of_the_recipes_allows_beats_newer_scans_and_withdrawal() {
    use sha2::Digest as _;
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let (h, worker) = (site.h.as_ref(), &site.worker);
    let text = format!(
        "doc.builder.recipe-text.{}",
        hex::encode(sha2::Sha256::digest(RECIPE))
    );
    let listed = format!("doc.builder.recipes.{LINUX}");
    let key = format!("doc.builder.sign.{LINUX}");
    let read = async || h.doc_get(&key).await.unwrap().unwrap();
    for point in [
        format!("get:{text}"),
        format!("create:{text}"),
        format!("create:{listed}"),
    ] {
        for name in [&text, &listed] {
            if let Some(d) = h.doc_get(name).await.unwrap() {
                h.doc_delete(name, d.revision).await.unwrap();
            }
        }
        worker.admit();
        let gate = memory.gate(&point);
        let activation = worker.share_placements(h, None);
        let during = async {
            gate.reached().await;
            let before = read().await.revision;
            clock.advance(chrono::Duration::seconds(1));
            worker.beat(h).await.unwrap();
            let sign = read().await;
            assert_ne!(sign.revision, before, "{point}");
            assert_eq!(sign.value["buildable_repositories"], Value::Null, "{point}");
            // The next activation finds no recipe any more. It waits for its turn.
            let newer = worker.refresh_repositories(h, async { Ok(BTreeMap::new()) });
            tokio::pin!(newer);
            assert!(newer.as_mut().now_or_never().is_none());
            worker.withdraw(h).await.unwrap();
            assert_eq!(read().await.value["holds_secs"], 0, "{point}");
            worker.admit();
            gate.open();
            newer.await;
        };
        let (got, ()) = tokio::join!(activation, during);
        got.unwrap();
        assert_eq!(
            read().await.value["buildable_repositories"],
            json!([]),
            "{point}"
        );
        let recipes = h.doc_get(&listed).await.unwrap().unwrap().value;
        assert_eq!(recipes["repositories"], json!({}), "{point}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_sign_write_still_shares_the_recipe_and_the_next_beat_repairs_the_sign() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let head = "a".repeat(40);
    fs::write(snapshot(&site, &head).join("demo"), RECIPE).unwrap();
    let worker = site.worker.with_admin(Arc::new(Activation));
    worker.admit();
    let key = format!("doc.builder.sign.{LINUX}");
    let h = site.h.as_ref();
    let before = h.doc_get(&key).await.unwrap().unwrap().revision;
    let fault = faulty::Faulty::at(&site.h, "put", &key, faulty::Fault::Away, 1);
    let mut ask = placement::gate();
    ask.env.host = Some(LINUX.into());
    ask.body = json!({"way":"recipe","item":{"id":"demo","host":LINUX},"reason":"refresh"});
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    worker.way(fault.clone(), &ask, &ov).await.unwrap();
    assert_eq!(h.doc_get(&key).await.unwrap().unwrap().revision, before);
    let placement = format!("doc.builder.placement.{head}.demo");
    assert_eq!(
        h.doc_get(&placement).await.unwrap().unwrap().value["recipe"],
        RECIPE
    );
    worker.beat(fault.as_ref()).await.unwrap();
    let sign = h.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(sign.value["buildable_repositories"], json!(["demo"]));
}

#[tokio::test(start_paused = true)]
async fn activation_requires_the_addressed_host_and_only_shares_unit_files() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let head = "a".repeat(40);
    let dir = snapshot(&site, &head);
    for unit in ["demo", "demo.bak", "a_b", "packages.json"] {
        fs::write(dir.join(unit), RECIPE).unwrap();
    }
    let h = site.h.as_ref();
    let worker = site.worker.clone().with_admin(Arc::new(Activation));
    let mut ask = placement::gate();
    ask.body = json!({"way":"recipe","item":{"id":"demo"},"reason":"refresh"});
    for (address, item) in [
        (None, None),
        (None, Some(LINUX)),
        (Some(LINUX), Some(MAC)),
        (Some(MAC), Some(LINUX)),
        (Some(LINUX), Some(LINUX)),
    ] {
        ask.env.host = address.map(String::from);
        if let Some(host) = item {
            ask.body["item"]["host"] = host.into();
        }
        let ov = serde_json::from_value(ask.body.clone()).unwrap();
        assert_eq!(
            worker.way(site.h.clone(), &ask, &ov).await.is_ok(),
            address == Some(LINUX) && item == Some(LINUX)
        );
    }
    // Another repository's recipe is named with it.
    ask.env.host = Some(LINUX.into());
    let item = json!({"id":"repository","repo":"hgl_std","host":LINUX});
    ask.body["item"] = item;
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    let change = worker.way(site.h.clone(), &ask, &ov).await.unwrap();
    let after = json!({"repo":"hgl_std","unit":"repository"});
    assert_eq!(change.after, Some(after));
    worker.share_placements(h, None).await.unwrap();
    let prefix = format!("doc.builder.placement.{head}.");
    assert_eq!(
        h.doc_keys(&prefix).await.unwrap(),
        [format!("{prefix}demo")]
    );
    let mut b = ready(FIRST).body;
    b["unit"] = "demo.bak".into();
    assert!(worker.placement_data(h, &b).await.is_err());
}

/// The ask `message` for the `iterate` build `id`, from the worker `seat` stamped with `role`.
fn worker_iterate(id: &str, message: &str, seat: &str, role: &str) -> Draft {
    let mut ask = ready(id).id(message);
    ask.seat = None;
    let seat = Seat::Worker {
        repo: "demo".into(),
        issue: 12,
        role: seat.into(),
    };
    let mut ask = ask
        .from_parts(seat, role)
        .binding("worker-a", "vendor/model");
    ask.body["purpose"] = "iterate".into();
    ask
}

#[tokio::test(start_paused = true)]
async fn debugger_run_build_with_or_without_tests_uses_an_ordinary_slot() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.worker.slots.resize(2, [("demo".to_owned(), 1)].into());
    site.control("draining").await;
    let service = site.serve().await;
    let bridge = memory.connect("bridge.host-a");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    for id in [FIRST, SECOND] {
        let mut ask = worker_iterate(id, id, "debug", "debugger");
        ask.body["tree"] = "host-a=demo=12=debug".into();
        if id == SECOND {
            ask.body["test"] = json!({"steps":["unit"],"times":1});
        }
        let handoff = ask.body.get("test").cloned();
        let answer = reply(bridge.request(ask, until).await).body;
        assert_eq!(answer["state"], "accepted", "{answer}");
        let r = get(site.h.as_ref(), id).await.unwrap().value;
        assert_eq!(request::handoff(asked_body(&r["asked"])), handoff);
        let slot = site
            .worker
            .slots
            .for_build(&r, &Cancel::default())
            .now_or_never();
        assert!(matches!(slot, Some(Ok(_))));
    }
    service.stop().await.unwrap();
}

/// hgl-ai#7371
#[tokio::test(start_paused = true)]
async fn an_implementor_can_name_no_steps_and_keeps_to_the_test_slots() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.worker.slots.resize(2, [("demo".to_owned(), 1)].into());
    site.control("draining").await;
    let service = site.serve().await;
    let bridge = memory.connect("bridge.host-a");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    let ask = async |name: &str, seat: &str, role: &str, change: Value| {
        let mut ask = worker_iterate(FIRST, name, seat, role);
        for (key, value) in change.as_object().unwrap() {
            ask.body[key] = value.clone();
        }
        reply(bridge.request(ask, until).await).body
    };
    for (name, seat, role, change) in [
        ("reviewer", "review", "reviewer", json!({})),
        ("no-steps", "impl", "implementor", json!({"steps":[]})),
        (
            "no-tests",
            "impl",
            "implementor",
            json!({"test":{"steps":[]}}),
        ),
    ] {
        let answer = ask(name, seat, role, change).await;
        assert_eq!(answer["state"], "refused", "{name}: {answer}");
        let why = answer["reason"].as_str().unwrap();
        assert!(why.contains("Name at least one test"), "{name}: {why}");
    }
    assert!(records(site.h.as_ref()).await.unwrap().is_empty());

    let answer = ask("default", "impl", "implementor", json!({})).await;
    assert_eq!(answer["state"], "accepted", "{answer}");
    let r = get(site.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["status"], "queued", "{r}");
    assert_eq!(request::handoff(asked_body(&r["asked"])), None);

    // With places free it still waits while the repository's TEST slot is occupied.
    let slots = &site.worker.slots;
    let busy = json!({"id":SECOND,"repo":"demo","purpose":"iterate"});
    let _held = slots.beside_build(None, SECOND, &busy);
    let cancel = Cancel::default();
    let waiting = slots.for_build(&r, &cancel);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    let (limit, ..) = slots.counts();
    slots.resize(limit, [("demo".to_owned(), 2)].into());
    assert!(waiting.await.is_ok());
    service.stop().await.unwrap();
}

/// hgl-ai#8509: the rules of the host say which steps an author may name.
#[tokio::test(start_paused = true)]
async fn a_step_that_the_rules_do_not_list_is_refused_by_its_name() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.worker.slots.resize(2, [("demo".to_owned(), 1)].into());
    site.control("draining").await;
    let service = site.serve().await;
    let bridge = memory.connect("bridge.host-a");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    let allow = |steps: Value| {
        let section = json!({"author_steps":{LINUX:{"demo":steps}}});
        let (rules, _) = crate::operating::Rules::parse(&section, LINUX).unwrap();
        site.worker.lane.operating.set(rules);
    };
    let ask = async |name: &str| {
        let mut ask = worker_iterate(FIRST, name, "impl", "implementor");
        ask.body["steps"] = json!(["lint"]);
        ask.body["worktree_trigger"] = "manual".into();
        reply(bridge.request(ask, until).await).body
    };
    for (name, steps) in [("none", json!([])), ("other", json!(["fmt"]))] {
        allow(steps);
        let answer = ask(name).await;
        assert_eq!(answer["state"], "refused", "{answer}");
        assert!(answer["reason"].as_str().unwrap().contains("step lint"));
    }
    assert!(records(site.h.as_ref()).await.unwrap().is_empty());
    allow(json!(["lint"]));
    let answer = ask("listed").await;
    assert_eq!(answer["state"], "accepted", "{answer}");
    service.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn operator_iteration_requires_named_build_steps_and_never_hands_off_a_gate() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.worker.slots.resize(2, [("demo".to_owned(), 1)].into());
    site.control("draining").await;
    let service = site.serve().await;
    let op = memory.connect("operator");
    let until = op.clock().now() + chrono::Duration::seconds(30);
    let mut b = ready(FIRST).body;
    b["purpose"] = "iterate".into();
    let ask = |id: &str, b: &Value| {
        op.request(Draft::new("req.builder.run", b.clone()).id(id).v(2), until)
    };
    for id in ["missing", "empty"] {
        let r = reply(ask(id, &b).await);
        assert_eq!(r.body["state"], "refused");
        assert!(
            r.body["reason"].as_str().unwrap().contains("--steps"),
            "{}",
            r.body
        );
        b["steps"] = json!([]);
    }
    b["steps"] = json!(["lint"]);
    b["worktree_trigger"] = "manual".into();
    let mut forged = b.clone();
    forged["notify"] = "seat-a".into();
    assert_eq!(
        reply(ask("foreign", &forged).await).body["state"],
        "refused"
    );
    assert!(records(site.h.as_ref()).await.unwrap().is_empty());
    let reply = reply(ask("named", &b).await);
    assert_eq!(reply.body["state"], "accepted", "{}", reply.body);
    let r = get(site.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["purpose"], "iterate");
    assert_eq!(request::handoff(asked_body(&r["asked"])), None);
    assert!(crate::render::status(&r).contains("TEST"));
    assert!(crate::render::list(&[r]).contains("TEST"));
    service.stop().await.unwrap();
}

/// Each read of the hub takes longer than half the time between two signs. The signs go on,
/// and the one share still comes to its end.
#[tokio::test(start_paused = true)]
async fn a_share_that_outlasts_the_time_between_signs_is_finished() {
    use sha2::Digest as _;
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let (worker, h) = (&site.worker, site.h.as_ref());
    let every = std::time::Duration::from_secs(1);
    worker.lane.cfg.waits.set(crate::waits::Waits {
        alive_every: every,
        ..Default::default()
    });
    let dir = worker.lane.cfg.installed_recipes("demo");
    let mut texts = Vec::new();
    for unit in ["demo", "one", "two", "three"] {
        let text = RECIPE.replace("unit='demo'", &format!("unit='{unit}'"));
        fs::write(dir.join(unit), &text).unwrap();
        let digest = hex::encode(sha2::Sha256::digest(&text));
        texts.push(format!("get:doc.builder.recipe-text.{digest}"));
    }
    worker.share_placements(h, None).await.unwrap();
    worker.admit();
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let slow = futures::future::join_all(texts.iter().map(async |text| {
        loop {
            let gate = memory.gate(text);
            gate.reached().await;
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert!(n < 4 * texts.len(), "the share begins again and again");
            clock.advance(chrono::Duration::milliseconds(600));
            gate.open();
        }
    }));
    let name = format!("doc.builder.sign.{LINUX}");
    let mut signs = h.doc_watch(&name).await.unwrap();
    let mut without = BTreeSet::new();
    let named = async {
        loop {
            let sign = signs.next().await.unwrap().unwrap();
            if sign.value["buildable_repositories"] == json!(["demo"]) {
                break;
            }
            without.insert(sign.created);
        }
    };
    tokio::select! {
        // The gates first.
        biased;
        _ = slow => unreachable!(),
        () = named => {}
        () = worker.beats(h) => unreachable!(),
    }
    assert!(without.len() > 1, "{without:?}");
}

/// Recipe inventory and default `override recipe` selection remain independent of
/// `[builder].judge_repository` (hgl-ai#8688).
#[tokio::test(start_paused = true)]
async fn recipe_inventory_and_default_activation_are_distinct_from_judge_selection() {
    struct Record(Arc<std::sync::Mutex<Vec<(String, String)>>>);
    impl Admin for Record {
        fn remove_place(&self, key: &str, _: &str, _: Option<u64>) -> Result<Value> {
            Ok(json!({"key":key,"marked":true}))
        }
        fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
            self.0.lock().unwrap().push((repo.into(), unit.into()));
            Ok(())
        }
    }

    for judge in [None, Some("second")] {
        let (memory, _) = fleet();
        let mut site = Site::new(&memory, LINUX).await;
        site.set_judge(judge).await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker = site.worker.with_admin(Arc::new(Record(seen.clone())));
        let cfg = &worker.lane.cfg;
        let home = crate::unit::HOME;
        assert_eq!(cfg.installed_recipes(home), cfg.root.join("placement"));
        assert_eq!(
            cfg.installed_recipes("second"),
            cfg.root.join("placement/repo=second")
        );
        for repo in [home, "second"] {
            let dir = cfg.installed_recipes(repo);
            fs::create_dir_all(&dir).unwrap();
            let text = format!("repo='{repo}'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n");
            fs::write(dir.join("demo"), text).unwrap();
        }
        let inventory = worker.lane.buildable_recipes().unwrap();
        assert!(inventory.contains_key(home), "{inventory:?}");
        assert!(inventory.contains_key("second"), "{inventory:?}");
        assert!(inventory.contains_key("demo"), "{inventory:?}");

        let mut ask = placement::gate();
        ask.env.host = Some(LINUX.into());
        ask.body = json!({"way":"recipe","reason":"refresh","item":{"id":"demo","host":LINUX}});
        let ov = serde_json::from_value(ask.body.clone()).unwrap();
        let done = worker.way(site.h.clone(), &ask, &ov).await.unwrap();
        assert_eq!(done.after, Some(json!({"repo":home,"unit":"demo"})));
        assert_eq!(
            *seen.lock().unwrap(),
            [(home.to_owned(), "demo".to_owned())]
        );
    }
}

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
    a.worker.handle(a.h.clone(), &first).await.unwrap();
    let mut row = get(h, &producer).await.unwrap().value;
    assert_eq!(row["status"], "queued");
    row["status"] = "running".into();
    row["version"] = version.into();
    owner::replace(a.h.as_ref(), &key(&producer), row.clone())
        .await
        .unwrap();
    peer.resume_artifacts(b.h.clone(), true).await.unwrap();
    assert!(h.doc_get(&key(&release)).await.unwrap().is_none());
    fs::create_dir_all(a.worker.lane.cfg.root.join("artifacts").join(&producer)).unwrap();
    row["status"] = "pass".into();
    row["package_present"] = true.into();
    owner::replace(a.h.as_ref(), &key(&producer), row)
        .await
        .unwrap();
    peer.resume_artifacts(b.h.clone(), false).await.unwrap();
    assert_eq!(
        h.doc_get(&claim).await.unwrap().unwrap().value["host"],
        LINUX
    );
    a.worker.handle(a.h.clone(), &next).await.unwrap();
    let build = get(h, &release).await.unwrap().value;
    assert_eq!(build["host"], LINUX);
    assert_eq!(build["status"], "queued");
    a.worker.quiesce();
    a.worker.drained().await;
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
    fn remove_place(&self, _: &str) -> Result<Value> {
        unreachable!()
    }
    fn refresh(&self, unit: &str) -> Result<()> {
        assert_eq!(unit, "demo");
        Ok(())
    }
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

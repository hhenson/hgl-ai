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
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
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
        assert!(
            x86.validate_local(a.h.as_ref(), &json!({"request":pinned.to_json()}), None)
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

#[tokio::test(start_paused = true)]
async fn a_shared_request_prefers_the_cpu_without_a_reserved_check_conflict() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    up(&memory, MAC).await;
    let worker = pair(&site, "aarch64").await;
    let dir = worker.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("demo"),
        format!(
            "{}[[step]]\nname='checks-units'\narch=['x86_64']\nrun='false'\n",
            RECIPE.replace("repo='demo'", "repo='hgl-ai'")
        ),
    )
    .unwrap();
    let mut ask = role_request(FIRST);
    ask.body["repo"] = "hgl-ai".into();
    ask.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
    ask.body["purpose"] = "iterate".into();
    ask.body["worktree_trigger"] = "manual".into();
    ask.body["steps"] = json!(["checks-units"]);
    ask.body.as_object_mut().unwrap().remove("arch");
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
    assert!(
        worker
            .validate_local(site.h.as_ref(), &json!({"request":ask.to_json()}), None)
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
    let site = Site::new(&memory, LINUX).await;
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
    let site = Site::new(&memory, LINUX).await;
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

#[cfg(feature = "integration")]
mod git_cases {
    use super::*;
    use crate::integration::git;

    #[tokio::test]
    async fn checkout_can_be_the_first_to_find_an_invalid_step() {
        let dir = tempfile::tempdir().unwrap();
        let head = execution::origin(dir.path());
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.checkout(dir.path(), true);
        let mut ask = gate();
        ask.body = ready(FIRST).body;
        ask.body["purpose"] = "iterate".into();
        ask.body["steps"] = json!(["unknown"]);
        ask.body["head"] = head.clone().into();
        ask.env.about.as_mut().unwrap().head = Some(head);
        site.worker.request(site.h.clone(), &ask).await.unwrap();
        site.worker.drained().await;
        let row = get(site.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["published"], true);
    }

    /// Its event would open a wait for tests that no tester runs.
    #[tokio::test]
    async fn an_accepted_build_with_a_test_named_twice_hands_nothing_on() {
        let dir = tempfile::tempdir().unwrap();
        let head = execution::origin(dir.path());
        for (id, tests, built) in [
            (FIRST, json!(["unit"]), true),
            (SECOND, json!(["unit", "unit"]), false),
        ] {
            let (memory, _) = fleet();
            let site = Site::new(&memory, LINUX).await;
            site.checkout(dir.path(), true);
            let mut ask = gate();
            ask.body = ready(id).body;
            ask.body["purpose"] = "iterate".into();
            ask.body["test"] = json!({"steps":tests});
            ask.body["head"] = head.clone().into();
            ask.env.about.as_mut().unwrap().head = Some(head.clone());
            // The worker's own entry, past the check of a new request.
            site.worker.request(site.h.clone(), &ask).await.unwrap();
            site.worker.drained().await;
            let row = get(site.h.as_ref(), id).await.unwrap().value;
            assert_eq!(row["published"], true, "{row}");
            let kinds: Vec<_> = memory
                .stored()
                .iter()
                .filter_map(|s| s.decode().ok())
                .map(|m| m.env.kind)
                .filter(|k| k == "evt.builder.built" || k == "evt.builder.not_run")
                .collect();
            if built {
                assert_eq!(row["status"], "pass", "{row}");
                assert_eq!(kinds, ["evt.builder.built"]);
            } else {
                assert_eq!(row["status"], "not-run");
                assert_eq!(row["not_run_cause"], "invalid-request", "{row}");
                assert_eq!(kinds, ["evt.builder.not_run"]);
            }
        }
    }

    #[tokio::test]
    async fn ready_checks_the_pending_omission_against_the_actual_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        let (needs, approved) = target_recipes();
        let recipe = repo.join("units/demo/recipe.toml");
        fs::write(&recipe, &approved).unwrap();
        git(repo, &["commit", "-am", "approve the omission"]);
        git(repo, &["checkout", "-b", "topic"]);
        for confirmed in [true, false] {
            if !confirmed {
                fs::write(&recipe, &needs).unwrap();
            }
            git(repo, &["commit", "--allow-empty", "-am", "candidate"]);
            let head = git(repo, &["rev-parse", "HEAD"]);
            let (memory, _) = fleet();
            let site = Site::new(&memory, LINUX).await;
            site.checkout(repo, true);
            let worker = &site.worker;
            fs::write(
                worker.lane.cfg.installed_recipes("demo").join("demo"),
                &approved,
            )
            .unwrap();
            let h = site.h.as_ref();
            let mut ask = gate();
            ask.body = ready(FIRST).body;
            ask.body["head"] = head.clone().into();
            ask.env.about.as_mut().unwrap().head = Some(head);
            assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
            let row = worker.initial(h, FIRST, json!({"request":ask.to_json()}));
            let job = worker
                .prepare(h, &row, &[], &Default::default())
                .await
                .unwrap();
            assert_eq!(job.opts.left_out.contains("lint"), confirmed);
            worker.free(&job.tree_key, FIRST).await.unwrap();
        }
    }

    fn release(repo: &Path, units: &str) {
        let dir = repo.join("units/release");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("recipe.toml"),
            RECIPE.replace("unit='demo'", "unit='release'"),
        )
        .unwrap();
        fs::write(dir.join("unit.toml"), "name='release'\n").unwrap();
        fs::write(dir.join("tests.toml"), "").unwrap();
        fs::write(
            dir.join("release.toml"),
            format!("[[release]]\n[[release.platform]]\nname='linux-x86_64'\nunits=[{units}]\n"),
        )
        .unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "release list"]);
    }

    async fn with_source(site: &Site, repo: &Path) -> Worker {
        let mut cfg = site.worker.lane.cfg.clone();
        cfg.placement_sources
            .insert("demo".into(), repo.to_str().unwrap().into());
        let peer = cfg.peers.values_mut().next().unwrap();
        peer.platform = Platform::Linux;
        peer.arch = "x86_64".into();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.arch = "x86_64".into();
        lane.exec = Arc::new(
            Local::new(
                lane.cfg.root.clone(),
                Default::default(),
                Default::default(),
            )
            .on_platform(Platform::Linux),
        );
        Worker::new(lane)
    }

    async fn mac_with_source(site: &Site, repo: &Path) -> Worker {
        let mut cfg = site.worker.lane.cfg.clone();
        cfg.placement_sources
            .insert("demo".into(), repo.to_str().unwrap().into());
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = site.worker.lane.exec.clone();
        lane.arch = "aarch64".into();
        Worker::new(lane)
    }

    #[tokio::test]
    async fn an_unfetched_head_or_bad_manifest_cannot_stick_the_landing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        release(repo, "'demo','release'");
        fs::write(repo.join("units/release/release.toml"), "bad manifest").unwrap();
        git(repo, &["commit", "-am", "invalid release list"]);
        for head in ["f".repeat(40), git(repo, &["rev-parse", "HEAD"])] {
            let (memory, _) = fleet();
            let mac = Site::new(&memory, MAC).await;
            let linux = Site::new(&memory, LINUX).await;
            linux.checkout(repo, false);
            let passer = mac_with_source(&mac, repo).await;
            let worker = with_source(&linux, repo).await;
            let h = mac.h.as_ref();
            for purpose in ["release", "artifact", "gate"] {
                let mut ask = gate();
                if purpose == "gate" {
                    ask.env.about.as_mut().unwrap().head = Some(head.clone());
                    ask.body["unit"] = "release".into();
                    ask.body["head"] = head.clone().into();
                    ask.body["base"] = head.clone().into();
                } else {
                    ask.env.sender = if purpose == "release" {
                        "release"
                    } else {
                        "operator"
                    }
                    .into();
                    ask.env.about = None;
                    ask.body = json!({"id":FIRST,"purpose":purpose,"head":head,"repo":"demo",
                        "unit":"release","platform":"linux","arch":"x86_64"});
                }
                assert_eq!(passer.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
            }
            let mut evt = landed(&head);
            evt.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
            let id = next_id(&evt, "release-linux-x86_64");
            passer.handle(mac.h.clone(), &evt).await.unwrap();
            worker.handle(linux.h.clone(), &evt).await.unwrap();
            worker.drained().await;
            let row = get(h, &id).await.unwrap().value;
            assert_eq!(row["host"], LINUX);
            assert_eq!(row["status"], "not-run", "{row}");
            assert!(row["not_run_cause"].is_null());
            assert_eq!(row["published"], true);
            assert_eq!(
                h.doc_get("doc.builder.retire.host-b.demo.1007")
                    .await
                    .unwrap()
                    .unwrap()
                    .value["builds"],
                json!([id])
            );
        }
    }

    #[tokio::test]
    async fn malformed_candidate_recipes_are_rejected_at_checkout_on_the_requested_platform() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        fs::write(repo.join("units/demo/recipe.toml"), target_recipes().1).unwrap();
        git(repo, &["commit", "-am", "approved omission on main"]);
        git(repo, &["checkout", "-b", "topic"]);
        for recipe in [
            "invalid".into(),
            RECIPE.replace("unit='demo'", "unit='other'"),
            RECIPE.replace("repo='demo'", "repo='other'"),
        ] {
            fs::write(repo.join("units/demo/recipe.toml"), recipe).unwrap();
            git(repo, &["commit", "-am", "invalid candidate"]);
            let head = git(repo, &["rev-parse", "HEAD"]);
            let (memory, _) = fleet();
            let mac = Site::new(&memory, MAC).await;
            let linux = Site::new(&memory, LINUX).await;
            linux.checkout(repo, true);
            let passer = mac_with_source(&mac, repo).await;
            let worker = with_source(&linux, repo).await;
            let source = "20261218-163500-4c2a22";
            linux
                .h
                .doc_create(&key(source), record(source, "pass"))
                .await
                .unwrap();
            for site in [&mac, &linux] {
                fs::write(
                    site.worker.lane.cfg.installed_recipes("demo").join("demo"),
                    target_recipes().1,
                )
                .unwrap();
            }
            for (purpose, id) in [("ready", FIRST), ("iterate", SECOND), ("custom", THIRD)] {
                let mut ask = role_request(id);
                ask.body["purpose"] = purpose.into();
                ask.body["head"] = head.clone().into();
                ask.env.about.as_mut().unwrap().head = Some(head.clone());
                if purpose == "custom" {
                    ask.body["for"] = source.into();
                    ask.body["test"] = json!({"steps":["smoke"]});
                }
                assert_eq!(
                    passer.route(mac.h.as_ref(), &ask).await.unwrap().as_deref(),
                    Some(LINUX)
                );
                ask.env.host = Some(LINUX.into());
                worker.request(linux.h.clone(), &ask).await.unwrap();
                worker.drained().await;
                let row = get(linux.h.as_ref(), id).await.unwrap().value;
                assert_eq!(row["status"], "not-run", "{row}");
                assert!(row["not_run_cause"].is_null());
                assert_eq!(row["published"], true);
            }
        }
    }

    #[tokio::test]
    async fn release_retry_follows_a_successful_producer_retry_and_keeps_the_landing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        release(repo, "'demo','release'");
        let head = git(repo, &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        a.checkout(repo, false);
        b.checkout(repo, false);
        let first = with_source(&a, repo).await;
        let producer = with_source(&b, repo).await;
        let h = a.h.as_ref();
        b.control("draining").await;
        let mut ask = gate();
        ask.env.sender = "operator".into();
        ask.env.about = None;
        ask.body = json!({"id":FIRST,"purpose":"artifact","head":head,"repo":"demo",
            "unit":"demo","platform":"linux","arch":"x86_64"});
        ask.env.host = Some(MAC.into());
        producer.request(b.h.clone(), &ask).await.unwrap();
        let mut evt = landed(&head);
        evt.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
        let id = next_id(&evt, "release-linux-x86_64");
        first.handle(a.h.clone(), &evt).await.unwrap();
        assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
        producer.end(b.h.as_ref(), FIRST).await.unwrap();
        producer.drained().await;
        first.resume_artifacts(a.h.clone(), false).await.unwrap();
        first.drained().await;
        let old = get(h, &id).await.unwrap().value;
        assert_eq!(old["host"], LINUX);
        assert_eq!(old["reason"], "release input unavailable", "{old}");
        assert!(old["not_run_cause"].is_null());
        b.control("active").await;
        ask.env.kind = "req.builder.again".into();
        ask.body = json!({"id":FIRST});
        producer.request(b.h.clone(), &ask).await.unwrap();
        producer.drained().await;
        let input = next_id(&ask, "again");
        let row = get(h, &input).await.unwrap().value;
        assert_eq!(row["status"], "pass", "{row}");
        ask.env.id = "retry-release".into();
        ask.env.host = None;
        ask.body = json!({"id":id});
        assert_eq!(first.route(h, &ask).await.unwrap().as_deref(), Some(MAC));
        ask.env.host = Some(MAC.into());
        producer.request(b.h.clone(), &ask).await.unwrap();
        producer.drained().await;
        let result = get(h, &next_id(&ask, "again")).await.unwrap().value;
        assert_eq!(result["status"], "pass", "{result}");
        assert_eq!(result["packed"][0]["build"], input);
        assert_eq!(result["retry_of"], id);
        assert_eq!(result["landing"], old["landing"]);
        assert_eq!(result["asked"], old["asked"]);
        assert_eq!(result["host"], MAC);
    }

    #[tokio::test]
    async fn unavailable_gate_comparison_keeps_the_platform_and_reports_checkout_failure() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        release(repo, "'demo','release'");
        let path = repo.join("units/demo/recipe.toml");
        let (_, approved) = target_recipes();
        fs::write(&path, &approved).unwrap();
        git(repo, &["commit", "-am", "approval"]);
        let base = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-b", "topic"]);
        fs::write(&path, "invalid").unwrap();
        git(repo, &["commit", "-am", "bad recipe"]);
        let bad = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "main"]);
        fs::write(&path, approved.replace("unavailable", "updated")).unwrap();
        git(repo, &["commit", "-am", "conflicting approval"]);
        let conflict = git(repo, &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let mac = Site::new(&memory, MAC).await;
        let linux = Site::new(&memory, LINUX).await;
        linux.checkout(repo, true);
        let passer = mac_with_source(&mac, repo).await;
        let worker = with_source(&linux, repo).await;
        let missing = "f".repeat(40);
        for (unit, main, head, id) in [
            ("demo", &base, &bad, FIRST),
            ("demo", &conflict, &bad, SECOND),
            ("release", &base, &missing, THIRD),
        ] {
            let mut ask = gate();
            ask.body["id"] = id.into();
            ask.body["unit"] = unit.into();
            ask.body["base"] = main.clone().into();
            ask.body["head"] = head.clone().into();
            ask.env.about.as_mut().unwrap().head = Some(head.clone());
            assert_eq!(
                passer.route(mac.h.as_ref(), &ask).await.unwrap().as_deref(),
                Some(LINUX)
            );
            ask.env.host = Some(LINUX.into());
            worker.request(linux.h.clone(), &ask).await.unwrap();
            worker.drained().await;
            let row = get(linux.h.as_ref(), id).await.unwrap().value;
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["host"], LINUX);
            assert!(row["not_run_cause"].is_null());
            assert_eq!(row["published"], true);
        }
    }

    #[tokio::test]
    async fn release_listed_first_waits_for_its_sibling_and_packs_it_before_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        release(repo, "'demo','release'");
        let head = git(repo, &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.checkout(repo, false);
        let worker = &site.worker;
        worker.lane.refresh_recipe("demo", "release").unwrap();
        site.control("draining").await;
        let h = site.h.as_ref();
        let mut evt = landed(&head);
        evt.body["units"] = json!([
            {"unit":"release","platforms":["linux-x86_64"]},
            {"unit":"demo","platforms":["linux-x86_64"]}
        ]);
        let producer = next_id(&evt, "demo-linux-x86_64");
        let pack = next_id(&evt, "release-linux-x86_64");
        worker.handle(site.h.clone(), &evt).await.unwrap();
        worker
            .record_landing(h, "demo", 1007, json!({"ended":true}))
            .await
            .unwrap();
        assert_eq!(get(h, &producer).await.unwrap().value["status"], "queued");
        assert!(h.doc_get(&key(&pack)).await.unwrap().is_none());
        assert!(!site.root.path().join("removed").exists());
        site.control("active").await;
        worker.drained().await;
        let input = get(h, &producer).await.unwrap().value;
        assert_eq!(input["status"], "pass", "{input}");
        assert!(!site.root.path().join("removed").exists());
        worker
            .resume_artifacts(site.h.clone(), false)
            .await
            .unwrap();
        worker.drained().await;
        let result = get(h, &pack).await.unwrap().value;
        assert_eq!(result["status"], "pass", "{result}");
        assert_eq!(result["packed"][0]["build"], producer);
        assert!(site.root.path().join("removed").exists());
    }

    #[tokio::test]
    async fn gate_uses_the_merged_release_list_and_first_parent_versions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        execution::origin(repo);
        release(repo, "'release'");
        git(repo, &["checkout", "-b", "topic"]);
        release(repo, "'release','demo'");
        let head = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "main"]);
        fs::write(repo.join("units/demo/changed"), "new on main").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "new package"]);
        let base = git(repo, &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.checkout(repo, true);
        let worker = with_source(&site, repo).await;
        let h = site.h.as_ref();
        let mut ask = gate();
        ask.body["unit"] = "release".into();
        ask.body["head"] = head.clone().into();
        ask.env.about.as_mut().unwrap().head = Some(head.clone());
        ask.body["base"] = base.clone().into();
        // Disk allocation can change while the object set stays fixed.
        let objects = || {
            git(
                repo,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ],
            )
        };
        let before = objects();
        assert!(
            worker
                .validate_local(h, &json!({"request":ask.to_json()}), None)
                .await
                .is_err()
        );
        assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
        let mut input = record(FIRST, "pass");
        input["purpose"] = "artifact".into();
        input["version"] = base.into();
        h.doc_create(&key(FIRST), input).await.unwrap();
        fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
        assert_eq!(worker.route(h, &ask).await.unwrap().as_deref(), Some(LINUX));
        assert_eq!(objects(), before);
        assert!(!site.root.path().join("make.json").exists());
        git(
            &site.root.path().join("src"),
            &["merge", "--no-edit", &head],
        );
        let id = field(&ask.body, "id").unwrap();
        let row = worker.initial(h, id, json!({"request":ask.to_json()}));
        let job = worker
            .prepare(h, &row, &[], &Default::default())
            .await
            .unwrap();
        assert_eq!(job.packed[0]["build"], FIRST);
        worker.free(&job.tree_key, id).await.unwrap();
    }

    fn new_package(repo: &Path) -> (String, String) {
        let version = execution::origin(repo);
        fs::create_dir_all(repo.join("units/next")).unwrap();
        fs::write(
            repo.join("units/next/recipe.toml"),
            RECIPE.replace("unit='demo'", "unit='next'"),
        )
        .unwrap();
        release(repo, "'demo','next','release'");
        let head = git(repo, &["rev-parse", "HEAD"]);
        (version, head)
    }

    #[tokio::test]
    async fn pre_activation_placement_keeps_the_new_package_with_its_unchanged_input() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let (version, head) = new_package(repo);
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let worker = with_source(&a, repo).await;
        let peer = second_linux(&b, &a).await;
        b.control("draining").await;
        let h = a.h.as_ref();
        for (id, unit, v) in [(FIRST, "demo", &version), (SECOND, "next", &head)] {
            let mut input = record(id, "pass");
            input["purpose"] = "artifact".into();
            input["unit"] = unit.into();
            input["version"] = v.clone().into();
            input["host"] = MAC.into();
            fs::create_dir_all(peer.lane.cfg.root.join("artifacts").join(id)).unwrap();
            h.doc_create(&key(id), input).await.unwrap();
            peer.refresh_presence(b.h.as_ref(), id).await.unwrap();
            let (requested, purpose) = if unit == "demo" {
                ("next", "artifact")
            } else {
                ("release", "release")
            };
            let body = json!({"id":THIRD,"unit":requested,"purpose":purpose,"repo":"demo","head":head,"platform":"linux","arch":"x86_64"});
            assert_eq!(
                worker
                    .select(h, &body, None, None)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(MAC)
            );
        }
    }

    /// Two builders with the package `demo`, whose files the first has lost since. The
    /// second is busy. Gives them and the commit that adds the package `next`.
    async fn lost_input(memory: &MemoryHub, repo: &Path) -> (Site, Site, String) {
        let (version, head) = new_package(repo);
        let mut a = Site::new(memory, LINUX).await;
        let mut b = Site::new(memory, MAC).await;
        let owner = with_source(&a, repo).await;
        let peer = with_source(&b, repo).await;
        for (worker, site, id) in [(&owner, &a, FIRST), (&peer, &b, SECOND)] {
            let mut input = record(id, "pass");
            input["purpose"] = "artifact".into();
            input["version"] = version.clone().into();
            input["host"] = worker.lane.cfg.host.clone().into();
            fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(id)).unwrap();
            site.h.doc_create(&key(id), input).await.unwrap();
            worker.refresh_presence(site.h.as_ref(), id).await.unwrap();
        }
        fs::remove_dir(owner.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
        let mut busy = record(THIRD, "running");
        busy["host"] = MAC.into();
        b.h.doc_create(&key(THIRD), busy).await.unwrap();
        a.worker = owner;
        b.worker = peer;
        (a, b, head)
    }

    #[tokio::test]
    async fn peer_first_landing_moves_before_submission_when_the_owner_lost_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, _) = fleet();
        let (a, b, head) = lost_input(&memory, dir.path()).await;
        let (owner, peer, h) = (&a.worker, &b.worker, a.h.as_ref());
        let mut event = landed(&head);
        event.body["units"] = json!([{"unit":"next","platforms":["linux-x86_64"]}]);
        let id = next_id(&event, "next-linux-x86_64");
        let name = format!("doc.builder.artifact-owner.{id}");
        peer.handle(b.h.clone(), &event).await.unwrap();
        assert_eq!(
            h.doc_get(&name).await.unwrap().unwrap().value["host"],
            LINUX
        );
        assert_eq!(get(h, FIRST).await.unwrap().value["package_present"], true);
        owner.handle(a.h.clone(), &event).await.unwrap();
        assert_eq!(get(h, FIRST).await.unwrap().value["package_present"], false);
        let claim = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(claim["host"], MAC);
        assert!(claim["submission"].is_null());
        assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
        b.control("draining").await;
        peer.resume_artifacts(b.h.clone(), false).await.unwrap();
        owner.handle(a.h.clone(), &event).await.unwrap();
        assert_eq!(get(h, &id).await.unwrap().value["host"], MAC);
        assert_eq!(
            memory
                .writes()
                .iter()
                .filter(|w| w.name == key(&id))
                .count(),
            1
        );
        peer.quiesce();
        peer.drained().await;
    }

    #[tokio::test]
    async fn a_passed_artifact_request_leaves_a_builder_that_lost_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, _) = fleet();
        let (a, b, head) = lost_input(&memory, dir.path()).await;
        // Accepted builds stay queued.
        a.control("draining").await;
        b.control("draining").await;
        let h = a.h.as_ref();
        let op = memory.connect("operator");
        let until = op.clock().now() + chrono::Duration::seconds(30);
        let body = |id: &str| {
            json!({"id":id,"repo":"demo","unit":"next","head":head,"purpose":"artifact",
                "platform":"linux","arch":"x86_64"})
        };
        let draft = |ask: &str, body: Value| Draft::new("req.builder.run", body).v(2).id(ask);
        let id = "20261218-163500-4c2a22";

        // The peer trusts the record of the lost files, and passes the request on.
        let mut peer = b.serve().await;
        let ask = op.request(draft("passed", body(id)), until);
        let receive = async {
            peer.wait(|s| !s.passed.is_empty()).await;
            a.serve().await
        };
        let (answer, owner) = tokio::join!(ask, receive);
        let answer = reply(answer);
        assert_eq!(answer.env.sender, "builder.host-a");
        assert_eq!(answer.body["state"], "refused");
        let reason = answer.body["reason"].as_str().unwrap();
        assert!(reason.contains("`--host host-b`"), "{reason}");
        assert_eq!(get(h, FIRST).await.unwrap().value["package_present"], false);
        assert!(h.doc_get(&key(id)).await.unwrap().is_none());

        // Asked again, it goes by what each builder has now.
        let answer = reply(op.request(draft("anew", body(id)), until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        assert_eq!(get(h, id).await.unwrap().value["host"], MAC);

        // One that names the builder stays there, in its body or by its address.
        let pinned = "20261218-163500-4c2a24";
        let route = "doc.builder.request-host.req.builder.run.pinned";
        let passed = json!({"host":LINUX,"passed":true});
        h.doc_create(route, passed).await.unwrap();
        let mut ask = gate();
        ask.env.id = "pinned".into();
        ask.env.sender = "operator".into();
        ask.env.host = Some(LINUX.into());
        ask.body = body(pinned);
        assert!(a.worker.request(a.h.clone(), &ask).await.is_err());
        ask.body["host"] = LINUX.into();
        a.worker.request(a.h.clone(), &ask).await.unwrap();
        assert_eq!(get(h, pinned).await.unwrap().value["host"], LINUX);
        let addressed = "20261218-163500-4c2a23";
        let ask = draft("addressed", body(addressed)).host(LINUX);
        let answer = reply(op.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        assert_eq!(get(h, addressed).await.unwrap().value["host"], LINUX);

        // A retry follows its saved work, though the peer has more of the packages.
        let ended = "20261218-163500-4c2a25";
        let mut saved = record(ended, "not-run");
        saved["purpose"] = "artifact".into();
        saved["unit"] = "next".into();
        saved["head"] = head.clone().into();
        saved["asked"] = json!({"event":{"body":body(ended)}});
        h.doc_create(&key(ended), saved).await.unwrap();
        let again = Draft::new("req.builder.again", json!({"id":ended}));
        let answer = reply(op.request(again.v(2).id("retry"), until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        assert_eq!(answer.env.sender, "builder.host-a");
        let retry = answer.body["value"]["id"].as_str().unwrap();
        assert_eq!(get(h, retry).await.unwrap().value["host"], LINUX);
        owner.stop().await.unwrap();
        peer.stop().await.unwrap();
        for worker in [&a.worker, &b.worker] {
            worker.quiesce();
            worker.drained().await;
        }
    }

    #[tokio::test]
    async fn consecutive_landings_meet_at_the_running_producer_for_the_release() {
        // Whether the running build has recorded its version yet.
        for recorded in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            let (_, one) = new_package(repo);
            let change = |unit: &str| {
                fs::write(repo.join("units").join(unit).join("changed"), unit).unwrap();
                git(repo, &["add", "."]);
                git(repo, &["commit", "-m", unit]);
                git(repo, &["rev-parse", "HEAD"])
            };
            let two = change("demo");
            let three = change("next");
            let (memory, _) = fleet();
            let a = Site::new(&memory, LINUX).await;
            let b = Site::new(&memory, MAC).await;
            let owner = with_source(&a, repo).await;
            let peer = with_source(&b, repo).await;
            let h = a.h.as_ref();
            // Accepted builds stay queued, and only the first host can take the first one.
            a.control("draining").await;
            b.control("retired").await;
            let mut first = landed(&one);
            first.body["units"] = json!([{"unit":"next","platforms":["linux-x86_64"]}]);
            let next = next_id(&first, "next-linux-x86_64");
            owner.handle(a.h.clone(), &first).await.unwrap();
            let mut running = get(h, &next).await.unwrap().value;
            assert_eq!(running["host"], LINUX);
            running["status"] = "running".into();
            if recorded {
                running["version"] = one.clone().into();
            }
            owner::replace(h, &key(&next), running).await.unwrap();
            b.control("draining").await;

            // A pending build of another version draws nothing: the load decides.
            let body = json!({"id":THIRD,"unit":"demo","purpose":"artifact","repo":"demo",
                "head":three,"platform":"linux","arch":"x86_64"});
            let other = peer.select(b.h.as_ref(), &body, None, None).await;
            assert_eq!(other.unwrap().as_deref(), Some(MAC));

            let mut second = landed(&two);
            second.env.id = "second-landing".into();
            second.env.about.as_mut().unwrap().issue = Some(1008);
            second.body["units"] = json!([
                {"unit":"demo","platforms":["linux-x86_64"]},
                {"unit":"release","platforms":["linux-x86_64"]}
            ]);
            let demo = next_id(&second, "demo-linux-x86_64");
            let release = next_id(&second, "release-linux-x86_64");
            peer.handle(b.h.clone(), &second).await.unwrap();
            let claim = h.doc_get(&claim_doc(&demo)).await.unwrap().unwrap().value;
            assert_eq!(claim["host"], LINUX, "recorded={recorded}");
            owner.handle(a.h.clone(), &second).await.unwrap();
            assert_eq!(get(h, &demo).await.unwrap().value["host"], LINUX);
            assert!(h.doc_get(&key(&release)).await.unwrap().is_none());

            for (id, version) in [(&next, &one), (&demo, &two)] {
                fs::create_dir_all(owner.lane.cfg.root.join("artifacts").join(id)).unwrap();
                let mut row = get(h, id).await.unwrap().value;
                row["status"] = "pass".into();
                row["version"] = version.clone().into();
                row["package_present"] = true.into();
                owner::replace(h, &key(id), row).await.unwrap();
            }
            owner.resume_artifacts(a.h.clone(), false).await.unwrap();
            let pack = get(h, &release).await.unwrap().value;
            assert_eq!(pack["host"], LINUX);
            assert_eq!(pack["status"], "queued");
            for worker in [&owner, &peer] {
                worker.quiesce();
                worker.drained().await;
            }
        }
    }
}

use super::*;
use std::ffi::OsString;

crate::integration_items!("src_cli_tests.rs");

/// The command with `env`, and with a host file that is not there.
async fn command(env: BTreeMap<OsString, OsString>, args: &[&str]) -> Result<Done> {
    let args = ["build"].iter().chain(args).map(|a| a.to_string());
    let ctx = Ctx {
        host_file: Some("no-such-host-file.toml".into()),
        args: args.collect(),
        env,
        ..Ctx::default()
    };
    tokio::task::spawn_blocking(move || Build.run(&ctx))
        .await
        .unwrap()
}

/// The exit code, stdout and stderr of `cmd` for the command line `args`, in the
/// context that `setup` makes of the parsed one.
fn captured(
    cmd: &dyn Command,
    args: &[String],
    setup: impl FnOnce(&mut Ctx),
) -> (i32, String, String) {
    use hgl_ai_kit::command;

    let mut ctx = command::parse(args, &mut std::io::empty()).unwrap();
    setup(&mut ctx);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = command::run_parsed(
        cmd,
        args,
        Ok(ctx),
        &mut std::io::empty(),
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

const BUILT: &str = "20261218-160000-7a6b5c";

#[tokio::test]
async fn windows_reads_address_the_builder_that_did_the_work() {
    let (hub, _) = hub();
    let builder = hub.connect("builder.host-a");
    let op = hub.connect("operator");
    let alias = "20261218-160001-7a6b5d";
    for (id, row) in [
        (
            BUILT,
            json!({"id":BUILT,"platform":"windows","host":"win-a"}),
        ),
        (
            alias,
            json!({
                "id":alias,"platform":"windows","host":"win-b",
                "reused":{"from":BUILT,"host":"win-a","how":"pass"}
            }),
        ),
    ] {
        builder
            .doc_create(&format!("doc.builder.build.{id}"), row)
            .await
            .unwrap();
    }
    for cmd in ["log", "artifact"] {
        let host = windows_host(&op, cmd, &json!({"id":alias})).await;
        assert_eq!(host.as_deref(), Some("win-a"));
    }
}

#[tokio::test(start_paused = true)]
async fn iterate_cli_requires_steps_selects_manual_and_labels_only_log_text() {
    let (hub, _) = hub();
    let op = hub.connect("operator");
    let builder = hub.connect("builder.host-a");
    let mut requests = builder.requests("builder").await.unwrap();
    let mut answer = async |value: Value| {
        let d = requests.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        builder
            .answer(&m, json!({"id":m.env.id,"state":"done","value":value}))
            .await
            .unwrap();
        d.ack().await.unwrap();
        m
    };
    let mut args = vec![
        "--purpose".into(),
        "iterate".into(),
        "--id".into(),
        BUILT.into(),
    ];
    let error = client(&op, "run", &args, None).await.unwrap_err();
    assert!(error.to_string().contains("--steps"));
    args.extend(["--steps".into(), "lint,unit".into()]);
    let (result, run) = tokio::join!(client(&op, "run", &args, None), answer(json!({"id":BUILT})));
    assert_eq!(result.unwrap().text, BUILT);
    assert_eq!(run.body["steps"], json!(["lint", "unit"]));
    assert_eq!(run.body["worktree_trigger"], "manual");
    assert_eq!(crate::request::handoff(&run.body), None);

    builder
        .doc_create(&format!("doc.builder.build.{BUILT}"), run.body)
        .await
        .unwrap();
    let bytes = json!({"data":"bGluZQo="});
    let args = [BUILT.into()];
    let (result, _) = tokio::join!(client(&op, "log", &args, None), answer(bytes.clone()));
    let log = result.unwrap();
    assert_eq!(log.text, "TEST\nline\n");
    assert_eq!(log.value, bytes);

    let op: Arc<dyn Hub> = Arc::new(op);
    let relay = crate::service::Faulty::in_turn(&op, |_| false);
    let (result, _) = tokio::join!(
        client(relay.as_ref(), "log", &args, None),
        answer(bytes.clone())
    );
    let log = result.unwrap();
    assert_eq!(log.text, "line\n");
    assert_eq!(log.value, bytes);

    let normal = "20261218-160000-7a6b5d";
    builder
        .doc_create(
            &format!("doc.builder.build.{normal}"),
            json!({"purpose":"gate"}),
        )
        .await
        .unwrap();
    for id in [normal, "20261218-160000-7a6b5e"] {
        let args = [id.into()];
        let (result, _) = tokio::join!(
            client(op.as_ref(), "log", &args, None),
            answer(bytes.clone())
        );
        let log = result.unwrap();
        assert_eq!(log.text, "line\n");
        assert_eq!(log.value, bytes);
    }
}

/// hgl-ai#5379, hgl-ai#5506
#[tokio::test]
async fn list_shows_the_builds_that_every_filter_wants() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");
    let op = hub.connect("operator");
    let id = |n: usize| format!("20261218-16000{n}-7a6b5c");
    // Not in the order of their times.
    for (n, repo, unit, platform, status, host, purpose) in [
        (3, "demo", "kit", "linux", "fail", "host-a", "gate"),
        (0, "demo", "kit", "linux", "pass", "host-b", "iterate"),
        (2, "other", "kit", "macos", "not-run", "host-a", "ready"),
        (1, "demo", "app", "macos", "fail", "host-b", "gate"),
    ] {
        let row = json!({"id":id(n),"repo":repo,"unit":unit,"platform":platform,
                "status":status,"host":host,"purpose":purpose,
                "started_at":format!("20261218T16000{n}Z"),"files":{"unit.toml":""}});
        let name = format!("doc.builder.build.{}", id(n));
        builder.doc_create(&name, row).await.unwrap();
    }
    // No builder has taken 4 and 5. The claim of 3 has its build.
    for (n, repo, platform, host) in [
        (4, "demo", "linux", "host-a"),
        (5, "other", "macos", "host-b"),
        (3, "demo", "linux", "host-a"),
    ] {
        let claim = json!({"host":host,"asked":{"event":{"body":{
                "repo":repo,"unit":"release","platform":platform}}}});
        builder.doc_create(&claim_doc(&id(n)), claim).await.unwrap();
    }
    let list = async |line: &str| {
        let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        let rows = client(&op, "list", &args, None).await.unwrap().value;
        let rows = rows.as_array().unwrap().clone();
        assert!(rows.iter().all(|r| r["files"].is_null()), "{line}");
        let ids = rows.iter().map(|r| r["id"].as_str().unwrap().to_owned());
        ids.collect::<Vec<_>>()
    };
    for (line, want) in [
        ("", &[0, 1, 2, 3, 4, 5][..]),
        ("kit", &[0, 2, 3]),
        ("--repo demo", &[0, 1, 3, 4]),
        ("--status fail", &[1, 3]),
        ("--status not-run", &[2]),
        ("--status queued", &[4, 5]),
        ("--platform macos", &[1, 2, 5]),
        ("--platform windows", &[]),
        ("--host host-a", &[2, 3, 4]),
        ("--host host-b", &[0, 1, 5]),
        ("--host host-c", &[]),
        ("--purpose gate", &[1, 3]),
        ("--purpose iterate", &[0]),
        ("--purpose ready", &[2]),
        ("--purpose artifact", &[4, 5]),
        ("--purpose custom", &[]),
        ("--repo demo --status queued", &[4]),
        ("release --platform macos", &[5]),
        ("--host host-a --purpose gate", &[3]),
        ("--host host-b --purpose artifact", &[5]),
        ("--repo demo --status fail --platform linux kit", &[3]),
    ] {
        // Without `--limit` the order is the hub's.
        let mut shown = list(line).await;
        shown.sort();
        let want: Vec<_> = want.iter().map(|n| id(*n)).collect();
        assert_eq!(shown, want, "{line}");
    }
    for (line, want) in [
        ("--limit 1", &[5][..]),
        ("--limit 3", &[5, 4, 3]),
        ("--limit 99", &[5, 4, 3, 2, 1, 0]),
        ("kit --limit 2", &[3, 2]),
        ("--host host-a --limit 2", &[4, 3]),
        ("--purpose gate --limit 1", &[3]),
        ("--limit 2 --repo demo --platform linux", &[4, 3]),
    ] {
        let want: Vec<_> = want.iter().map(|n| id(*n)).collect();
        assert_eq!(list(line).await, want, "{line}");
    }

    // A short list has enough matches before it reaches this older build.
    let old = hub.gate(&format!("get:doc.builder.build.{}", id(0)));
    tokio::select! {
        biased;
        () = old.reached() => panic!("the limited list read an older build"),
        shown = list("--status fail --limit 1") => assert_eq!(shown, vec![id(3)]),
    }
}

/// What each build has as its status. No builder has taken the last.
const STATES: [&str; 4] = ["pass", "fail", "pass", "queued"];

/// The hub with a claim for each of [`STATES`], and what writes the builds.
async fn claimed() -> (
    hgl_ai_kit::hub::memory::MemoryHub,
    Arc<dyn Hub>,
    impl Future<Output = ()>,
) {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");
    let op: Arc<dyn Hub> = Arc::new(hub.connect("operator"));
    let name = format!("{IN_FORCE}host-a");
    let figures = json!({"host":"host-a","waiting":0});
    builder.doc_create(&name, figures).await.unwrap();
    for n in 0..STATES.len() {
        let claim = json!({"host":"host-a","asked":{"event":{"body":{
                "repo":"demo","unit":"kit","platform":"linux"}}}});
        let name = claim_doc(&nth(n));
        builder.doc_create(&name, claim).await.unwrap();
    }
    let history = async move {
        for (n, status) in STATES.into_iter().enumerate().take(3) {
            let row = json!({"id":nth(n),"repo":"demo","unit":"kit","platform":"linux",
                    "status":status,"host":"host-a","purpose":"artifact"});
            let name = format!("{PREFIX}{}", nth(n));
            builder.doc_create(&name, row).await.unwrap();
        }
    };
    (hub, op, history)
}
fn nth(n: usize) -> String {
    format!("20261218-16000{n}-7a6b5c")
}
/// `cmd` shows each build as the hub has it.
fn shows_history(cmd: &str, shown: &Value) {
    if cmd == "resources" {
        assert_eq!(shown[0]["waiting"], 1);
        return;
    }
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    let rows = shown.as_array().unwrap().iter();
    let shown: BTreeMap<_, _> = rows.map(|r| (text(&r["id"]), text(&r["status"]))).collect();
    let want = STATES.into_iter().enumerate();
    let want: BTreeMap<_, _> = want.map(|(n, s)| (nth(n), s.to_owned())).collect();
    assert_eq!(shown, want);
}

/// Let `cmd` come to the held copy of the builds, do `late` there, and give its answer.
async fn at_the_look(
    hub: &hgl_ai_kit::hub::memory::MemoryHub,
    h: &dyn Hub,
    (cmd, line): (&str, &str),
    late: impl Future<Output = ()>,
) -> Value {
    let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
    let look = hub.gate(&format!("newest:{PREFIX}"));
    let asked = client(h, cmd, &args, None);
    tokio::pin!(asked);
    tokio::select! {
        biased;
        () = look.reached() => {}
        early = &mut asked => {
            panic!("{cmd} {line}: no look at the builds: {:?}", early.map(|done| done.value))
        }
    }
    late.await;
    look.open();
    asked.await.unwrap().value
}

/// hgl-ai#6659: the claims are there, and the builds come while the command reads them.
#[tokio::test]
async fn a_history_that_comes_late_is_waited_for() {
    let (hub, op, history) = claimed().await;
    let shown = at_the_look(&hub, op.as_ref(), ("list", ""), history).await;
    shows_history("list", &shown);
    // A read that is not whole gives no state at all.
    hub.cut(&format!("newest:{PREFIX}"), 0);
    assert!(client(op.as_ref(), "list", &[], None).await.is_err());
    for (n, want) in STATES.into_iter().enumerate() {
        let shown = client(op.as_ref(), "status", &[nth(n)], None).await;
        assert_eq!(shown.unwrap().value["status"], want);
    }
}

/// hgl-ai#6659: the claims show that the listing lacks builds, and the whole is read.
#[tokio::test]
async fn a_listing_that_lacks_builds_gives_way_to_the_whole_history() {
    use crate::service::{Fault, Faulty};
    let (hub, op, history) = claimed().await;
    history.await;
    let first = format!("{PREFIX}{}", nth(0));
    let short = Faulty::picked(&op, move |call, name, _| match call {
        "keys" if name == PREFIX => Fault::Short,
        // The one that is listed.
        "get" if name == first => Fault::Invalid,
        _ => Fault::No,
    });
    for asked in [("list", "--limit 4"), ("resources", "")] {
        let shown = at_the_look(&hub, short.as_ref(), asked, async {}).await;
        shows_history(asked.0, &shown);
        hub.cut(&format!("newest:{PREFIX}"), 0);
        let args: Vec<_> = asked.1.split_whitespace().map(str::to_owned).collect();
        assert!(client(short.as_ref(), asked.0, &args, None).await.is_err());
    }
}

/// The hub as in [`claimed`] with its history, and older claims that wait for host-b.
async fn backlog() -> (hgl_ai_kit::hub::memory::MemoryHub, Arc<dyn Hub>) {
    let (hub, op, history) = claimed().await;
    history.await;
    let builder = hub.connect("builder");
    for n in 0..100 {
        let name = claim_doc(&format!("20261217-160000-{n:06x}"));
        let claim = json!({"host":"host-b"});
        builder.doc_create(&name, claim).await.unwrap();
    }
    // The held copy is not to be asked.
    hub.cut(&format!("newest:{PREFIX}"), 0);
    (hub, op)
}

/// hgl-ai#6659: older artifacts that wait cost a short list nothing.
#[tokio::test]
async fn a_short_list_reads_the_newest_alone_however_many_artifacts_wait() {
    use crate::service::{Fault, Faulty};
    let (_hub, op) = backlog().await;
    let h = Faulty::picked(&op, |call, name, _| {
        match call == "get" && !name.ends_with(&nth(3)) && !name.ends_with(&nth(2)) {
            true => Fault::Invalid,
            false => Fault::No,
        }
    });
    let args = ["--limit", "2"].map(str::to_owned);
    let shown = client(h.as_ref(), "list", &args, None).await.unwrap().value;
    let ids: Vec<_> = shown.as_array().unwrap().iter().map(|r| &r["id"]).collect();
    assert_eq!(ids, [&json!(nth(3)), &json!(nth(2))]);
}

/// hgl-ai#6659: the artifacts that wait are looked up some at once, and no listed build.
#[tokio::test]
async fn the_resources_look_up_a_bounded_number_of_claims_at_once() {
    use crate::service::{Fault, Faulty};
    use std::sync::atomic::AtomicUsize;
    let (hub, op) = backlog().await;
    let begun = Arc::new(AtomicUsize::new(0));
    let count = begun.clone();
    let h = Faulty::picked(&op, move |call, name, _| {
        let Some(id) = name.strip_prefix(PREFIX).filter(|_| call == "get") else {
            return Fault::No;
        };
        count.fetch_add(1, Ordering::SeqCst);
        match (0..3).any(|n| id == nth(n)) {
            true => Fault::Invalid,
            false => Fault::No,
        }
    });
    let first = hub.gate(&format!("get:{PREFIX}20261217-160000-000000"));
    let asked = client(h.as_ref(), "resources", &[], None);
    tokio::pin!(asked);
    tokio::select! {
        biased;
        () = first.reached() => {}
        early = &mut asked => panic!("no lookup: {:?}", early.map(|done| done.value)),
    }
    assert_eq!(begun.load(Ordering::SeqCst), LOOKUPS);
    first.open();
    shows_history("resources", &asked.await.unwrap().value);
    assert_eq!(begun.load(Ordering::SeqCst), 101);
}

/// hgl-ai#6659: a listing can lack builds when the held copy is unavailable.
#[tokio::test]
async fn an_ended_build_that_a_listing_lacks_is_not_shown_as_queued() {
    use crate::service::{Fault, Faulty};
    let (_hub, op, history) = claimed().await;
    history.await;
    for fault in [Fault::Short, Fault::No] {
        let unheld = Faulty::unheld(&op, move |call, name, _| match (call, name) {
            ("keys", PREFIX) => fault,
            _ => Fault::No,
        });
        for (cmd, line) in [("list", ""), ("list", "--limit 9"), ("resources", "")] {
            let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
            let shown = client(unheld.as_ref(), cmd, &args, None).await.unwrap();
            shows_history(cmd, &shown.value);
        }
    }
}

/// hgl-ai#6767
#[tokio::test]
async fn control_turns_list_and_show_only_public_builds() {
    use crate::service::Faulty;
    let (_hub, op, history) = claimed().await;
    history.await;
    for args in [vec![], vec!["--limit".to_owned(), "4".to_owned()]] {
        let shown = client(op.as_ref(), "list", &args, None).await.unwrap();
        shows_history("list", &shown.value);
    }
    let relay = Faulty::in_turn(&op, |name| name.starts_with(PREFIX));
    for (line, want) in [
        ("", &[0, 1, 2][..]),
        ("--limit 4", &[2, 1, 0]),
        ("--limit 2", &[2, 1]),
        ("--status fail", &[1]),
    ] {
        let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        let shown = client(relay.as_ref(), "list", &args, None).await.unwrap();
        let rows = shown.value.as_array().unwrap();
        assert_eq!(rows.len(), want.len(), "{line}");
        for (row, &n) in rows.iter().zip(want) {
            assert_eq!(row["id"], nth(n), "{line}");
            assert_eq!(row["status"], STATES[n], "{line}");
        }
    }
    let shown = client(relay.as_ref(), "status", &[nth(1)], None)
        .await
        .unwrap();
    assert_eq!(shown.value["status"], "fail");
    for n in [3, 4] {
        let why = client(relay.as_ref(), "status", &[nth(n)], None)
            .await
            .unwrap_err();
        assert_eq!(why.to_string(), "unknown build");
    }
    // The left places are the operator's (hgl-ai#7349).
    let bulk = ["tree-remove", "--left", "host-a", "--reason", "full"];
    for (cmd, args) in [("status", &[][..]), ("left", &[]), ("override", &bulk)] {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        let why = client(relay.as_ref(), cmd, &args, None).await.unwrap_err();
        assert!(why.to_string().contains("is for the operator"), "{why}");
    }
}

#[tokio::test]
async fn a_limited_control_list_skips_a_build_deleted_after_listing() {
    use crate::service::Faulty;
    let (hub, op, history) = claimed().await;
    history.await;
    let relay = Faulty::in_turn(&op, |name| name.starts_with(PREFIX));
    let listed = hub.gate(&format!("keys:{PREFIX}"));
    let args = ["--limit", "2"].map(str::to_owned);
    let asked = client(relay.as_ref(), "list", &args, None);
    tokio::pin!(asked);
    tokio::select! {
        biased;
        () = listed.reached() => {}
        early = &mut asked => panic!("no listing: {:?}", early.map(|done| done.value)),
    }
    let builder = hub.connect("builder");
    let name = format!("{PREFIX}{}", nth(2));
    let rev = builder.doc_get(&name).await.unwrap().unwrap().revision;
    builder.doc_delete(&name, rev).await.unwrap();
    listed.open();
    let shown = asked.await.unwrap();
    let rows = shown.value.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], nth(1));
    assert_eq!(rows[1]["id"], nth(0));
}

/// hgl-ai#5379, hgl-ai#5506
#[tokio::test]
async fn list_refuses_a_bad_filter_as_usage() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let op = hub.connect("operator");
    for (args, want) in [
        (&["--limit", "0"][..], "--limit 0: expected"),
        (&["--limit", "-1"], "--limit -1: expected"),
        (&["--limit", "ten"], "--limit ten: expected"),
        (&["--limit"], "--limit needs a value"),
        (&["--repo", "--status", "fail"], "--repo needs a value"),
        (&["--repo", ""], "--repo needs a value"),
        (&["--host"], "--host needs a value"),
        (&["--host", ""], "--host needs a value"),
        (&["--host", "   "], "--host needs a value"),
        (&["--host", "--status", "fail"], "--host needs a value"),
        (&["--host", "a", "--host", "b"], "--host is given twice"),
        (&["--purpose"], "--purpose needs a value"),
        (&["--purpose", ""], "--purpose needs a value"),
        (&["--purpose", "   "], "--purpose needs a value"),
        (&["--purpose", "--host", "a"], "--purpose needs a value"),
        (&["--purpose", "bogus"], "--purpose bogus: expected"),
        (
            &["--purpose", "gate", "--purpose", "ready"],
            "--purpose is given twice",
        ),
        (&["--status", "not_run"], "--status not_run: expected"),
        (&["--platform", "amiga"], "--platform amiga: expected"),
        (&["--repo", "a", "--repo", "a"], "--repo is given twice"),
        (
            &["--status", "fail", "--status", "pass"],
            "--status is given twice",
        ),
        (
            &["--platform", "linux", "--platform", "macos"],
            "--platform is given twice",
        ),
        (&["--limit", "1", "--limit", "2"], "--limit is given twice"),
        (&["kit", "app"], "UNIT is given twice"),
        (&["--flaky"], "unknown option --flaky"),
        (&["-n", "3"], "unknown option -n"),
    ] {
        let owned: Vec<_> = args.iter().map(|a| a.to_string()).collect();
        let why = client(&op, "list", &owned, None).await.unwrap_err();
        assert!(why.is::<Usage>(), "{args:?}: {why:#}");
        assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
        let mut full = vec!["list"];
        full.extend_from_slice(args);
        let why = command(BTreeMap::new(), &full).await.unwrap_err();
        assert!(why.is::<Usage>(), "{args:?}: {why:#}");
        assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
    }
}

/// hgl-ai#5451
#[tokio::test]
async fn speed_filters_by_repo_unit_platform_and_limit_and_renders_table() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");
    let op = hub.connect("operator");
    let id = |n: usize| format!("20261218-16000{n}-7a6b5c");
    let make = |row: (usize, &str, &str, &str, &str, &str, u64)| {
        let (n, repo, unit, host, platform, arch, wall_ms) = row;
        json!({
            "v": 1, "id": id(n), "repo": repo, "unit": unit, "purpose": "ready",
            "host": host, "platform": platform, "arch": arch, "executor": "local",
            "status": "pass", "started_at": "20261218T160000Z", "wall_ms": wall_ms,
            "log_dir": "", "steps": []
        })
    };
    for spec in [
        (0, "demo", "kit", "host-a", "linux", "x86_64", 1000),
        (2, "demo", "kit", "host-b", "linux", "x86_64", 3000),
        (5, "demo", "kit", "host-a", "linux", "x86_64", 10_000),
        (1, "demo", "app", "host-c", "macos", "aarch64", 5000),
        (4, "other", "kit", "host-c", "macos", "aarch64", 20_000),
    ] {
        let name = format!("doc.builder.build.{}", id(spec.0));
        builder.doc_create(&name, make(spec)).await.unwrap();
    }
    // Excluded builds: failed, reused, replaced, and without.
    let reused = json!({"from": id(0), "host": "host-a", "how": "pass"});
    for (n, extra_key, extra_val) in [
        (6, "status", json!("fail")),
        (7, "reused", reused),
        (8, "replaced", json!({"by": id(5)})),
        (9, "without", json!("lint")),
    ] {
        let mut row = make((n, "demo", "kit", "host-a", "linux", "x86_64", 99_000));
        row[extra_key] = extra_val;
        let name = format!("doc.builder.build.{}", id(n));
        builder.doc_create(&name, row).await.unwrap();
    }
    let speed = async |line: &str| {
        let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        client(&op, "speed", &args, None).await.unwrap()
    };

    let all = speed("").await;
    assert_eq!(
        all.value,
        json!({
            "demo/app/macos-aarch64": {
                "count": 1, "median_ms": 5000.0, "p90_ms": 5000, "hosts": ["host-c"]
            },
            "demo/kit/linux-x86_64": {
                "count": 3, "median_ms": 3000.0, "p90_ms": 10_000, "hosts": ["host-a", "host-b"]
            },
            "other/kit/macos-aarch64": {
                "count": 1, "median_ms": 20_000.0, "p90_ms": 20_000, "hosts": ["host-c"]
            }
        })
    );
    assert!(all.text.starts_with("GROUP"));
    assert!(all.text.contains("MAX"));
    assert!(all.text.contains("demo/kit/linux-x86_64"));
    assert!(all.text.contains("host-a, host-b"));

    // Backward-compatible positional UNIT, --unit, and --unit=.
    let positional = speed("kit").await;
    assert_eq!(positional, speed("--unit kit").await);
    assert_eq!(positional, speed("--unit=kit").await);
    assert_eq!(positional.value.as_object().unwrap().len(), 2);
    assert!(positional.value.get("demo/kit/linux-x86_64").is_some());
    assert!(positional.value.get("other/kit/macos-aarch64").is_some());

    let by_repo = speed("--repo demo").await;
    assert_eq!(by_repo.value.as_object().unwrap().len(), 2);
    assert!(by_repo.value.get("demo/app/macos-aarch64").is_some());
    assert!(by_repo.value.get("demo/kit/linux-x86_64").is_some());

    let by_os = speed("--platform macos").await;
    assert_eq!(by_os, speed("--platform macos-arm64").await);
    assert_eq!(by_os, speed("--platform macos-aarch64").await);
    assert_eq!(by_os.value.as_object().unwrap().len(), 2);

    let by_arch = speed("--platform linux-x86_64").await;
    assert_eq!(by_arch.value.as_object().unwrap().len(), 1);
    assert!(by_arch.value.get("demo/kit/linux-x86_64").is_some());

    // --limit takes the N newest matching passed builds by ID.
    let limited = speed("--repo demo --unit kit --platform linux --limit 2").await;
    assert_eq!(
        limited.value,
        json!({
            "demo/kit/linux-x86_64": {
                "count": 2, "median_ms": 6500.0, "p90_ms": 10_000, "hosts": ["host-a", "host-b"]
            }
        })
    );
    assert!(limited.text.contains("6.5s"));
    assert!(limited.text.contains("10s"));

    let newest = speed("--limit 1").await;
    {
        use crate::service::{Fault, Faulty};
        let bus: Arc<dyn Hub> = Arc::new(hub.connect("operator"));
        let short = Faulty::unheld(&bus, move |call, name, _| {
            if call == "get" && name.ends_with(&id(0)) {
                Fault::Invalid
            } else {
                Fault::No
            }
        });
        let args = ["--limit".to_owned(), "1".to_owned()];
        let one = client(short.as_ref(), "speed", &args, None).await.unwrap();
        assert_eq!(one.value, newest.value);
    }
    assert_eq!(
        newest.value,
        json!({
            "demo/kit/linux-x86_64": {
                "count": 1, "median_ms": 10_000.0, "p90_ms": 10_000, "hosts": ["host-a"]
            }
        })
    );

    let empty = speed("--platform windows").await;
    assert_eq!(empty.value, json!({}));
    assert_eq!(empty.text, "no matching passed builds\n");

    // Inline `--repo=-demo` is a valid repository name (leading hyphen allowed by schema).
    let dash = SpeedFilter::parse(&["--repo=-demo".into()]).unwrap();
    assert_eq!(dash.repo.as_deref(), Some("-demo"));
    assert_eq!(speed("--repo=-demo").await.value, json!({}));
}

/// hgl-ai#8243: the builds of the task and of its pull request, with their test runs.
#[tokio::test]
async fn a_change_tells_what_its_builds_and_runs_waited_compiled_and_ran() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let (builder, op) = (hub.connect("builder"), hub.connect("operator"));
    let tester = hub.connect("tester");
    let id = |n: usize| format!("20261218-16000{n}-7a6b5c");
    let row = |n: usize, purpose: &str, about: Value| {
        json!({
            "v": 1, "id": id(n), "repo": "demo", "unit": "kit", "purpose": purpose,
            "host": "host-a", "platform": "linux", "arch": "x86_64", "executor": "local",
            "status": "pass", "started_at": "20261218T160010Z",
            "ended_at": "20261218T160100Z", "wall_ms": 30_000, "log_dir": "", "steps": [],
            "asked": {"request": {"env": {"about": about}}}
        })
    };
    let mut ready = row(0, "ready", json!({"repo": "demo", "issue": 7}));
    ready["issue"] = 7.into();
    ready["slot"] = "cold".into();
    ready["steps"] = json!([
        {"name": "fmt", "status": "pass", "wall_ms": 1000, "start_offset_ms": 0},
        {"name": "compile", "status": "pass", "wall_ms": 20_000, "cpu_ms": 90_000,
            "start_offset_ms": 1000, "admission_wait_ms": 300, "cache": "miss",
            "test_counts": [0, 0, 0]}
    ]);
    // It names its pull request alone.
    let mut gate = row(1, "gate", json!({"repo": "demo", "pr": 9}));
    gate["issue"] = 9.into();
    gate["slot"] = "warm".into();
    gate["reused"] = json!({"from": id(0), "host": "host-a", "how": "pass"});
    gate["steps"] = ready["steps"].clone();
    let mut other = row(2, "ready", json!({"repo": "demo", "issue": 8}));
    other["issue"] = 8.into();
    for build in [&ready, &gate, &other] {
        let name = format!("{PREFIX}{}", build["id"].as_str().unwrap());
        builder.doc_create(&name, build.clone()).await.unwrap();
    }
    for (n, build, purpose) in [(3, 0, "ready"), (4, 0, "nightly"), (5, 2, "ready")] {
        let mut run = row(n, purpose, json!({}));
        run["build"] = id(build).into();
        run["steps"] = json!([{"name": "unit", "status": "pass", "wall_ms": 7000,
            "cpu_ms": 6000, "start_offset_ms": 0}]);
        let name = format!("doc.tester.run.{}", id(n));
        tester.doc_create(&name, run).await.unwrap();
    }
    // A record of before the steps had their place.
    let mut old = row(6, "iterate", json!({"repo": "demo", "issue": 11}));
    old["steps"] = json!([{"name": "fmt", "status": "pass", "wall_ms": 1000}]);
    let name = format!("{PREFIX}{}", id(6));
    builder.doc_create(&name, old).await.unwrap();
    let pull = json!({"repo": "demo", "number": 9, "task": {"repo": "demo", "issue": 7}});
    let state = hub.connect("state");
    state.doc_create("doc.state.pr.demo.9", pull).await.unwrap();
    let change = async |of: &str| client(&op, "change", &[of.to_owned()], None).await.unwrap();

    let done = change("demo#7").await;
    let builds = &done.value["builds"];
    assert_eq!(builds.as_array().unwrap().len(), 2);
    let first = &builds[0];
    assert_eq!(first["tree"], "cold");
    assert_eq!(first["total_ms"], 60_000);
    assert_eq!(first["waited_ms"], 39_000);
    assert_eq!(first["compiled_ms"], 20_000);
    assert_eq!(first["ran_ms"], 0);
    assert_eq!(first["unknown_ms"], 1000);
    assert_eq!(
        first["steps"][1],
        json!({"name": "compile", "status": "pass", "did": "compiled", "wall_ms": 20_000,
            "cpu_ms": 90_000, "waited_ms": 300})
    );
    assert_eq!(first["runs"].as_array().unwrap().len(), 1);
    assert_eq!(first["runs"][0]["id"], id(3));
    assert_eq!(first["runs"][0]["ran_ms"], 7000);
    // It did no work of its own, and the tree was the other build's.
    let second = &builds[1];
    assert_eq!(second["reused"], id(0));
    assert_eq!(second["steps"], json!([]));
    assert_eq!(second["waited_ms"], second["total_ms"]);
    assert!(second.get("tree").is_none());
    assert_eq!(
        done.value["sum"],
        json!({
            "count": 3, "total": {"count": 3, "ms": 176_000},
            "waited": {"count": 3, "ms": 148_000}, "compiled": {"count": 3, "ms": 20_000},
            "ran": {"count": 3, "ms": 7000}, "unknown": {"count": 3, "ms": 1000}
        })
    );
    assert!(
        done.text.starts_with(
            "demo#7: builds 2, test runs 1; in sum waited 2m28s, compiled 20s, ran 7.0s, \
             unknown 1.0s\n"
        ),
        "{}",
        done.text
    );
    assert!(done.text.contains("build ready kit"), "{}", done.text);
    assert!(done.text.contains("test ready kit"), "{}", done.text);

    // The pull request is the same change.
    assert_eq!(change("demo#9").await.value["builds"], *builds);
    assert_eq!(change("demo#70").await.text, "no builds of demo#70\n");

    // What no record tells is no zero.
    let untold = change("demo#11").await;
    assert_eq!(untold.value["sum"]["compiled"], json!({"count": 0}));
    assert!(
        untold.text.contains("compiled - (0 of 1 tell it)"),
        "{}",
        untold.text
    );

    // `speed` splits its builds the same way, and a reused one is none of them.
    let speed = client(&op, "speed", &["--limit=9".to_owned()], None).await;
    let speed = speed.unwrap();
    let group = &speed.value["demo/kit/linux-x86_64"];
    assert_eq!(group["count"], 3);
    let compiled = json!({"count": 2, "median_ms": 10_000.0, "p90_ms": 20_000});
    assert_eq!(group["compiled"], compiled);

    // hgl-ai#8446: the split is of the time from the ask, and the row says that time too,
    // beside the time of the builds alone.
    assert_eq!(group["median_ms"], 30_000.0);
    let total = json!({"count": 3, "median_ms": 58_000.0, "p90_ms": 60_000});
    assert_eq!(group["total"], total);
    for name in ["BUILD P50", "BUILD P90", "BUILD MAX", "TOTAL P50/P90"] {
        assert!(speed.text.contains(name), "{name}: {}", speed.text);
    }
}

/// hgl-ai#5451
#[tokio::test]
async fn speed_refuses_a_bad_filter_as_usage() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let op = hub.connect("operator");
    for (args, want) in [
        (&["--limit", "0"][..], "--limit 0: expected"),
        (&["--limit", "-1"], "--limit -1: expected"),
        (&["--limit", "ten"], "--limit ten: expected"),
        (&["--limit"], "--limit needs a value"),
        (&["--repo", "--unit", "kit"], "--repo needs a value"),
        (&["--repo", ""], "--repo needs a value"),
        (&["--repo="], "--repo needs a value"),
        (&["--repo", "-n"], "--repo needs a value"),
        (&["--repo", "bad/name"], "--repo bad/name: expected"),
        (&["--repo=bad/name"], "--repo bad/name: expected"),
        (&["--repo", ".dot"], "--repo .dot: expected"),
        (&["--repo=.dot"], "--repo .dot: expected"),
        (&["--unit", ""], "--unit needs a value"),
        (&["--unit="], "--unit needs a value"),
        (&["--unit", "-n"], "--unit needs a value"),
        (&["--unit=-n"], "--unit -n: expected"),
        (&["--unit=--bogus"], "--unit --bogus: expected"),
        (&["--unit", "bad/name"], "--unit bad/name: expected"),
        (&["bad/name"], "UNIT bad/name: expected"),
        (&[""], "UNIT needs a value"),
        (&["--platform", "amiga"], "--platform amiga: expected"),
        (
            &["--platform", "linux-sparc"],
            "--platform linux-sparc: expected",
        ),
        (&["--platform"], "--platform needs a value"),
        (&["--repo", "a", "--repo", "a"], "--repo is given twice"),
        (&["--unit", "a", "--unit", "b"], "--unit is given twice"),
        (&["kit", "app"], "UNIT is given twice"),
        (&["kit", "--unit", "kit"], "--unit is given twice"),
        (&["--unit", "kit", "app"], "UNIT is given twice"),
        (
            &["--platform", "linux", "--platform", "macos"],
            "--platform is given twice",
        ),
        (&["--limit", "1", "--limit", "2"], "--limit is given twice"),
        (&["--flaky"], "unknown option --flaky"),
        (&["-n", "3"], "unknown option -n"),
        (&["-"], "unknown option -"),
    ] {
        let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
        let why = client(&op, "speed", &args, None).await.unwrap_err();
        assert!(why.is::<Usage>(), "{args:?}: {why:#}");
        assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
    }
}

/// hgl-ai#5451
#[tokio::test]
async fn resources_renders_table_handles_empty_and_refuses_bad_args() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");
    let op = hub.connect("operator");

    let empty = client(&op, "resources", &[], None).await.unwrap();
    assert_eq!(empty.value, json!([]));
    assert_eq!(empty.text, "no builder resources\n");
    assert!(
        client(&op, "resources", &["build-1".into()], None)
            .await
            .is_err()
    );

    let parse = |raw: &str| serde_json::from_str::<Value>(raw).unwrap();
    let build_2 = parse(include_str!(
        "../../../../contracts/builder/doc.builder.resources.v1.examples/ok/in-force.json"
    ));
    let build_3 = parse(include_str!(
        "../../../../contracts/builder/doc.builder.resources.v1.examples/ok/no-pool.json"
    ));
    builder
        .doc_create(&format!("{IN_FORCE}build-3"), build_3.clone())
        .await
        .unwrap();
    builder
        .doc_create(&format!("{IN_FORCE}build-2"), build_2.clone())
        .await
        .unwrap();

    let all = client(&op, "resources", &[], None).await.unwrap();
    assert_eq!(all.value, json!([build_2, build_3]));
    assert!(all.text.starts_with("HOST"));
    assert!(all.text.contains("build-2"));
    assert!(all.text.contains("116G"));
    assert!(all.text.contains("build-3"));

    // hgl-ai#6591: a landed artifact that its builder has not taken waits there too.
    let claim = json!({"host":"build-3","asked":{"event":{"body":{"repo":"demo"}}}});
    let id = "20261218-160000-7a6b5c";
    builder.doc_create(&claim_doc(id), claim).await.unwrap();
    let more = client(&op, "resources", &[], None).await.unwrap().value;
    let waiting = |row: &Value| row["waiting"].as_u64().unwrap_or(0);
    assert_eq!(waiting(&more[0]), waiting(&build_2));
    assert_eq!(waiting(&more[1]), waiting(&build_3) + 1);
    builder
        .doc_create(&format!("{PREFIX}{id}"), json!({"host":"build-3"}))
        .await
        .unwrap();
    let taken = client(&op, "resources", &[], None).await.unwrap().value;
    assert_eq!(taken, all.value);

    let one = client(&op, "resources", &["build-2".into()], None)
        .await
        .unwrap();
    assert_eq!(one.value, json!([build_2]));
    assert!(one.text.contains("build-2"));
    assert!(!one.text.contains("build-3"));

    for args in [&["--bad"][..], &["build-2", "build-3"], &["BAD_HOST"]] {
        let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
        let why = client(&op, "resources", &args, None).await.unwrap_err();
        assert!(why.is::<Usage>(), "{args:?}: {why:#}");
    }
}

/// hgl-ai#4334
#[tokio::test]
async fn help_reads_no_host_file_and_no_hub_setting() {
    let unusable = BTreeMap::from([("HGL_AI_RELAY".into(), "nothing".into())]);
    for env in [BTreeMap::new(), unusable.clone()] {
        for flag in ["--help", "-h"] {
            let done = command(env.clone(), &[flag]).await.unwrap();
            assert_eq!(done.text, HELP);
        }
    }
    // The control: another command does read it.
    let why = command(unusable, &["status", BUILT]).await.unwrap_err();
    assert!(why.to_string().contains("HGL_AI_RELAY"), "{why}");
    assert!(command(BTreeMap::new(), &["status", BUILT]).await.is_err());
}
fn hub() -> (
    hgl_ai_kit::hub::memory::MemoryHub,
    hgl_ai_kit::clock::ScriptedClock,
) {
    let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    (hub, clock)
}
fn host_a(root: &std::path::Path) -> Settings {
    let mut cfg: Settings = serde_json::from_value(json!({"host":"host-a","root":root,
"tree":"unused","checks":"unused",
            "toolchain":"example"}))
    .unwrap();
    cfg.script = Some(Default::default());
    cfg
}

/// hgl-ai#4090: the host file has a bad `[builder.waits]` table, and a request waits already.
/// `restore_waits` finishes before `up`, while the kit's standby returns requests after
/// `[kit] return_after_s`.
#[tokio::test(start_paused = true)]
async fn a_standby_returns_its_first_request_after_the_last_good_wait() {
    use hgl_ai_kit::hub::memory::Ev;
    let (hub, _) = hub();
    hub.unit("bridge", "bridge", true);
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("host.toml");
    std::fs::write(
        &file,
        "[kit]\nreturn_after_s = 9\n[builder.waits]\nstandby_return = '0s'\n",
    )
    .unwrap();
    let mut cfg = host_a(root.path());
    cfg.waits = Live::of(file);
    let waits = cfg.waits.clone();
    let lock = root.path().join("builder.lock");
    let _other = crate::lock::FileLock::try_lock(&lock).unwrap().unwrap();
    let builder = Arc::new(hub.connect("builder.host-a"));
    let last = json!({"owner":1,"in_force":{"standby_return":"9s"}});
    let name = waits_doc("host-a");
    builder.doc_create(&name, last).await.unwrap();

    let bridge = hub.connect("bridge.host-a");
    let until = bridge.clock().now() + chrono::Duration::hours(1);
    let ask = json!({"id":"20261218-163500-4c2a19","step":null});
    let ask = Draft::new("req.builder.log", ask);
    let asked = tokio::spawn(async move { bridge.request(ask, until).await });
    let sent = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
        let mut stored = h.stored().into_iter();
        stored.find(|s| s.by.as_deref() == Some("bridge.host-a"))
    };
    hub.until(|h| sent(h).is_some()).await;
    let place = sent(&hub).unwrap().place;

    let read = hub.gate(&format!("get:{name}"));
    let mut served = std::pin::pin!(serve(builder, cfg, stream::pending(), Default::default()));
    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
        () = read.reached() => {}
    }
    assert!(hub.stored().iter().all(|s| s.subject != "evt.builder.up"));
    assert!(hub.events(&place).is_empty());
    read.open();
    tokio::select! {
        ended = &mut served => panic!("{:?}", ended.err()),
        () = hub.until(|h| !h.events(&place).is_empty()) => {}
    }
    let wait = std::time::Duration::from_secs(9);
    assert_eq!(waits.get().standby_return, wait);
    assert_eq!(hub.events(&place), [Ev::Nak(wait)]);
    asked.abort();
}
#[tokio::test(start_paused = true)]
async fn a_standby_refreshes_the_host_baseline_before_following_rules() {
    let (hub, _) = hub();
    let root = tempfile::tempdir().unwrap();
    let mut cfg = host_a(root.path());
    cfg.waits = Live::of(root.path().join("missing.toml"));
    let lock = crate::lock::FileLock::try_lock(&root.path().join("builder.lock"))
        .unwrap()
        .unwrap();
    let builder = Arc::new(hub.connect("builder.host-a"));
    let name = waits_doc("host-a");
    let posted = |seconds| {
        let duration = format!("{seconds}s");
        json!({"owner":1, "host_file":{"alive_for":duration}, "in_force":{"alive_for":duration}})
    };
    let previous = builder.doc_create(&name, posted(120)).await.unwrap();
    let rules = hub.connect("rules");
    rules
        .doc_create(
            "doc.rules.rules",
            json!({"builder":{"waits":{"host-a":{"alive_every":90}}}}),
        )
        .await
        .unwrap();

    let mut served = std::pin::pin!(serve(
        builder.clone(),
        cfg,
        stream::pending(),
        Default::default()
    ));
    tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        () = hub.until(|h| h.stored().iter().any(|s| s.subject == "evt.builder.up")) => {}
    }
    let newest = builder
        .doc_update(&name, posted(300), previous)
        .await
        .unwrap();
    let mut waits = builder.doc_watch(&name).await.unwrap();
    assert_eq!(waits.next().await.unwrap().unwrap().revision, newest);
    drop(lock);

    let applied = tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        applied = waits.next() => applied.unwrap().unwrap().value,
    };
    assert_eq!(applied["host_file"]["alive_for"], "300s");
    assert_eq!(applied["in_force"]["alive_for"], "300s");
    assert_eq!(applied["in_force"]["alive_every"], "90s");
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_start_never_reports_standby_and_a_standby_keeps_its_id_at_takeover() {
    async fn health(operator: &dyn Hub) -> Value {
        let until = operator.clock().now() + chrono::Duration::hours(1);
        let ask = Draft::new("req.builder.health", json!({})).host("host-a");
        let Answer::Reply(reply) = operator.request(ask, until).await.unwrap() else {
            panic!("no health reply")
        };
        Reply::of(&reply.body).unwrap().1.value.unwrap()
    }
    fn checks(report: &Value) -> Vec<String> {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect()
    }
    fn up_id(hub: &hgl_ai_kit::hub::memory::MemoryHub) -> Value {
        hub.stored()
            .into_iter()
            .find(|s| s.subject == "evt.builder.up")
            .unwrap()
            .decode()
            .unwrap()
            .body["id"]
            .clone()
    }

    // Ordinary start: `builder.lock` is free, so health after `evt.builder.up` is never `standby`.
    let (mem, _) = hub();
    mem.only("req.builder.health", &["operator"]);
    let operator = mem.connect("operator");
    let root = tempfile::tempdir().unwrap();
    let builder = Arc::new(mem.connect("builder.host-a"));
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let mut served = std::pin::pin!(serve(
        builder,
        host_a(root.path()),
        stops,
        Default::default()
    ));
    tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        () = mem.until(|h| h.stored().iter().any(|s| s.subject == "evt.builder.up")) => {}
    }
    let id = up_id(&mem);
    let report = tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        report = health(&operator) => report,
    };
    assert_eq!(report["id"], id);
    let names = checks(&report);
    assert!(!names.iter().any(|n| n == "standby"), "{names:?}");
    assert!(names.iter().any(|n| n == "executor"), "{names:?}");
    stop.unbounded_send(()).unwrap();
    served.await.unwrap();

    // Standby start: reports `standby` until `builder.lock` is released, then `executor` with the
    // same `up` ID and no `standby`.
    let (mem, _) = hub();
    mem.only("req.builder.health", &["operator"]);
    let operator = mem.connect("operator");
    let root = tempfile::tempdir().unwrap();
    let lock = crate::lock::FileLock::try_lock(&root.path().join("builder.lock"))
        .unwrap()
        .unwrap();
    let builder = Arc::new(mem.connect("builder.host-a"));
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let mut served = std::pin::pin!(serve(
        builder.clone(),
        host_a(root.path()),
        stops,
        Default::default()
    ));
    tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        () = mem.until(|h| h.stored().iter().any(|s| s.subject == "evt.builder.up")) => {}
    }
    let id = up_id(&mem);
    let before = tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        report = health(&operator) => report,
    };
    assert_eq!(before["id"], id);
    assert!(checks(&before).iter().any(|n| n == "standby"));

    let mut signs = builder.doc_watch("doc.builder.sign.host-a").await.unwrap();
    drop(lock);
    tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        sign = signs.next() => sign.unwrap().unwrap(),
    };
    let after = tokio::select! {
        ended = &mut served => panic!("{ended:?}"),
        report = health(&operator) => report,
    };
    assert_eq!(after["id"], id);
    let names = checks(&after);
    assert!(!names.iter().any(|n| n == "standby"), "{names:?}");
    assert!(names.iter().any(|n| n == "executor"), "{names:?}");
    stop.unbounded_send(()).unwrap();
    served.await.unwrap();
}

/// hgl-ai#3027, hgl-ai#3940
#[tokio::test(start_paused = true)]
async fn serve_goes_on_after_a_hub_error_that_ended_its_requests() {
    for control_state in ["handover", "retired"] {
        let (hub, clock) = hub();
        hub.unit("bridge", "bridge", true);
        let root = tempfile::tempdir().unwrap();
        let cfg = host_a(root.path());
        let builder = Arc::new(hub.connect("builder.host-a"));
        let service = serve(builder.clone(), cfg, stream::pending(), Default::default());
        let bridge = hub.connect("bridge.host-a");
        let ask = async || {
            let draft = Draft::new(
                "req.builder.log",
                json!({"id":"20261218-163500-4c2a19","step":null}),
            );
            let until = bridge.clock().now() + chrono::Duration::hours(30);
            let answer = bridge.request(draft, until).await.unwrap();
            assert!(matches!(answer, Answer::Reply(_)), "{answer:?}");
        };
        let ups = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
            let stored = h.stored().into_iter();
            stored.filter(|s| s.subject == "evt.builder.up").count()
        };
        let used = async {
            let sign = "doc.builder.sign.host-a";
            let mut signs = builder.doc_watch(sign).await.unwrap();
            signs.next().await.unwrap().unwrap();
            assert_eq!(ups(&hub), 1);
            hub.cut("ack:REQ/1", 0);
            ask().await;
            let time = async {
                loop {
                    tokio::task::yield_now().await;
                    clock.advance(chrono::Duration::seconds(15));
                }
            };
            tokio::select! {
                () = hub.until(|h| ups(h) == 2) => {}
                () = time => unreachable!(),
            }
            ask().await;
            builder
                .doc_create("doc.builder.control.host-a", json!({"state":control_state}))
                .await
                .unwrap();
        };
        tokio::join!(service, used).0.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_service_user_can_write_local_controls() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");
    let key = "doc.builder.control.host-a";
    let denied = control(&hub.connect("operator"), "host-a", "drain")
        .await
        .err()
        .unwrap();
    assert!(denied.to_string().contains("service user"));
    assert!(builder.doc_get(key).await.unwrap().is_none());
    for (cmd, state) in [
        ("drain", "draining"),
        ("resume", "active"),
        ("handover", "handover"),
        ("retire", "retired"),
    ] {
        control(&builder, "host-a", cmd).await.unwrap();
        assert_eq!(
            builder.doc_get(key).await.unwrap().unwrap().value["state"],
            state
        );
    }
}

const RECORD: &str = "0f6b1c2d3e4a59687788990a1b2c3d4e";

/// hgl-ai#4390
#[tokio::test(start_paused = true)]
async fn any_builder_may_take_a_retire_or_a_resume() {
    use futures::FutureExt;
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    hub.only("req.builder.override", &["operator"]);
    let op = hub.connect("operator");
    for way in ["retire", "resume"] {
        let args = [way, "host-a", "--reason", "its disk"].map(String::from);
        let asked = client(&op, "override", &args, None).now_or_never();
        assert!(asked.is_none());
        let request = hub.stored().last().unwrap().decode().unwrap();
        assert_eq!(request.env.host, None);
        let want = json!({"way":way,"item":{"id":"host-a"},"reason":"its disk"});
        assert_eq!(request.body, want);
    }
}

/// hgl-ai#4390: no peer has the record, so to retire the host settles nothing.
#[test]
fn a_settle_without_an_answer_needs_the_builder_of_its_host() {
    let why = unanswered("override", "settle", "o-1", "");
    assert!(why.contains("ask again with --id o-1"), "{why}");
    assert!(why.contains("start it first"), "{why}");
    assert!(!why.contains("retire"), "{why}");
    let why = unanswered("override", "end", "o-1", "");
    assert!(why.contains("override retire HOST"), "{why}");
    assert_eq!(unanswered("run", "", "o-1", ""), "outcome unknown for o-1");
}

/// hgl-ai#4390: the host's own command replaces what an override wrote.
#[tokio::test]
async fn a_host_command_keeps_that_an_override_was_done() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let h = hub.connect("builder.host-a");
    let plan = "doc.builder.steer.o1";
    h.doc_create(plan, json!({"state":"active"})).await.unwrap();
    let wrote = json!({"state":"active","override":"o1"});
    let key = "doc.builder.control.host-a";
    let at = h.doc_create(key, wrote).await.unwrap();
    for cmd in ["drain", "retire"] {
        control(&h, "host-a", cmd).await.unwrap();
        let plan = h.doc_get(plan).await.unwrap().unwrap().value;
        assert_eq!(plan["revision"], at.0, "{cmd}");
    }
}

/// The command line `args` of a run, which reads no clock for an ID.
fn windows_run(more: &str) -> String {
    let head = "a".repeat(40);
    format!(
        "--id 20261218-160000-7a6b5f --head {head} --purpose artifact --repo demo \
             --unit demo --arch x86_64 --platform {more}"
    )
}

/// Builds of a Windows builder on host-b and of a Linux one, by ID.
const WINDOWS_BUILD: &str = "20261218-160000-7a6b5c";
const LINUX_BUILD: &str = "20261218-160000-7a6b5d";

async fn windows_fleet() -> (
    hgl_ai_kit::hub::memory::MemoryHub,
    hgl_ai_kit::clock::ScriptedClock,
) {
    let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    for (id, host, platform) in [
        (WINDOWS_BUILD, "host-b", "windows"),
        (LINUX_BUILD, "host-a", "linux"),
    ] {
        let row = json!({"id":id,"host":host,"platform":platform});
        let key = format!("doc.builder.build.{id}");
        let builder = hub.connect(&format!("builder.{host}"));
        builder.doc_create(&key, row).await.unwrap();
    }
    (hub, clock)
}

/// The kit's sign of life of the builder on `host`.
async fn sign(hub: &hgl_ai_kit::hub::memory::MemoryHub, host: &str) {
    let h = hub.connect(&format!("builder.{host}"));
    let at = hgl_ai_kit::clock::utc_stamp(h.clock().now());
    let value = json!({"unit":"builder","host":host,"version":"0.1.0","id":"up-1",
            "started_at":at,"at":at,"every_s":60});
    let name = format!("doc.builder.alive.{host}");
    match h.doc_get(&name).await.unwrap() {
        Some(old) => h.doc_update(&name, value, old.revision).await.unwrap(),
        None => h.doc_create(&name, value).await.unwrap(),
    };
}

/// hgl-ai#6397, hgl-ai#6400
#[tokio::test(start_paused = true)]
async fn only_requests_for_a_windows_build_name_its_host() {
    use futures::FutureExt;
    let (hub, _) = windows_fleet().await;
    sign(&hub, "host-b").await;
    let op = hub.connect("operator");
    let pack = "--step artifacts/pack/a";
    for (cmd, args, host) in [
        ("run", windows_run("windows --host host-b"), Some("host-b")),
        ("run", windows_run("windows"), None),
        ("run", windows_run("linux --host host-b"), None),
        ("log", WINDOWS_BUILD.into(), Some("host-b")),
        ("log", LINUX_BUILD.into(), None),
        ("log", "20261218-160000-7a6b5e".into(), None),
        (
            "artifact",
            format!("{WINDOWS_BUILD} {pack}"),
            Some("host-b"),
        ),
        ("artifact", format!("{LINUX_BUILD} {pack}"), None),
    ] {
        let args: Vec<_> = args.split_whitespace().map(String::from).collect();
        assert!(client(&op, cmd, &args, None).now_or_never().is_none());
        let request = hub.stored().last().unwrap().decode().unwrap();
        assert_eq!(request.env.kind, format!("req.builder.{cmd}"));
        assert_eq!(request.env.host.as_deref(), host, "{cmd} {args:?}");
    }
}

/// No other builder knows a Windows build, so without this the operator waits until the
/// deadline and learns nothing.
#[tokio::test(start_paused = true)]
async fn a_request_for_an_absent_windows_builder_fails_at_once() {
    use futures::FutureExt;
    let (hub, clock) = windows_fleet().await;
    let op = hub.connect("operator");
    sign(&hub, "host-b").await;
    let cases = [
        ("run", windows_run("windows --host host-b")),
        ("log", WINDOWS_BUILD.into()),
        (
            "artifact",
            format!("{WINDOWS_BUILD} --step artifacts/pack/a"),
        ),
    ];
    let ask = |cmd: &str, args: &str| {
        let args: Vec<_> = args.split_whitespace().map(String::from).collect();
        client(&op, cmd, &args, None)
            .now_or_never()
            .map(|end| end.map(|_| ()).unwrap_err().to_string())
    };
    // Its sign holds for three beats, by the time of a builder that still signs.
    for (secs, away) in [(180, false), (1, true)] {
        clock.advance(chrono::Duration::seconds(secs));
        sign(&hub, "host-a").await;
        for (cmd, args) in &cases {
            let before = hub.stored().len();
            let end = ask(cmd, args);
            assert_eq!(end.is_some(), away, "{cmd}: {end:?}");
            assert_eq!(hub.stored().len() == before, away, "{cmd}");
            if let Some(why) = end {
                assert!(why.contains("host-b is away: last seen"), "{why}");
            }
        }
    }
    let why = ask("run", &windows_run("windows --host host-x")).unwrap();
    assert!(why.contains("host-x has given no sign of life"), "{why}");
}

/// The one sign that is old is the one that this program read before the others.
#[tokio::test(start_paused = true)]
async fn a_windows_builder_that_signs_during_a_slow_read_is_not_absent() {
    let (hub, clock) = windows_fleet().await;
    let op = hub.connect("operator");
    sign(&hub, "host-b").await;
    let keys = hub.gate("keys:doc.builder.alive.");
    let args = [WINDOWS_BUILD.to_owned()];
    let asking = client(&op, "log", &args, None);
    tokio::pin!(asking);
    tokio::select! {
        biased;
        end = &mut asking => panic!("ended before the listing: {:?}", end.err()),
        () = keys.reached() => {}
    }
    for _ in [60, 120, 180, 240] {
        clock.advance(chrono::Duration::seconds(60));
        sign(&hub, "host-b").await;
    }
    keys.open();
    tokio::select! {
        biased;
        end = &mut asking => panic!("refused: {:?}", end.err()),
        () = hub.until(|h| !h.stored().is_empty()) => {}
    }
    let request = hub.stored().last().unwrap().decode().unwrap();
    assert_eq!(request.env.kind, "req.builder.log");
    assert_eq!(request.env.host.as_deref(), Some("host-b"));
}

#[tokio::test(start_paused = true)]
async fn operator_requests_are_addressed_before_publication() {
    use futures::FutureExt;
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    hub.only("req.builder.override", &["operator"]);
    let builder = hub.connect("builder.host-a");
    let op = hub.connect("operator");
    let source = "20261218-160000-7a6b5c";
    let copy = "20261218-160000-7a6b5d";
    builder
        .doc_create(
            &format!("doc.builder.build.{source}"),
            json!({"id":source,"host":"host-a"}),
        )
        .await
        .unwrap();
    builder
        .doc_create(
            &format!("doc.builder.build.{copy}"),
            json!({"id":copy,"host":"host-b","reused":{"from":source}}),
        )
        .await
        .unwrap();
    for (cmd, args, host) in [
        (
            "override",
            vec!["tree-remove", "host-b=demo=12", "--reason", "done"],
            "host-b",
        ),
        (
            "override",
            vec!["settle", RECORD, "--host", "host-b", "--reason", "gone"],
            "host-b",
        ),
        ("override", vec!["end", copy, "--reason", "stop"], "host-b"),
        (
            "override",
            vec!["end", copy, "--host", "host-a", "--reason", "removed"],
            "host-a",
        ),
        (
            "override",
            vec!["fresh", copy, "--reason", "rerun"],
            "host-a",
        ),
        (
            "override",
            vec!["without", copy, "lint", "--reason", "omit"],
            "host-a",
        ),
        (
            "recipe",
            vec!["activate", "demo", "--host", "host-b"],
            "host-b",
        ),
        (
            "override",
            vec!["recipe", "demo", "--host", "host-a", "--reason", "update"],
            "host-a",
        ),
        (
            "recipe",
            vec![
                "activate",
                "repository",
                "--repo",
                "hgl_std",
                "--host",
                "host-b",
            ],
            "host-b",
        ),
    ] {
        let args: Vec<_> = args.into_iter().map(String::from).collect();
        assert!(client(&op, cmd, &args, None).now_or_never().is_none());
        let request = hub.stored().last().unwrap().decode().unwrap();
        assert_eq!(request.env.host.as_deref(), Some(host));
        assert_eq!(request.env.v, 3);
        if let Some(at) = args.iter().position(|a| a == "--repo") {
            assert_eq!(request.body["item"]["repo"], args[at + 1].as_str());
        }
    }
}

#[tokio::test]
async fn a_builder_that_is_down_is_retired_from_another_host() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let cfg: Settings = serde_json::from_value(json!({"host":"host-b","root":"r","tree":"t",
            "checks":"c","toolchain":"x",
            "peers":{"host-a":{"platform":"linux","arch":"x86_64"}}}))
    .unwrap();
    let host = |cmd: &str, args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        control_host(&cfg, cmd, &args).map(str::to_owned)
    };
    assert_eq!(host("retire", &[]).unwrap(), "host-b");
    assert!(host("retire", &["--host", "host-c"]).is_err());
    assert!(host("handover", &["--host", "host-a"]).is_err());
    let down = host("retire", &["--host", "host-a"]).unwrap();
    let h = hub.connect("builder.host-b");
    control(&h, &down, "retire").await.unwrap();
    let d = h.doc_get("doc.builder.control.host-a").await.unwrap();
    assert_eq!(d.unwrap().value["state"], "retired");
}

#[test]
fn operator_ways_use_the_request_shape() {
    let parse =
        |args: &[&str]| override_body(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let (b, _) = parse(&["tree-remove", "host-a=demo=7", "--reason", "done"]).unwrap();
    assert_eq!(b["item"], json!({"id":"host-a=demo=7","host":"host-a"}));
    let (b, _) = parse(&[
        "without",
        "20261218-160000-7a6b5c",
        "lint",
        "--reason",
        "broken lint",
    ])
    .unwrap();
    assert_eq!(b["value"], "lint");
    let (b, _) = parse(&[
        "recipe",
        "repository",
        "--repo",
        "hgl_std",
        "--reason",
        "new",
    ])
    .unwrap();
    assert_eq!(b["item"], json!({"id":"repository","repo":"hgl_std"}));
    let again = [
        "end",
        "20261218-160000-7a6b5c",
        "--reason",
        "stuck",
        "--thread",
        "c-1",
    ];
    let more = ["--id", "o-1", "--host", "host-b"];
    let (b, asked) = parse(&[&again[..], &more].concat()).unwrap();
    assert_eq!(b["thread"], "c-1");
    assert_eq!(b["item"], json!({"id":"20261218-160000-7a6b5c"}));
    let (id, to) = (Some("o-1".into()), Some(Some("host-b".into())));
    assert_eq!(asked, Asked { id, to });
    let (_, asked) = parse(&[&again[..], &["--any-host", "--id", "o-1"]].concat()).unwrap();
    assert_eq!(asked.to, Some(None));
    assert_eq!(asked.id.as_deref(), Some("o-1"));
    assert!(parse(&[&again[..], &more, &["--any-host"]].concat()).is_err());
    assert!(b["id"].is_null());
    assert!(parse(&[&again[..], &["--id", "o 1"]].concat()).is_err());
    assert!(parse(&["fresh", "20261218-160000-7a6b5c", "--repo", "hgl_std"]).is_err());
    assert!(parse(&["fresh", "20261218-160000-7a6b5c"]).is_err());
    let (b, _) = parse(&["settle", RECORD, "--host", "host-a", "--reason", "gone"]).unwrap();
    assert_eq!(b["item"], json!({"id":RECORD,"host":"host-a"}));
    assert!(parse(&["settle", RECORD, "--reason", "gone"]).is_err());
    let path = format!("records/{RECORD}");
    assert!(parse(&["settle", &path, "--host", "host-a", "--reason", "gone"]).is_err());
}

#[tokio::test]
async fn override_alone_lists_the_ways_and_sends_nothing() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let done = client(&hub.connect("operator"), "override", &[], None).await;
    let mut own = vec!["end", "fresh", "without", "recipe", "tree-remove"];
    own.extend(["settle", "retire", "resume", "skip", "unskip"]);
    assert_eq!(done.unwrap().value, json!(own));
    assert!(hub.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_end_on_a_retired_builder_goes_to_any_other() {
    use futures::FutureExt;
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    hub.only("req.builder.override", &["operator"]);
    let builder = hub.connect("builder.host-b");
    let op = hub.connect("operator");
    let id = "20261218-160000-7a6b5c";
    let row = json!({"id":id,"host":"host-a","status":"running"});
    builder
        .doc_create(&format!("doc.builder.build.{id}"), row)
        .await
        .unwrap();
    let args = ["end", id, "--reason", "its host is gone"].map(String::from);
    for (state, host) in [("active", Some("host-a")), ("retired", None)] {
        let key = "doc.builder.control.host-a";
        crate::service::replace(&builder, key, json!({"state":state}))
            .await
            .unwrap();
        assert!(
            client(&op, "override", &args, None)
                .now_or_never()
                .is_none()
        );
        let request = hub.stored().last().unwrap().decode().unwrap();
        assert_eq!(request.env.host.as_deref(), host, "{state}");
    }
}

#[tokio::test]
async fn status_names_the_way_out_and_shows_an_artifact_that_nobody_has() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let builder = hub.connect("builder.host-a");
    let op = hub.connect("operator");
    let id = |n: usize| format!("20261218-160000-00000{n}");
    let replaced = json!({"by":id(1)});
    for (n, (status, replaced, way)) in [
        ("queued", Value::Null, "override end"),
        ("running", Value::Null, "override end"),
        ("not-run", Value::Null, "again"),
        ("pass", Value::Null, "override fresh"),
        ("fail", replaced, "again"),
    ]
    .into_iter()
    .enumerate()
    {
        let row = json!({"id":id(n),"host":"host-a","status":status,"replaced":replaced});
        builder
            .doc_create(&format!("doc.builder.build.{}", id(n)), row)
            .await
            .unwrap();
        let shown = client(&op, "status", &[id(n)], None).await.unwrap().value;
        let said = shown["way_out"].as_str().unwrap();
        let want = format!("hgl-ai build {way} {}", id(n));
        assert!(said.starts_with(&want), "{status}: {said}");
    }
    // hgl-ai#4390: a former command keeps the checkout, or the builder is stopped.
    let settle = format!(
        "{}{RECORD} --host host-a --reason TEXT",
        crate::exec::launch::SETTLE
    );
    let held = json!({"id":id(5),"host":"host-a","status":"not-run",
            "reason":format!("the checkout is not free: `{settle}` (record")});
    let (said, _) = way_out(&op, &held, None, false).await.unwrap().unwrap();
    let again = format!("then {settle}, then hgl-ai build again {}", id(5));
    assert!(said.ends_with(&again), "{said}");
    let control = "doc.builder.control.host-a";
    for state in ["draining", "retired"] {
        crate::service::replace(&builder, control, json!({"state":state}))
            .await
            .unwrap();
        for (n, want) in [
            (0, "resume host-a".to_owned()),
            (1, format!("end {}", id(1))),
        ] {
            let shown = client(&op, "status", &[id(n)], None).await.unwrap().value;
            let want = format!("hgl-ai build override {want} --reason TEXT");
            assert_eq!(shown["way_out"], want, "{state}");
        }
    }
    // An untaken Windows artifact claim still belongs to a Unix builder.
    let claim = json!({"host":"host-a","landing":7,"asked":{"event":{"body":{
            "repo":"demo","unit":"release","platform":"windows"}}}});
    builder.doc_create(&claim_doc(&id(9)), claim).await.unwrap();
    let shown = client(&op, "status", &[id(9)], None).await.unwrap().value;
    assert_eq!(
        (&shown["status"], &shown["unit"]),
        (&json!("queued"), &json!("release"))
    );
    let end = format!("hgl-ai build override end {} --reason TEXT", id(9));
    assert_eq!(shown["way_out"], end);
    let list = client(&op, "list", &["release".into()], None)
        .await
        .unwrap();
    assert_eq!(list.value[0]["id"], json!(id(9)));
    assert!(client(&op, "status", &[id(8)], None).await.is_err());
    // A Ready that was accepted, and that no pair has yet.
    let row = json!({
        "id": id(8),
        "host": "host-a",
        "status": "queued",
        "platform": "windows",
        "placing": {}
    });
    let name = format!("doc.builder.build.{}", id(8));
    builder.doc_create(&name, row).await.unwrap();
    let shown = client(&op, "status", &[id(8)], None).await.unwrap().value;
    assert_eq!(shown["reason"], "it waits for a builder and tester pair");
    // A turn reads the builds alone.
    let relay = crate::service::Faulty::in_turn(&(Arc::new(op.clone()) as Arc<dyn Hub>), |name| {
        name.starts_with("doc.builder.build.")
    });
    let turn = client(relay.as_ref(), "status", &[id(8)], None).await;
    assert_eq!(turn.unwrap().value["reason"], shown["reason"]);
    let end = format!("hgl-ai build override end {} --reason TEXT", id(8));
    assert_eq!(shown["way_out"], end);
    let end = json!({"way":"end","item":{"id":id(8)}});
    assert_eq!(override_host(&op, &end).await.unwrap(), None);
    // The result of another build, which `fresh` has replaced since.
    let copy = json!({"id":id(7),"host":"host-a","status":"pass","reused":{"from":id(4)}});
    let name = format!("doc.builder.build.{}", id(7));
    builder.doc_create(&name, copy).await.unwrap();
    let shown = client(&op, "status", &[id(7)], None).await.unwrap().value;
    assert_eq!(
        shown["way_out"],
        format!("hgl-ai build again {}", id(7)).as_str()
    );
}

/// hgl-ai#8800 (3): `way_out` must not advise commands the builder unconditionally refuses
/// for superseded author `iterate` builds or terminal `purpose == "main"` builds.
#[tokio::test]
async fn status_way_out_reflects_superseded_author_and_main_builds() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let builder = hub.connect("builder.host-a");
    let op = hub.connect("operator");

    // Superseded author `iterate` build: `again` is unconditionally refused.
    let author_old = "20261218-163500-4c2a19";
    let author_new = "20261218-164000-1b0c33";
    let row = json!({
        "id": author_old,
        "host": "host-a",
        "purpose": "iterate",
        "status": "not-run",
        "not_run_cause": "ended",
        "superseded_by": author_new,
        "reason": format!("ended: replaced by build {author_new} of a newer head"),
        "asked": {
            "request": {
                "env": {
                    "role": "implementor",
                    "sender": "bridge.host-a"
                },
                "body": {
                    "purpose": "iterate"
                }
            }
        }
    });
    builder
        .doc_create(&format!("doc.builder.build.{author_old}"), row)
        .await
        .unwrap();
    let shown = client(&op, "status", &[author_old.into()], None)
        .await
        .unwrap();
    assert!(
        shown.value.get("way_out").is_none(),
        "superseded author build must not advise `again`: {}",
        shown.value
    );
    assert!(!shown.text.contains("way_out:"), "{}", shown.text);

    // Superseded landed packaging build: `again` IS still accepted for explicit retries/rolls.
    let art_old = "20261218-163500-4c2a20";
    let row = json!({
        "id": art_old,
        "host": "host-a",
        "purpose": "artifact",
        "landing": 10,
        "status": "not-run",
        "superseded_by": author_new,
        "reason": format!("newer landing in build {author_new}")
    });
    builder
        .doc_create(&format!("doc.builder.build.{art_old}"), row)
        .await
        .unwrap();
    let shown = client(&op, "status", &[art_old.into()], None)
        .await
        .unwrap();
    assert_eq!(
        shown.value["way_out"],
        format!("hgl-ai build again {art_old}")
    );

    // `purpose == "main"` builds: `again` and `override fresh` are unconditionally refused.
    let settle = format!(
        "{}{RECORD} --host host-a --reason TEXT",
        crate::exec::launch::SETTLE
    );
    for (n, (status, extra, want)) in [
        ("not-run", json!({}), Some("ask for a new main batch".to_owned())),
        (
            "not-run",
            json!({"reason": format!("the checkout is not free: `{settle}` (record")}),
            Some(format!(
                "make sure that the former command is gone, then {settle}, then ask for a new main batch"
            )),
        ),
        ("not-run", json!({"not_run_cause": "invalid-request"}), None),
        ("pass", json!({}), Some("ask for a new main batch".to_owned())),
        ("fail", json!({}), Some("ask for a new main batch".to_owned())),
        (
            "queued",
            json!({}),
            Some("hgl-ai build override end 20261218-164500-000005 --reason TEXT".to_owned()),
        ),
        (
            "running",
            json!({}),
            Some("hgl-ai build override end 20261218-164500-000006 --reason TEXT".to_owned()),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("20261218-164500-00000{n}");
        let mut row = json!({
            "id": id,
            "host": "host-a",
            "purpose": "main",
            "status": status
        });
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        builder
            .doc_create(&format!("doc.builder.build.{id}"), row)
            .await
            .unwrap();
        let shown = client(&op, "status", &[id], None).await.unwrap();
        assert_eq!(
            shown.value.get("way_out").and_then(Value::as_str),
            want.as_deref(),
            "case {n} ({status}): {}",
            shown.value
        );
    }
}

#[tokio::test]
async fn status_offers_guidance_for_windows_builds() {
    let (hub, _) = windows_fleet().await;
    sign(&hub, "host-b").await;
    let unix = hub.connect("builder.host-a");
    unix.doc_create(
        "doc.builder.sign.host-a",
        json!({"host":"host-a","owner":0,"holds_secs":60,"runs":true}),
    )
    .await
    .unwrap();

    let windows = hub.connect("builder.host-b");
    let op = hub.connect("operator");
    let name = format!("doc.builder.build.{WINDOWS_BUILD}");
    for (status, guidance) in [
        ("queued", "contact the Windows builder on host-b"),
        ("running", "contact the Windows builder on host-b"),
        ("pass", "ask for a new build"),
        ("fail", "ask for a new build"),
        ("not-run", "ask for a new build"),
    ] {
        let row = json!({"id":WINDOWS_BUILD,"host":"host-b","platform":"windows","status":status});
        crate::service::replace(&windows, &name, row).await.unwrap();
        let shown = client(&op, "status", &[WINDOWS_BUILD.into()], None)
            .await
            .unwrap();
        assert_eq!(shown.value["way_out"], guidance, "{status}");
        assert!(shown.value.get("way_out_if_builder_gone").is_none());
        assert!(shown.text.contains(&format!("way_out:  {guidance}\n")));
    }
}

/// hgl-ai#4518
#[tokio::test]
async fn status_names_a_builder_that_can_act_for_one_that_is_away() {
    let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    let builder = hub.connect("builder.host-b");
    let op = hub.connect("operator");
    let id = "20261218-160000-7a6b5c";
    let row = json!({"id":id,"host":"host-a","status":"running"});
    let name = format!("doc.builder.build.{id}");
    builder.doc_create(&name, row).await.unwrap();
    let sign = async |host: &str, holds: u64| {
        let sign = json!({"host":host,"owner":0,"holds_secs":holds,"runs":true});
        let name = format!("doc.builder.sign.{host}");
        crate::service::replace(&builder, &name, sign)
            .await
            .unwrap();
    };
    let end = format!("hgl-ai build override end {id} --reason TEXT");
    let on = format!("{end} --host host-b");
    // The seconds since the last case, who signs then and for how long, and the ways. In
    // the third and the last the sign of host-a is too old, and no later write says so.
    for (after, up, want, if_gone) in [
        (60, vec![("host-b", 60), ("host-a", 60)], &end, None),
        (55, vec![("host-b", 60)], &end, Some(&on)),
        (6, vec![], &end, Some(&on)),
        (14, vec![("host-b", 60)], &on, None),
        (14, vec![("host-a", 60)], &end, None),
        // The sign of host-a is the newest, and that of host-b outlasts it.
        (60, vec![("host-b", 120)], &on, None),
        (1, vec![("host-a", 10)], &end, Some(&on)),
        (11, vec![], &end, Some(&on)),
    ] {
        clock.advance(chrono::Duration::seconds(after));
        for (host, holds) in up {
            sign(host, holds).await;
        }
        let shown = client(&op, "status", &[id.into()], None).await.unwrap();
        assert_eq!(shown.value["way_out"], want.as_str());
        let other = shown.value.get("way_out_if_builder_gone");
        assert_eq!(other, if_gone.map(|way| json!(way)).as_ref());
    }
    // A drained builder that is gone runs nothing after a resume either.
    let control = "doc.builder.control.host-a";
    let drained = json!({"state":"draining"});
    builder.doc_create(control, drained).await.unwrap();
    let row = json!({"id":id,"host":"host-a","status":"queued"});
    crate::service::replace(&builder, &name, row).await.unwrap();
    let shown = client(&op, "status", &[id.into()], None).await.unwrap();
    let resume = "hgl-ai build override resume host-a --reason TEXT";
    assert_eq!(shown.value["way_out"], resume);
    assert_eq!(shown.value["way_out_if_builder_gone"], on.as_str());
}

/// hgl-ai#5611: `build waits` renders a human-readable summary without `--json` and
/// preserves the hub's JSON document byte-for-byte under `--json`.
#[tokio::test]
async fn waits_renders_human_summary_without_json_and_preserves_json_output() {
    use hgl_ai_kit::command;

    struct Fixed(Done);
    impl Command for Fixed {
        fn unit(&self) -> &str {
            "builder"
        }
        fn version(&self) -> &str {
            "0.0.0"
        }
        fn run(&self, _ctx: &Ctx) -> Result<Done> {
            Ok(self.0.clone())
        }
    }

    let run = |done: &Done, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        captured(&Fixed(done.clone()), &args, |_| ())
    };

    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    let builder = hub.connect("builder");

    let missing = waits(&builder, "host-a", &[]).await.unwrap_err();
    assert!(missing.to_string().contains("host-a has shown no waits"));
    let bogus = ["--bogus".into()];
    assert!(waits(&builder, "host-a", &bogus).await.is_err());
    let bad_host = ["--host".into(), "BAD_HOST".into()];
    assert!(waits(&builder, "host-a", &bad_host).await.is_err());

    let empty_doc = json!({
        "owner": 1,
        "in_force": {},
        "refused": "bad\x1b[31m\nconfig"
    });
    builder
        .doc_create(&waits_doc("host-a"), empty_doc.clone())
        .await
        .unwrap();
    let done = waits(&builder, "host-a", &[]).await.unwrap();
    let (code, text, err) = run(&done, &["build", "waits"]);
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert!(serde_json::from_str::<Value>(&text).is_err(), "{text}");
    assert!(text.starts_with("waits on host-a (owner 1)\n"), "{text}");
    assert!(text.contains(r"refused: bad\u{1b}[31m\nconfig"), "{text}");
    assert!(text.contains("no waits in force\n"), "{text}");
    let no_ctrl = text.chars().all(|c| c == '\n' || !c.is_control());
    assert!(no_ctrl, "{text:?}");
    let (code, raw, err) = run(&done, &["build", "waits", "--json"]);
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert_eq!(raw, format!("{empty_doc}\n"));

    let mut populated = serde_json::to_value(crate::waits::Shown::default()).unwrap();
    populated["owner"] = json!(42);
    builder
        .doc_create(&waits_doc("host-b"), populated.clone())
        .await
        .unwrap();
    let args = ["--host".into(), "host-b".into()];
    let done = waits(&builder, "host-a", &args).await.unwrap();
    let (code, text, err) = run(&done, &["build", "waits", "--host", "host-b"]);
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert!(serde_json::from_str::<Value>(&text).is_err(), "{text}");
    assert!(text.starts_with("waits on host-b (owner 42)\n"), "{text}");
    assert!(text.contains("WAIT"), "{text}");
    assert!(text.contains("VALUE"), "{text}");
    assert!(text.contains("fetch_main"), "{text}");
    assert!(text.contains("10m"), "{text}");
    assert!(text.contains("fault_known"), "{text}");
    assert!(text.contains("7d"), "{text}");
    assert!(!text.contains("refused:"), "{text}");
    let (code, raw, err) = run(&done, &["build", "waits", "--host", "host-b", "--json"]);
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert_eq!(raw, format!("{populated}\n"));
}

/// hgl-ai#4518: no builder takes the first request, so the kit has no claim of it.
#[tokio::test(start_paused = true)]
async fn an_override_that_nobody_has_taken_is_asked_again_as_it_was() {
    use futures::FutureExt;
    let id = "20261218-160000-7a6b5c";
    for (submitted, own) in [(false, false), (true, false), (false, true), (true, true)] {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let builder = hub.connect("builder.host-b");
        let op = hub.connect("operator");
        let mut claim = json!({"host":"host-a","landing":7});
        if submitted {
            claim["submission"] = json!({"status":"queued"});
        }
        builder.doc_create(&claim_doc(id), claim).await.unwrap();
        let mut args: Vec<_> = ["end", id, "--reason", "stuck"].map(String::from).into();
        let plain = args.clone();
        if own {
            args.extend(["--id", "o-1"].map(String::from));
        }
        let late = async {
            hub.until(|h| h.stored().len() == 1).await;
            clock.advance(chrono::Duration::minutes(6));
        };
        let (asked, ()) = tokio::join!(client(&op, "override", &args, None), late);
        let why = asked.err().unwrap().to_string();
        let first = hub.stored().last().unwrap().decode().unwrap().env;
        assert_eq!(first.host.as_deref(), submitted.then_some("host-a"));
        // Another builder has it by now.
        let row = json!({"id":id,"host":"host-c","status":"queued"});
        let name = format!("doc.builder.build.{id}");
        builder.doc_create(&name, row).await.unwrap();
        // As the operator is told.
        let (_, advice) = why.split_once("ask again with ").unwrap();
        let (advice, _) = advice.split_once(". ").unwrap();
        let mut args = plain;
        args.extend(advice.split(' ').map(String::from));
        let asked = client(&op, "override", &args, None).now_or_never();
        assert!(asked.is_none(), "another request: {advice}");
        assert_eq!(hub.stored().len(), 1);
    }
    assert_eq!(id_host("skip-1"), None);
    assert_eq!(id_host("release-of-the-first-week-of-may-any"), None);
}

/// hgl-ai#4518: an ID that only looks like one of this command.
#[tokio::test(start_paused = true)]
async fn the_kits_record_of_a_request_outweighs_its_id() {
    use futures::FutureExt;
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(true));
    hub.only("req.builder.override", &["operator"]);
    let builder = hub.connect("builder.host-b");
    let op = hub.connect("operator");
    let id = format!("{}-any", "0".repeat(32));
    let name = format!("doc.builder.override-claim.{id}");
    let kept = json!({"env":{"host":"host-a"}});
    builder.doc_create(&name, kept).await.unwrap();
    let ask = |to: &[&str]| {
        let args = [
            "end",
            "20261218-160000-7a6b5c",
            "--reason",
            "stuck",
            "--id",
            &id,
        ];
        let args: Vec<_> = args.iter().chain(to).map(|s| s.to_string()).collect();
        client(&op, "override", &args, None).now_or_never()
    };
    for to in [&[] as &[&str], &["--host", "host-a"]] {
        assert!(ask(to).is_none());
        let sent = hub.stored().last().unwrap().decode().unwrap();
        assert_eq!(sent.env.host.as_deref(), Some("host-a"));
    }
    let why = ask(&["--any-host"]).unwrap().err().unwrap().to_string();
    assert!(why.starts_with("that request went to host-a"), "{why}");
}

/// hgl-ai#4518: what the hub has of the item changes between the two requests.
#[tokio::test(start_paused = true)]
async fn an_override_that_is_asked_again_goes_where_it_went_first() {
    use futures::FutureExt;
    let id = "20261218-160000-7a6b5c";
    for (taken, host, first) in [
        (false, None, None),
        (true, None, Some("host-a")),
        (true, Some("host-b"), Some("host-b")),
    ] {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let builder = hub.connect("builder.host-b");
        let op = hub.connect("operator");
        let mut claim = json!({"host":"host-a","landing":7});
        if taken {
            // Its builder was lost before it created the build.
            claim["submission"] = json!({"status":"queued"});
        }
        let name = claim_doc(id);
        builder.doc_create(&name, claim).await.unwrap();
        let ask = async |host: Option<&str>| {
            let mut args = vec!["end", id, "--reason", "stuck", "--id", "o-1"];
            args.extend(host.into_iter().flat_map(|host| ["--host", host]));
            let args: Vec<_> = args.into_iter().map(String::from).collect();
            // It waits for the answer: the hub took it as the same request.
            let asked = client(&op, "override", &args, None).now_or_never();
            assert!(asked.is_none());
            hub.stored().last().unwrap().decode().unwrap()
        };
        let request = ask(host).await;
        assert_eq!(request.env.host.as_deref(), first);
        // As the kit does when a builder takes the request.
        let kept = json!({"env":request.env.fixed(),"body":request.body});
        let name = "doc.builder.override-claim.o-1";
        builder.doc_create(name, kept).await.unwrap();
        let row = json!({"id":id,"host":"host-c","status":"queued"});
        let name = format!("doc.builder.build.{id}");
        builder.doc_create(&name, row).await.unwrap();
        assert_eq!(ask(None).await.env.host.as_deref(), first);
        assert_eq!(hub.stored().len(), 1);
    }
}

/// hgl-ai#7349: the bulk form asks for each place by itself, leaves that of a task that was
/// opened again, and tells what came of the others.
#[tokio::test(start_paused = true)]
async fn the_left_places_of_a_host_are_shown_and_asked_for_one_by_one() {
    let (hub, clock) = hub();
    hub.only("req.builder.override", &["operator"]);
    let builder = Arc::new(hub.connect("builder.host-a"));
    let state = hub.connect("state");
    let op = hub.connect("operator");
    let run = async |cmd: &str, args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        client(&op, cmd, &args, None).await
    };
    let bulk = ["tree-remove", "--left", "host-a", "--reason", "full"];
    let none = run("override", &bulk).await.unwrap_err().to_string();
    assert!(none.contains("host-a has told of no left places"), "{none}");
    assert!(run("override", &bulk[..3]).await.is_err());
    assert!(
        run("override", &[&bulk[..], &["--id", "o-1"]].concat())
            .await
            .is_err()
    );

    let place = |issue: u64, size: Value| {
        json!({"place":format!("host-a=demo={issue}"),"repo":"demo","issue":issue,
            "reason":"nothing proves it","since":format!("202612{issue}T000000Z"),
            "size_bytes":size,"in_use":issue == 13,"ask":format!("left-{issue}")})
    };
    let places = [
        place(12, json!(5u64 << 30)),
        place(13, json!(1u64 << 30)),
        place(14, Value::Null),
    ];
    let left = json!({"host":"host-a","owner":1,"count":3,"size_bytes":6u64 << 30,"unmeasured":1,
        "oldest":"20261212T000000Z","reasons":{"nothing proves it":3},"places":places});
    builder
        .doc_create(&format!("{LEFT}host-a"), left)
        .await
        .unwrap();
    let shown = run("status", &[]).await.unwrap();
    assert_eq!(shown.value[0]["count"], 3);
    assert!(shown.value[0]["places"].is_null());
    let line = shown.text.lines().nth(2).unwrap();
    for part in [
        "host-a",
        " 3 ",
        "6G and 1 not measured",
        "20261212T000000Z",
        "3: nothing",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
    let shown = run("left", &["host-a"]).await.unwrap();
    assert_eq!(shown.value[0]["places"], json!(places));
    assert!(shown.text.contains("host-a=demo=12") && shown.text.contains("5G"));
    assert!(
        shown
            .text
            .contains("override tree-remove --left host-a --reason TEXT")
    );
    assert!(run("left", &["host-b"]).await.is_err());

    // The task of 14 was opened again after the builder's look. 13 is in use.
    let task = |issue: u64| json!({"repo":"demo","issue":issue,"folded":{"place":1,"id":"e"}});
    state
        .doc_create("doc.state.task.demo.14", task(14))
        .await
        .unwrap();
    let mut requests = builder.requests("builder").await.unwrap();
    let serve = async {
        for (place, refusal) in [("host-a=demo=12", None), ("host-a=demo=13", Some("in-use"))] {
            let ask = requests.next().await.unwrap().unwrap();
            let m = ask.message.as_ref().unwrap();
            assert_eq!(m.env.host.as_deref(), Some("host-a"));
            assert_eq!(m.body["item"], json!({"id":place,"host":"host-a"}));
            assert_eq!(m.body["reason"], "full");
            assert!(m.env.id.starts_with("left-1"), "{}", m.env.id);
            let journal = json!({"key":place,"answer":{"salvage":"the/patch"}});
            let name = format!("doc.builder.salvage.{}", m.env.id);
            builder.doc_create(&name, journal).await.unwrap();
            let reply = refusal.map_or_else(Reply::done, Reply::refused);
            builder.answer(m, reply.body(&m.env.id)).await.unwrap();
            ask.ack().await.unwrap();
        }
    };
    let (done, ()) = tokio::join!(run("override", &bulk), serve);
    let error = done.unwrap_err();
    let told = error
        .downcast_ref::<hgl_ai_kit::command::WithValue>()
        .unwrap();
    let states: Vec<_> = told.value.as_array().unwrap().iter().collect();
    assert_eq!(states[0]["why"], "work saved in the/patch");
    assert_eq!(states[1]["why"], "in-use");
    let states: Vec<_> = states
        .iter()
        .map(|r| r["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["removed", "refused", "stays"]);
    assert!(
        told.text
            .contains("stays  host-a=demo=14  its task is open")
    );

    // A builder that does not answer is asked once, and asked again it is the same request.
    let hidden = json!({"place":"host-a=demo=11","repo":"demo","issue":11,"hold":"not closed"});
    let more =
        json!({"host":"host-a","places":[hidden, place(15, Value::Null), place(16, Value::Null)]});
    crate::service::replace(builder.as_ref(), &format!("{LEFT}host-a"), more)
        .await
        .unwrap();
    let before = hub.stored().len();
    let options = ["--reason", "it is full", "--thread", "t-1", "--value", "v"];
    let bulk = [&bulk[..3], &options].concat();
    let time = async {
        hub.until(|h| h.stored().len() > before).await;
        clock.advance(chrono::Duration::minutes(6));
        std::future::pending::<()>().await
    };
    let error = tokio::select! {
        done = run("override", &bulk) => done.unwrap_err(),
        () = time => unreachable!(),
    };
    let told = error
        .downcast_ref::<hgl_ai_kit::command::WithValue>()
        .unwrap();
    assert_eq!(told.value[0]["why"], "not closed");
    assert_eq!(told.value[1]["state"], "not known");
    assert_eq!(told.value[2]["state"], "not asked");
    assert_eq!(hub.stored().len(), before + 1);
    let request = hub.stored().last().unwrap().decode().unwrap();
    let id = request.env.id.as_str();
    assert!(id.starts_with("left-15-") && id.ends_with("-0"), "{id}");
    let why = told.value[1]["why"].as_str().unwrap();
    let command = format!(
        "override tree-remove 'host-a=demo=15' --id {id} --reason 'it is full' --thread t-1 --value v\n"
    );
    assert!(why.contains(&command), "{why}");
    assert!(told.text.contains(&command), "{}", told.text);
    // What it says asks for the same, as the kit compares it.
    let args = shlex::split(command.strip_prefix("override ").unwrap()).unwrap();
    let (body, asked) = override_body(&args).unwrap();
    assert_eq!(
        (body, asked.id.as_deref()),
        (request.body.clone(), Some(id))
    );
}

/// hgl-ai#8303: the bulk form ends each queued build of an author, of a host or of a task.
#[tokio::test(start_paused = true)]
async fn the_waiting_builds_of_authors_are_ended_one_by_one() {
    const IDS: [&str; 5] = [
        "20261218-163500-00000a",
        "20261218-163500-00000b",
        "20261218-163500-00000c",
        "20261218-163500-00000d",
        "20261218-163500-00000e",
    ];
    let (hub, clock) = hub();
    hub.only("req.builder.override", &["operator"]);
    let builder = Arc::new(hub.connect("builder.host-a"));
    let op = hub.connect("operator");
    let run = async |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        client(&op, "override", &args, None).await
    };
    let row = |id: &str, issue: u64, host: &str, status: &str, role: &str| {
        json!({"id":id,"repo":"demo","issue":issue,"host":host,"status":status,
            "purpose":"iterate","asked":{"request":{"body":{"id":id,"issue":issue},
            "env":{"id":"ask","sender":"bridge.host-a","role":role,
                "about":{"repo":"demo","issue":issue}}}}})
    };
    for row in [
        row(IDS[0], 12, "host-a", "queued", "implementor"),
        row(IDS[1], 13, "host-a", "queued", "implementor"),
        row(IDS[2], 14, "host-a", "running", "implementor"),
        row(IDS[3], 15, "host-a", "queued", "debugger"),
        row(IDS[4], 16, "host-b", "queued", "implementor"),
    ] {
        let name = format!("{PREFIX}{}", row["id"].as_str().unwrap());
        builder.doc_create(&name, row).await.unwrap();
    }
    for bad in [
        &["end", "--authors", "host-a"][..],
        &["end", "--authors"],
        &["end", "--authors", "demo#x", "--reason", "full"],
        &[
            "end",
            "--authors",
            "host-a",
            "--reason",
            "full",
            "--id",
            "o-1",
        ],
        &[
            "end",
            "--authors",
            "host-a",
            "--reason",
            "full",
            "--any-host",
        ],
    ] {
        assert!(run(bad).await.is_err(), "{bad:?}");
    }
    let none = run(&["end", "--authors", "demo#99", "--reason", "full"]);
    assert!(none.await.unwrap().text.contains("no queued build"));

    let mut requests = builder.requests("builder").await.unwrap();
    for (of, ids) in [("host-a", &IDS[..2]), ("demo#13", &IDS[1..2])] {
        let serve = async {
            for id in ids {
                let ask = requests.next().await.unwrap().unwrap();
                let m = ask.message.as_ref().unwrap();
                assert_eq!(m.env.host.as_deref(), Some("host-a"));
                assert_eq!(m.body["way"], "end");
                assert_eq!(m.body["item"]["id"], **id);
                assert_eq!(m.body["reason"], "full");
                let reply = Reply::done().body(&m.env.id);
                builder.answer(m, reply).await.unwrap();
                ask.ack().await.unwrap();
            }
        };
        let args = ["end", "--authors", of, "--reason", "full"];
        let (done, ()) = tokio::join!(run(&args), serve);
        let done = done.unwrap();
        let ended = done.value.as_array().unwrap();
        assert_eq!(ended.len(), ids.len());
        assert!(ended.iter().all(|r| r["state"] == "ended"), "{ended:?}");
    }

    // No host has this one yet. host-a only accepted it, and any builder can end it.
    const UNPLACED: &str = "20261218-163500-00000f";
    let mut unplaced = row(UNPLACED, 17, "host-a", "queued", "implementor");
    unplaced["placing"] = json!({});
    let name = format!("{PREFIX}{UNPLACED}");
    builder.doc_create(&name, unplaced).await.unwrap();
    for id in &IDS[..2] {
        let name = format!("{PREFIX}{id}");
        let at = builder.doc_get(&name).await.unwrap().unwrap().revision;
        builder.doc_delete(&name, at).await.unwrap();
    }
    let none = run(&["end", "--authors", "host-a", "--reason", "full"]);
    assert!(none.await.unwrap().text.contains("no queued build"));
    let serve = async {
        let ask = requests.next().await.unwrap().unwrap();
        let m = ask.message.as_ref().unwrap();
        assert_eq!(m.env.host, None);
        assert_eq!(m.body["item"]["id"], UNPLACED);
        let reply = Reply::done().body(&m.env.id);
        builder.answer(m, reply).await.unwrap();
        ask.ack().await.unwrap();
    };
    let args = ["end", "--authors", "demo#17", "--reason", "full"];
    let (done, ()) = tokio::join!(run(&args), serve);
    assert_eq!(done.unwrap().value[0]["state"], "ended");

    // A builder that does not answer is asked once, and that of another host all the same. A
    // text that reads as an option is a text.
    const MORE: [&str; 3] = [
        "20261218-163500-000010",
        "20261218-163500-000011",
        "20261218-163500-000012",
    ];
    for (id, host) in MORE.iter().zip(["host-a", "host-a", "host-b"]) {
        let row = row(id, 20, host, "queued", "implementor");
        let name = format!("{PREFIX}{id}");
        builder.doc_create(&name, row).await.unwrap();
    }
    let other = Arc::new(hub.connect("builder.host-b"));
    let mut requests = other.requests("builder").await.unwrap();
    let before = hub.stored().len();
    let serve = async {
        hub.until(|h| h.stored().len() > before).await;
        clock.advance(chrono::Duration::minutes(6));
        let ask = requests.next().await.unwrap().unwrap();
        let m = ask.message.as_ref().unwrap();
        assert_eq!(m.body["item"]["id"], MORE[2]);
        assert_eq!(m.body["reason"], "--id");
        other
            .answer(m, Reply::done().body(&m.env.id))
            .await
            .unwrap();
        ask.ack().await.unwrap();
    };
    let args = ["end", "--authors", "demo#20", "--reason", "--id"];
    let (done, ()) = tokio::join!(run(&args), serve);
    let error = done.unwrap_err();
    assert!(error.to_string().starts_with("2 of 3 builds"), "{error}");
    let told = error
        .downcast_ref::<hgl_ai_kit::command::WithValue>()
        .unwrap();
    let states: Vec<_> = told.value.as_array().unwrap().iter().collect();
    let states: Vec<_> = states.iter().map(|r| &r["state"]).collect();
    assert_eq!(states, ["not known", "not asked", "ended"]);

    // Any builder acts for a retired one, so no answer for one says nothing of the next.
    const GONE: [&str; 2] = ["20261218-163500-000020", "20261218-163500-000021"];
    for (id, host) in GONE.iter().zip(["host-c", "host-d"]) {
        let name = format!("{PREFIX}{id}");
        let row = row(id, 21, host, "queued", "implementor");
        builder.doc_create(&name, row).await.unwrap();
        let control = format!("doc.builder.control.{host}");
        let retired = json!({"state":"retired"});
        builder.doc_create(&control, retired).await.unwrap();
    }
    let serve = async {
        for id in GONE {
            let ask = requests.next().await.unwrap().unwrap();
            let m = ask.message.as_ref().unwrap();
            assert_eq!(m.env.host, None);
            assert_eq!(m.body["item"]["id"], id);
            if id == GONE[1] {
                let reply = Reply::done().body(&m.env.id);
                other.answer(m, reply).await.unwrap();
            }
            ask.ack().await.unwrap();
            if id == GONE[0] {
                clock.advance(chrono::Duration::minutes(6));
            }
        }
    };
    let args = ["end", "--authors", "demo#21", "--reason", "full"];
    let (done, ()) = tokio::join!(run(&args), serve);
    let error = done.unwrap_err();
    let told = error
        .downcast_ref::<hgl_ai_kit::command::WithValue>()
        .unwrap();
    assert_eq!(told.value[0]["state"], "not known");
    assert_eq!(told.value[1]["state"], "ended");
}

#[tokio::test(start_paused = true)]
async fn fixed_main_cli_asks_each_pair_once_and_keeps_the_batch() {
    let (hub, _) = hub();
    let op = hub.connect("operator");
    let builder = hub.connect("builder.host-a");
    let mut requests = builder.requests("builder").await.unwrap();
    let cfg: Settings = serde_json::from_value(json!({
        "host":"host-a","root":"unused","tree":"unused","checks":"unused","toolchain":"fixture",
        "main_platforms":{"demo":{"platforms":["linux","macos","linux-x86_64"]}}
    }))
    .unwrap();
    let head = "a".repeat(40);
    let args = [
        "--purpose",
        "main",
        "--head",
        &head,
        "--repo",
        "demo",
        "--unit",
        "repository",
    ]
    .map(String::from);
    for full in [false, true] {
        let send = async {
            if full {
                let targets = ["cli", "repository"]
                    .map(|name| (name.into(), "linux".into(), "x86_64".into()))
                    .into();
                send_main(&op, "demo", &head, targets, true).await
            } else {
                fixed_main(&op, cfg.clone(), &args).await
            }
        };
        let answer = async {
            let mut rows = Vec::new();
            for i in 0..2 {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                assert_eq!(m.env.v, 4);
                crate::request::check(&m).unwrap();
                let reply = if full && i == 1 {
                    json!({"id":m.env.id,"state":"refused","reason":"pair unavailable"})
                } else {
                    json!({"id":m.env.id,"state":"accepted","value":{"id":m.body["id"]}})
                };
                builder.answer(&m, reply).await.unwrap();
                d.ack().await.unwrap();
                rows.push(m.body);
            }
            rows
        };
        let (result, rows) = tokio::join!(send, answer);
        assert_eq!(rows[0]["batch"], rows[1]["batch"]);
        assert_ne!(rows[0]["id"], rows[1]["id"]);
        if full {
            assert!(result.unwrap_err().to_string().contains("pair unavailable"));
            assert_eq!(rows[0]["matrix"], rows[1]["matrix"]);
            assert_eq!(rows[0]["matrix"].as_array().unwrap().len(), 2);
            assert_eq!(rows[0]["matrix"][1]["id"], rows[1]["id"]);
            assert_eq!(rows[0]["unit"], "cli");
            assert_eq!(rows[1]["unit"], "repository");
        } else {
            assert!(rows.iter().all(|r| r.get("matrix").is_none()));
            assert_eq!(rows[0]["unit"], "repository");
            assert_eq!(rows[1]["arch"], "aarch64");
            assert_eq!(result.unwrap().value["builds"], json!(rows));
        }
    }
}

/// hgl-ai#8850: `status` shows a missing or zero `builder.test_slots` key as a settings fault
/// and never as a place in a queue, for both ended records and legacy queued records.
#[tokio::test(start_paused = true)]
async fn status_shows_missing_or_zero_test_slots_as_a_settings_fault_not_a_queue_place() {
    for (case, set, detail) in [
        ("missing", json!({}), "is not set in the rules"),
        (
            "zero",
            json!({"test_slots":{"mac192":{"hgraph":0}}}),
            "is 0",
        ),
    ] {
        let (hub, _) = hub();
        let builder = hub.connect("builder.mac192");
        let op = hub.connect("operator");
        let want = format!(
            "settings fault: no TEST slot on mac192 for hgraph: \
             builder.test_slots.mac192.hgraph {detail}"
        );
        let id = "20270102-073000-abcdef";
        let asked = json!({"request":{"env":{"sender":"bridge.mac192","role":"implementor"}}});

        // Case 1: already ended as not-run with the settings fault reason.
        let ended = json!({
            "v": 1, "id": id, "repo": "hgraph", "unit": "hgraph", "purpose": "iterate",
            "platform": "macos", "arch": "aarch64", "host": "mac192", "status": "not-run",
            "reason": want, "asked": asked, "steps": []
        });
        builder
            .doc_create(&format!("{PREFIX}{id}"), ended)
            .await
            .unwrap();
        let shown = client(&op, "status", &[id.into()], None).await.unwrap();
        assert!(
            shown.text.contains("NOT-RUN (settings fault)"),
            "{case}: {}",
            shown.text
        );
        assert!(shown.text.contains(&want), "{case}: {}", shown.text);
        assert!(!shown.text.contains("queue:"), "{case}: {}", shown.text);
        assert!(!shown.text.contains("position "), "{case}: {}", shown.text);
        assert!(
            shown
                .text
                .contains("hgl-ai rules set builder.test_slots.mac192.hgraph 1 --reason TEXT, then hgl-ai build again"),
            "{case}: {}",
            shown.text
        );

        // Case 2: legacy queued record with queue_position 1 while resources show missing/0.
        let id2 = "20270102-073100-abcdef";
        let queued = json!({
            "v": 1, "id": id2, "repo": "hgraph", "unit": "hgraph", "purpose": "iterate",
            "platform": "macos", "arch": "aarch64", "host": "mac192", "status": "queued",
            "queue_position": 1,
            "reason": "waits for a TEST slot (builder.test_slots.mac192.hgraph)",
            "asked": asked, "steps": []
        });
        builder
            .doc_create(&format!("{PREFIX}{id2}"), queued)
            .await
            .unwrap();
        let host_set = if set["test_slots"]["mac192"].is_object() {
            json!({"test_slots": set["test_slots"]["mac192"]})
        } else {
            json!({})
        };
        builder
            .doc_create(
                &format!("{}mac192", crate::service::resources::IN_FORCE),
                json!({"host":"mac192","owner":1,"in_force":{"figures":{"slots":4},"set":host_set}}),
            )
            .await
            .unwrap();
        let shown = client(&op, "status", &[id2.into()], None).await.unwrap();
        assert!(
            shown.text.contains("QUEUED (settings fault)"),
            "{case}: {}",
            shown.text
        );
        assert!(shown.text.contains(&want), "{case}: {}", shown.text);
        assert!(!shown.text.contains("queue:"), "{case}: {}", shown.text);
        assert!(!shown.text.contains("position "), "{case}: {}", shown.text);
        assert!(
            shown.value["queue_position"].is_null(),
            "{case}: {}",
            shown.value
        );
        assert!(
            shown
                .text
                .contains("hgl-ai rules set builder.test_slots.mac192.hgraph 1 --reason TEXT"),
            "{case}: {}",
            shown.text
        );

        // `list` and `summary` also omit queue position for a settings fault.
        let listed = crate::render::list(std::slice::from_ref(&shown.value));
        assert!(listed.contains(&want), "{case}: {listed}");
        assert!(!listed.contains("#1"), "{case}: {listed}");
        let mut summary: crate::build::Summary = serde_json::from_value(json!({
            "v": 1, "id": id2, "repo": "hgraph", "host": "mac192", "platform": "macos",
            "executor": "local", "started_at": "20270102T073100Z", "log_dir": "",
            "status": "queued", "queue_position": 1, "reason": want, "steps": []
        }))
        .unwrap();
        let rendered = crate::render::render(&summary);
        assert!(rendered.contains(&want), "{case}: {rendered}");
        assert!(!rendered.contains("position 1"), "{case}: {rendered}");
        summary.status = crate::build::BuildStatus::NotRun;
        let rendered = crate::render::render(&summary);
        assert!(!rendered.contains("position 1"), "{case}: {rendered}");
    }
}

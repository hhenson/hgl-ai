//! An override needs a build where a host runs the unit, and nowhere else.
use super::*;

const LINUX: &str = "linux-x86_64";
const MAC: &str = "macos-arm64";
const MAC_BUILD: &str = "20261218-162020-123456";

async fn both_gates() -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = memory().await;
    f.seed_platforms("builder", None, &[LINUX, MAC], true).await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(MAC));
    (f, running)
}

async fn mac_build(f: &Fleet, status: &str) {
    let mut b = f.work("builder", "build", BUILD).await;
    b["id"] = json!(MAC_BUILD);
    b["platform"] = json!("macos");
    b["arch"] = json!("aarch64");
    for k in ["id", "platform", "arch"] {
        b["asked"]["event"]["body"][k] = b[k].clone();
    }
    if status == "fail" {
        b["status"] = json!("fail");
        b["steps"][0]["status"] = json!("fail");
        b.as_object_mut().unwrap().remove("test");
    }
    f.result(b).await;
    f.tick().await;
}

async fn mac_host(f: &Fleet) {
    let mut mac = f.report().await;
    mac["platform"] = json!(MAC);
    mac["units"].as_object_mut().unwrap().remove("deploy");
    f.hub("deploy")
        .doc_create("doc.deploy.host.mac", mac)
        .await
        .unwrap();
}

async fn roll(f: &Fleet, builds: &[&str]) -> Result<()> {
    let mut args = vec!["deploy".to_owned(), "override".into(), "roll".into()];
    args.push(format!("builder@{MAIN}"));
    args.extend(["--reason".into(), "the Mac gate is down".into()]);
    for build in builds {
        args.extend(["--build".into(), (*build).into()]);
    }
    hgl_ai_deploy::command(f.hub("operator"), &args).await?;
    Ok(())
}

async fn refused(f: &Fleet, builds: &[&str], why: &str) {
    let e = roll(f, builds).await.unwrap_err().to_string();
    assert!(e.contains(why), "{e}");
    assert!(Plan::load(f.hub("deploy")).await.unwrap().0.asks.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_override_needs_no_build_where_no_host_runs_the_unit() {
    for (mac, named) in [
        (None, &[][..]),
        (None, &[BUILD][..]),
        (Some("fail"), &[][..]),
        (Some("fail"), &[BUILD][..]),
    ] {
        let (f, running) = both_gates().await;
        if let Some(status) = mac {
            mac_build(&f, status).await;
        }
        // The version cannot be installed on a Mac at all.
        f.builder_platforms(&[LINUX]);
        roll(&f, named).await.unwrap();
        let p = f.tick().await;
        let flight = p.flight.as_ref().unwrap();
        assert!(flight.force.is_some());
        assert_eq!(
            (flight.platform.as_str(), flight.op().build.as_str()),
            (LINUX, BUILD)
        );
        let ask = p.asks.values().next().unwrap();
        assert_eq!(json!(ask.builds), json!({LINUX: BUILD}));
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
        assert!(f.tick().await.asks.is_empty());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_override_needs_a_good_build_for_each_host() {
    let (f, running) = both_gates().await;
    mac_host(&f).await;
    refused(
        &f,
        &[],
        &format!("waiting for artifact builder {MAIN} {MAC}"),
    )
    .await;
    refused(&f, &[BUILD], &format!("name a build for {MAC}")).await;
    mac_build(&f, "fail").await;
    refused(&f, &[], &format!("artifact {MAC_BUILD} failed")).await;
    refused(
        &f,
        &[BUILD, MAC_BUILD],
        &format!("artifact {MAC_BUILD} failed"),
    )
    .await;
    f.builder_platforms(&[LINUX]);
    refused(&f, &[], "unsupported platform").await;
    running.stop().await.unwrap();

    let (f, running) = both_gates().await;
    mac_host(&f).await;
    mac_build(&f, "pass").await;
    roll(&f, &[BUILD, MAC_BUILD]).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.as_ref().unwrap().force.is_some());
    let ask = p.asks.values().next().unwrap();
    assert_eq!(json!(ask.builds), json!({LINUX: BUILD, MAC: MAC_BUILD}));
    running.stop().await.unwrap();
}

// Nothing that the operator names is left unchecked.
#[tokio::test(start_paused = true)]
async fn a_build_named_for_no_host_is_still_checked() {
    let (f, running) = both_gates().await;
    mac_build(&f, "fail").await;
    refused(
        &f,
        &[BUILD, MAC_BUILD],
        &format!("artifact {MAC_BUILD} failed"),
    )
    .await;
    running.stop().await.unwrap();

    let (f, running) = both_gates().await;
    mac_build(&f, "pass").await;
    roll(&f, &[BUILD, MAC_BUILD]).await.unwrap();
    assert_eq!(f.tick().await.flight.unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_of_a_unit_that_no_host_runs_is_refused() {
    let (f, running) = both_gates().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"].as_object_mut().unwrap().remove("builder");
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    refused(&f, &[], "no host runs builder").await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_ends_when_a_host_joins_that_it_has_no_build_for() {
    let (f, running) = both_gates().await;
    roll(&f, &[]).await.unwrap();
    mac_host(&f).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    assert_eq!(p.closed.len(), 1);
    assert_eq!(
        p.closed[0].reason,
        format!("it names no build for the host on {MAC}")
    );
    running.stop().await.unwrap();
}

fn way(p: &Plan) -> &str {
    &p.ways["builder"]
}

#[tokio::test(start_paused = true)]
async fn deploy_status_names_a_way_for_the_platforms_of_the_hosts_only() {
    let (f, running) = both_gates().await;
    let plain = format!("hgl-ai deploy override roll builder@{MAIN} --reason TEXT");
    assert_eq!(way(&f.tick().await), plain);
    mac_build(&f, "fail").await;
    assert_eq!(way(&f.tick().await), plain);
    mac_host(&f).await;
    assert_eq!(
        way(&f.tick().await),
        format!("hgl-ai build override without {MAC_BUILD} STEP --reason TEXT")
    );
    running.stop().await.unwrap();
}

/// The build failed, and builder made it again without the step that failed.
#[tokio::test(start_paused = true)]
async fn deploy_status_names_the_build_that_was_made_without_a_step() {
    marked_build(false).await;
}

/// The set still has it as passed.
#[tokio::test(start_paused = true)]
async fn deploy_status_names_no_marked_build_that_was_replaced() {
    marked_build(true).await;
}

async fn marked_build(replaced: bool) {
    const MARKED: &str = "20261218-182001-aabbcc";
    let (f, running) = both_gates().await;
    mac_host(&f).await;
    mac_build(&f, "pass").await;
    let (mut failed, _) = fresh_pair(&f).await;
    failed["status"] = json!("fail");
    failed["steps"][0]["status"] = json!("fail");
    failed.as_object_mut().unwrap().remove("test");
    f.result(failed).await;
    let without = format!("hgl-ai build override without {FRESH_BUILD} STEP --reason TEXT");
    assert_eq!(way(&f.tick().await), without);

    let (mut marked, _) = fresh_pair(&f).await;
    marked["id"] = json!(MARKED);
    marked["asked"]["event"]["body"]["id"] = json!(MARKED);
    // As in builder's example of a marked artifact.
    assert_eq!(marked["steps"][1]["name"], "clippy");
    marked["steps"][1] = json!({"name":"clippy","status":"skipped",
        "reason":"left out by the override (without)"});
    marked["without"] = json!("clippy");
    f.result(marked).await;
    if replaced {
        replace(f.hub("builder"), &format!("doc.builder.build.{MARKED}")).await;
        assert_eq!(way(&f.tick().await), without);
        running.stop().await.unwrap();
        return;
    }
    assert_eq!(
        way(&f.tick().await),
        format!(
            "hgl-ai deploy override roll builder@{MAIN} --reason TEXT \
             --build {MARKED} --build {MAC_BUILD}"
        )
    );
    // The command goes as it is named.
    roll(&f, &[MARKED, MAC_BUILD]).await.unwrap();
    let flight = f.tick().await.flight.unwrap();
    assert_eq!(flight.op().build, MARKED);
    assert_eq!(flight.without, ["clippy"]);
    running.stop().await.unwrap();
}

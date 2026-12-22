//! A request ends: with its roll, or in `closed` with the reason.
use super::*;

const LONG_AGO: &str = "20200101T000000Z";

async fn ask(f: &Fleet, body: Value) -> Reply {
    let h = f.hub("deploy");
    let until = h.clock().now() + chrono::Duration::seconds(30);
    let request = Draft::new("req.deploy.roll", body).id("ask");
    let answer = h.request(request, until).await.unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    Reply::of(&reply.body).unwrap().1
}

async fn change(f: &Fleet, name: &str, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(name).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(name, d.value, d.revision).await.unwrap();
}

// builder@OLD landed too, and has no artifact.
async fn wait_for_old(f: &Fleet) -> Plan {
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    change(f, SET, |set| {
        set["landed"]["builder"][OLD] = json!(["linux-x86_64"]);
        set["asks"] = json!({});
    })
    .await;
    let reply = ask(f, json!({"unit":"builder","version":OLD})).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.contains_key("ask"));
    assert_eq!(p.wanted["builder"], OLD);
    assert!(p.stalled["builder"].contains("waiting for artifact"));
    p
}

#[tokio::test(start_paused = true)]
async fn a_rollback_to_a_prior_that_never_landed_is_refused_at_once() {
    let (f, running) = memory().await;
    f.seed().await;
    f.tick().await;
    let bootstrap = "9999999999999999999999999999999999999999";
    change(&f, HOST, |host| {
        host["units"]["builder"]["prior"] = json!(bootstrap);
    })
    .await;
    let args = ["deploy", "rollback", "builder"].map(String::from);
    let error = hgl_ai_deploy::command(f.hub("deploy"), &args)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("has not landed"), "{error}");
    let unknown = ask(&f, json!({"unit":"nobody","version":MAIN})).await;
    assert_eq!(unknown.state, hgl_ai_kit::State::Refused);
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.flight.is_some());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_queued_request_that_can_never_roll_ends_and_lets_others_go() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    // An older service queued it. It sorts before every other request.
    change(&f, SET, |set| {
        let gone = "9999999999999999999999999999999999999999";
        set["asks"]["0"] = json!({"unit":"builder","version":gone});
    })
    .await;
    f.pin(&[]).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    let closed = &p.closed[0];
    assert_eq!((closed.id.as_str(), closed.unit.as_str()), ("0", "builder"));
    assert!(closed.reason.contains("has not landed"));
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "builder");
    let args = ["deploy", "status"].map(String::from);
    let status = hgl_ai_deploy::command(f.hub("deploy"), &args).await;
    assert_eq!(status.unwrap()["set"]["closed"][0]["id"], "0");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_request_waits_a_day_for_its_proof_and_then_gives_the_unit_back() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = wait_for_old(&f).await;
    assert!(p.closed.is_empty());
    assert_eq!(p.asks["ask"].instead_of.as_deref(), Some(MAIN));
    change(&f, SET, |set| set["asks"]["ask"]["since"] = json!(LONG_AGO)).await;
    // No host runs builder@OLD.
    change(&f, HOST, |host| {
        let mut record = host["units"]["builder"].clone();
        record["installed"] = json!("8".repeat(40));
        host["units"]["builder"] = record;
    })
    .await;
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    let reason = &p.closed[0].reason;
    assert!(
        reason.contains("waited for 24h: waiting for artifact"),
        "{reason}"
    );
    assert_eq!(p.wanted["builder"], MAIN);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_ended_request_does_not_turn_back_a_host_that_it_reached() {
    let (f, running) = memory().await;
    f.seed().await;
    wait_for_old(&f).await;
    change(&f, SET, |set| set["asks"]["ask"]["since"] = json!(LONG_AGO)).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.flight.is_none());
    assert_eq!(p.wanted["builder"], OLD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_request_from_an_older_service_waits_from_the_upgrade_on() {
    let (f, running) = memory().await;
    f.seed().await;
    wait_for_old(&f).await;
    change(&f, SET, |set| {
        set["asks"]["ask"].as_object_mut().unwrap().remove("since");
    })
    .await;
    let p = f.tick().await;
    assert!(parse_stamp(&p.asks["ask"].since).is_some());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_order_for_a_replaced_build_ends_with_its_reason() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    let signed = request_signed_roll(&f, &key, "builder", BUILD).await;
    change(&f, SET, |set| {
        set["retried"][BUILD] = json!("20261218-191000-abcdef");
    })
    .await;
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.flight.is_none());
    assert_eq!(p.closed[0].id, signed.order.id);
    assert!(p.closed[0].reason.contains("was replaced"));
    // The signature stays spent.
    assert!(p.seen.contains(&signed.order.id));
    running.stop().await.unwrap();
}

fn settings(f: &Fleet, text: &str) {
    std::fs::write(f.dir.path().join("host.toml"), text).unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_wait_and_the_list_follow_the_host_file_without_a_restart() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = wait_for_old(&f).await;
    assert_eq!((p.requests.wait.as_str(), p.requests.closed), ("24h", 32));
    let since = f.hub("deploy").clock().now() - chrono::Duration::hours(2);
    let since = hgl_ai_kit::clock::utc_stamp(since);
    change(&f, SET, |set| set["asks"]["ask"]["since"] = json!(since)).await;
    assert!(f.tick().await.asks.contains_key("ask"));
    settings(&f, "[deploy.requests]\nwait = \"90m\"\n");
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    assert!(p.closed[0].reason.starts_with("waited for 90m: "));
    // The one left out has its default.
    assert_eq!(p.requests.closed, 32);
    settings(&f, "[deploy.requests]\nclosed = 0\n");
    let p = f.tick().await;
    assert!(p.closed.is_empty());
    assert_eq!(p.requests.wait, "24h");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_bad_setting_keeps_the_last_good_ones_and_deploy_status_says_why() {
    let (f, running) = memory().await;
    f.seed().await;
    settings(&f, "[deploy.requests]\nwait = \"3d\"\nclosed = 5\n");
    let good = f.tick().await.requests;
    assert_eq!((good.wait.as_str(), good.closed), ("3d", 5));
    for (bad, why) in [
        ("[deploy.requests]\nwait = \"0h\"\nclosed = 9\n", "wait"),
        ("[deploy.requests]\nwait = \"soon\"\n", "wait"),
        ("[deploy.requests]\nclosed = 1025\n", "at most 1024"),
        ("[deploy.requests]\nclosed = -1\n", "invalid value"),
        ("[deploy.requests]\nwiat = \"1h\"\n", "unknown field"),
        ("[deploy", ""),
    ] {
        settings(&f, bad);
        let p = f.tick().await;
        assert_eq!(p.requests, good, "{bad}");
        let error = p.settings_error.unwrap();
        assert!(error.contains(why) && !error.contains('\n'), "{error}");
    }
    std::fs::remove_file(f.dir.path().join("host.toml")).unwrap();
    assert_eq!(f.tick().await.requests, good);
    let args = ["deploy", "status"].map(String::from);
    let status = hgl_ai_deploy::command(f.hub("deploy"), &args).await;
    let set = &status.unwrap()["set"];
    assert_eq!(set["requests"], json!({"wait":"3d","closed":5}));
    assert!(set["settings_error"].is_string());
    settings(&f, "");
    let p = f.tick().await;
    assert_eq!(p.requests, hgl_ai_deploy::Requests::default());
    assert!(p.settings_error.is_none());
    running.stop().await.unwrap();
}

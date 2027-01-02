//! A request ends: with its roll, or in `closed` with the reason.
use super::*;
use hgl_ai_kit::{Ctx, Place, State, Unit};

const LONG_AGO: &str = "20200101T000000Z";

pub(super) async fn ask(f: &Fleet, body: Value) -> Reply {
    ask_by(f, "deploy", body).await
}

async fn ask_by(f: &Fleet, sender: &str, body: Value) -> Reply {
    let h = f.hub(sender);
    let until = h.clock().now() + chrono::Duration::seconds(30);
    let request = Draft::new("req.deploy.roll", body).id("ask");
    let answer = h.request(request, until).await.unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    Reply::of(&reply.body).unwrap().1
}

pub(super) async fn change(f: &Fleet, name: &str, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(name).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(name, d.value, d.revision).await.unwrap();
}

// As after a roll by request to builder@OLD.
pub(super) fn want_old(set: &mut Value) {
    let at = set["seq"].clone();
    set["wanted"]["builder"] = json!(OLD);
    set["places"]["wanted"]["builder"] = at.clone();
    set["places"]["rolls"]["builder"] = json!([OLD, at]);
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
async fn requests_that_end_together_leave_what_was_wanted_before_them() {
    let (f, running) = memory().await;
    f.seed().await;
    wait_for_old(&f).await;
    for next in ["0", "later"] {
        change(&f, SET, |set| {
            set["asks"][next] = json!({"unit":"builder","version":OLD,"since":LONG_AGO});
            set["asks"]["ask"]["since"] = json!(LONG_AGO);
        })
        .await;
        f.pin(&["builder", "deploy"]).await;
        let p = f.tick().await;
        assert!(p.asks.is_empty() && p.closed.len() == 2);
        assert_eq!(p.wanted["builder"], MAIN);
        change(&f, SET, |set| {
            set["closed"] = json!([]);
            want_old(set);
            set["asks"]["ask"] = json!({"unit":"builder","version":OLD,"set_at":set["seq"],
                "instead_of":MAIN,"since":LONG_AGO});
        })
        .await;
    }
    running.stop().await.unwrap();
}

// The unit wants OLD, and a request for MAIN has an order.
async fn order_main(f: &Fleet) -> Plan {
    order_main_by(f, "deploy").await
}

async fn order_main_by(f: &Fleet, sender: &str) -> Plan {
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    change(f, SET, want_old).await;
    f.pin(&["deploy"]).await;
    let reply = ask_by(f, sender, json!({"unit":"builder","version":MAIN})).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
    let p = f.tick().await;
    assert_eq!(p.asks["ask"].instead_of.as_deref(), Some(OLD));
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    p
}

// What the hub would refuse, or gives again, straight to a service on the same set.
async fn given(f: &Fleet, key: &Credential, sender: &str, id: &str) -> Reply {
    let m = Message {
        env: serde_json::from_value(json!({"id":id, "kind":"req.deploy.roll", "v":1,
            "time":"20261218T031000Z", "sender":sender, "until":"20261218T031500Z"}))
        .unwrap(),
        body: json!({"unit":"builder","version":MAIN}),
        place: Place::new("REQ", 1),
    };
    let ctx = Ctx {
        unit: "deploy".into(),
        hub: f.clients["deploy"].clone(),
    };
    let deploy = Deploy::new(f.opts(), key.keypair()).unwrap();
    deploy.request(&ctx, &m).await
}

#[tokio::test(start_paused = true)]
async fn the_owner_unit_rolls_a_unit() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = order_main_by(&f, "owner").await;
    assert_eq!(p.flight.as_ref().unwrap().request.as_deref(), Some("ask"));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.closed.is_empty(), "{:?}", p.closed);
    assert_eq!(p.wanted["builder"], MAIN);
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn console_and_slack_are_refused() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    for sender in ["console", "slack"] {
        let reply = given(&f, &key, sender, sender).await;
        assert_eq!(reply.state, State::Refused);
        assert_eq!(reply.reason.as_deref(), Some("unknown sender"));
    }
    assert!(f.tick().await.asks.is_empty());
    // The same request is good from the owner's unit.
    assert_eq!(given(&f, &key, "owner", "tap").await.state, State::Accepted);
    let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
    assert!(p.asks.contains_key("tap"));
    running.stop().await.unwrap();
}

/// An earlier service took it from the console or Slack. The set does not say from whom.
#[tokio::test(start_paused = true)]
async fn a_roll_under_way_for_the_console_or_slack_is_finished() {
    for sender in ["console", "slack"] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed().await;
        let order = order_main(&f).await.flight.unwrap().id().to_owned();
        running.stop().await.unwrap();
        let running = deploy(f.opts(), &key)
            .start(
                f.clients["deploy"].clone(),
                parse_stamp(BOOT).unwrap(),
                None,
            )
            .await
            .unwrap();
        // The hub gives it again, as its answer was lost. A new one is refused.
        assert_eq!(given(&f, &key, sender, "ask").await.state, State::Accepted);
        assert_eq!(given(&f, &key, sender, "new").await.state, State::Refused);
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().id(), order);
        assert_eq!(p.asks.len(), 1);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert!(p.asks.is_empty() && p.closed.is_empty(), "{:?}", p.closed);
        assert!(p.flight.is_none());
        assert_eq!(p.wanted["builder"], MAIN);
        assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
        running.stop().await.unwrap();
    }
}

pub(super) fn refusing() -> Fake {
    let mut local = Fake::new(false);
    local.refuse = true;
    local
}

#[tokio::test(start_paused = true)]
async fn a_request_cancelled_at_the_host_is_not_ordered_again() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = order_main(&f).await;
    f.apply(&p, &refusing()).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.flight.is_none());
    assert_eq!((p.closed[0].id.as_str(), p.closed.len()), ("ask", 1));
    assert_eq!(p.wanted["builder"], OLD);
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_request_is_kept_and_ordered_again() {
    for restart in [true, false] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = order_main(&f).await;
        if restart {
            overrides::stop_in_checking(&f, &p).await;
        } else {
            let path = f.dir.path().join(MAIN).join("builder/unit.toml");
            let text = std::fs::read(&path).unwrap();
            let mut local = Fake::new(false);
            local.remove_manifest = Some(path.clone());
            f.apply(&p, &local).await.unwrap();
            assert_eq!(*local.calls.lock().unwrap(), ["check"]);
            std::fs::write(&path, text).unwrap();
        }
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.closed.is_empty(), "{:?}", p.closed);
        assert_eq!(
            (p.asks["ask"].interrupted, &*p.wanted["builder"]),
            (1, MAIN)
        );
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().request.as_deref(), Some("ask"));
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert!(p.asks.is_empty() && p.closed.is_empty(), "{:?}", p.closed);
        assert_eq!(p.wanted["builder"], MAIN);
        assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_request_does_not_turn_back_the_host_that_it_moved() {
    let (mut f, running) = memory().await;
    f.seed().await;
    let other = f.report().await;
    let h = f.hub("deploy");
    h.doc_create("doc.deploy.host.other", other).await.unwrap();
    let p = order_main(&f).await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
    assert!(p.asks["ask"].adopted);
    f.opts.host = "other".into();
    f.apply(&p, &refusing()).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.closed.len() == 1);
    assert_eq!(p.wanted["builder"], MAIN);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_signed_order_leaves_its_reason() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    let signed = request_signed_roll(&f, &key, "builder", BUILD).await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().id(), signed.order.id);
    f.apply(&p, &refusing()).await.unwrap();
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.flight.is_none());
    assert_eq!(p.closed[0].id, signed.order.id);
    assert_eq!(Some(&p.closed[0].reason), p.blocked.as_ref());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_roll_that_ended_well_after_its_wait_is_no_failure() {
    for forced in [false, true] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = if forced {
            f.pin(&["builder", "deploy"]).await;
            f.tick().await;
            override_builder(&f, MAIN).await.unwrap();
            f.tick().await
        } else {
            order_main(&f).await
        };
        let id = p.flight.as_ref().unwrap().request.clone().unwrap();
        // The host took longer than the whole wait.
        change(&f, SET, |set| set["asks"][&id]["since"] = json!(LONG_AGO)).await;
        let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert!(p.asks.is_empty() && p.closed.is_empty(), "{:?}", p.closed);
        assert_eq!(p.wanted["builder"], MAIN);
        running.stop().await.unwrap();
    }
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
    let text = format!("[deploy]\nhost = 'demo'\n{text}");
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
        ("[deploy.requests]\nclosed = -1\n", "a value out of range"),
        ("[deploy.requests]\nwiat = \"1h\"\n", "unknown key `wiat`"),
        ("[deploy", "cannot parse at line 3, column "),
    ] {
        settings(&f, bad);
        let p = f.tick().await;
        assert_eq!(p.requests, good, "{bad}");
        let error = p.settings_error.unwrap();
        assert!(error.contains(why) && !error.contains('\n'), "{error}");
    }
    let path = f.dir.path().join("host.toml");
    // Cut short during a rewrite in place, and no table at all.
    for (bad, why) in [
        ("", "missing key `host`"),
        ("[deploy]\n", "missing key `host`"),
        ("deploy = 1\n", "[deploy] is not a table"),
    ] {
        std::fs::write(&path, bad).unwrap();
        let p = f.tick().await;
        assert_eq!(p.requests, good, "{bad}");
        let error = p.settings_error.unwrap();
        assert!(
            error.contains(why) && !error.contains("host.toml"),
            "{error}"
        );
    }
    std::fs::remove_file(path).unwrap();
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

#[tokio::test(start_paused = true)]
async fn a_waiting_request_does_not_turn_back_what_another_one_rolled() {
    // The other host has no order yet, or there is no other host.
    for other in [false, true] {
        let (f, running) = memory().await;
        f.seed().await;
        if other {
            let mut report = f.report().await;
            report["units"].as_object_mut().unwrap().remove("deploy");
            let h = f.hub("deploy");
            h.doc_create("doc.deploy.host.other", report).await.unwrap();
        }
        // "ask" changed the target. "a" sorts before it and gives the order.
        order_main(&f).await;
        change(&f, SET, |set| {
            set["asks"]["a"] = json!({"unit":"builder","version":MAIN,"since":LONG_AGO});
            set["flight"]["request"] = json!("a");
            set["asks"]["ask"]["since"] = json!(LONG_AGO);
        })
        .await;
        // Saved as the service saves it, so the record of the host names "a" too.
        let (p, revision) = Plan::load(f.hub("deploy")).await.unwrap();
        p.save(f.hub("deploy"), revision).await.unwrap();
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert!(p.closed.is_empty(), "{:?}", p.closed);
        assert_eq!(p.wanted["builder"], MAIN);
        assert_eq!(p.asks.len(), if other { 2 } else { 0 });
        if other {
            assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
            change(&f, SET, |set| {
                set["flight"] = Value::Null;
                for id in ["a", "ask"] {
                    set["asks"][id]["since"] = json!(LONG_AGO);
                }
            })
            .await;
            f.pin(&["builder", "deploy"]).await;
            let p = f.tick().await;
            assert_eq!(p.closed.len(), 2);
            assert_eq!(p.wanted["builder"], MAIN);
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_landing_during_the_wait_is_wanted_once_the_request_ends() {
    const NEXT: &str = "3333333333333333333333333333333333333333";
    // It comes before the request ends, after that, or not at all. It landed
    // before the request took effect, or after that and is then wanted at once.
    for (before_end, before_roll) in [(true, true), (false, true), (true, false), (false, false)] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = wait_for_old(&f).await;
        let places = json!(p.places);
        let roll = places["wanted"]["builder"].as_u64().unwrap();
        let landed = places["landings"]["builder"][MAIN].as_u64().unwrap();
        let at = if before_roll { landed + 1 } else { roll + 1 };
        let land = async || {
            let (mut p, rev) = Plan::load(f.hub("deploy")).await.unwrap();
            let late = replay::Stream::new().land(at, NEXT, &["builder"]);
            p.ingest(&late, "hgl-ai");
            p.save(f.hub("deploy"), rev).await.unwrap();
        };
        f.pin(&["builder", "deploy"]).await;
        if before_end {
            land().await;
        }
        change(&f, SET, |set| set["asks"]["ask"]["since"] = json!(LONG_AGO)).await;
        let p = f.tick().await;
        assert_eq!(p.closed.len(), 1);
        if !before_end {
            assert_eq!(p.wanted["builder"], MAIN);
            land().await;
        }
        let wanted = f.tick().await.wanted["builder"].clone();
        assert_eq!(wanted, NEXT, "{before_end} {before_roll}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_rollback_queued_behind_an_order_for_its_version_still_sets_the_target() {
    let key = Credential::generate("signer").unwrap();
    for forced in [false, true] {
        let (f, running) = signed_memory(&key).await;
        f.seed().await;
        f.pin(&["builder", "deploy"]).await;
        f.tick().await;
        change(&f, SET, want_old).await;
        if forced {
            override_builder(&f, MAIN).await.unwrap();
        } else {
            request_signed_roll(&f, &key, "builder", BUILD).await;
        }
        f.pin(&["deploy"]).await;
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().version, MAIN);
        let reply = ask(&f, json!({"unit":"builder","version":MAIN})).await;
        assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert_eq!(p.wanted["builder"], MAIN, "forced {forced}");
        assert!(p.asks.is_empty() && p.closed.is_empty() && p.flight.is_none());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_for_a_target_in_doubt_takes_effect() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    let landed = json!(f.tick().await.places)["wanted"]["builder"].clone();
    let landed = landed.as_u64().unwrap();
    // A later landing was dropped before events were given again.
    change(&f, SET, |set| {
        set["fences"]["landings"]["builder"] = json!([[landed + 1, landed + 1]]);
    })
    .await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.stalled["builder"].contains("roll it by request"));
    ask(&f, json!({"unit":"builder","version":MAIN})).await;
    let p = f.tick().await;
    assert_eq!(p.wanted["builder"], MAIN);
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_landing_during_an_order_stays_wanted_once_the_order_is_done() {
    const NEXT: &str = "3333333333333333333333333333333333333333";
    let (f, running) = memory().await;
    f.seed().await;
    let p = order_main(&f).await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    // Before deploy reads the host's answer.
    let (mut set, rev) = Plan::load(f.hub("deploy")).await.unwrap();
    let next = replay::Stream::new().land(set.seq + 1, NEXT, &["builder"]);
    set.ingest(&next, "hgl-ai");
    set.save(f.hub("deploy"), rev).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.closed.is_empty(), "{:?}", p.closed);
    assert_eq!(p.wanted["builder"], NEXT);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_whose_last_host_is_retired_ends_with_the_reason() {
    // With the build there already, it is done and leaves nothing.
    for (retired, listed) in [(true, 1), (false, 0)] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        f.pin(&["builder"]).await;
        f.tick().await;
        override_builder(&f, MAIN).await.unwrap();
        change(&f, HOST, |host| {
            let units = host["units"].as_object_mut().unwrap();
            if retired {
                units.remove("builder");
            } else {
                units["builder"]["installed"] = json!(MAIN);
                units["builder"]["build"] = json!(BUILD);
            }
        })
        .await;
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.asks.is_empty());
        assert_eq!(p.closed.len(), listed);
        if retired {
            assert_eq!(p.closed[0].reason, "no host runs builder");
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_a_later_landing_replaces_ends_with_the_reason() {
    const NEXT: &str = "3333333333333333333333333333333333333333";
    let (f, running) = memory().await;
    f.seed().await;
    wait_for_old(&f).await;
    let (mut set, rev) = Plan::load(f.hub("deploy")).await.unwrap();
    let next = replay::Stream::new().land(set.seq + 1, NEXT, &["builder"]);
    set.ingest(&next, "hgl-ai");
    set.save(f.hub("deploy"), rev).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.closed.len() == 1);
    let reason = &p.closed[0].reason;
    assert!(reason.contains(&format!("{NEXT} landed")), "{reason}");
    assert_eq!(p.wanted["builder"], NEXT);
    running.stop().await.unwrap();
}

async fn ask_as(f: &Fleet, id: &str, unit: &str) {
    let h = f.hub("deploy");
    let until = h.clock().now() + chrono::Duration::seconds(30);
    let request = Draft::new("req.deploy.roll", json!({"unit":unit,"version":MAIN})).id(id);
    let answer = h.request(request, until).await.unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    let reply = Reply::of(&reply.body).unwrap().1;
    assert_eq!(reply.state, State::Accepted, "{:?}", reply.reason);
}

// It sorts before every other request, one with a new ID too.
const HELD: &str = "0";

fn held(p: &Plan) {
    assert!(p.asks[HELD].set_at.is_some());
    assert_eq!(p.waiting[RUN], RUN);
    let why = &p.stalled["builder"];
    assert!(why.contains("waiting for fresh proof"), "{why}");
}

// HELD wants builder@MAIN, whose tests were replaced and are not run again. The fleet
// wants deploy@OLD, so only a request rolls deploy.
async fn hold_builder(f: &Fleet) {
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    change(f, SET, |set| {
        let at = set["seq"].clone();
        set["wanted"]["deploy"] = json!(OLD);
        set["places"]["wanted"]["deploy"] = at.clone();
        set["places"]["rolls"]["deploy"] = json!([OLD, at]);
    })
    .await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert_eq!(f.tick().await.retries[RUN], "tester");
    ask_as(f, HELD, "builder").await;
    let refused = Reply::refused("run is still in force");
    let (p, _) = tokio::join!(f.tick(), f.reply("tester", "req.tester.again", refused));
    assert!(p.flight.is_none(), "{:?}", p.flight);
    f.pin(&[]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none(), "{:?}", p.flight);
    held(&p);
}

#[tokio::test(start_paused = true)]
async fn a_held_request_lets_a_later_one_for_another_unit_go() {
    for signed in [false, true] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        hold_builder(&f).await;
        let later = if signed {
            let order = request_signed_roll(&f, &key, "deploy", DEPLOY_BUILD).await;
            order.order.id
        } else {
            // The way back to MAIN from OLD, which is installed.
            change(&f, HOST, |host| {
                host["units"]["deploy"]["prior"] = json!(MAIN);
            })
            .await;
            let args = ["deploy", "rollback", "deploy"].map(String::from);
            let hub = f.hub("deploy");
            hgl_ai_deploy::command(hub, &args).await.unwrap();
            let (set, _) = Plan::load(hub).await.unwrap();
            let mut others = set.asks.iter().filter(|(id, _)| *id != HELD);
            let (id, roll) = others.next().expect("the rollback");
            assert_eq!(roll.prior.as_deref(), Some(OLD));
            assert_eq!(roll.version, MAIN);
            id.clone()
        };
        assert!(later.as_str() > HELD);
        let p = f.tick().await;
        let flight = p.flight.as_ref().expect("an order");
        assert_eq!(flight.request.as_ref(), Some(&later));
        assert_eq!(flight.op().build, DEPLOY_BUILD);
        held(&p);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert_eq!(p.asks.keys().collect::<Vec<_>>(), [HELD]);
        assert!(p.flight.is_none() && p.closed.is_empty(), "{:?}", p.closed);
        held(&p);
        let args = ["deploy", "status"].map(String::from);
        let status = hgl_ai_deploy::command(f.hub("deploy"), &args).await;
        let set = &status.unwrap()["set"];
        assert_eq!(set["asks"][HELD]["unit"], "builder");
        assert_eq!(set["waiting"][RUN], RUN);
        assert_eq!(set["stalled"]["builder"], p.stalled["builder"]);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_newer_landing_of_a_held_unit_rolls_and_ends_the_request() {
    let (f, running) = memory().await;
    hold_builder(&f).await;
    // The new tests are copied from these.
    let h = f.hub("tester");
    let key = format!("doc.tester.run.{RUN}");
    let mut run = h.doc_get(&key).await.unwrap().unwrap();
    run.value.as_object_mut().unwrap().remove("replaced");
    h.doc_update(&key, run.value, run.revision).await.unwrap();
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    limits::land_next(&f, "builder", build, run).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().expect("an order").op().build, build);
    assert!(p.asks.is_empty() && p.closed.len() == 1);
    assert_eq!(p.closed[0].id, HELD);
    let reason = &p.closed[0].reason;
    assert!(reason.contains("landed or was asked for later"), "{reason}");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.wanted["builder"], p.main_versions["builder"]);
    assert_eq!(f.report().await["units"]["builder"]["build"], build);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_landing_before_a_request_takes_effect_ends_it() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder"]).await;
    let first = f.tick().await;
    assert_eq!(first.flight.as_ref().unwrap().op().unit, "deploy");
    // builder@MAIN waits behind the order of deploy, and the next one lands.
    ask_as(&f, "ask", "builder").await;
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    limits::land_next(&f, "builder", build, run).await;
    f.pin(&[]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().id(), first.flight.unwrap().id());
    assert!(p.asks["ask"].set_at.is_none());
    let next = p.wanted["builder"].clone();
    assert_ne!(next, MAIN);

    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.wanted["builder"], next);
    assert_eq!(p.flight.as_ref().expect("an order").op().build, build);
    assert!(p.asks.is_empty() && p.closed.len() == 1);
    let reason = &p.closed[0].reason;
    assert_eq!(*reason, format!("{next} landed later"));
    running.stop().await.unwrap();
}

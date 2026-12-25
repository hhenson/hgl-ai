//! A unit whose order ends before the install lets the others go first, and
//! what an override or a signed order rolled stays.
use super::*;
use requests::{ask, change, refusing, want_old};

const NEXT: &str = "3333333333333333333333333333333333333333";
const OTHER: &str = "doc.deploy.host.other";

fn unit(p: &Plan) -> Option<&str> {
    p.flight.as_ref().map(|f| f.op().unit.as_str())
}

// The order of the builder is cancelled, and nothing else happens.
async fn cancel(f: &Fleet, p: &Plan) -> Plan {
    assert_eq!(unit(p), Some("builder"));
    f.apply(p, &refusing()).await.unwrap();
    let p = f.tick().await;
    assert_eq!(unit(&p), None);
    let why = "cancelled on demo: check refused";
    assert_eq!(p.stalled["builder"], why);
    p
}

#[tokio::test(start_paused = true)]
async fn a_unit_that_is_cancelled_each_time_lets_the_others_roll() {
    for request in [false, true] {
        let (f, running) = memory().await;
        f.seed().await;
        cancel(&f, &f.tick().await).await;
        if request {
            let reply = ask(&f, json!({"unit":"deploy","version":MAIN})).await;
            assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
        }
        let p = f.tick().await;
        assert_eq!(unit(&p), Some("deploy"));
        assert!(p.stalled["builder"].starts_with("cancelled on demo"));
        f.apply(&p, &Fake::new(false)).await.unwrap();
        // Its turn comes again, and a roll ends the matter.
        let p = f.tick().await;
        assert!(p.asks.is_empty());
        cancel(&f, &p).await;
        let p = f.tick().await;
        assert_eq!(unit(&p), Some("builder"));
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.cancelled.is_empty() && p.stalled.is_empty());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn units_that_are_all_cancelled_take_turns() {
    let (f, running) = memory().await;
    f.seed().await;
    let mut p = f.tick().await;
    for turn in ["builder", "deploy", "builder", "deploy"] {
        assert_eq!(unit(&p), Some(turn));
        f.apply(&p, &refusing()).await.unwrap();
        assert!(f.tick().await.flight.is_none());
        p = f.tick().await;
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_partial_roll_that_is_cancelled_on_the_next_host_lets_the_others_roll() {
    let (f, running) = memory().await;
    f.seed().await;
    let mut other = f.report().await;
    other["units"]["builder"]["installed"] = json!(MAIN);
    other["units"]["builder"]["build"] = json!(BUILD);
    other["units"].as_object_mut().unwrap().remove("deploy");
    f.hub("deploy").doc_create(OTHER, other).await.unwrap();
    cancel(&f, &f.tick().await).await;
    assert_eq!(unit(&f.tick().await), Some("deploy"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_new_build_of_a_cancelled_unit_does_not_wait_for_the_others() {
    let (f, running) = memory().await;
    f.seed().await;
    cancel(&f, &f.tick().await).await;
    let (artifact, run) = fresh_pair(&f).await;
    f.result(artifact).await;
    f.result(run).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, FRESH_BUILD);
    assert!(!p.stalled.contains_key("builder"));
    running.stop().await.unwrap();
}

// The builder wants OLD, and an override or a signed order names MAIN.
async fn against_the_target(forced: bool, other: bool) -> (Fleet, hgl_ai_kit::Running) {
    let key = Credential::generate("signer").unwrap();
    against_the_target_by(&key, forced, other).await
}

pub(super) async fn against_the_target_by(
    key: &Credential,
    forced: bool,
    other: bool,
) -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = signed_memory(key).await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    if other {
        let mut host = f.report().await;
        host["units"].as_object_mut().unwrap().remove("deploy");
        f.hub("deploy").doc_create(OTHER, host).await.unwrap();
    }
    f.tick().await;
    change(&f, SET, want_old).await;
    if forced {
        override_builder(&f, MAIN).await.unwrap();
    } else {
        request_signed_roll(&f, key, "builder", BUILD).await;
        if !other {
            f.pin(&["deploy"]).await;
        }
    }
    (f, running)
}

#[tokio::test(start_paused = true)]
async fn a_roll_to_another_version_than_the_wanted_one_stays() {
    for (forced, other) in [(true, false), (true, true), (false, false)] {
        for landed in [false, true] {
            let (f, running) = against_the_target(forced, other).await;
            let p = f.tick().await;
            assert_eq!(p.flight.as_ref().unwrap().op().version, MAIN);
            if landed {
                let (mut set, rev) = Plan::load(f.hub("deploy")).await.unwrap();
                let next = replay::Stream::new().land(set.seq + 1, NEXT, &["builder"]);
                set.ingest(&next, "hgl-ai");
                set.save(f.hub("deploy"), rev).await.unwrap();
            }
            f.apply(&p, &Fake::new(false)).await.unwrap();
            let p = f.tick().await;
            let wanted = if landed { NEXT } else { MAIN };
            assert_eq!(p.wanted["builder"], wanted, "{forced} {other} {landed}");
            assert_eq!(p.asks.len(), usize::from(other));
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_signed_order_against_the_target_of_other_hosts_needs_a_pin() {
    for pinned in [false, true] {
        let (f, running) = against_the_target(false, true).await;
        let version = if pinned { MAIN } else { OLD };
        let rules = f.hub("rules");
        let mut d = rules.doc_get(RULES).await.unwrap().unwrap();
        d.value["pins"]["builder"]["version"] = json!(version);
        rules.doc_update(RULES, d.value, d.revision).await.unwrap();
        let p = f.tick().await;
        if pinned {
            assert_eq!(p.flight.as_ref().unwrap().op().version, MAIN);
            f.apply(&p, &Fake::new(false)).await.unwrap();
            let p = f.tick().await;
            assert!(p.asks.is_empty() && p.closed.is_empty() && p.flight.is_none());
        } else {
            assert!(p.flight.is_none() && p.asks.is_empty());
            let why = format!("pin builder at {MAIN} first");
            assert!(p.closed[0].reason.contains(&why), "{:?}", p.closed);
        }
        assert_eq!(p.wanted["builder"], OLD);
        running.stop().await.unwrap();
    }
}

//! A transferred assign must enter the destination's existing tree (hgl-ai#1639).

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use hgl_ai_gh::forge::forgejo::ForgejoForge;
use hgl_ai_gh::forge::http::{Boxed, Reply, Request, Transport};
use hgl_ai_gh::forge::{ResolvedRepo, RoleCredential};
use hgl_ai_gh::sequence::{Outcome, TaskSequence, key};
use hgl_ai_install::{
    nats::{Auth, render_conf},
    users::{Registry, Role as HubRole},
};
use hgl_ai_proto::utc_now_stamp;
use serde_json::json;

use super::*;

struct Parent;

impl Transport for Parent {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_gh::Result<Reply>> {
        Box::pin(async move {
            if request.url.ends_with("/repos/example/demo/pulls/41") {
                return Ok(Reply::new(200, json!({
                    "number":41,"state":"closed","merged":true,"merge_commit_sha":"2".repeat(40),
                    "draft":false,"mergeable":true,
                    "head":{"ref":"codex/q7-item-41","sha":"1".repeat(40),"repo":{"full_name":"example/demo"}},
                    "base":{"ref":"main","repo":{"full_name":"example/demo"}}
                }).to_string()));
            }
            if request.url.ends_with("/labels") {
                return Ok(Reply::new(200, "[]"));
            }
            assert!(
                request.url.ends_with("/repos/example/demo/issues/7"),
                "{}",
                request.url
            );
            Ok(Reply::new(
                200,
                r#"{"number":7,"state":"open","labels":[]}"#,
            ))
        })
    }
}

#[test]
fn a_transferred_assign_runs_once_in_the_existing_tree() {
    let d = Scratch::new("sequence-transfer");
    let mut users = Registry::default();
    let admin = users.issue("admin", HubRole::Admin, false).unwrap();
    let seat_cred = users.issue("host", HubRole::Seat, false).unwrap();
    let store = d.0.join("store");
    std::fs::create_dir_all(&store).unwrap();
    let conf = render_conf("127.0.0.1", 0, &store, &Auth::Users(&users));
    let hub = Hub::start_conf(&d.0, conf, String::new()).unwrap();
    remote(&git(&d.0), &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, seat_cred).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (dir, cfg) = seat_host(
        &d.0,
        &hub,
        &token,
        "test-host",
        r#"
        if [ -f "$CODEX_HOME/started" ]; then
            while [ ! -e "$CODEX_HOME/release" ]; do sleep 0.1; done
        fi
        touch "$CODEX_HOME/started"
    "#,
    );
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt
        .block_on(hgl_ai_bus::Bus::connect_with(
            &hub.url,
            hgl_ai_bus::parse_credential(&admin).unwrap(),
        ))
        .unwrap();
    rt.block_on(bus.provision()).unwrap();
    rt.block_on(bus.state_put(
        hgl_ai_proto::usage_dispatch::KEY,
        r#"{"guards":{},"reservations":[]}"#,
    ))
    .unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 7,
    };
    let seat = Seat::new("w1").unwrap();
    let sender = Seat::new("claude").unwrap();
    let mut initial = Note::new(sender.clone(), seat.clone(), Kind::Assign, "Take demo#7");
    initial.repo = Some(task.repo.clone());
    initial.issue = task.issue;
    let first = rt.block_on(bus.send(&initial)).unwrap().seq;
    let bridge = start_bridge(&d.0, &dir, &cfg);
    until(
        "the destination holds the task and is idle",
        60,
        &log,
        || {
            turn_ended_with(&log(), "w1", first)
                && rt
                    .block_on(bus.dispatch_hosts(chrono::Utc::now()))
                    .unwrap()
                    .iter()
                    .flat_map(|host| &host.seats)
                    .any(|entry| entry.seat == seat && entry.turn.is_none())
        },
    );

    // The actual seat account registered the exact buffered handoff
    // before the turn could start, independently of checkout publication.
    let delivery = hgl_ai_bus::DeliveryStamp {
        stream_created: rt.block_on(bus.notes_created()).unwrap(),
        seq: first,
    };
    assert!(
        rt.block_on(bus.buffered_handoff(&seat, &task, delivery))
            .unwrap()
    );
    let credential = d.0.join("forge.token");
    std::fs::write(&credential, "fixture").unwrap();
    std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
    let forge = ForgejoForge::with_transport(
        Arc::new(Parent),
        ResolvedRepo::new(
            "demo",
            hgl_ai_config::ForgeProvider::Forgejo,
            "example",
            "https://example.invalid",
            "https://example.invalid/api/v1",
            "",
        ),
        RoleCredential {
            token_file: Some(credential),
            ..Default::default()
        },
    )
    .unwrap();
    let settings = hgl_ai_gh::Settings::from_config(&Config::load(&cfg).unwrap()).unwrap();
    let sequence = TaskSequence {
        bus: &bus,
        forge: &forge,
        task: &task,
        full_repo: "example/demo",
        target_branch: "main",
        branch_prefix: "codex/",
    };
    let mut plan = json!({
        "seat":"w2","priority":{"level":"priority","source":"fixture"},
        "items":[{"id":"A","instructions":"First"},{"id":"B","instructions":"Second"}]
    });
    let record = json!({
        "version":1,"task":task,"plan":plan,"responder":true,
        "completed":[{"binding":{"pr":41,"head":"1".repeat(40)},"merge":"2".repeat(40),
                      "target_branch":"main","acknowledged_at":utc_now_stamp()}],
        "intent":{"item":"B","generation":1,"recipient":"w2","sender":sender,
                  "start":"assign","message_id":"sequence-start/fixture/g1/B/w2",
                  "claimed_at":utc_now_stamp(),"hub_claim":true,"by":"coord","delivery":{"state":"claimed"}}
    });
    let rev = rt
        .block_on(bus.state_create(&key(&task), &record.to_string()))
        .unwrap();
    plan["seat"] = json!("w1");
    rt.block_on(sequence.register(rev, serde_json::from_value(plan).unwrap()))
        .unwrap();
    let pass = || {
        rt.block_on(sequence.respond(&settings, chrono::Utc::now, &sender, "coord", false))
            .unwrap()
    };
    let published = pass();
    let Outcome::Queued { seq, .. } = published else {
        panic!("expected a queued start: {published:?}")
    };
    until(
        "the bridge admits the transferred start",
        60,
        &log,
        || matches!(pass(), Outcome::Admitted { seq: seen, .. } if seen == seq),
    );
    std::fs::write(codex_home(&dir).join("release"), "").unwrap();
    until("the successor turn completes", 60, &log, || {
        turn_ended_with(&log(), "w1", seq)
    });
    stop_bridge(bridge, &log);
    // With no live turn, the registered tree still identifies the actual
    // message taken into the turn, even for a note in an existing tree.
    let entry = rt.block_on(bus.state_get(&key(&task))).unwrap().unwrap();
    let saved: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
    let registered = rt
        .block_on(bus.trees())
        .unwrap()
        .into_iter()
        .find(|tree| tree.task == task && tree.seat == seat && !tree.review)
        .unwrap();
    let admitted = registered.sequence_start.unwrap();
    assert_eq!(admitted.ordinal, 1);
    assert_eq!(admitted.seq, seq);
    assert_eq!(saved["intent"]["message_id"], admitted.message_id);
    let calls = std::fs::read_to_string(codex_home(&dir).join("calls")).unwrap();
    let tree = dir.join("work/w1/demo-7/src");
    assert_eq!(
        calls.lines().map(Path::new).collect::<Vec<_>>(),
        [tree.as_path(), tree.as_path()]
    );
}

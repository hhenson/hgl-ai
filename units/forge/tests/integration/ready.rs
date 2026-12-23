//! The installed binary consumes a bridge Ready on the actual hub.
use super::*;
use hgl_ai_kit::{About, Draft, Seat};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn routes(
    router: Router,
    unavailable: Arc<AtomicBool>,
    labels: tokio::sync::mpsc::UnboundedSender<Value>,
) -> Router {
    let pulls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let list = pulls.clone();
    let created = pulls.clone();
    let by_branch = pulls.clone();
    let rate_limited = Arc::new(AtomicBool::new(true));
    let comments = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (posted, one) = (comments.clone(), comments.clone());
    router
        .route("/api/v1/repos/owner/demo/issues/99/comments", get(move || async move {
            let rows=comments.lock().unwrap();
            ([("x-total-count",rows.len().to_string())],json!(*rows).to_string())
        }).post(move |body: String| async move {
            let input: Value=serde_json::from_str(&body).unwrap();
            let row=json!({"id":5,"body":input["body"],"user":{"id":7},"created_at":"2026-12-18T17:00:00Z"});
            let mut rows=posted.lock().unwrap();
            assert!(rows.is_empty(),"a restart made the comment a second time");
            rows.push(row.clone());
            (axum::http::StatusCode::CREATED,row.to_string())
        }))
        .route("/api/v1/repos/owner/demo/issues/comments/5", get(move || async move {
            one.lock().unwrap()[0].to_string()
        }))
        .route("/api/v1/user",get(||async {r#"{"id":7}"#}))
        .route("/api/v1/repos/owner/demo/issues/41/timeline", get(|| async { ([("x-total-count","0")],"[]") }))
        .route("/api/v1/users/owner", get(|| async { r#"{"id":8,"login":"owner"}"# }))
        .route("/api/v1/repos/owner/demo/issues/41/comments", get(|| async {
            ([("x-total-count","0")],"[]")
        }))
        .route("/api/v1/repos/owner/demo/issues/{number}/labels", get(|axum::extract::Path(number): axum::extract::Path<u64>|async move{
            let names=if number==99 {json!([{"id":1,"name":"ready"},{"id":2,"name":"risk:sensitive"}])} else {json!([])};
            names.to_string()
        }).post(move |axum::extract::Path(number): axum::extract::Path<u64>, body: String| async move {
            assert_eq!(number, 41);
            let input: Value = serde_json::from_str(&body).unwrap();
            let now = json!([{"id":3,"name":input["labels"][0]}]);
            labels.send(input).unwrap();
            now.to_string()
        }))
        .route("/api/v1/repos/owner/demo/issues/99/timeline", get(|| async {
            let row=|id:u64,body:&str,label:&str,user:Value|json!({"id":id,"type":"label","body":body,
                "label":{"name":label},"user":user,"created_at":"2026-12-18T17:00:00Z"});
            let other=json!({"id":21,"login":"seat"});
            ([("x-total-count","4")],json!([row(1,"1","ready",other.clone()),row(2,"1","risk:sensitive",other.clone()),
                row(3,"1","risk-high",other),row(4,"","risk-high",json!({"id":8,"login":"Owner"}))]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/activities/feeds", get(|| async {
            ([("x-total-count","2")],json!([
                {"id":12,"op_type":"create_pull_request","act_user_id":7,"content":"[\"41\",\"Task #99\"]"},
                {"id":11,"op_type":"commit_repo","ref_name":"refs/heads/work/99",
                    "content":json!({"HeadCommit":{"Sha1":HEAD}}).to_string()}
            ]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/git/refs/heads/{*branch}", get(|axum::extract::Path(branch): axum::extract::Path<String>|async move{
            let sha=if branch=="main"{MAIN}else{HEAD};
            json!([{"ref":format!("refs/heads/{branch}"),"object":{"type":"commit","sha":sha}}]).to_string()
        }))
        .route("/api/v1/repos/owner/demo/commits",get(move ||async move{
            let status=if unavailable.load(Ordering::SeqCst) {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {axum::http::StatusCode::OK};
            (status,[("x-total-count","1")],json!([{"sha":HEAD,"parents":[{"sha":MAIN}]}]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/git/trees/{sha}",get(|axum::extract::Path(sha): axum::extract::Path<String>|async move{
            let entries=if sha==HEAD {vec![json!({"path":"units/demo/source","type":"blob","mode":"100644","sha":MAIN})]} else {vec![]};
            json!({"page":1,"total_count":entries.len(),"tree":entries,"sha":sha}).to_string()
        }))
        .route("/api/v1/repos/owner/demo/pulls",get(move ||async move{
            let rows=list.lock().unwrap();
            ([("x-total-count",rows.len().to_string())],json!(*rows).to_string())
        }).post(move |body:String|async move{
            // The deferred Ready must recover from a rejected create on the live hub.
            if rate_limited.swap(false, Ordering::SeqCst) {
                return (axum::http::StatusCode::TOO_MANY_REQUESTS, String::new());
            }
            let input:Value=serde_json::from_str(&body).unwrap();
            let repo=json!({"full_name":"owner/demo"});
            let pr=json!({"number":41,"state":"open","merged":false,"draft":false,"user":{"id":7},"title":input["title"],
                "body":input["body"],"updated_at":"2026-12-18T17:00:00Z","labels":[],
                "head":{"repo":repo,"ref":input["head"],"sha":HEAD},
                "base":{"repo":repo,"ref":input["base"],"sha":MAIN}});
            let mut rows=created.lock().unwrap();
            assert!(rows.is_empty(),"a restart tried to create a second PR");
            rows.push(pr.clone());
            (axum::http::StatusCode::CREATED,pr.to_string())
        }))
        .route("/api/v1/repos/owner/demo/commits/{head}/status", get(|axum::extract::Path(head): axum::extract::Path<String>|async move{
            ([("x-total-count","1")],json!({"sha":head,"statuses":[{"context":"ci","status":"success"}]}).to_string())
        }))
        .route("/api/v1/repos/owner/demo/pulls/41/reviews", get(|| async {
            ([("x-total-count","1")],json!([{"id":10,"comments_count":1,"commit_id":HEAD,"state":"APPROVED",
                "dismissed":false,"user":{"id":8,"login":"owner"}}]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/pulls/41/reviews/10/comments", get(|| async {
            json!([{"id":90,"path":"lib.rs","position":1,"original_position":0,
                "user":{"login":"reviewer"},"resolver":{"login":"other"},"body":"fix this"}]).to_string()
        }))
        .route("/api/v1/repos/owner/demo/pulls/main/work/99",get(move ||async move{
            let rows=by_branch.lock().unwrap();
            match rows.first() {
                Some(pull)=>(axum::http::StatusCode::OK,pull.to_string()),
                None=>(axum::http::StatusCode::NOT_FOUND,String::new()),
            }
        }))
        .route("/api/v1/repos/owner/demo/pulls/41",get(move ||async move{
            pulls.lock().unwrap()[0].to_string()
        }))
}

fn ready() -> Draft {
    Draft::new(
        "evt.roles.ready",
        json!({"branch":"work/99","text":"Ready"}),
    )
    .about(About {
        repo: Some("demo".into()),
        issue: Some(99),
        head: Some(HEAD.into()),
        ..Default::default()
    })
    .from_parts(worker(), "implementor")
}

fn worker() -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue: 99,
    }
}

/// The bridge's record of the worker, as it is before the first turn.
pub(super) async fn bind(bridge: &dyn Hub) {
    let key = format!("doc.bridge.seat.{}", worker().key().unwrap());
    let doc = json!({"seat":worker(),"repo":"demo","issue":99,
        "bindings":[{"number":1,"host":"host-a"}]});
    bridge.doc_create(&key, doc).await.unwrap();
}

pub(super) async fn observe(bridge: &dyn Hub, events: &mut Deliveries) {
    bridge.publish(ready()).await.unwrap();
    snapshot(events).await;
    is_read(&next(events, "pr").await);
}

async fn snapshot(events: &mut Deliveries) {
    let threads = next(events, "review").await;
    let about = threads.env.about.unwrap();
    assert_eq!((about.pr, about.head.as_deref()), (Some(41), Some(HEAD)));
    assert_eq!(threads.body, json!({"kind":"review-threads","blocking":1}));
    let open = next(events, "pr").await;
    let about = open.env.about.unwrap();
    assert_eq!(
        (about.issue, about.pr, about.head.as_deref()),
        (Some(99), Some(41), Some(HEAD))
    );
    assert_eq!(open.body["kind"], "pull-request-opened");
    assert_eq!(open.body["files"], json!(["units/demo/source"]));
    assert_eq!(open.body["whole"], true);
    assert_eq!(
        next(events, "pr").await.body["kind"],
        "pull-request-labelled"
    );
}

fn is_read(m: &Message) {
    let about = m.env.about.as_ref().unwrap();
    assert_eq!(
        (about.issue, about.pr, about.head.as_deref()),
        (Some(99), Some(41), Some(HEAD))
    );
    assert_eq!(
        m.body,
        json!({"kind":"pull-request-read","draft":false,"bot":"none","unresolved":1,
            "checks":"pass","counts":{"passed":1,"total":1}})
    );
}

pub(super) async fn approval(client: &reqwest::Client, url: &str, events: &mut Deliveries) {
    let hook = json!({"repository":{"full_name":"owner/demo"},"action":"reviewed",
        "pull_request":{"number":41},"sender":{"id":8,"login":"reviewer"},
        "review":{"type":"pull_request_review_approved","id":10,"commit_id":HEAD}});
    for _ in 0..2 {
        assert_eq!(
            post(client, url, "pull_request_approved", hook.clone(), true).await,
            204
        );
    }
    let review = next(events, "review").await;
    assert_eq!(review.env.about.unwrap().head.as_deref(), Some(HEAD));
    assert_eq!(review.body["review"], 10);
    assert_eq!(review.body["blocking"], 1);
}

// The retained document on the live hub, as its readers and askers see it.
pub(super) async fn risk(lander: &dyn Hub, first: bool) {
    let ask = async |id: &str| {
        let request = Draft::new("req.forge.refresh-risk", json!({"visit":{"by":"opened"}}))
            .about(About {
                repo: Some("demo".into()),
                pr: Some(41),
                head: Some(HEAD.into()),
                ..Default::default()
            })
            .id(id);
        // The first answer is asked for again after the restart, and is kept until then.
        let until = lander.clock().now() + chrono::Duration::hours(1);
        let hgl_ai_kit::Answer::Reply(reply) = lander.request(request, until).await.unwrap() else {
            panic!("no reply to {id}");
        };
        assert_eq!(reply.body["state"], "done", "{}", reply.body);
        reply.body
    };
    let tail = lander.events_tail().await.unwrap().seq;
    let id = if first { "ask-land-1" } else { "ask-land-2" };
    let reply = ask(id).await;
    let doc = lander.doc_get("doc.forge.risk.demo.41").await.unwrap();
    let doc = doc.unwrap();
    let read = &doc.value["read"];
    assert_eq!(doc.value["state"], "read");
    assert_eq!(read["complete"], true, "{read:#}");
    assert_eq!(read["head"], HEAD);
    assert_eq!(read["task"]["to"]["number"], 99);
    assert_eq!(read["refresh"]["asks"], json!([id]));
    assert!(read["refresh"]["through"].as_u64().unwrap() >= tail);
    assert_eq!(reply["value"]["revision"], doc.revision.0);
    assert_eq!(reply["value"]["refresh"], read["refresh"]["id"]);
    let subjects = read["subjects"].as_array().unwrap();
    let task = subjects.iter().find(|s| s["number"] == 99).unwrap();
    assert_eq!(task["labels"]["names"], json!(["ready", "risk:sensitive"]));
    let latest = task["transitions"]["latest"].as_array().unwrap();
    let removed = latest.iter().find(|t| t["label"] == "risk-high").unwrap();
    assert_eq!(removed["action"], "removed");
    assert_eq!(removed["actor"]["owner"], true);
    if !first {
        // The first answer stands after the restart, and nothing is read.
        let before = ask("ask-land-1").await;
        assert!(before["value"]["revision"].as_u64() < Some(doc.revision.0));
        let after = lander.doc_get("doc.forge.risk.demo.41").await.unwrap();
        assert_eq!(after.unwrap().revision, doc.revision);
    }
}

/// The owner's review of the same head. The lander may ask for it on the real hub.
pub(super) async fn owner_review(lander: &dyn Hub, forge: &dyn Hub, first: bool) {
    let id = if first { "ask-owner-1" } else { "ask-owner-2" };
    let kind = "req.forge.refresh-owner-review";
    let request = Draft::new(kind, json!({"visit":{"by":"opened"}}))
        .about(About {
            repo: Some("demo".into()),
            pr: Some(41),
            head: Some(HEAD.into()),
            ..Default::default()
        })
        .id(id);
    let until = lander.clock().now() + chrono::Duration::minutes(5);
    let hgl_ai_kit::Answer::Reply(reply) = lander.request(request, until).await.unwrap() else {
        panic!("no reply to {id}");
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    let doc = forge.doc_get("doc.forge.owner-review.demo.41").await;
    let doc = doc.unwrap().unwrap();
    let read = &doc.value["read"];
    assert_eq!(doc.value["state"], "read");
    assert_eq!(read["head"], HEAD);
    assert_eq!(read["refresh"]["asks"], json!([id]));
    assert_eq!(reply.body["value"]["revision"], doc.revision.0);
    let decision = &read["decision"];
    assert_eq!(decision["review"], 10, "{read:#}");
    assert_eq!(decision["verdict"], "approved");
    assert_eq!(decision["commit"], HEAD);
}

/// One comment for its key, over the rights of the real hub: made in the first run of the
/// program, and answered in the second one from what the first left.
pub(super) async fn write(bridge: &dyn Hub, first: bool) {
    let body = json!({"op":"post_comment","key":"impl-99:validation-1","repo":"demo",
        "number":99,"body":"Validated."});
    let id = if first { "write-1" } else { "write-2" };
    let request = Draft::new("req.forge.write", body).id(id);
    let until = bridge.clock().now() + chrono::Duration::minutes(5);
    let hgl_ai_kit::Answer::Reply(reply) = bridge.request(request, until).await.unwrap() else {
        panic!("no reply to {id}");
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    assert_eq!(
        reply.body["value"],
        json!({"op":"post_comment","key":"impl-99:validation-1","outcome":"posted",
            "created_at":"2026-12-18T17:00:00Z"})
    );
}

/// The coordinator's candidate, over the rights of the real hub.
pub(super) fn candidate(tier: u64) -> Draft {
    Draft::new(
        "evt.coordinator.decision",
        json!({"trigger":1,"rule":"ready-review","action":"candidate","state":"applied",
            "to":null,"candidates":[],"reason":"Ready and verified PR","tier":tier}),
    )
    .v(2)
    .id(format!("inputs-1-tier-{tier}"))
    .about(About {
        repo: Some("demo".into()),
        issue: Some(99),
        pr: Some(41),
        head: Some(HEAD.into()),
        ..Default::default()
    })
}

/// The API never shows the label, so one that is written again is seen here.
pub(super) async fn labelled(
    forge: &dyn Hub,
    written: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    tier: u64,
) {
    let name = format!("tier-{tier}");
    assert_eq!(written.recv().await.unwrap(), json!({"labels":[name]}));
    let keys = forge.doc_keys("doc.forge.tier.").await.unwrap();
    assert_eq!(keys.len(), 1);
    let mut saved = forge.doc_watch(&keys[0]).await.unwrap();
    while saved.next().await.unwrap().unwrap().value["settled"] != true {}
}

/// A forge from before the tier decisions (#3469): its durable has only the filter of
/// Ready, and takes one that comes after the decision. It keeps no place of decisions.
pub(super) async fn old_forge(forge: &dyn Hub, coordinator: &dyn Hub, bridge: &dyn Hub, tier: u64) {
    const THROUGH: &str = "doc.forge.tiers";
    let doc = forge.doc_get(THROUGH).await.unwrap().unwrap();
    forge.doc_delete(THROUGH, doc.revision).await.unwrap();
    let filters = ["evt.roles.ready".into()];
    let mut old = forge.consume("forge", &filters).await.unwrap();
    let decided = coordinator.publish(candidate(tier)).await.unwrap().place;
    let later = bridge.publish(ready().id("old-forge")).await.unwrap().place;
    assert!(decided.seq < later.seq);
    let given = old.next().await.unwrap().unwrap();
    assert_eq!(given.place(), &later);
    given.ack().await.unwrap();
    assert!(forge.settled("forge", "forge", &later).await.unwrap());
}

/// A Ready from a host where the worker was never bound.
pub(super) async fn refused(stranger: &dyn Hub, events: &mut Deliveries) {
    stranger.publish(ready().id("stranger")).await.unwrap();
    let event = next(events, "refused").await;
    assert_eq!(event.env.about, ready().about);
    assert_eq!(event.body["ready"], "stranger");
    assert_eq!(event.body["cause"], "unbound");
    assert_eq!(event.body["to"], "operator");
}

// Exercise the real consumer settlement check and kit skip protocol.
pub(super) async fn repair(
    bridge: &dyn Hub,
    operator: &dyn Hub,
    forge: &dyn Hub,
    events: &mut Deliveries,
    unavailable: &AtomicBool,
) {
    unavailable.store(true, Ordering::SeqCst);
    let mut held = forge.doc_watch("doc.forge.stuck.deferred").await.unwrap();
    bridge.publish(ready().id("deferred")).await.unwrap();
    assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "stuck");
    for way in ["skip", "unskip"] {
        if way == "unskip" {
            unavailable.store(false, Ordering::SeqCst);
        }
        let request = Draft::new(
            "req.forge.override",
            json!({"way":way,"item":{"id":"deferred"},"reason":"repair comparison"}),
        );
        let reply = operator
            .request(
                request,
                operator.clock().now() + chrono::Duration::minutes(1),
            )
            .await
            .unwrap();
        let hgl_ai_kit::Answer::Reply(reply) = reply else {
            panic!("missing {way} reply");
        };
        assert_eq!(reply.body["state"], "done", "{way}: {}", reply.body);
        if way == "unskip" {
            snapshot(events).await;
        }
        // The kit records the override while the pull request is read.
        let mut found = Vec::new();
        while found.len() < if way == "unskip" { 2 } else { 1 } {
            let d = events.next().await.unwrap().unwrap();
            d.ack().await.unwrap();
            found.push(d.message.unwrap());
        }
        found.sort_by(|a, b| a.env.kind.cmp(&b.env.kind));
        if way == "unskip" {
            is_read(&found[1]);
        }
        let record = &found[0];
        assert_eq!(record.env.kind, "evt.forge.override");
        assert_eq!(record.body["aside"], "deferred");
        assert_eq!(record.body["outcome"], "done");
    }
}

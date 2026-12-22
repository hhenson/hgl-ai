//! The installed binary consumes a bridge Ready on the actual hub.
use super::*;
use hgl_ai_kit::{About, Draft};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn routes(router: Router, unavailable: Arc<AtomicBool>) -> Router {
    let pulls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let list = pulls.clone();
    let created = pulls.clone();
    let rate_limited = Arc::new(AtomicBool::new(true));
    router
        .route("/api/v1/user",get(||async {r#"{"id":7}"#}))
        .route("/api/v1/repos/owner/demo/issues/41/timeline", get(|| async { "[]" }))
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
            let pr=json!({"number":41,"state":"open","merged":false,"user":{"id":7},
                "body":input["body"],"updated_at":"2026-12-18T17:00:00Z","labels":[],
                "head":{"repo":repo,"ref":input["head"],"sha":HEAD},
                "base":{"repo":repo,"ref":input["base"],"sha":MAIN}});
            let mut rows=created.lock().unwrap();
            assert!(rows.is_empty(),"a restart tried to create a second PR");
            rows.push(pr.clone());
            (axum::http::StatusCode::CREATED,pr.to_string())
        }))
        .route("/api/v1/repos/owner/demo/pulls/41/reviews", get(|| async {
            ([("x-total-count","1")],json!([{"id":10,"comments_count":1,"commit_id":HEAD}]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/pulls/41/reviews/10/comments", get(|| async {
            json!([{"id":90,"path":"lib.rs","position":1,"original_position":0,
                "user":{"login":"reviewer"},"resolver":{"login":"other"},"body":"fix this"}]).to_string()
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
    .from_seat("seat-a", "implementor")
}

pub(super) async fn observe(bridge: &dyn Hub, events: &mut Deliveries) {
    bridge.publish(ready()).await.unwrap();
    snapshot(events).await;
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
        let record = next(events, "override").await;
        assert_eq!(record.body["aside"], "deferred");
        assert_eq!(record.body["outcome"], "done");
    }
}

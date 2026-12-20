//! The installed binary consumes a bridge Ready on the actual hub.
use super::*;
use hgl_ai_kit::{About, Draft};
use std::sync::Mutex;

const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn routes(router: Router) -> Router {
    let pulls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let list = pulls.clone();
    let created = pulls.clone();
    router
        .route("/api/v1/user",get(||async {r#"{"id":7}"#}))
        .route("/api/v1/repos/owner/demo/git/refs/heads/{*branch}", get(|axum::extract::Path(branch): axum::extract::Path<String>|async move{
            let sha=if branch=="main"{MAIN}else{HEAD};
            json!([{"ref":format!("refs/heads/{branch}"),"object":{"type":"commit","sha":sha}}]).to_string()
        }))
        .route("/api/v1/repos/owner/demo/commits",get(||async{
            ([("x-total-count","1")],json!([{"sha":HEAD,"parents":[{"sha":MAIN}]}]).to_string())
        }))
        .route("/api/v1/repos/owner/demo/git/trees/{sha}",get(|axum::extract::Path(sha): axum::extract::Path<String>|async move{
            let entries=if sha==HEAD {vec![json!({"path":"units/demo/source","type":"blob","mode":"100644","sha":MAIN})]} else {vec![]};
            json!({"page":1,"total_count":entries.len(),"tree":entries,"sha":sha}).to_string()
        }))
        .route("/api/v1/repos/owner/demo/pulls",get(move ||async move{
            let rows=list.lock().unwrap();
            ([("x-total-count",rows.len().to_string())],json!(*rows).to_string())
        }).post(move |body:String|async move{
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
        .route("/api/v1/repos/owner/demo/pulls/41",get(move ||async move{
            pulls.lock().unwrap()[0].to_string()
        }))
}

pub(super) async fn observe(bridge: &dyn Hub, events: &mut Deliveries) {
    bridge
        .publish(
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
            .from_seat("seat-a", "implementor"),
        )
        .await
        .unwrap();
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

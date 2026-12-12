//! The title step of a drop's rebuild on a Forgejo draft (hgl-ai#1866): the batch's own
//! read and retitle of the draft, over a loopback Forgejo (a stateful fake transport) that
//! keeps the `WIP: ` mark in the title. Scope: live NATS JetStream for the service's hub.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::exec::fake::FakeGh;
use crate::forge::http::{Boxed, Method, Reply, Request, Transport};
use crate::live_tests::{bus, hub};

const REPO: &str = "alpha";
const DRAFT: u64 = 99;
const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const TIP: &str = "1111111111111111111111111111111111111111";

#[derive(Default)]
struct State {
    title: String,
    retitles: usize,
    /// The next retitle is stored, and its answer lost.
    lose: bool,
}

struct Forgejo {
    pull: Value,
    state: Mutex<State>,
}

impl Transport for Forgejo {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let url = request.url.split('?').next().unwrap();
            assert!(url.ends_with(&format!("/{REPO}/pulls/{DRAFT}")), "{url}");
            let mut s = self.state.lock().unwrap();
            if request.method == Method::Patch {
                s.title = request.body.unwrap()["title"].as_str().unwrap().into();
                s.retitles += 1;
                if std::mem::take(&mut s.lose) {
                    return Err(invalid("reading the reply failed"));
                }
                return Ok(Reply::new(201, "{}"));
            }
            assert_eq!(request.method, Method::Get);
            let mut pull = self.pull.clone();
            pull["title"] = json!(s.title);
            Ok(Reply::new(200, pull.to_string()))
        })
    }
}

#[tokio::test]
async fn a_forgejo_rebuild_does_not_rewrite_a_title_that_already_reads() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    crate::testutil::on_forgejo(&mut s, REPO, dir.path());
    let next = Batch {
        id: 1,
        main: MAIN.into(),
        tip: TIP.into(),
        members: [2, 3]
            .map(|pr| Member {
                at: MemberHead {
                    pr,
                    head: TIP.into(),
                },
                family: Family::Claude,
                branch: format!("pr-{pr}"),
            })
            .into(),
        omitted: Vec::new(),
        draft_pr: Some(DRAFT),
        dropped: Vec::new(),
        reviewer_families: Vec::new(),
        requested: Vec::new(),
        drop_source: None,
        pending: None,
        small: Vec::new(),
    };
    let repo = json!({"full_name": s.full(REPO)});
    let api = Arc::new(Forgejo {
        pull: json!({
            "number": DRAFT, "state": "open", "merged": false, "mergeable": true,
            "draft": true, "merge_commit_sha": null,
            "head": {"ref": next.branch(REPO), "sha": TIP, "repo": repo},
            "base": {"ref": "main", "sha": MAIN, "repo": repo},
            "labels": [], "user": {"login": s.note_authors[0]},
        }),
        state: Mutex::default(),
    });
    let gh = FakeGh::default();
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    // What `drop` does once the rebuilt tip is pushed.
    let rebuild = async || {
        let draft = service.verify_draft(&next, &[&next.tip]).await?;
        if draft.title != next.title() {
            service.rename_draft(&next).await?;
        }
        Ok::<_, Error>(())
    };
    let written = format!("WIP: {}", next.title());
    let run = async {
        api.state.lock().unwrap().title = written.clone();
        rebuild().await.unwrap();
        assert_eq!(api.state.lock().unwrap().retitles, 0);

        *api.state.lock().unwrap() = State {
            title: "WIP: Batch 1: #1 #2 #3".into(),
            retitles: 0,
            lose: true,
        };
        assert!(rebuild().await.is_err());
        rebuild().await.unwrap();
        let state = api.state.lock().unwrap();
        assert_eq!(
            (state.title.as_str(), state.retitles),
            (written.as_str(), 1)
        );
    };
    crate::forge::test_transport::CURRENT
        .scope(api.clone(), run)
        .await;
    assert!(gh.calls().is_empty());
}

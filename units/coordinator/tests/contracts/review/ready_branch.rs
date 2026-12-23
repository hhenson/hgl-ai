//! The branch of a Ready (#2958). Only `body.branch` differs between the cases.
use super::regressions::joined;
use super::*;

fn first_ready(seq: u64, branch: Option<Value>) -> Message {
    let mut m = event(
        "roles/evt.roles.ready.v1.examples/ok/first-issue-branch",
        seq,
    );
    let body = m.body.as_object_mut().unwrap();
    body.remove("branch");
    if let Some(branch) = branch {
        body.insert("branch".into(), branch);
    }
    m
}

fn malformed() -> [Value; 3] {
    [json!(""), Value::Null, json!(7)]
}

/// The task's row with its revision, and how much EVT and the inboxes hold.
async fn written(p: &Player, ctx: &Ctx) -> (String, usize) {
    let doc = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    let doc = doc.map(|d| (d.revision, d.value));
    (format!("{doc:?}"), p.hub.stored().len())
}

async fn refuse(p: &Player, ctx: &Ctx, m: &Message) {
    let before = written(p, ctx).await;
    let handled = service().handle(ctx, m).await;
    let branch = &m.body["branch"];
    assert!(
        matches!(&handled, Handled::Refused(why) if why.contains("invalid Ready")),
        "{branch}: {handled:?}"
    );
    assert_eq!(written(p, ctx).await, before, "{branch}");
}

#[tokio::test]
async fn a_malformed_branch_is_no_ready_when_the_pr_arrives() {
    for branch in malformed() {
        let (p, _, ctx, _a) = answered().await;
        refuse(&p, &ctx, &first_ready(4, Some(branch))).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, None)).await;
        assert!(inputs(&ctx).await.iter().all(|s| s.choice.is_err()));
        // The Ready was all that was missing.
        play(&ctx, &first_ready(7, Some(json!("q12-fix")))).await;
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 7);
    }
}

#[tokio::test]
async fn a_stated_or_omitted_branch_is_a_first_ready() {
    for branch in [Some(json!("q12-fix")), None] {
        let (_p, _, ctx, _a) = answered().await;
        play(&ctx, &first_ready(4, branch)).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, None)).await;
        let candidate = one(&ctx).await.choice.unwrap();
        assert_eq!((candidate.pr, candidate.ready_at), (40, 4));
    }
}

#[tokio::test]
async fn a_malformed_branch_leaves_the_review_order() {
    let (p, ctx, _a) = joined().await;
    let before = inputs(&ctx).await;
    for (seq, branch) in (7..).zip(malformed()) {
        refuse(&p, &ctx, &first_ready(seq, Some(branch))).await;
    }
    assert_eq!(inputs(&ctx).await, before);
}

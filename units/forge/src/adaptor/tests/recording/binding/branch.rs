//! `doc.forge.branch.v1`: public task-branch document maintained from active
//! `doc.forge.binding.*` claims and reconciled at startup (hgl-ai#8866).
use super::life::{LATER, later, next_pull, reopen};
use super::refused::events as refusal_events;
use super::taken::ready;
use super::*;

fn check_schema(doc: &Value) {
    let dir = contracts();
    let roots = [dir.path().to_owned()];
    let errors = contract::check(&roots, "doc.forge.branch.v1", doc);
    assert!(errors.is_empty(), "{errors:?}: {doc}");
}

async fn branch_doc(hub: &dyn Hub, repo: &str, issue: u64) -> Option<Value> {
    let token = hgl_ai_kit::key_token(repo).unwrap();
    let key = format!("doc.forge.branch.{token}.{issue}");
    let doc = hub.doc_get(&key).await.unwrap()?;
    check_schema(&doc.value);
    Some(doc.value)
}

fn binding_key_of(repo: &str, issue: u64) -> String {
    format!("doc.forge.binding.{}", crate::fact::digest(&(repo, issue)))
}

#[tokio::test(start_paused = true)]
async fn active_claim_publishes_and_updates_branch_document() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // Uncertain create: claim is active (`unsent == false`) with no PR known yet.
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        }))
    );

    // Once the PR appears and the Ready verifies it, `pr` is added.
    {
        let mut f = state.lock().unwrap();
        let made = f.in_flight.take().unwrap();
        f.pulls.push(made);
        f.delay_commit = false;
    }
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );
}

#[tokio::test(start_paused = true)]
async fn branch_document_omits_pr_when_forge_reports_issue_number() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        after_create: Some(Reply::new(
            201,
            json!({"number": 12, "head": {"sha": HEAD}, "base": {"sha": BASE}}).to_string(),
        )),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
    let outcome = apply(&ingress, &msg).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    let doc = branch_doc(hub, "demo", 12).await.unwrap();
    assert_eq!(
        doc,
        json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        })
    );
    assert!(doc.get("pr").is_none());
}

#[tokio::test(start_paused = true)]
async fn failed_create_restores_unsent_and_removes_branch_document() {
    for cut_delete in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            rejected: Some(Ok(Reply::new(422, r#"{"message":"bad"}"#))),
            ..Default::default()
        }));
        let ingress = start(&bus, &state);
        let hub = ingress.hub.as_ref();
        if cut_delete {
            // 0 = create succeeds before open; 1 = delete fails after restore.
            bus.cut("doc.forge.branch.demo.12", 1);
        }

        let first = ready(&ingress, "first", 12, BRANCH, "host-a");
        let outcome = apply(&ingress, &first).await;
        if cut_delete {
            assert!(matches!(outcome, Handled::Stuck(_)), "{outcome:?}");
            // Retrying the same refused Ready completes the interrupted delete.
            let retry = apply(&ingress, &first).await;
            assert!(matches!(retry, Handled::Refused(_)), "{retry:?}");
        } else {
            assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
        }
        assert_eq!(branch_doc(hub, "demo", 12).await, None);
    }
}

#[tokio::test(start_paused = true)]
async fn reopened_life_with_closed_pr_replaces_branch_pr_and_life_together() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );

    // Close PR #40 and reopen task #12 in life 500.
    {
        let mut f = state.lock().unwrap();
        f.pulls[1]["state"] = json!("closed");
        f.pulls[1]["merged"] = json!(true);
    }
    reopen(&bus, "host-b").await;
    next_pull(&state, LATER);

    // A failure before the new life spends its claim leaves life 0's document intact.
    state.lock().unwrap().actor = 999;
    let blocked = later(&ingress, "blocked", LATER, "host-b");
    assert!(matches!(
        apply(&ingress, &blocked).await,
        Handled::Refused(_)
    ));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );

    // Once life 500 spends its claim (with lost reply), branch, pr (absent) and life replace together.
    {
        let mut f = state.lock().unwrap();
        f.actor = 7;
        f.delay_commit = true;
    }
    let second = later(&ingress, "second", LATER, "host-b");
    assert!(matches!(apply(&ingress, &second).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": LATER,
            "life": 500
        }))
    );

    // Once PR #41 is verified, `pr` updates to 41.
    {
        let mut f = state.lock().unwrap();
        let made = f.in_flight.take().unwrap();
        f.pulls.push(made);
        f.delay_commit = false;
    }
    assert_eq!(apply(&ingress, &second).await, Handled::Done);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": LATER,
            "pr": 41,
            "life": 500
        }))
    );
}

#[tokio::test(start_paused = true)]
async fn reopened_life_with_open_pr_keeps_old_life_until_published() {
    for cut_pass in [false, true] {
        let (bus, state, ingress) = super::transitions::opened().await;
        let hub = ingress.hub.as_ref();
        assert_eq!(
            branch_doc(hub, "demo", 12).await,
            Some(json!({
                "repo": "demo",
                "issue": 12,
                "branch": BRANCH,
                "pr": 40,
                "life": 0
            }))
        );

        reopen(&bus, "host-b").await;
        // Another branch is refused while PR #40 is still open; life stays 0.
        let other = later(&ingress, "other", LATER, "host-b");
        assert!(matches!(apply(&ingress, &other).await, Handled::Refused(_)));
        assert_eq!(
            branch_doc(hub, "demo", 12).await,
            Some(json!({
                "repo": "demo",
                "issue": 12,
                "branch": BRANCH,
                "pr": 40,
                "life": 0
            }))
        );

        if cut_pass {
            // Cut the post-publish `intent.pass()` update on `doc.forge.binding.*`.
            // 0 = save `passing` before publish; 1 = save `pass()` after publish.
            bus.cut(&binding_key_of("demo", 12), 1);
        }
        let same = later(&ingress, "same", BRANCH, "host-b");
        assert_eq!(apply(&ingress, &same).await, Handled::Done);

        if cut_pass {
            // Life stays 0 until the next Ready commits `passing`.
            assert_eq!(
                branch_doc(hub, "demo", 12).await,
                Some(json!({
                    "repo": "demo",
                    "issue": 12,
                    "branch": BRANCH,
                    "pr": 40,
                    "life": 0
                }))
            );
            let next = later(&ingress, "next", BRANCH, "host-b");
            assert_eq!(apply(&ingress, &next).await, Handled::Done);
        }
        assert_eq!(
            branch_doc(hub, "demo", 12).await,
            Some(json!({
                "repo": "demo",
                "issue": 12,
                "branch": BRANCH,
                "pr": 40,
                "life": 500
            }))
        );
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn startup_load_backfills_replaces_and_prunes_branch_documents() {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // 1. Active claim with verified PR, missing `doc.forge.branch`.
    hub.doc_create(
        &binding_key_of("demo", 12),
        json!({
            "repository": "Owner/demo",
            "issue": 12,
            "branch": "v3/q12-task",
            "base": "main",
            "writer_id": 7,
            "marker": "m12",
            "unsent": false,
            "pr": 40,
            "life": 120345
        }),
    )
    .await
    .unwrap();

    // 2. Active claim without PR yet, with stale `doc.forge.branch` to be replaced.
    hub.doc_create(
        &binding_key_of("demo", 13),
        json!({
            "repository": "Owner/demo",
            "issue": 13,
            "branch": "v3/q13-new",
            "base": "main",
            "writer_id": 7,
            "marker": "m13",
            "unsent": false,
            "pr": null,
            "life": 0
        }),
    )
    .await
    .unwrap();
    hub.doc_create(
        "doc.forge.branch.demo.13",
        json!({
            "repo": "demo",
            "issue": 13,
            "branch": "v3/q13-stale",
            "pr": 99,
            "life": 0
        }),
    )
    .await
    .unwrap();

    // 3. Restored unsent claim whose stale `doc.forge.branch` must be deleted.
    hub.doc_create(
        &binding_key_of("demo", 14),
        json!({
            "repository": "Owner/demo",
            "issue": 14,
            "branch": "v3/q14-aborted",
            "base": "main",
            "writer_id": 7,
            "marker": "m14",
            "unsent": true,
            "pr": null,
            "life": 0
        }),
    )
    .await
    .unwrap();
    hub.doc_create(
        "doc.forge.branch.demo.14",
        json!({
            "repo": "demo",
            "issue": 14,
            "branch": "v3/q14-aborted",
            "life": 0
        }),
    )
    .await
    .unwrap();

    // 4. Repo needing key-token.v1 encoding (`team_demo` -> `team_5fdemo`).
    hub.doc_create(
        &binding_key_of("team_demo", 7),
        json!({
            "repository": "Owner/team_demo",
            "issue": 7,
            "branch": "v3/q7-first",
            "base": "main",
            "writer_id": 7,
            "marker": "m7",
            "unsent": false,
            "created": 19,
            "pr": null,
            "life": 0
        }),
    )
    .await
    .unwrap();

    // 5. Foreign owner binding must not clobber our owner's documents.
    hub.doc_create(
        "doc.forge.binding.other",
        json!({
            "repository": "Other/demo",
            "issue": 12,
            "branch": "foreign-branch",
            "base": "main",
            "writer_id": 7,
            "marker": "mf",
            "unsent": false,
            "pr": 999,
            "life": 0
        }),
    )
    .await
    .unwrap();

    // Cut the first write to demo#12 to verify startup recovery retries transient errors.
    bus.cut("doc.forge.branch.demo.12", 0);
    let load = ready::load(&ingress);
    tokio::pin!(load);
    assert!(futures::poll!(&mut load).is_pending());
    clock.advance(chrono::Duration::seconds(1));
    load.await.unwrap();

    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": "v3/q12-task",
            "pr": 40,
            "life": 120345
        }))
    );
    assert_eq!(
        branch_doc(hub, "demo", 13).await,
        Some(json!({
            "repo": "demo",
            "issue": 13,
            "branch": "v3/q13-new",
            "life": 0
        }))
    );
    assert_eq!(branch_doc(hub, "demo", 14).await, None);
    assert_eq!(
        branch_doc(hub, "team_demo", 7).await,
        Some(json!({
            "repo": "team_demo",
            "issue": 7,
            "branch": "v3/q7-first",
            "pr": 19,
            "life": 0
        }))
    );
    let encoded = hub.doc_get("doc.forge.branch.team_5fdemo.7").await.unwrap();
    assert!(encoded.is_some());
}

#[tokio::test(start_paused = true)]
async fn stop_between_binding_and_branch_doc_is_repaired_on_startup() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // Cut the second write to `doc.forge.branch.demo.12` (the update adding `pr: 40`
    // after `doc.forge.binding` records `created: 40`).
    bus.cut("doc.forge.branch.demo.12", 1);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        }))
    );

    // On restart, `ready::load` reconciles the saved binding before any Ready runs.
    let restarted = start(&bus, &state);
    ready::load(&restarted).await.unwrap();
    assert_eq!(
        branch_doc(restarted.hub.as_ref(), "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );
    // Retrying the Ready completes without a duplicate POST.
    assert_eq!(apply(&restarted, &first).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn wrong_branch_refusal_ensures_branch_document_stands_before_event() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // Active binding exists without its public `doc.forge.branch` document yet.
    hub.doc_create(
        &binding_key_of("demo", 12),
        json!({
            "repository": "Owner/demo",
            "issue": 12,
            "branch": BRANCH,
            "base": "main",
            "writer_id": 7,
            "marker": "m12",
            "unsent": false,
            "pr": 40,
            "life": 0
        }),
    )
    .await
    .unwrap();

    // Cutting the branch-doc write defers the Ready rather than publishing a refusal without it.
    bus.cut("doc.forge.branch.demo.12", 0);
    let wrong = ready(&ingress, "wrong-1", 12, LATER, "host-a");
    assert!(matches!(apply(&ingress, &wrong).await, Handled::Stuck(_)));
    assert!(refusal_events(&bus).is_empty());
    assert_eq!(branch_doc(hub, "demo", 12).await, None);

    // Once the hub takes the branch doc, the refusal publishes with the doc already in place.
    let outcome = ready::handle(&ingress, hub, &wrong).await;
    assert!(
        matches!(&outcome, Handled::Refused(why) if why.contains("the task's branch is")),
        "{outcome:?}"
    );
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );
    let refused = refusal_events(&bus);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].body["cause"], "branch");
    // Rollout order in evt.forge.refused.v1: `expected_branch` and `to: "worker"` wait
    // until tree, state, bridge, roles and coordinator support wrong-branch mends.
    assert_eq!(refused[0].body["to"], "operator");
    assert!(refused[0].body.get("expected_branch").is_none());
}

#[tokio::test(start_paused = true)]
async fn retry_repairs_branch_doc_after_cut_following_pr_verification() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // First attempt spends the claim with a lost create reply: branch doc has no `pr`.
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        }))
    );

    // PR #40 appears, `intent.pr = Some(40)` commits, and the branch-doc update is cut.
    {
        let mut f = state.lock().unwrap();
        let made = f.in_flight.take().unwrap();
        f.pulls.push(made);
        f.delay_commit = false;
    }
    bus.cut("doc.forge.branch.demo.12", 0);
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        }))
    );

    // Retry without restart reconciles `pr: 40` from the saved binding before finishing.
    assert_eq!(apply(&ingress, &first).await, Handled::Done);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );
}

#[tokio::test(start_paused = true)]
async fn retry_repairs_branch_doc_after_cut_following_life_pass() {
    let (bus, state, ingress) = super::transitions::opened().await;
    let hub = ingress.hub.as_ref();
    reopen(&bus, "host-b").await;

    // Cut the branch-doc update right after `intent.pass()` advances `life` to 500.
    bus.cut("doc.forge.branch.demo.12", 0);
    let same = later(&ingress, "same", BRANCH, "host-b");
    assert!(matches!(apply(&ingress, &same).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 0
        }))
    );

    // Retrying the same Ready without restart updates `life` to 500 before `record::completed`.
    assert_eq!(apply(&ingress, &same).await, Handled::Done);
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "pr": 40,
            "life": 500
        }))
    );
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn non_refusal_restore_cleans_up_stale_branch_doc_on_next_ready() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        rejected: Some(Ok(Reply::new(429, r#"{"message":"busy"}"#))),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();

    // 0 = create succeeds before open; 1 = delete fails after non-refusal restore (HTTP 429).
    bus.cut("doc.forge.branch.demo.12", 1);
    let first = ready(&ingress, "first", 12, BRANCH, "host-a");
    assert!(matches!(apply(&ingress, &first).await, Handled::Stuck(_)));
    assert_eq!(
        branch_doc(hub, "demo", 12).await,
        Some(json!({
            "repo": "demo",
            "issue": 12,
            "branch": BRANCH,
            "life": 0
        }))
    );

    // A later Ready that is refused before create still prunes the stale branch doc.
    state.lock().unwrap().issue["labels"] = json!([]);
    let second = ready(&ingress, "second", 12, BRANCH, "host-a");
    assert!(matches!(
        apply(&ingress, &second).await,
        Handled::Refused(_)
    ));
    assert_eq!(branch_doc(hub, "demo", 12).await, None);
}

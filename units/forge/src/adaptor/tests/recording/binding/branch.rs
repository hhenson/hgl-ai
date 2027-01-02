//! `doc.forge.branch.v1`: public task-branch document maintained from active
//! `doc.forge.binding.*` claims and reconciled at startup (hgl-ai#8866).
use super::life::{LATER, later, next_pull, reopen};
use super::refused::events as refusal_events;
use super::taken::{bind_pin, ready, sent_by};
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
    for cut_pr_sync in [false, true] {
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
        if cut_pr_sync {
            // Cut the branch-doc update after `intent.pr = Some(40)` commits;
            // retrying without restart must still reconcile `pr: 40`.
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
    // The worker's bridge mends it from this event and the document.
    assert_eq!(refused[0].body["to"], "worker");
    assert_eq!(refused[0].body["expected_branch"], BRANCH);
    assert_eq!(
        refused[0].body["line"],
        format!(
            "the task's branch is {BRANCH}, not {LATER}: the service will mend the clean copy and send the Ready again"
        )
    );
}

/// A mend cannot put these right, and the coordinator hands a refusal with
/// `expected_branch` to nobody.
#[tokio::test(start_paused = true)]
async fn any_other_branch_refusal_names_no_expected_branch_and_goes_to_the_operator() {
    for (case, reason) in [
        ("main", "is the main branch"),
        ("another task's", "push the work there"),
        ("other pull request", "push the work there"),
        ("other main branch", "push the work there"),
        ("pin updater", "push the work there"),
        ("v2 authors", "push the work there"),
        ("closed", "#40 of branch tasks/demo-12 is closed"),
        ("ended life", "is still open from before"),
    ] {
        let (bus, state, ingress) = super::transitions::opened().await;
        let hub = ingress.hub.as_ref();
        let mut msg = ready(&ingress, "wrong", 12, LATER, "host-a");
        match case {
            "main" => msg.body["branch"] = json!("main"),
            "another task's" => {
                let claim = json!({
                    "repository": "Owner/demo",
                    "issue": 13,
                    "branch": LATER,
                    "base": "main",
                    "writer_id": 7,
                    "marker": "m13",
                    "unsent": false,
                    "pr": 41
                });
                let key = binding_key_of("demo", 13);
                hub.doc_create(&key, claim).await.unwrap();
                ready::load(&ingress).await.unwrap();
            }
            "other pull request" => msg.env.about.as_mut().unwrap().pr = Some(39),
            "other main branch" => {
                let key = binding_key_of("demo", 12);
                let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
                doc.value["base"] = json!("trunk");
                hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
            }
            "pin updater" => {
                bind_pin(&bus).await;
                msg = sent_by(&ingress, "wrong", "pin-updater", "pin");
                msg.body["branch"] = json!(LATER);
            }
            "v2 authors" => {
                msg.body["ready_authors"] = json!({
                    "task": {"repo": "demo", "issue": 12},
                    "families": ["claude"]
                });
            }
            "closed" => {
                {
                    let mut f = state.lock().unwrap();
                    f.open_items = json!([]);
                    f.timeline = json!([{"id":82,"type":"close","created_at":DATE}]);
                    f.pulls[1]["state"] = json!("closed");
                    f.pulls[1]["closed_at"] = json!(DATE);
                }
                assert!(ingress.reconcile().await.unwrap().is_empty());
            }
            _ => {
                reopen(&bus, "host-b").await;
                msg = later(&ingress, "wrong", LATER, "host-b");
            }
        }
        let outcome = ready::handle(&ingress, hub, &msg).await;
        assert!(
            matches!(&outcome, Handled::Refused(why) if why.contains(reason)),
            "{case}: {outcome:?}"
        );
        let refused = refusal_events(&bus);
        assert_eq!(refused.len(), 1, "{case}");
        let body = &refused[0].body;
        assert_eq!(body["cause"], "branch", "{case}");
        assert_eq!(body["to"], "operator", "{case}");
        assert!(body.get("expected_branch").is_none(), "{case}");
    }
}

/// The saved refusal is published whole by a later attempt.
#[tokio::test(start_paused = true)]
async fn a_mendable_refusal_keeps_its_expected_branch_over_a_restart() {
    let (bus, state, ingress) = super::transitions::opened().await;
    let wrong = ready(&ingress, "wrong", 12, LATER, "host-a");
    bus.cut("evt.forge.refused", 0);
    let outcome = ready::handle(&ingress, ingress.hub.as_ref(), &wrong).await;
    assert!(matches!(outcome, Handled::Stuck(_)), "{outcome:?}");
    assert!(refusal_events(&bus).is_empty());

    let restarted = start(&bus, &state);
    let outcome = ready::handle(&restarted, restarted.hub.as_ref(), &wrong).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    let refused = refusal_events(&bus);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].body["to"], "worker");
    assert_eq!(refused[0].body["expected_branch"], BRANCH);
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

use super::*;

#[tokio::test]
async fn a_landing_is_recorded() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let sub = "{\"type\":\"submodule\",\"sha\":\"5555555555555555555555555555555555555555\"}";
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"cccccccccccccccccccccccccccccccccccccccc\"}}",
        )
        .on("contents/", sub);
    let merge = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";
    land::record(&gh, &s, &b, "alpha", 7, merge, None)
        .await
        .unwrap();
    land::record(&gh, &s, &b, "alpha", 8, merge, None)
        .await
        .unwrap();
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].ends_with(&format!(" alpha #8 {merge}")), "{log}");
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.starts_with("updated "), "{main}");
    assert!(main.contains("alpha main cccccccccccccccccccccccccccccccccccccccc\n"));
    assert!(main.contains("hgl-project pins hgl_spec 5555555555555555555555555555555555555555\n"));
}

/// An accepted `merge-async` still pending at the deadline (#21): not refused, the landing
/// record is kept and the lock released; a later run that finds the pull request merged
/// finishes the landing.
#[tokio::test]
async fn a_merge_still_pending_keeps_its_record() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts {
        timeout: Duration::from_millis(50),
        ..land::LandOpts::default()
    };
    let pending =
        "{\"status\":\"pending\",\"details\":{\"uuid\":\"u-1\",\"merge_method\":\"merge\"}}";
    let gh = mergeable()
        .once("pulls/7/merge-async --input", pending)
        .on("merge-async/u-1", pending);
    // The rules above go first: `mergeable` answers the merge as done.
    gh.rules.lock().unwrap().rotate_right(2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind,
        crate::gate::Kind::Wait,
        "{}",
        l.outcome.line
    );
    assert!(
        l.outcome.line.contains("merge accepted, not done yet"),
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.line.contains("refused"), "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!((rec.head.as_str(), rec.merge.as_deref()), (HEAD, None));
    // The lock is free again.
    LandLock::acquire(&b, "alpha", "other", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
    // GitHub merged it meanwhile: the next run finishes the landing without merging again.
    let gh = landing_gh(|g| g);
    gh.rules
        .lock()
        .unwrap()
        .retain(|r| r.0 != "pulls/7" || !r.2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind,
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

/// Carbon's check 4 (hgl-ai#7): the read right after the merge fails (one HTTP 502):
/// `PARTIAL`, naming every step after the merge as not done, not a bare error. The retry
/// finds the pull request merged and finishes its landing (`landed.log`, `main`, the notes,
/// the comment) instead of reporting it merged with nothing recorded; a third run finds it
/// landed and does nothing.
#[tokio::test]
async fn a_landing_cut_off_after_the_merge_is_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = landing_gh(|g| g.push_fail_once("pulls/7", "gh: Server Error (HTTP 502)"));
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind, crate::gate::Kind::Partial);
    assert!(!l.outcome.kind.satisfied(), "exit 3");
    assert!(
        l.outcome.line.starts_with(
            "alpha #7 is merged, but landed.log, main, the landed notes and the comment are not done ("
        ) && l.outcome.line.contains("HTTP 502")
            && l.outcome
                .line
                .ends_with("; run the same command again to finish PARTIAL"),
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "merged");
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (rec.head.as_str(), rec.merge.as_deref()),
        (HEAD, None),
        "the intent"
    );
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_none());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind,
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.kind.satisfied());
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    // With the merged pull request's own title.
    assert!(
        log.trim_end()
            .ends_with(&format!("alpha #7 {MERGE} Format patterns through helpers")),
        "{log}"
    );
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.contains("alpha main 0a0a0a0a"), "{main}");
    assert_eq!(
        landed_notes(&b).await,
        [
            ("w1".to_string(), 980),
            ("all".into(), 980),
            ("all".into(), 7)
        ]
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "{:?}", l.after);
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none(),
        "done"
    );

    // Asked with an older head (the gate updated the branch before the merge): the merged
    // head is reported, and the line ends in its status word (r6 on #133).
    let older = "e".repeat(40);
    let again = land::land(&gh, &s, &b, "alpha", 7, &older, &o)
        .await
        .unwrap();
    assert_eq!(again.outcome.kind, crate::gate::Kind::AlreadyMerged);
    assert_eq!(again.outcome.head, HEAD);
    assert_eq!(again.outcome.merge_commit.as_deref(), Some(MERGE));
    assert!(
        again.outcome.line.ends_with(" MERGED")
            && again
                .outcome
                .line
                .contains(&format!("at {}", crate::short(HEAD))),
        "{}",
        again.outcome.line
    );
    let again = land::merge_once(&gh, &s, &b, "alpha", 7, &older, &o)
        .await
        .unwrap();
    assert_eq!(again.outcome.kind, crate::gate::Kind::AlreadyMerged);
    assert_eq!(again.outcome.head, HEAD);
    assert!(
        again.after[0].starts_with("landed earlier"),
        "{:?}",
        again.after
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "no second comment");
    assert_eq!(landed_notes(&b).await.len(), 3);
}

/// `main` cannot be read after the merge (HTTP 502, three times): `PARTIAL` rather than a
/// `main` without the repository, naming the steps left; the retry finishes from where it
/// stopped, without a second `landed.log` line.
#[tokio::test]
async fn a_landing_that_could_not_read_main_resumes_there() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let gh = landing_gh(|g| {
        // The gate's read of main answers; the three of the steps after the merge do not.
        g.once("git/ref/heads/main", main)
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
    });
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind, crate::gate::Kind::Partial);
    assert_eq!(l.outcome.merge_commit.as_deref(), Some(MERGE));
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but main, the landed notes and the comment are not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(l.after.is_empty(), "{:?}", l.after);
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "no partial main"
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.merge.as_deref(), Some(MERGE));
    assert_eq!(rec.done, [crate::progress::LANDED_LOG]);
    assert!(landed_notes(&b).await.is_empty());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind,
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_some());
    assert_eq!(landed_notes(&b).await.len(), 3);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
}

/// hgl-ai#7: the comment cannot be posted after the merge (one HTTP 502) under
/// `merge-if-clean`: `PARTIAL`, naming only the comment, with the lines of the steps done;
/// the record keeps them done. The same command posts the comment, and sends no note again.
#[tokio::test]
async fn a_landing_whose_comment_failed_is_partial_and_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = landing_gh(|g| {
        g.push_fail_once("issues/7/comments -f body", "gh: Server Error (HTTP 502)")
    });
    // Ahead of the rule that answers every comments call.
    {
        let mut rules = gh.rules.lock().unwrap();
        let i = rules
            .iter()
            .position(|r| r.0 == "issues/7/comments -f body")
            .unwrap();
        let r = rules.remove(i);
        rules.insert(0, r);
    }
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind, crate::gate::Kind::Partial);
    assert!(!l.outcome.kind.satisfied(), "exit 3");
    assert_eq!(l.outcome.merge_commit.as_deref(), Some(MERGE));
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but the comment is not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(
        l.after
            .iter()
            .any(|a| a.starts_with("sent landed for alpha-980 to w1")),
        "{:?}",
        l.after
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!(
        rec.done,
        [
            crate::progress::LANDED_LOG,
            crate::progress::MAIN,
            crate::progress::NOTES
        ]
    );
    assert_eq!(landed_notes(&b).await.len(), 3);

    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind,
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(l.after, ["commented on alpha#7"]);
    assert_eq!(
        posts(&gh, "issues/7/comments"),
        2,
        "the failed post and one more"
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    assert_eq!(landed_notes(&b).await.len(), 3, "no note sent again");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn evaluate_carries_only_past_merges_without_unresolved_findings() {
    use crate::gate::{Kind as GateKind, Opts, evaluate};
    use hgl_ai_proto::{Family, Note, ReviewReceipt, Verdict};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let repo = "hgl-ai";
    register_pr_author(&b, repo).await;

    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let commit = |file: &str| {
        std::fs::write(path.join(file), file).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "--quiet", "-m", file]);
        git(path, &["rev-parse", "HEAD"])
    };
    commit("base");
    git(path, &["switch", "-c", "pr"]);
    let reviewed = commit("pr");
    let update = |file: &str| {
        git(path, &["switch", "main"]);
        let main = commit(file);
        git(path, &["switch", "pr"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        (main, git(path, &["rev-parse", "HEAD"]))
    };
    let (_, middle) = update("main-first");
    let (main, head) = update("main-second");

    let mut s = settings();
    s.receipt_carry_url = path.to_str().unwrap().into();
    s.gates.entry(repo.into()).or_default().checks = vec!["lint".into()];
    let gh = FakeGh::default()
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
        .on("pulls/7", &fixture("pr-open.json").replace(HEAD, &head))
        .on("git/ref/heads/main", &json!({"object": {"sha": main}}).to_string())
        .on("compare/", r#"{"ahead_by":0}"#)
        .on(
            "graphql",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#,
        )
        .on(
            "issues/7/comments",
            &fixture("comments-clean.json").replace(HEAD, &head).replace(&HEAD[..10], &head[..10]),
        )
        .on(
            &format!("git/commits/{head}"),
            &json!({"parents": [{"sha": middle}, {"sha": main}]}).to_string(),
        )
        .on(
            &format!("commits/{head}/check-runs"),
            r#"{"check_runs":[{"id":1,"name":"lint","status":"completed","conclusion":"success"}]}"#,
        )
        .on(&format!("commits/{head}/status?"), r#"{"statuses":[]}"#);
    let receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
    let send = async |sha: &str, family: Family, verdict: Verdict| {
        let mut receipt = receipt.clone();
        receipt.repo = repo.into();
        receipt.head = sha.into();
        receipt.main.clone_from(&main);
        receipt.family = family;
        receipt.verdict = verdict;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some(repo.into());
        note.issue = 7;
        note.head = Some(sha.into());
        b.send(&note).await.unwrap();
    };
    let run = async || {
        evaluate(
            &gh,
            &s,
            Some(&b),
            repo,
            7,
            &head,
            &Opts::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap()
    };
    send(&reviewed, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind, GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {reviewed}")),
        "{}",
        o.line
    );

    send(&middle, Family::Claude, Verdict::Findings).await;
    send(&middle, Family::Gpt, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind, GateKind::Blocked, "{}", o.line);

    send(&middle, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind, GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {middle}")),
        "{}",
        o.line
    );

    send(&head, Family::Claude, Verdict::Findings).await;
    send(&head, Family::Gpt, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind, GateKind::Blocked, "{}", o.line);
    assert!(
        o.line.contains("receipts at the head have findings"),
        "{}",
        o.line
    );

    send(&head, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind, GateKind::WouldMerge, "{}", o.line);
    assert!(o.line.contains("receipt r1/claude"), "{}", o.line);
}

/// Ready order (WORK-6) from the hub: the latest `ready` note to the controller per
/// repository and head, other kinds and other seats' notes left out.
#[tokio::test]
async fn ready_notes_are_read_from_the_controllers_notes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = |kind: Kind, to: &str, head: &str, at: &str| {
        let mut n = hgl_ai_proto::Note::new(
            Seat::new("w1").unwrap(),
            Seat::new(to).unwrap(),
            kind,
            format!("[codex] {kind}: alpha#7 at {head} ({at})"),
        );
        n.repo = Some("alpha".into());
        n.issue = 7;
        n.head = Some(head.into());
        n.created_at = at.into();
        n
    };
    let other = "2222222222222222222222222222222222222222";
    for n in [
        note(Kind::Ready, "controller", HEAD, "20261128T090000Z"),
        note(Kind::Ready, "controller", HEAD, "20261128T100000Z"),
        note(Kind::Ready, "controller", other, "20261128T080000Z"),
        note(Kind::Blocked, "controller", HEAD, "20261128T110000Z"),
        note(Kind::Ready, "r1", HEAD, "20261128T120000Z"),
    ] {
        b.send(&n).await.unwrap();
    }
    let got = crate::candidates::read_ready_notes(&b, &settings())
        .await
        .unwrap();
    let at = |s| crate::table::parse_time(s).unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(
        got[&("alpha".to_string(), HEAD.to_string())],
        at("20261128T100000Z")
    );
    assert_eq!(
        got[&("alpha".to_string(), other.to_string())],
        at("20261128T080000Z")
    );
}

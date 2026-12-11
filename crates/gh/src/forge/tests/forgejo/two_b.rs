//! Slice 2b's shared per-repository cases (`conformance_2b::cases`, #871) run unchanged
//! against the Forgejo provider over its scripted transport (#832 PR 2).

use super::*;
use crate::forge::conformance_2b::cases;

// The cases' own commits.
const C_HEAD: &str = "1111111111111111111111111111111111111111";
const C_OTHER: &str = "2222222222222222222222222222222222222222";
const C_MAIN: &str = "3333333333333333333333333333333333333333";

fn pull(number: u64, branch: &str, head: &str, repo: &str, extra: Value) -> Value {
    let mut p = json!({
        "number": number, "state": "open", "draft": false, "merged": false,
        "head": {"ref": branch, "sha": head, "repo": {"full_name": repo}},
        "base": {"ref": "main", "repo": {"full_name": "org-alpha/alpha"}},
        "body": "", "html_url": format!("{WEB}/org-alpha/alpha/pulls/{number}")
    });
    if let (Some(p), Value::Object(extra)) = (p.as_object_mut(), extra) {
        p.extend(extra);
    }
    p
}

#[tokio::test]
async fn forgejo_2b_issue_reads_an_item_or_none() {
    let fx = forgejo(
        script()
            .ok(
                &format!("{R}/issues/5"),
                &json!({"number": 5, "state": "open", "pull_request": null,
                        "labels": [{"name": "ready"}], "body": "b",
                        "user": {"login": "filer"}, "created_at": "2026-12-01T08:00:00Z"})
                .to_string(),
            )
            .ok(
                &format!("{R}/issues/6"),
                &json!({"number": 6, "state": "open", "pull_request": {"merged": false},
                        "labels": []})
                .to_string(),
            )
            .status(&format!("{R}/issues/7"), 404),
    );
    cases::issue_reads_an_item_or_none(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_branch_pulls() {
    let open = json!([
        pull(3, "b", C_HEAD, "org-alpha/alpha", json!({})),
        pull(4, "b", C_OTHER, "org-fork/alpha", json!({})),
    ]);
    let closed = json!([
        pull(
            8,
            "b",
            C_HEAD,
            "org-alpha/alpha",
            json!({"state": "closed", "merged": true})
        ),
        pull(
            9,
            "b",
            C_OTHER,
            "org-alpha/alpha",
            json!({"state": "closed", "merged": false})
        ),
    ]);
    // B1: this repository's pull requests in the asked state.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &open.to_string(),
                2,
                None,
            )
            .page(
                &format!("{R}/pulls?state=closed&limit=50"),
                &closed.to_string(),
                2,
                None,
            ),
    );
    cases::branch_pulls_keep_this_repository_and_the_asked_state(&fx.f).await;

    // B2: two pages, #3 on the second.
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let first = json!([pull(10, "other", C_OTHER, "org-alpha/alpha", json!({}))]);
    let second = json!([pull(3, "b", C_HEAD, "org-alpha/alpha", json!({}))]);
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &first.to_string(),
                2,
                Some(&p2),
            )
            .page(&p2[API.len() + 1..], &second.to_string(), 2, None),
    );
    cases::branch_pulls_read_every_page(&fx.f).await;

    // B3: the second page fails.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &first.to_string(),
                2,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
    );
    cases::branch_pulls_refuse_a_failed_page(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_merged_pulls_holding() {
    let merged = |number, head, merged| {
        pull(
            number,
            "b",
            head,
            "org-alpha/alpha",
            json!({"state": "closed", "merged": merged}),
        )
    };
    let p2 = format!("{API}/{R}/pulls?state=closed&limit=50&page=2");
    let first = json!([merged(7, C_OTHER, true), merged(9, C_HEAD, false)]);
    let second = json!([merged(8, C_HEAD, true)]);
    // H1: every closed pull request read; the merged one ending at the commit kept.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=closed&limit=50"),
                &first.to_string(),
                3,
                Some(&p2),
            )
            .page(&p2[API.len() + 1..], &second.to_string(), 3, None),
    );
    cases::merged_pulls_holding_keep_the_merged(&fx.f).await;
    assert!(
        fx.t.calls()
            .iter()
            .all(|c| c.contains("pulls?state=closed"))
    );

    // H2: the second page fails.
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=closed&limit=50"),
                &first.to_string(),
                3,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
    );
    cases::merged_pulls_holding_refuse_a_failed_page(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_open_pulls() {
    let rows = json!([
        pull(3, "b", C_HEAD, "org-alpha/alpha", json!({})),
        pull(4, "c", C_OTHER, "org-alpha/alpha", json!({"draft": true})),
    ]);
    let fx = forgejo(script().page(
        &format!("{R}/pulls?state=open&limit=50"),
        &rows.to_string(),
        2,
        None,
    ));
    cases::open_pulls_list_every_open_pull(&fx.f).await;

    let mut headless = pull(3, "b", C_HEAD, "org-alpha/alpha", json!({}));
    headless["head"].as_object_mut().unwrap().remove("sha");
    let fx = forgejo(script().page(
        &format!("{R}/pulls?state=open&limit=50"),
        &json!([headless]).to_string(),
        1,
        None,
    ));
    cases::open_pulls_refuse_a_row_without_identity(&fx.f).await;
}

#[tokio::test]
async fn forgejo_2b_pull_identity_account_and_comments() {
    let mut seven = pr(7, C_HEAD);
    seven["user"] = json!({"login": "fleet"});
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &seven.to_string()));
    cases::pull_identity_names_author_and_base(&fx.f).await;

    let mut eight = pr(8, C_HEAD);
    eight["user"] = json!({"login": "fleet"});
    let fx = forgejo(script().ok(&format!("{R}/pulls/7"), &eight.to_string()));
    cases::pull_identity_refuses_another_number(&fx.f).await;

    let fx = forgejo(script().ok("user", &json!({"login": "fleet"}).to_string()));
    cases::writer_login_names_the_acting_login(&fx.f).await;

    let comment = |id: Option<u64>| {
        let mut c = json!({"user": {"login": "fleet"}, "body": "x",
                           "created_at": "2026-12-03T10:00:00Z", "updated_at": "2026-12-03T10:00:00Z"});
        if let Some(id) = id {
            c["id"] = json!(id);
        }
        c
    };
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/issues/9/comments?limit=50"),
                &json!([comment(Some(11)), comment(Some(12))]).to_string(),
                2,
                None,
            )
            .page(
                &format!("{R}/issues/10/comments?limit=50"),
                &json!([comment(None)]).to_string(),
                1,
                None,
            ),
    );
    cases::comment_records_are_complete_or_an_error(&fx.f).await;
}

fn status_page(sha: Option<&str>, ok: bool) -> String {
    let mut page = json!({"total_count": 1, "statuses": [
        {"id": 1, "context": "ci", "status": if ok { "success" } else { "failure" }}
    ]});
    if let Some(sha) = sha {
        page["sha"] = json!(sha);
    }
    page.to_string()
}

/// Forgejo has statuses only, no check runs: the run-side scenarios of K1 and K2 are the
/// same status pages naming another commit or none.
#[tokio::test]
async fn forgejo_2b_checks_name_their_commit() {
    let url = format!("{R}/commits/{C_HEAD}/status?limit=50&page=1");
    let page = |sha, ok| script().reply(&url, 200, &status_page(sha, ok), Some(1), None);
    let ok = forgejo(page(Some(C_HEAD), true));
    let elsewhere = forgejo(page(Some(C_OTHER), true));
    let elsewhere2 = forgejo(page(Some(C_OTHER), true));
    cases::checks_are_of_the_asked_head(&ok.f, &elsewhere.f, &elsewhere2.f).await;
    let unnamed = forgejo(page(None, true));
    let unnamed2 = forgejo(page(None, true));
    cases::checks_must_name_their_commit(&unnamed.f, &unnamed2.f).await;
}

/// T1: the open list's second page fails; no evidence is returned.
#[tokio::test]
async fn forgejo_2b_open_pull_evidence_refuses_a_partial_list() {
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &json!([pull(1, "a", C_HEAD, "org-alpha/alpha", json!({}))]).to_string(),
                2,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
    );
    cases::open_pull_evidence_refuses_a_partial_list(&fx.f).await;
}

/// C1 (shared, unchanged) for Forgejo. C2 does not apply until #919. A verified,
/// train-headlined head by a note author is still not taken for the train's own merge,
/// because Forgejo cannot say the forge made it (PC-12; architect ruling on #832).
#[tokio::test]
async fn forgejo_2b_head_commit_reads_a_commit_or_none() {
    let commit = |verification: Value| {
        json!({"sha": C_HEAD, "author": {"login": "fleet"},
               "commit": {"message": format!("Train merge for #1 (own {C_OTHER})\n\nbody"),
                          "verification": verification},
               "parents": [{"sha": C_MAIN}, {"sha": "4".repeat(40)}]})
        .to_string()
    };
    let url = format!("{R}/git/commits/{C_HEAD}?stat=false&verification=true&files=false");
    let none = format!("{R}/git/commits/{C_OTHER}?stat=false&verification=true&files=false");
    let unsigned = json!({"verified": false, "reason": "gpg.error.not_signed_commit"});
    let fx = forgejo(script().ok(&url, &commit(unsigned)).status(&none, 404));
    cases::head_commit_reads_a_commit_or_none(&fx.f).await;
    let read = fx.f.head_commit("alpha", C_HEAD).await.unwrap().unwrap();
    assert_eq!(
        (read.signature_valid, read.signed_by_forge),
        (Some(false), None)
    );

    // Verified, train-headlined, by a note author: still not the train's merge.
    let signed = json!({"verified": true, "reason": "", "signer": {"name": "x", "email": "x@x"}});
    let fx = forgejo(script().ok(&url, &commit(signed)));
    let read = fx.f.head_commit("alpha", C_HEAD).await.unwrap().unwrap();
    assert_eq!(
        (read.signature_valid, read.signed_by_forge),
        (Some(true), None)
    );
    let authors = ["fleet".to_owned()];
    assert!(crate::table::TrainMerge::from_head(&read, 1, C_HEAD, &authors).is_none());
    // The same head with the forge's signature would be recognised: the refusal above is
    // the missing forge fact alone.
    let forged = crate::forge::HeadCommit {
        signed_by_forge: Some(true),
        ..read
    };
    assert!(crate::table::TrainMerge::from_head(&forged, 1, C_HEAD, &authors).is_some());
}

// ---------------------------------------------------------------------------------------
// The fleet-wide cases (`FleetReads`) over Forgejo-served repositories
// ---------------------------------------------------------------------------------------

use crate::forge::FleetReads;
use crate::forge::forgejo::ForgejoFleet;

struct FleetFx {
    t: Arc<Scripted>,
    fleet: ForgejoFleet,
    _dir: tempfile::TempDir,
}

/// A Forgejo fleet of `repos` under `org-alpha`, every repository on the one scripted forge.
fn fleet_of(t: Scripted, repos: &[&str], tweak: impl FnOnce(&mut crate::Settings)) -> FleetFx {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
    let t = Arc::new(t);
    let mut s = settings();
    s.repos = repos.iter().map(|r| r.to_string()).collect();
    tweak(&mut s);
    let forges = repos
        .iter()
        .map(|repo| {
            let resolved = ResolvedRepo::new(
                *repo,
                ForgeProvider::Forgejo,
                "org-alpha",
                WEB,
                API,
                format!("{WEB}/org-alpha/{repo}.git"),
            );
            let credential = RoleCredential {
                role: Some("coordinator".into()),
                token_file: Some(tok.clone()),
                landing_token_file: None,
            };
            let forge = ForgejoForge::with_transport(t.clone(), resolved, credential).unwrap();
            (repo.to_string(), forge)
        })
        .collect();
    FleetFx {
        t,
        fleet: ForgejoFleet::new(s, forges),
        _dir: dir,
    }
}

/// An open pull request's evidence reads with nothing on it: no comments, reviews,
/// signature facts or statuses.
fn quiet_evidence(t: Scripted, repo: &str, number: u64, head: &str) -> Scripted {
    let r = format!("repos/org-alpha/{repo}");
    // Reviews are listed twice: once for the reviews, once for their code comments.
    t.page(
        &format!("{r}/issues/{number}/comments?limit=50"),
        "[]",
        0,
        None,
    )
    .page(
        &format!("{r}/pulls/{number}/reviews?limit=50"),
        "[]",
        0,
        None,
    )
    .page(
        &format!("{r}/pulls/{number}/reviews?limit=50"),
        "[]",
        0,
        None,
    )
    .status(
        &format!("{r}/git/commits/{head}?stat=false&verification=true&files=false"),
        404,
    )
    .ok(
        &format!("{r}/commits/{head}/status?limit=50&page=1"),
        &json!({"sha": head, "total_count": 0, "statuses": []}).to_string(),
    )
}

/// R1: `alpha` answers with #1 (tier-2) and #2 and `main` at MAIN; `beta` does not exist.
#[tokio::test]
async fn forgejo_2b_round_lists_each_answer_and_names_the_silent() {
    let open = json!([
        pull(
            1,
            "b1",
            C_HEAD,
            "org-alpha/alpha",
            json!({"labels": [{"name": "tier-2"}]})
        ),
        pull(2, "b2", C_OTHER, "org-alpha/alpha", json!({"labels": []})),
    ]);
    let t = script()
        .ok(R, "{}")
        .status("repos/org-alpha/beta", 404)
        .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
        .page(
            &format!("{R}/pulls?state=open&limit=50"),
            &open.to_string(),
            2,
            None,
        );
    let t = quiet_evidence(t, "alpha", 1, C_HEAD);
    let t = quiet_evidence(t, "alpha", 2, C_OTHER);
    let fx = fleet_of(t, &["alpha", "beta"], |_| {});
    cases::round_lists_each_answer_and_names_the_silent(&fx.fleet).await;
    assert!(fx.t.all_authenticated());
}

/// The round carries each pull request's added and deleted lines at its head (hgl-ai#1784);
/// a pull request the forge gives no counts for has none.
#[tokio::test]
async fn forgejo_2b_round_carries_the_changed_lines_at_the_head() {
    let open = json!([
        pull(
            1,
            "b1",
            C_HEAD,
            "org-alpha/alpha",
            json!({"labels": [], "additions": 25, "deletions": 15})
        ),
        pull(2, "b2", C_OTHER, "org-alpha/alpha", json!({"labels": []})),
    ]);
    let t = script()
        .ok(R, "{}")
        .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
        .page(
            &format!("{R}/pulls?state=open&limit=50"),
            &open.to_string(),
            2,
            None,
        );
    let t = quiet_evidence(t, "alpha", 1, C_HEAD);
    let t = quiet_evidence(t, "alpha", 2, C_OTHER);
    let fx = fleet_of(t, &["alpha"], |_| {});
    let round = fx.fleet.open_pull_requests().await.unwrap();
    let pulls = round.repo("alpha").unwrap().pulls.clone().unwrap();
    assert_eq!(
        pulls.iter().map(|p| p.lines).collect::<Vec<_>>(),
        [Some((25, 15)), None]
    );
}

/// R1's allowance: Forgejo meters no reads, so a round never sets `hold`.
#[tokio::test]
async fn forgejo_2b_round_is_unmetered() {
    let fx = fleet_of(
        script()
            .ok(R, "{}")
            .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
            .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None),
        &["alpha"],
        |_| {},
    );
    let round = fx.fleet.open_pull_requests().await.unwrap();
    assert_eq!(round.allowance, crate::table::RateLimit::unmetered());
    let alpha = round.repo("alpha").unwrap();
    assert_eq!((alpha.listed, alpha.total), (0, Some(0)));
}

/// R2: the open list spans two pages and the second fails: the round is an error.
#[tokio::test]
async fn forgejo_2b_round_refuses_a_page_that_fails() {
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let fx = fleet_of(
        script()
            .ok(R, "{}")
            .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
            .page(
                &format!("{R}/pulls?state=open&limit=50"),
                &json!([pull(1, "b1", C_HEAD, "org-alpha/alpha", json!({}))]).to_string(),
                2,
                Some(&p2),
            )
            .status(&p2[API.len() + 1..], 500),
        &["alpha"],
        |s| s.gates.entry("alpha".into()).or_default().train = true,
    );
    cases::round_refuses_a_page_that_fails(&fx.fleet).await;
}

/// One open issue as Forgejo lists it.
fn issue(number: u64, title: &str, created: &str, labels: &[&str], assigned: bool) -> Value {
    json!({
        "id": 1000 + number, "number": number, "title": title, "state": "open",
        "created_at": created, "updated_at": created, "closed_at": null,
        "user": {"login": "someone"}, "pull_request": null,
        "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
        "assignees": if assigned { json!([{"login": "fleet"}]) } else { Value::Null },
    })
}

/// L1: the backlog fixture of the GitHub run (`backlog-batch`), as Forgejo lists it: the
/// same open issues, labels and creation times, so the same rendering. Each issue the
/// GitHub fixture gives no assignee count for has an assignee here (neither is unassigned).
fn backlog_fixture(now: &str, day: &str) -> Scripted {
    backlog_fixture_of(now, day, &["alpha", "beta", "gamma"])
}

/// [`backlog_fixture`] for the repositories `only`.
fn backlog_fixture_of(now: &str, day: &str, only: &[&str]) -> Scripted {
    let at = |d: &str| format!("{d}T00:00:00Z");
    let alpha = json!([
        issue(
            101,
            "Fix the parser\tfor tabs",
            "2026-01-01T10:00:00Z",
            &["codex"],
            true
        ),
        issue(
            102,
            "Claimed already",
            "2026-01-02T09:00:00Z",
            &["codex", "codex-claimed"],
            true
        ),
        issue(
            103,
            "Starter one",
            &at("2025-12-01"),
            &["good first issue"],
            false
        ),
        issue(
            104,
            "Starter two",
            &at("2025-12-02"),
            &["good first issue"],
            false
        ),
        issue(
            105,
            "Priority work",
            "2026-01-03T08:00:00Z",
            &["codex-priority", "codex"],
            true
        ),
        issue(106, "Unlabelled", &at("2025-12-03"), &[], false),
        issue(
            107,
            "Document the loop",
            "2026-01-04T12:00:00Z",
            &["codex", "documentation"],
            true
        ),
        issue(108, "Unlabelled", &at("2025-12-04"), &[], false),
        issue(109, "Unlabelled", &at("2025-12-05"), &[], false),
    ]);
    let beta = json!([
        issue(
            3,
            "Opened with alpha 101",
            "2026-01-01T10:00:00Z",
            &["codex"],
            true
        ),
        issue(
            4,
            "Waits on another issue",
            &at("2026-01-02"),
            &["codex", "codex-blocked"],
            true
        ),
        issue(
            6,
            "Waits on the owner",
            &at("2026-01-05"),
            &["codex-priority", "needs-owner"],
            false
        ),
        issue(
            8,
            "Priority without codex",
            &at("2026-01-06"),
            &["codex-priority"],
            false
        ),
        issue(9, "Unlabelled", &at("2025-12-06"), &[], false),
    ]);
    let gamma = json!([
        issue(
            20,
            "Ready at a head",
            "2025-12-31T23:00:00Z",
            &["codex", "codex-ready"],
            true
        ),
        issue(
            21,
            "Line one\r\nline two",
            "2026-01-01T10:00:00Z",
            &["codex"],
            true
        ),
        issue(22, "Unlabelled", &at("2025-12-07"), &[], false),
    ]);
    // The day's issues: alpha opened two and closed one; beta closed three; gamma opened one.
    let closed = |number: u64, created: &str| {
        let mut i = issue(number, "x", created, &[], false);
        i["state"] = json!("closed");
        i["closed_at"] = json!(now);
        i
    };
    let alpha_day = json!([
        issue(110, "x", now, &[], false),
        issue(111, "x", now, &[], false),
        closed(90, &at("2025-11-01")),
        // Updated today, opened and closed earlier: neither.
        issue(
            103,
            "Starter one",
            &at("2025-12-01"),
            &["good first issue"],
            false
        ),
    ]);
    let beta_day = json!([
        closed(1, &at("2025-11-01")),
        closed(2, &at("2025-11-02")),
        closed(5, &at("2025-11-03")),
    ]);
    let gamma_day = json!([issue(23, "x", now, &[], false)]);
    let mut t = script();
    for (repo, open, today) in [
        ("alpha", alpha, alpha_day),
        ("beta", beta, beta_day),
        ("gamma", gamma, gamma_day),
    ] {
        if !only.contains(&repo) {
            continue;
        }
        let r = format!("repos/org-alpha/{repo}");
        let n = open.as_array().unwrap().len();
        let m = today.as_array().unwrap().len();
        t = t
            .ok(&r, "{}")
            .page(
                &format!("{r}/issues?state=open&type=issues&limit=50"),
                &open.to_string(),
                n,
                None,
            )
            .page(
                &format!("{r}/issues?state=all&type=issues&since={day}T00:00:00Z&limit=50"),
                &today.to_string(),
                m,
                None,
            );
    }
    t
}

#[tokio::test]
async fn forgejo_2b_backlog_renders_exactly() {
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let fx = fleet_of(
        backlog_fixture("2026-01-05T12:00:00Z", "2026-01-05"),
        &["alpha", "beta", "gamma"],
        |_| {},
    );
    cases::backlog_renders_exactly(&fx.fleet, now, &fixture("backlog-batch.backlog")).await;
}

/// The day's samples, from the issues updated since the day began.
#[tokio::test]
async fn forgejo_backlog_samples_count_the_day() {
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let fx = fleet_of(
        backlog_fixture("2026-01-05T12:00:00Z", "2026-01-05"),
        &["alpha", "beta", "gamma"],
        |_| {},
    );
    let reading = fx.fleet.backlog(now).await.unwrap();
    let got: Vec<_> = reading
        .samples
        .iter()
        .map(|m| (m.repo.as_str(), m.date.as_str(), m.open, m.opened, m.closed))
        .collect();
    assert_eq!(
        got,
        [
            ("alpha", "20260105", 9, 2, 1),
            ("beta", "20260105", 5, 0, 3),
            ("gamma", "20260105", 3, 1, 0),
        ]
    );
    assert_eq!(reading.rate, crate::table::RateLimit::unmetered());
    assert_eq!(reading.samples[0].labels.get("good first issue"), Some(&2));
}

/// Unassigned ready issues and the screening set (`screen_intake`): the most recently
/// updated open issues, less any with a security label.
#[tokio::test]
async fn forgejo_backlog_names_unassigned_and_screenable_issues() {
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let open = json!([
        issue(1, "a", "2026-01-01T00:00:00Z", &["codex"], false),
        issue(
            2,
            "b",
            "2026-01-02T00:00:00Z",
            &["codex", "Security"],
            false
        ),
        issue(3, "c", "2026-01-03T00:00:00Z", &["codex"], true),
    ]);
    let fx = fleet_of(
        script()
            .ok(R, "{}")
            .page(
                &format!("{R}/issues?state=open&type=issues&limit=50"),
                &open.to_string(),
                3,
                None,
            )
            .page(
                &format!("{R}/issues?state=all&type=issues&since=2026-01-05T00:00:00Z&limit=50"),
                "[]",
                0,
                None,
            ),
        &["alpha"],
        |s| s.screen_intake = true,
    );
    let b = fx.fleet.backlog(now).await.unwrap().backlog;
    let alpha = |ns: &[u64]| ns.iter().map(|n| ("alpha".to_owned(), *n)).collect();
    assert_eq!(b.unassigned, alpha(&[1, 2]));
    assert_eq!(b.screenable, alpha(&[1, 3]));
}

/// A backlog with a failing list is an error, never a partial queue.
#[tokio::test]
async fn forgejo_backlog_is_complete_or_an_error() {
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let fx = fleet_of(
        script()
            .ok(R, "{}")
            .status(&format!("{R}/issues?state=open&type=issues&limit=50"), 500),
        &["alpha"],
        |_| {},
    );
    assert!(fx.fleet.backlog(now).await.is_err());
    // A repository that does not answer is named missing; whether any answered is the
    // fleet's rule (`a_mixed_fleet_backlog_answers_while_github_is_silent`).
    let fx = fleet_of(script().status(R, 404), &["alpha"], |_| {});
    assert_eq!(fx.fleet.backlog(now).await.unwrap().missing, ["alpha"]);
}

const FROM: &str = "2026-01-05T12:00:00Z";

/// The intake lists of `repo` since [`FROM`]: open pull requests, then changed issues and
/// pull requests.
fn intake_lists(t: Scripted, repo: &str, pulls: Value, issues: Value, prs: Value) -> Scripted {
    let r = format!("repos/org-alpha/{repo}");
    let n = |v: &Value| v.as_array().unwrap().len();
    t.page(
        &format!("{r}/pulls?state=open&limit=50"),
        &pulls.to_string(),
        n(&pulls),
        None,
    )
    .page(
        &format!("{r}/issues?state=open&type=issues&since={FROM}&limit=50"),
        &issues.to_string(),
        n(&issues),
        None,
    )
    .page(
        &format!("{r}/issues?state=open&type=pulls&since={FROM}&limit=50"),
        &prs.to_string(),
        n(&prs),
        None,
    )
}

fn timeline(t: Scripted, repo: &str, number: u64, events: Value) -> Scripted {
    let n = events.as_array().unwrap().len();
    t.page(
        &format!("repos/org-alpha/{repo}/issues/{number}/timeline?limit=50"),
        &events.to_string(),
        n,
        None,
    )
}

/// N1 and N2.
#[tokio::test]
async fn forgejo_2b_changes_are_complete_or_refused() {
    let from = crate::table::parse_time(FROM).unwrap();
    let fx = fleet_of(
        intake_lists(script(), "alpha", json!([]), json!([]), json!([])),
        &["alpha"],
        |_| {},
    );
    cases::nothing_changed_is_a_complete_answer(&fx.fleet, from).await;

    // N2: the second page repeats the first; the list does not advance.
    let first = format!("{R}/issues?state=open&type=issues&since={FROM}&limit=50");
    let again = format!("{API}/{first}&page=2");
    let row = json!([issue(1, "a", "2026-01-05T12:30:00Z", &[], false)]).to_string();
    let fx = fleet_of(
        script()
            .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None)
            .page(&first, &row, 2, Some(&again))
            .page(&again[API.len() + 1..], &row, 2, None),
        &["alpha"],
        |_| {},
    );
    cases::changes_that_do_not_advance_are_refused(&fx.fleet, from).await;
}

/// N3: changes come back in the configured order of the repositories, then by number.
#[tokio::test]
async fn forgejo_2b_changes_follow_the_configured_order() {
    let at = "2026-01-05T12:30:00Z";
    let t = intake_lists(
        script(),
        "zulu",
        json!([]),
        json!([issue(9, "t", at, &[], false)]),
        json!([]),
    );
    let t = timeline(t, "zulu", 9, json!([]));
    let t = intake_lists(
        t,
        "alpha",
        json!([]),
        json!([issue(3, "t", at, &[], false), issue(1, "t", at, &[], false)]),
        json!([]),
    );
    let t = timeline(t, "alpha", 3, json!([]));
    let t = timeline(t, "alpha", 1, json!([]));
    let fx = fleet_of(t, &["zulu", "alpha"], |_| {});
    let from = crate::table::parse_time(FROM).unwrap();
    cases::changes_follow_the_configured_order(
        &fx.fleet,
        from,
        &[("zulu", 9), ("alpha", 1), ("alpha", 3)],
    )
    .await;
}

/// Intake's view of a changed pull request and a reopened issue: the pull request's branch,
/// source and requested reviewers; the issue's latest reopening.
#[tokio::test]
async fn forgejo_changes_carry_pull_and_reopen_facts() {
    let at = "2026-01-05T12:30:00Z";
    let mut pr_item = issue(4, "A change", at, &["tier-2"], false);
    // Opened long ago, reopened since FROM: updated within the window.
    let mut reopened = issue(2, "Again", "2026-01-01T00:00:00Z", &[], false);
    reopened["updated_at"] = json!(at);
    pr_item["pull_request"] = json!({"merged": false});
    let pulls = json!([pull(
        4,
        "codex/q4",
        C_HEAD,
        "org-fork/alpha",
        json!({"requested_reviewers": [{"login": "r6"}]})
    )]);
    let t = intake_lists(
        script(),
        "alpha",
        pulls,
        json!([reopened]),
        json!([pr_item]),
    );
    let t = timeline(
        t,
        "alpha",
        2,
        json!([
            {"id": 70, "type": "reopen", "created_at": "2026-01-03T00:00:00Z"},
            {"id": 71, "type": "close", "created_at": "2026-01-04T00:00:00Z"},
            {"id": 72, "type": "reopen", "created_at": "2026-01-05T12:15:00Z"},
        ]),
    );
    // An item with no events: Forgejo gives its timeline as `null` with a count of zero.
    let t = t.page(
        "repos/org-alpha/alpha/issues/4/timeline?limit=50",
        "null",
        0,
        None,
    );
    let fx = fleet_of(t, &["alpha"], |_| {});
    let from = crate::table::parse_time(FROM).unwrap();
    let items = fx.fleet.changed_since(from).await.unwrap().items.unwrap();
    let (issue2, pr4) = (&items[0], &items[1]);
    assert_eq!(issue2.node.number, 2);
    let reopened = issue2.node.reopened.as_ref().unwrap();
    assert_eq!(reopened.id, format!("forgejo-reopen-72@{API}"));
    assert_eq!(
        reopened.at,
        crate::table::parse_time("2026-01-05T12:15:00Z").unwrap()
    );
    assert!(matches!(pr4.kind, crate::intake::ItemKind::Pr));
    assert_eq!(pr4.node.head_branch.as_deref(), Some("codex/q4"));
    assert!(pr4.node.cross_repository && pr4.node.review_requested);
    assert_eq!(pr4.node.labels, ["tier-2"]);
    assert_eq!(pr4.node.created.id, format!("forgejo-issue-1004@{API}"));
}

/// r16 F4: a review requested of a team alone is a requested review, as GitHub's
/// `reviewRequests` counts it; a pull request with neither has none.
#[tokio::test]
async fn forgejo_changes_count_a_team_review_request() {
    let at = "2026-01-05T12:30:00Z";
    let mut items = Vec::new();
    for n in [5, 6] {
        let mut item = issue(n, "A change", at, &[], false);
        item["pull_request"] = json!({"merged": false});
        items.push(item);
    }
    let pulls = json!([
        pull(
            5,
            "codex/q5",
            C_HEAD,
            "org-alpha/alpha",
            json!({"requested_reviewers": [], "requested_reviewers_teams": [{"name": "core"}]})
        ),
        pull(
            6,
            "codex/q6",
            C_OTHER,
            "org-alpha/alpha",
            json!({"requested_reviewers": null, "requested_reviewers_teams": []})
        ),
    ]);
    let t = intake_lists(script(), "alpha", pulls, json!([]), Value::Array(items));
    let t = timeline(timeline(t, "alpha", 5, json!([])), "alpha", 6, json!([]));
    let fx = fleet_of(t, &["alpha"], |_| {});
    let from = crate::table::parse_time(FROM).unwrap();
    let items = fx.fleet.changed_since(from).await.unwrap().items.unwrap();
    let requested: Vec<_> = items
        .iter()
        .map(|i| (i.node.number, i.node.review_requested))
        .collect();
    assert_eq!(requested, [(5, true), (6, false)]);
}

/// r16 F2: two Forgejo profiles on different instances can hold the same issue id. Their
/// openings are named by instance, so the fleet's intake cursor (`Cursor.seen`) keeps both:
/// each is announced, and neither is taken for the other.
#[tokio::test]
async fn forgejo_openings_on_two_instances_do_not_collide_in_the_intake_cursor() {
    const API_B: &str = "https://forge-b.example.test/forge/api/v1";
    let at = "2026-01-05T12:05:00Z";
    let dir = tempfile::tempdir().unwrap();
    let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
    let mut s = settings();
    s.repos = ["alpha", "beta"].map(String::from).to_vec();
    let mut forges = Vec::new();
    for (repo, api) in [("alpha", API), ("beta", API_B)] {
        // The same Forgejo id (1003) for #3 on each instance.
        let t = intake_lists(
            Scripted::new(api),
            repo,
            json!([]),
            json!([issue(3, "t", at, &[], false)]),
            json!([]),
        );
        let t = timeline(t, repo, 3, json!([]));
        let web = api.trim_end_matches("/api/v1");
        let resolved = ResolvedRepo::new(
            repo,
            ForgeProvider::Forgejo,
            "org-alpha",
            web,
            api,
            format!("{web}/org-alpha/{repo}.git"),
        );
        let credential = RoleCredential {
            role: Some("coordinator".into()),
            token_file: Some(tok.clone()),
            landing_token_file: None,
        };
        forges.push((
            repo.to_string(),
            ForgejoForge::with_transport(Arc::new(t), resolved, credential).unwrap(),
        ));
    }
    let fleet = ForgejoFleet::new(s.clone(), forges);
    let until = crate::table::parse_time("2026-01-05T12:15:00Z").unwrap();
    let round = crate::intake::Round::load(None, until).await.unwrap();
    let from = round.from().unwrap();
    assert_eq!(from, crate::table::parse_time(FROM).unwrap());
    let items = fleet.changed_since(from).await.unwrap().items.unwrap();
    let ids: Vec<_> = items.iter().map(|i| i.node.created.id.clone()).collect();
    assert_eq!(
        ids,
        [
            format!("forgejo-issue-1003@{API}"),
            format!("forgejo-issue-1003@{API_B}")
        ]
    );
    let mut out = Vec::new();
    round.finish(None, &s, items, &mut out).await.unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("alpha#3 [new issue]"), "{out}");
    assert!(out.contains("beta#3 [new issue]"), "{out}");
}

/// X1: an accepted credential reads the account; a refused one is `Auth`.
#[tokio::test]
async fn forgejo_2b_access_is_checked() {
    let allowed = fleet_of(
        script().ok("user", &json!({"login": "fleet"}).to_string()),
        &["alpha"],
        |_| {},
    );
    let denied = fleet_of(script().status("user", 401), &["alpha"], |_| {});
    cases::access_is_checked(&allowed.fleet, &denied.fleet).await;
}

/// R3 does not apply: Forgejo meters no reads, so there is no reset to report, and no
/// request is made for one.
#[tokio::test]
async fn forgejo_read_resume_at_is_none() {
    let fx = fleet_of(script(), &["alpha"], |_| {});
    assert_eq!(fx.fleet.read_resume_at().await, None);
    assert!(fx.t.calls().is_empty());
}

// ---------------------------------------------------------------------------------------
// A mixed fleet: GitHub and Forgejo subsets answering as one
// ---------------------------------------------------------------------------------------

/// FORGE-2, FORGE-12: `alpha` and `gamma` on GitHub, `beta` on Forgejo. Intake's changes
/// come back as one answer in the configured order, whichever provider read them.
#[tokio::test]
async fn a_mixed_fleet_answers_intake_as_one() {
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let at = "2026-01-05T12:30:00Z";
    let node = |number: u64| {
        json!({"id": format!("I_{number}"), "number": number, "title": "t",
            "createdAt": at, "updatedAt": at, "author": {"login": "someone"},
            "assignees": {"totalCount": 0}, "labels": {"nodes": []},
            "timelineItems": {"nodes": []}})
    };
    // r0, r1: alpha's issues and pull requests; r2, r3: gamma's.
    let mut changes = crate::testutil::empty_intake(2);
    changes["data"]["r0"]["items"]["nodes"] = json!([node(5)]);
    changes["data"]["r2"]["items"]["nodes"] = json!([node(1)]);
    let gh = FakeGh::default().on("query Intake", &changes.to_string());
    let mut subset = s.clone();
    subset.repos = ["alpha", "gamma"].map(String::from).to_vec();
    let github = crate::forge::github::GithubFleet::new(
        &gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap();
    let t = intake_lists(
        script(),
        "beta",
        json!([]),
        json!([issue(2, "t", at, &[], false), issue(7, "t", at, &[], false)]),
        json!([]),
    );
    let t = timeline(t, "beta", 2, json!([]));
    let t = timeline(t, "beta", 7, json!([]));
    let fx = fleet_of(t, &["beta"], |_| {});
    let fleet = crate::forge::Fleet::from_parts(&s, Some(github), Some(fx.fleet));
    let from = crate::table::parse_time(FROM).unwrap();
    cases::changes_follow_the_configured_order(
        &fleet,
        from,
        &[("alpha", 5), ("beta", 2), ("beta", 7), ("gamma", 1)],
    )
    .await;
}

/// The backlogs of a mixed fleet as one: one queue (priority, then ready, oldest first,
/// then `queue_priority`), every count and set joined, samples and missing repositories in
/// the configured order, and the metered allowance.
#[test]
fn a_mixed_fleet_answers_the_backlog_as_one() {
    use crate::backlog::{Backlog, QueueRow, Reading};
    use hgl_ai_proto::MetricsSample;
    let order = ["alpha", "beta", "gamma", "delta"]
        .map(String::from)
        .to_vec();
    let row = |repo: &str, number: u64, priority: bool, created: &str| QueueRow {
        repo: repo.into(),
        number,
        priority,
        created: created.into(),
        title: format!("{repo} {number}"),
    };
    let sample = |repo: &str| MetricsSample {
        repo: repo.into(),
        date: "20260105".into(),
        open: 1,
        opened: 0,
        closed: 0,
        labels: Default::default(),
        taken_at: "20260105T120000Z".into(),
    };
    let metered = crate::table::RateLimit {
        limit: 5000,
        cost: 1,
        remaining: 4000,
        reset_at: "2100-01-01T00:00:00Z".into(),
    };
    let reading = |rows: Vec<QueueRow>, repos: &[&str], missing: &[&str], rate| Reading {
        backlog: Backlog {
            read: "20260105T120000Z".into(),
            open: repos.iter().map(|r| (r.to_string(), 1)).collect(),
            queue: rows,
            unassigned: repos.iter().map(|r| (r.to_string(), 1)).collect(),
            ..Backlog::default()
        },
        samples: repos.iter().rev().map(|r| sample(r)).collect(),
        rate,
        missing: missing.iter().map(|r| r.to_string()).collect(),
    };
    let github = reading(
        vec![
            row("gamma", 1, true, "20260103T000000Z"),
            row("alpha", 3, false, "20260102T000000Z"),
        ],
        &["alpha", "gamma"],
        &["delta"],
        metered.clone(),
    );
    let forgejo = reading(
        vec![
            row("beta", 4, true, "20260104T000000Z"),
            row("beta", 2, false, "20260101T000000Z"),
        ],
        &["beta"],
        &[],
        crate::table::RateLimit::unmetered(),
    );
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let merged = crate::forge::merge_backlogs(
        &order,
        &["alpha".to_owned()],
        now,
        vec![forgejo.clone(), github.clone()],
    )
    .unwrap();
    assert_eq!(merged.backlog.read, "20260105T120000Z");
    let queue: Vec<(&str, u64)> = merged
        .backlog
        .queue
        .iter()
        .map(|q| (q.repo.as_str(), q.number))
        .collect();
    assert_eq!(
        queue,
        [("gamma", 1), ("beta", 4), ("alpha", 3), ("beta", 2)]
    );
    assert_eq!(merged.backlog.priority, ["alpha"]);
    assert_eq!(merged.backlog.open.len(), 3);
    assert_eq!(merged.backlog.unassigned.len(), 3);
    let samples: Vec<&str> = merged.samples.iter().map(|m| m.repo.as_str()).collect();
    assert_eq!(samples, ["alpha", "beta", "gamma"]);
    assert_eq!(merged.missing, ["delta"]);
    assert_eq!(merged.rate, metered);

    // A queue row whose time does not read back is an error, not a guess.
    let mut odd = forgejo.clone();
    odd.backlog.queue[0].created = "yesterday".into();
    assert!(crate::forge::merge_backlogs(&order, &[], now, vec![github.clone(), odd]).is_err());
    // No configured repository answering is the fleet's error, whichever provider was silent.
    let silent = |repos: &[&str]| reading(vec![], &[], repos, crate::table::RateLimit::unmetered());
    let none = crate::forge::merge_backlogs(
        &order,
        &[],
        now,
        vec![silent(&["alpha", "gamma", "delta"]), silent(&["beta"])],
    );
    assert!(none.is_err());
}

/// U1 (R3's complement, architect ruling on #832, comment 31289): Forgejo meters no reads,
/// so every reading is unmetered and there is no reset.
#[tokio::test]
async fn forgejo_2b_unmetered_reads_report_no_reset() {
    let now = "2026-01-05T12:00:00Z";
    // The round and the backlog each probe the repository; the round and intake each list
    // its open pull requests (intake's lists come from `intake_lists`, since FROM = now).
    let t = script()
        .ok(R, "{}")
        .ok(R, "{}")
        .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
        .page(&format!("{R}/pulls?state=open&limit=50"), "[]", 0, None)
        .page(
            &format!("{R}/issues?state=open&type=issues&limit=50"),
            "[]",
            0,
            None,
        )
        .page(
            &format!("{R}/issues?state=all&type=issues&since=2026-01-05T00:00:00Z&limit=50"),
            "[]",
            0,
            None,
        );
    let t = intake_lists(t, "alpha", json!([]), json!([]), json!([]));
    let fx = fleet_of(t, &["alpha"], |_| {});
    let now = crate::table::parse_time(now).unwrap();
    cases::unmetered_reads_report_no_reset(&fx.fleet, now).await;
}

/// GitHub reading `alpha` and `gamma` of the fleet fixture, as one batch for that subset:
/// the fixture's batches cut to those two repositories (its `r0` and `r2`).
fn github_alpha_gamma<'g>(
    gh: &'g FakeGh,
    s: &crate::Settings,
) -> crate::forge::github::GithubFleet<'g, FakeGh> {
    let mut subset = s.clone();
    subset.repos = ["alpha", "gamma"].map(String::from).to_vec();
    crate::forge::github::GithubFleet::new(
        gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap()
}

/// The backlog fixture's GitHub batch for `alpha` and `gamma` only.
fn backlog_batch_alpha_gamma() -> String {
    let full: Value = serde_json::from_str(&fixture("backlog-batch.json")).unwrap();
    let d = &full["data"];
    json!({"data": {
        "rateLimit": d["rateLimit"],
        "r0": d["r0"], "opened0": d["opened0"], "closed0": d["closed0"],
        "r1": d["r2"], "opened1": d["opened2"], "closed1": d["closed2"],
    }})
    .to_string()
}

/// r16 L1/T2 parity: the backlog counts issues only, as GitHub does. A pull request in
/// Forgejo's `type=issues` answer is refused, never counted as an open issue.
#[tokio::test]
async fn forgejo_backlog_refuses_a_pull_request_counted_as_an_issue() {
    let mut row = issue(4, "A change", "2026-01-05T08:00:00Z", &[], false);
    row["pull_request"] = json!({"merged": false});
    let t = script().ok(R, &json!({"name": "alpha"}).to_string()).page(
        &format!("{R}/issues?state=open&type=issues&limit=50"),
        &json!([issue(3, "t", "2026-01-05T08:00:00Z", &[], false), row]).to_string(),
        2,
        None,
    );
    let fx = fleet_of(t, &["alpha"], |_| {});
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let err = fx.fleet.backlog(now).await.err().unwrap();
    assert!(
        matches!(&err, Error::Response { msg, .. } if msg.contains("a pull request in the issue list")),
        "{err:?}"
    );
}

/// L1 over a mixed fleet (architect's suggestion, doc2's merge rule 3): `alpha` and `gamma`
/// on GitHub, `beta` on Forgejo, render the same bytes as the all-GitHub run of the fleet
/// fixture.
#[tokio::test]
async fn a_mixed_fleet_backlog_renders_the_all_github_bytes() {
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let gh = FakeGh::default().on("query Backlog", &backlog_batch_alpha_gamma());
    let fx = fleet_of(
        backlog_fixture_of("2026-01-05T12:00:00Z", "2026-01-05", &["beta"]),
        &["beta"],
        |_| {},
    );
    let fleet =
        crate::forge::Fleet::from_parts(&s, Some(github_alpha_gamma(&gh, &s)), Some(fx.fleet));
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    cases::backlog_renders_exactly(&fleet, now, &fixture("backlog-batch.backlog")).await;
}

/// doc2's merge rule 1: GitHub's subset is silent while Forgejo's answers: the backlog is
/// Forgejo's, with the GitHub repositories named missing; all silent is an error.
#[tokio::test]
async fn a_mixed_fleet_backlog_answers_while_github_is_silent() {
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let silent = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4000, "resetAt": "2100-01-01T00:00:00Z", "limit": 5000},
        "r0": null, "r1": null,
    }})
    .to_string();
    let gh = FakeGh::default().on("query Backlog", &silent);
    let fx = fleet_of(
        backlog_fixture_of("2026-01-05T12:00:00Z", "2026-01-05", &["beta"])
            .status("repos/org-alpha/beta", 404),
        &["beta"],
        |_| {},
    );
    let fleet =
        crate::forge::Fleet::from_parts(&s, Some(github_alpha_gamma(&gh, &s)), Some(fx.fleet));
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    let reading = fleet.backlog(now).await.unwrap();
    assert_eq!(reading.missing, ["alpha", "gamma"]);
    assert_eq!(reading.backlog.open.keys().collect::<Vec<_>>(), ["beta"]);
    assert!(reading.backlog.queue.iter().all(|q| q.repo == "beta"));
    // Then `beta` too is silent: no configured repository answered.
    assert!(fleet.backlog(now).await.is_err());
}

/// PC-22 (architect ruling on #832): when the Forgejo subset fails, each entry of a mixed
/// fleet is an error, never GitHub's part alone.
#[tokio::test]
async fn a_mixed_fleet_refuses_when_one_provider_fails() {
    let mut s = settings();
    s.repos = ["alpha", "beta"].map(String::from).to_vec();
    let gh = FakeGh::default()
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on(
            "query Intake",
            &crate::testutil::empty_intake(1).to_string(),
        )
        .on("auth status", "")
        .on("graphql", &fixture("coord-batch.json"));
    let mut subset = s.clone();
    subset.repos = vec!["alpha".into()];
    let github = crate::forge::github::GithubFleet::new(
        &gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap();
    let beta = "repos/org-alpha/beta";
    let fx = fleet_of(
        script()
            .status(beta, 500)
            .status(beta, 500)
            .status(&format!("{beta}/pulls?state=open&limit=50"), 500)
            .status("user", 500),
        &["beta"],
        |_| {},
    );
    let fleet = crate::forge::Fleet::from_parts(&s, Some(github), Some(fx.fleet));
    let now = crate::table::parse_time("2026-01-05T12:00:00Z").unwrap();
    assert!(fleet.open_pull_requests().await.is_err());
    assert!(fleet.backlog(now).await.is_err());
    assert!(fleet.changed_since(now).await.is_err());
    assert!(fleet.check_access().await.is_err());
    // GitHub's part was read each time: the refusal is the Forgejo part's.
    assert!(gh.calls().iter().any(|c| c.contains("auth status")));
}

/// PC-22: GitHub's intake scan pauses (its allowance ran low mid-pagination): the merged
/// reading is no complete scan, even though Forgejo's part is complete.
#[tokio::test]
async fn a_mixed_fleet_intake_pauses_with_any_provider() {
    let mut s = settings();
    s.repos = ["alpha", "beta"].map(String::from).to_vec();
    let at = "2026-01-05T12:30:00Z";
    let mut paused = crate::testutil::empty_intake(1);
    paused["data"]["rateLimit"]["remaining"] = json!(s.hold_below);
    paused["data"]["r0"]["items"] = json!({
        "pageInfo": {"hasNextPage": true, "endCursor": "c1"},
        "nodes": [crate::testutil::intake_node(
            5,
            crate::table::parse_time(at).unwrap(),
            crate::table::parse_time(at).unwrap(),
        )],
    });
    let gh = FakeGh::default().on("query Intake", &paused.to_string());
    let mut subset = s.clone();
    subset.repos = vec!["alpha".into()];
    let github = crate::forge::github::GithubFleet::new(
        &gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap();
    let t = intake_lists(
        script(),
        "beta",
        json!([]),
        json!([issue(2, "t", at, &[], false)]),
        json!([]),
    );
    let t = timeline(t, "beta", 2, json!([]));
    let fx = fleet_of(t, &["beta"], |_| {});
    let fleet = crate::forge::Fleet::from_parts(&s, Some(github), Some(fx.fleet));
    let reading = fleet
        .changed_since(crate::table::parse_time(FROM).unwrap())
        .await
        .unwrap();
    assert!(reading.items.is_none());
    assert_ne!(reading.rate, crate::table::RateLimit::unmetered());
}

/// A mixed fleet's reset is the latest any provider reports: GitHub's (Forgejo has none).
#[tokio::test]
async fn a_mixed_fleet_resumes_at_the_metered_reset() {
    let mut s = settings();
    s.repos = ["alpha", "beta"].map(String::from).to_vec();
    let gh = FakeGh::default().on(
        "rate_limit",
        r#"{"resources":{"graphql":{"reset":4102444800}}}"#,
    );
    let mut subset = s.clone();
    subset.repos = vec!["alpha".into()];
    let github = crate::forge::github::GithubFleet::new(
        &gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap();
    let fx = fleet_of(script(), &["beta"], |_| {});
    let fleet = crate::forge::Fleet::from_parts(&s, Some(github), Some(fx.fleet));
    assert_eq!(
        fleet.read_resume_at().await,
        crate::table::parse_time("2100-01-01T00:00:00Z")
    );
}

/// F1 point 5 (architect ruling on #832): the Forgejo subset reads each repository under its
/// own resolved API and role credential; GitHub's one-owner, one-API, one-credential batch
/// limit does not apply to it.
#[test]
fn a_forgejo_fleet_spans_apis_owners_and_credentials() {
    let mut s = settings();
    s.repos = ["alpha", "beta"].map(String::from).to_vec();
    for (repo, owner, base) in [
        ("alpha", "org-alpha", "https://forge.example.test/a"),
        ("beta", "org-beta", "https://forge.example.test/b"),
    ] {
        let resolved = ResolvedRepo::new(
            repo,
            ForgeProvider::Forgejo,
            owner,
            base,
            format!("{base}/api/v1"),
            format!("{base}/{owner}/{repo}.git"),
        );
        s.resolved_repos.insert(repo.into(), resolved);
        s.repo_credentials.insert(
            repo.into(),
            RoleCredential {
                role: Some(format!("coordinator-{repo}")),
                token_file: None,
                landing_token_file: None,
            },
        );
    }
    let gh = FakeGh::default();
    assert!(crate::forge::for_fleet(&gh, &s).is_ok());
    assert!(gh.calls().is_empty());
}

/// T2 over a mixed fleet (architect's suggestion; controller seq 24603): the coordinator
/// fixture fleet with `beta` on Forgejo renders the all-GitHub table, row for row. The one
/// difference is two detail lines: the GitHub fixture gives beta's checks as a rollup state
/// without counts, where Forgejo's statuses carry them (1 of 1 passed for #3, 0 of 1 for #5).
#[tokio::test]
async fn a_mixed_fleet_round_renders_the_all_github_rows() {
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    s.review_bot = "chatgpt-codex-connector".into();
    s.note_authors = vec!["octo".into()];
    // GitHub: the fixture batch cut to `alpha` and `gamma` (its `r0` and `r2`).
    let full: Value = serde_json::from_str(&fixture("coord-batch.json")).unwrap();
    let d = &full["data"];
    let cut = json!({"data": {"rateLimit": d["rateLimit"], "r0": d["r0"], "r1": d["r2"]}});
    let gh = FakeGh::default().on("graphql", &cut.to_string());
    // Forgejo: `beta` as the fixture has it, through Forgejo's REST shapes.
    let b = "repos/org-alpha/beta";
    let bot = "chatgpt-codex-connector";
    let state = |sha: &str, status: &str, findings: &str| {
        format!(
            "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {{\"code_review\":{{\"commit_sha\":\"{sha}\",\"has_any_findings\":{findings},\"has_unresolved_findings\":{findings},\"status\":\"{status}\"}},\"security_review\":{{\"commit_sha\":null,\"has_any_findings\":null,\"has_unresolved_findings\":null,\"status\":null}}}} -->\n"
        )
    };
    let comment = |id: u64, body: String, at: &str| {
        json!({"id": id, "user": {"login": bot}, "body": body,
               "created_at": at, "updated_at": at})
    };
    let pull = |number: u64, head: &str| {
        json!({
            "number": number, "state": "open", "draft": false, "merged": false,
            "head": {"ref": format!("codex/{number}-x"), "sha": head,
                     "repo": {"full_name": "org-alpha/beta"}},
            "base": {"ref": "main", "repo": {"full_name": "org-alpha/beta"}},
            "labels": [], "body": "",
            "html_url": format!("{WEB}/org-alpha/beta/pulls/{number}"),
        })
    };
    let (h3, h5) = ("a3".repeat(20), "b5".repeat(20));
    let prs = [
        (
            3,
            h3.clone(),
            json!([
                comment(106, state(&"9".repeat(40), "completed", "false"), "2026-01-05T08:00:00Z"),
                comment(
                    107,
                    "You have reached your Codex usage limits for code reviews. You can see your limits in the Codex usage dashboard.".into(),
                    "2026-01-05T08:05:00Z",
                ),
            ]),
            "success",
        ),
        (
            5,
            h5.clone(),
            json!([comment(108, state(&h5, "running", "null"), "2026-01-05T10:00:00Z")]),
            "pending",
        ),
    ];
    let mut t = script()
        .ok(b, "{}")
        .status(&format!("{b}/branches/main"), 404)
        .page(
            &format!("{b}/pulls?state=open&limit=50"),
            &json!([pull(3, &h3), pull(5, &h5)]).to_string(),
            2,
            None,
        );
    for (number, head, comments, status) in prs {
        let n = comments.as_array().unwrap().len();
        t = t
            .page(
                &format!("{b}/issues/{number}/comments?limit=50"),
                &comments.to_string(),
                n,
                None,
            )
            .page(
                &format!("{b}/pulls/{number}/reviews?limit=50"),
                "[]",
                0,
                None,
            )
            .page(
                &format!("{b}/pulls/{number}/reviews?limit=50"),
                "[]",
                0,
                None,
            )
            .status(
                &format!("{b}/git/commits/{head}?stat=false&verification=true&files=false"),
                404,
            )
            .reply(
                &format!("{b}/commits/{head}/status?limit=50&page=1"),
                200,
                &json!({"sha": head, "total_count": 1,
                        "statuses": [{"id": number, "context": "ci", "status": status}]})
                .to_string(),
                Some(1),
                None,
            );
    }
    let fx = fleet_of(t, &["beta"], |_| {});
    let mut subset = s.clone();
    subset.repos = ["alpha", "gamma"].map(String::from).to_vec();
    let github = crate::forge::github::GithubFleet::new(
        &gh,
        subset,
        &RoleCredential {
            role: None,
            token_file: None,
            landing_token_file: None,
        },
    )
    .unwrap();
    let fleet = crate::forge::Fleet::from_parts(&s, Some(github), Some(fx.fleet));
    let mut expected = String::new();
    for line in fixture("coord-batch.prs").lines() {
        expected.push_str(line);
        expected.push('\n');
        if line.starts_with(&format!("beta\t3\t{h3}\t")) {
            expected.push_str("# pr\tbeta\t3\t1\t1\n");
        }
        if line.starts_with(&format!("beta\t5\t{h5}\t")) {
            expected.push_str("# pr\tbeta\t5\t0\t1\n");
        }
    }
    cases::round_renders_exactly(&fleet, &s, "20260105T120000Z", &expected).await;
}

/// Found by the live fleet comparison: a round with no metered allowance (Forgejo alone)
/// publishes no `# cost`/`# limit` lines, rather than `remaining 18446744073709551615`,
/// and the table reads back as written.
#[test]
fn an_unmetered_round_publishes_no_allowance() {
    let table = crate::table::Table {
        read: "20260105T120000Z".into(),
        rate: Some(crate::table::RateLimit::unmetered()),
        rows: Vec::new(),
        conflicts: None,
    };
    let text = table.render();
    assert_eq!(text, "# read 20260105T120000Z\n");
    assert_eq!(crate::table::Table::parse(&text).render(), text);
}

/// The list pager reads `Link` through the shared RFC 8288 parser (#959): an unquoted
/// `rel=next` is followed, and a malformed header refuses the list rather than ending it early.
#[tokio::test]
async fn forgejo_pager_follows_unquoted_next_and_refuses_a_malformed_link() {
    let first_url = format!("{R}/pulls?state=open&limit=50");
    let p2 = format!("{API}/{R}/pulls?state=open&limit=50&page=2");
    let first = json!([pull(10, "other", C_OTHER, "org-alpha/alpha", json!({}))]).to_string();
    let second = json!([pull(3, "b", C_HEAD, "org-alpha/alpha", json!({}))]).to_string();
    let unquoted = forgejo(
        script()
            .reply(
                &first_url,
                200,
                &first,
                Some(2),
                Some(&format!("<{p2}>; rel=next")),
            )
            .page(&p2[API.len() + 1..], &second, 2, None),
    );
    let pulls = unquoted.f.open_pulls("alpha").await.unwrap();
    assert_eq!(
        pulls.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![10, 3]
    );

    let malformed = forgejo(script().reply(
        &first_url,
        200,
        &first,
        Some(2),
        Some(&format!("<{p2}; rel=\"next\"")),
    ));
    let err = malformed.f.open_pulls("alpha").await.unwrap_err();
    assert!(
        matches!(&err, Error::Response { msg, .. } if msg.contains("malformed Link header")),
        "{err:?}"
    );
}

#[tokio::test]
async fn forgejo_2d_gitlink() {
    let at = |path: &str| format!("{R}/contents/{path}?ref={C_HEAD}");
    let fx = forgejo(
        script()
            .ok(
                &at("lib/sub"),
                &json!({"type": "submodule", "sha": C_OTHER}).to_string(),
            )
            .ok(
                &at("README"),
                &json!({"type": "file", "sha": C_MAIN}).to_string(),
            )
            .status(&at("gone"), 404)
            .ok(&at("bad"), &json!({"type": "submodule"}).to_string())
            .ok(
                &at("deps/c%2B%2B"),
                &json!({"type": "submodule", "sha": C_MAIN}).to_string(),
            ),
    );
    cases::gitlink_reads_a_submodule_pin(&fx.f).await;
    let fx = forgejo(script());
    cases::gitlink_refuses_an_unsafe_query(&fx.f).await;
    assert!(fx.t.calls().is_empty(), "{:?}", fx.t.calls());
}

#[tokio::test]
async fn forgejo_926_file_at_and_moved_past() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let at = |path: &str| format!("{R}/contents/{path}?ref={C_HEAD}");
    let fx = forgejo(
        script()
            .ok(
                &at("release.toml"),
                &json!({"type": "file", "encoding": "base64", "sha": C_OTHER,
                    "content": STANDARD.encode("x = 1\n")})
                .to_string(),
            )
            .status(&at("gone.toml"), 404)
            .ok(
                &at("link"),
                &json!({"type": "symlink", "sha": C_OTHER, "target": "x"}).to_string(),
            )
            .ok(
                &at("bad"),
                &json!({"type": "file", "encoding": "base64", "sha": C_OTHER, "content": "%%"})
                    .to_string(),
            )
            .counted(C_MAIN, C_HEAD, 2)
            .counted(C_OTHER, C_HEAD, 0),
    );
    cases::file_at_reads_a_file_or_none(&fx.f).await;
    cases::moved_past_says_whether_main_has_more(&fx.f).await;
    let fx = forgejo(script());
    cases::file_at_refuses_an_unsafe_query(&fx.f).await;
    assert!(fx.t.calls().is_empty(), "{:?}", fx.t.calls());
}

#[tokio::test]
async fn forgejo_926_inline_comments() {
    let fx = forgejo(
        script()
            .page(
                &format!("{R}/pulls/7/reviews?limit=50"),
                &json!([{"id": 10, "comments_count": 2}]).to_string(),
                1,
                None,
            )
            .ok(
                &format!("{R}/pulls/7/reviews/10/comments"),
                &json!([
                    {"id": 200, "body": "a finding", "path": "lib.rs", "position": 12,
                     "original_position": 0, "original_commit_id": C_HEAD,
                     "user": {"login": "bot"}, "created_at": "2026-01-01T00:00:00Z"},
                    {"id": 201, "body": "a reply", "path": "lib.rs", "position": 12,
                     "original_position": 0, "original_commit_id": C_HEAD,
                     "user": {"login": "owner"}, "created_at": "2026-01-01T00:01:00Z"},
                ])
                .to_string(),
            ),
    );
    cases::inline_comments_name_the_opening_comment(&fx.f).await;
}

#[tokio::test]
async fn forgejo_926_config_reads_are_bounded() {
    let commit_url =
        |sha: &str| format!("{R}/git/commits/{sha}?stat=false&verification=false&files=false");
    let fx = forgejo(
        script()
            .ok(&format!("{R}/branches/main"), &branch(C_MAIN))
            .ok(
                &commit_url(C_HEAD),
                &commit(C_HEAD, &[C_MAIN, C_OTHER]).to_string(),
            )
            .ok(
                &commit_url(C_OTHER),
                &crate::forge::conformance_2b::oversize_commit(C_OTHER),
            ),
    );
    cases::config_reads_are_bounded(&fx.f).await;
}

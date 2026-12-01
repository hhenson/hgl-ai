use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_owner::{Thread, ThreadKind, ThreadState};
use serde::Deserialize;
use serde_json::Value;

use super::Pr;
use crate::exec::{self, Gh};
use crate::{Error, Result, Settings, authors, invalid, redacted_gh_error, state, tier};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerQuestion {
    Label,
    Thread,
}

impl OwnerQuestion {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Label => "an owner-question label is present on the PR or an associated issue",
            Self::Thread => "an owner question is open for the PR or an associated issue",
        }
    }
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

pub(super) async fn check<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: &Pr,
    labels: &[String],
    closes: Option<u64>,
) -> Result<Option<OwnerQuestion>> {
    let pages = tier::closing_issue_pages(gh, s, repo, pr.number)
        .await
        .map_err(redacted_gh_error(
            "reading closing issues for the owner gate",
        ))?;
    let full = s.full(repo).to_ascii_lowercase();
    let mut scope = BTreeSet::from([(full.clone(), pr.number)]);
    for page in pages {
        let linked = page
            .pointer("/data/repository/pullRequest/closingIssuesReferences")
            .ok_or_else(|| invalid("missing closing issues for the owner gate"))?;
        if linked
            .pointer("/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            .is_none()
        {
            return Err(invalid(
                "unreadable closing-issue pagination for the owner gate",
            ));
        }
        scope.extend(
            tier::linked_issues(linked.get("nodes").unwrap_or(&Value::Null)).map_err(
                redacted_gh_error("reading closing issues for the owner gate"),
            )?,
        );
    }

    let bus = bus.ok_or_else(|| invalid("no hub connection to read owner questions"))?;
    scope.extend(closes.map(|number| (full.clone(), number)));
    let mut branch_only = None;
    let source = pr
        .head_repo
        .as_deref()
        .filter(|repo| valid_issue_repo(repo))
        .ok_or_else(|| invalid("missing or invalid PR source repository for the owner gate"))?;
    if source.eq_ignore_ascii_case(&full) {
        let trees = bus.trees_strict().await?;
        let tasks = state::registered_pr_tasks(&trees, repo, &pr.branch, pr.number);
        let ledger = authors::read(bus, repo, pr.number).await?;
        scope.extend(
            tasks
                .map(|tree| tree.task.issue)
                .chain(ledger.tasks)
                .map(|number| (full.clone(), number)),
        );
        if let Some(number) = state::issue_from_branch(&pr.branch, &s.branch_prefix) {
            let issue = (full, number);
            if scope.insert(issue.clone()) {
                branch_only = Some(issue);
            }
        }
    }

    for issue @ (full, number) in &scope {
        if !valid_issue_repo(full) || *number == 0 {
            return Err(invalid(
                "invalid repository or issue in owner-question scope",
            ));
        }
        if !labels.is_empty() {
            match has_question_label(gh, full, *number, labels).await {
                Ok(true) => return Ok(Some(OwnerQuestion::Label)),
                Ok(false) => (),
                // A branch guess can lack a GitHub issue but still have a hub question.
                Err(Error::BoundedReadNotFound) if branch_only.as_ref() == Some(issue) => (),
                Err(error) => {
                    return Err(redacted_gh_error("reading owner-question labels")(error));
                }
            }
        }
    }
    let threads = bus.threads_strict::<Thread>().await?;
    Ok(threads
        .iter()
        .any(|t| is_open_question(t, s, &scope))
        .then_some(OwnerQuestion::Thread))
}

fn valid_issue_repo(full: &str) -> bool {
    full.split_once('/').is_some_and(|(owner, repo)| {
        hgl_ai_proto::build::check_repo(owner).is_ok()
            && hgl_ai_proto::build::check_repo(repo).is_ok()
    })
}

async fn has_question_label<G: Gh>(
    gh: &G,
    full: &str,
    number: u64,
    labels: &[String],
) -> Result<bool> {
    let path = format!("repos/{full}/issues/{number}/labels?per_page=100");
    let text = gh.read_bounded(&path, true, 1024 * 1024).await?;
    let pages = exec::parse_stream("owner-question labels", &text)
        .map_err(redacted_gh_error("reading owner-question labels"))?;
    if pages.is_empty() {
        return Err(invalid("missing owner-question labels page"));
    }
    for page in pages {
        let found = serde_json::from_value::<Vec<Label>>(page)
            .map_err(|_| invalid("unreadable owner-question labels"))?;
        if found.iter().any(|label| {
            labels
                .iter()
                .any(|name| label.name.eq_ignore_ascii_case(name))
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_open_question(thread: &Thread, s: &Settings, scope: &BTreeSet<(String, u64)>) -> bool {
    if thread.kind != ThreadKind::Question || thread.state != ThreadState::Open {
        return false;
    }
    let Some((repo, number)) = thread
        .issue
        .as_deref()
        .and_then(|issue| issue.rsplit_once('#'))
    else {
        return false;
    };
    let Ok(number) = number.parse() else {
        return false;
    };
    let full = if repo.contains('/') {
        repo.to_owned()
    } else {
        s.full(repo)
    };
    scope.contains(&(full.to_ascii_lowercase(), number))
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::gate::{self, Kind, Opts};
    use crate::live_tests::{bus, hub};
    use crate::testutil::{json as fixture, settings, without_receipts};
    use crate::train::{Car, CarGate, GateAdapter, Inspect};

    const REPO: &str = "alpha";
    const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
    const NOT_FOUND: &str = "gh: Not Found (HTTP 404)";
    const NEEDS_OWNER: &str = r#"[{"name":"needs-owner"}]"#;

    fn pr() -> Pr {
        Pr::from_rest(&fixture("pr-open.json")).unwrap()
    }

    fn github(pr_labels: &str, issue_labels: &str) -> FakeGh {
        FakeGh::default()
            .on(
                "closingIssuesReferences",
                &json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{
                    "pageInfo":{"hasNextPage":false},
                    "nodes":[{"number":42,"repository":{"nameWithOwner":"hhenson/beta"}}]
                }}}}})
                .to_string(),
            )
            .on("repos/hhenson/alpha/issues/7/labels?", pr_labels)
            .on("repos/hhenson/beta/issues/42/labels?", issue_labels)
    }

    #[tokio::test]
    async fn configured_labels_block_on_the_pr_and_closing_issues() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let s = settings();
        let custom = r#"[{"name":"ask-owner"}]"#;
        for (pr_labels, issue_labels, configured) in [
            (NEEDS_OWNER, "[]", "needs-owner"),
            ("[]", custom, "ask-owner"),
        ] {
            assert_eq!(
                check(
                    &github(pr_labels, issue_labels).on("issues/980/labels?", "[]"),
                    &s,
                    Some(&bus),
                    REPO,
                    &pr(),
                    &[configured.into()],
                    None,
                )
                .await
                .unwrap(),
                Some(OwnerQuestion::Label),
            );
        }
    }

    #[tokio::test]
    async fn open_questions_on_every_associated_issue_block() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let s = settings();
        let gh = github("[]", "[]")
            .on("issues/21/labels?", "[]")
            .on("issues/35/labels?", "[]")
            .on("issues/36/labels?", "[]")
            .on("issues/54/labels?", "[]")
            .fail("issues/980/labels?", NOT_FOUND);
        let pr = pr();
        for issue in [35, 36] {
            let record = json!({
                "host":"test", "seat":"w1", "task":{"repo":REPO,"issue":issue},
                "path":"unused", "branch":pr.branch, "created_at":"20261201T000000Z"
            });
            bus.tree_put(&serde_json::from_value(record).unwrap())
                .await
                .unwrap();
        }
        authors::record(&bus, REPO, pr.number, [54], [])
            .await
            .unwrap();
        let labels = s.gate_rules(REPO).owner_question_labels;
        let closes = Some(21);
        let owner_question = async || {
            check(&gh, &s, Some(&bus), REPO, &pr, &labels, closes)
                .await
                .unwrap()
        };
        let mut thread = json!({
            "id":"q-test", "title":"Owner decision", "seat":"w1", "kind":"question",
            "issue":"beta#7", "state":"open", "seq":1,
            "created_at":"20261201T000000Z", "updated_at":"20261201T000000Z"
        });
        let mut rev = bus.thread_put("q-test", &thread, 0).await.unwrap();
        assert_eq!(owner_question().await, None);
        for issue in [
            "alpha#7",
            "Beta#42",
            "alpha#21",
            "alpha#35",
            "alpha#36",
            "alpha#54",
            "alpha#980",
        ] {
            thread["issue"] = json!(issue);
            rev = bus.thread_put("q-test", &thread, rev).await.unwrap();
            assert_eq!(owner_question().await, Some(OwnerQuestion::Thread));
        }
        thread["state"] = json!("answered");
        bus.thread_put("q-test", &thread, rev).await.unwrap();
        assert_eq!(owner_question().await, None);
        bus.thread_put("broken", &json!({"kind":"question"}), 0)
            .await
            .unwrap();
        assert!(
            check(&gh, &s, Some(&bus), REPO, &pr, &labels, closes)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn missing_github_or_hub_evidence_refuses_the_gate() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let s = settings();
        let pr = pr();
        let labels = s.gate_rules(REPO).owner_question_labels;
        let check_missing = async |gh: &FakeGh, bus, closes| {
            assert!(
                check(gh, &s, bus, REPO, &pr, &labels, closes)
                    .await
                    .is_err()
            );
        };
        check_missing(&github("[]", "[]"), None, None).await;
        let unknown_source = Pr {
            head_repo: None,
            ..pr.clone()
        };
        assert!(
            check(
                &github("[]", "[]"),
                &s,
                Some(&bus),
                REPO,
                &unknown_source,
                &labels,
                None
            )
            .await
            .is_err()
        );
        let next = "https://api.github.com/repos/hhenson/alpha/issues/980/labels?page=2";
        for (gh, closes) in [
            (
                FakeGh::default().fail("closingIssuesReferences", "API failure"),
                None,
            ),
            (github("[]", "{}").on("issues/980/labels?", "[]"), None),
            (
                github("[]", "[]").fail("issues/980/labels?", NOT_FOUND),
                Some(980),
            ),
            (
                github("[]", "[]").fail("issues/980/labels?", "HTTP 503"),
                None,
            ),
            (
                github("[]", "[]").fail(next, NOT_FOUND).on(
                    "issues/980/labels?",
                    &format!("HTTP/2 200\nLink: <{next}>; rel=\"next\"\n\n[]"),
                ),
                None,
            ),
        ] {
            check_missing(&gh, Some(&bus), closes).await;
        }
    }

    fn gate_github(pr: &Pr) -> FakeGh {
        let mut rest = fixture("pr-open.json");
        rest["head"]["ref"] = json!(pr.branch);
        FakeGh::default()
            .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}"#)
            .on("issues/7/labels?", "[]")
            .on("pulls/7/reviews?", &json!([{"user":{"login":"hhenson"},"state":"APPROVED","commit_id":pr.head}]).to_string())
            .on("pulls/7", &rest.to_string())
            .on("git/ref/heads/main", &json!({"object":{"sha":MAIN}}).to_string())
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#)
            .on("compare/", r#"{"ahead_by":0,"files":[]}"#)
            .on("check-runs", r#"{"check_runs":[]}"#)
            .on("/status?per_page", r#"{"statuses":[]}"#)
    }

    #[tokio::test]
    async fn train_waits_on_a_branch_task_only_when_the_owner_bar_is_enabled() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let mut s = without_receipts(settings(), &[REPO]);
        let pr = pr();
        let car: Car = serde_json::from_value(json!({
            "pr":pr.number, "head":pr.head, "own":pr.head, "ready_at":"20261201T000000Z"
        }))
        .unwrap();
        for (owner_bar, expected) in [(true, CarGate::Wait), (false, CarGate::Ready)] {
            s.gates.get_mut(REPO).unwrap().owner_bar = owner_bar;
            let gh = gate_github(&pr).on("issues/980/labels?", NEEDS_OWNER);
            let adapter = GateAdapter {
                gh: &gh,
                settings: &s,
                bus: &bus,
                repo: REPO,
                url: "unused",
                builds: None,
            };
            assert_eq!(adapter.inspect(&car, MAIN).await.unwrap(), expected);
            assert_eq!(
                gh.calls()
                    .iter()
                    .any(|call| call.contains("closingIssuesReferences")),
                owner_bar
            );
        }
    }

    #[tokio::test]
    async fn landing_rechecks_explicit_issue_labels_before_merging() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let mut s = without_receipts(settings(), &[REPO]);
        s.gates.get_mut(REPO).unwrap().owner_bar = true;
        let pr = Pr {
            branch: "codex/non-numbered-task".into(),
            ..pr()
        };
        let gh = gate_github(&pr)
            .once("issues/21/labels?", "[]")
            .on("issues/21/labels?", NEEDS_OWNER);
        let result = Box::pin(gate::evaluate(
            &gh,
            &s,
            Some(&bus),
            REPO,
            pr.number,
            &pr.head,
            pr.clone(),
            &Opts {
                closes: Some(21),
                ..Default::default()
            },
            true,
            None,
            None,
        ))
        .await
        .unwrap();
        assert_eq!(result.kind(), Kind::Blocked, "{}", result.line);
        assert!(!result.approved());
        assert!(
            result.line.contains(OwnerQuestion::Label.reason()),
            "{}",
            result.line
        );
        assert_eq!(
            gh.calls()
                .iter()
                .filter(|call| call.contains("issues/21/labels?"))
                .count(),
            2
        );
    }
}

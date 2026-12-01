use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_owner::{Thread, ThreadKind, ThreadState};
use serde::Deserialize;
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::{Result, Settings, invalid, redacted_gh_error, tier};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerQuestion {
    Label,
    Thread,
}

impl OwnerQuestion {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Label => "an owner-question label is present on the PR or a closing issue",
            Self::Thread => "an owner question is open for the PR or a closing issue",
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
    pr: u64,
    labels: &[String],
) -> Result<Option<OwnerQuestion>> {
    let pages = tier::closing_issue_pages(gh, s, repo, pr)
        .await
        .map_err(redacted_gh_error(
            "reading closing issues for the owner gate",
        ))?;
    let mut scope = BTreeSet::from([(s.full(repo).to_ascii_lowercase(), pr)]);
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

    for (full, number) in &scope {
        let valid_repo = full.split_once('/').is_some_and(|(owner, repo)| {
            hgl_ai_proto::build::check_repo(owner).is_ok()
                && hgl_ai_proto::build::check_repo(repo).is_ok()
        });
        if !valid_repo || *number == 0 {
            return Err(invalid(
                "invalid repository or issue in owner-question scope",
            ));
        }
        if !labels.is_empty() && has_question_label(gh, full, *number, labels).await? {
            return Ok(Some(OwnerQuestion::Label));
        }
    }
    let bus = bus.ok_or_else(|| invalid("no hub connection to read owner questions"))?;
    let threads = bus.threads_strict::<Thread>().await?;
    Ok(threads
        .iter()
        .any(|t| is_open_question(t, s, &scope))
        .then_some(OwnerQuestion::Thread))
}

async fn has_question_label<G: Gh>(
    gh: &G,
    full: &str,
    number: u64,
    labels: &[String],
) -> Result<bool> {
    let path = format!("repos/{full}/issues/{number}/labels?per_page=100");
    let text = gh
        .read_bounded(&path, true, 1024 * 1024)
        .await
        .map_err(redacted_gh_error("reading owner-question labels"))?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::live_tests::{bus, hub};
    use crate::testutil::settings;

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
        let s = settings();
        let needs_owner = r#"[{"name":"needs-owner"}]"#;
        let custom = r#"[{"name":"ask-owner"}]"#;
        for (pr, issue, configured) in [
            (needs_owner, "[]", "needs-owner"),
            ("[]", custom, "ask-owner"),
        ] {
            assert_eq!(
                check(
                    &github(pr, issue),
                    &s,
                    None,
                    "alpha",
                    7,
                    &[configured.into()]
                )
                .await
                .unwrap(),
                Some(OwnerQuestion::Label),
            );
        }
    }

    #[tokio::test]
    async fn only_open_questions_for_the_pr_or_its_closing_issues_block() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let s = settings();
        let gh = github("[]", "[]");
        let labels = s.gate_rules("alpha").owner_question_labels;
        let owner_question = async || {
            check(&gh, &s, Some(&bus), "alpha", 7, &labels)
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
        for issue in ["alpha#7", "Beta#42"] {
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
            check(&gh, &s, Some(&bus), "alpha", 7, &labels)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn missing_github_or_hub_evidence_refuses_the_gate() {
        let s = settings();
        let labels = s.gate_rules("alpha").owner_question_labels;
        for gh in [
            FakeGh::default().fail("closingIssuesReferences", "API failure"),
            github("[]", "{}"),
            github("[]", "[]"),
        ] {
            assert!(check(&gh, &s, None, "alpha", 7, &labels).await.is_err());
        }
    }
}

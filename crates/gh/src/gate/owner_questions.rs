use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_owner::{Thread, matching_question_label};

use super::Pr;
use crate::forge::{Forge, IssueRef};
use crate::{Result, Settings, authors, invalid, redacted_gh_error, state};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerQuestion {
    Label,
    Thread,
}

impl OwnerQuestion {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Label => "an owner-question label is present on the PR or an associated issue",
            Self::Thread => "an owner question is open for the PR or an associated issue",
        }
    }
}

pub(crate) async fn check<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: &Pr,
    labels: &[String],
    closes: Option<u64>,
) -> Result<Option<OwnerQuestion>> {
    let full = s.full(repo).to_ascii_lowercase();
    let mut scope = BTreeSet::from([(full.clone(), pr.number)]);
    for issue in forge.verified_closing_issues(repo, pr.number).await? {
        scope.insert((issue.full_repo, issue.number));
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
            let issue_ref = IssueRef::new(full, *number);
            match forge.issue_labels(&issue_ref).await {
                Ok(Some(found)) => {
                    if matching_question_label(&found, labels).is_some() {
                        return Ok(Some(OwnerQuestion::Label));
                    }
                }
                // A branch guess can lack a forge issue but still have a hub question.
                Ok(None) if branch_only.as_ref() == Some(issue) => (),
                Ok(None) => return Err(invalid("reading owner-question labels")),
                Err(error) => {
                    return Err(redacted_gh_error("reading owner-question labels")(error));
                }
            }
        }
    }
    let threads = bus.threads_strict::<Thread>().await?;
    Ok(threads
        .iter()
        .filter_map(|t| t.open_question_issue(|repo| s.full(repo)))
        .any(|issue| scope.contains(&issue))
        .then_some(OwnerQuestion::Thread))
}

fn valid_issue_repo(full: &str) -> bool {
    full.split_once('/').is_some_and(|(owner, repo)| {
        hgl_ai_proto::build::check_repo(owner).is_ok()
            && hgl_ai_proto::build::check_repo(repo).is_ok()
    })
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::forge::{
        self,
        http::{Method, Reply},
    };
    use crate::gate::{self, Kind, Opts};
    use crate::live_tests::{bus, hub};
    use crate::testutil::{
        forgejo::{Fixture, Hook},
        json as fixture, without_receipts,
    };
    use crate::train::{Car, CarGate, GateAdapter, Inspect};

    const REPO: &str = "alpha";
    const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";

    fn pr() -> Pr {
        Pr::from_rest(&fixture("pr-open.json")).unwrap()
    }

    fn linked() -> Fixture {
        let fx = Fixture::new(&[REPO, "beta"]);
        let pr = pr();
        fx.api.set(|r| {
            r.main = MAIN.into();
            let p = r.pull(7, &pr.head);
            p.branch = Some(pr.branch);
            p.body = Some("Closes hhenson/beta#42".into());
            r.labels.insert(1, "needs-owner".into());
        });
        let mut beta = fx.api.repo(&fx.s.full("beta"));
        beta.labels.insert(1, "ask-owner".into());
        beta.issue(42)
            .timeline
            .push(json!({"id":1,"ref_action":"closes",
            "ref_issue":{"number":7,"repository":{"full_name":fx.s.full(REPO)}}}));
        drop(beta);
        fx
    }

    async fn question(
        fx: &Fixture,
        bus: Option<&Bus>,
        pr: &Pr,
        labels: &[String],
        closes: Option<u64>,
    ) -> Result<Option<OwnerQuestion>> {
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, REPO).unwrap();
            check(&forge, &fx.s, bus, REPO, pr, labels, closes).await
        })
        .await
    }

    #[tokio::test]
    async fn configured_labels_block_on_the_pr_and_closing_issues() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        for (repo, number, configured) in [(REPO, 7, "needs-owner"), ("beta", 42, "ask-owner")] {
            let fx = linked();
            fx.api.state().issue(980);
            fx.api.repo(&fx.s.full(repo)).issue(number).labels.push(1);
            assert_eq!(
                question(&fx, Some(&bus), &pr(), &[configured.into()], None)
                    .await
                    .unwrap(),
                Some(OwnerQuestion::Label)
            );
        }
    }

    #[tokio::test]
    async fn open_questions_on_every_associated_issue_block() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let fx = linked();
        // The branch guess, 980, is absent.
        for n in [21, 35, 36, 54] {
            fx.api.state().issue(n);
        }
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
        let labels = fx.s.gate_rules(REPO).owner_question_labels;
        let closes = Some(21);
        let owner_question = async || {
            question(&fx, Some(&bus), &pr, &labels, closes)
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
            question(&fx, Some(&bus), &pr, &labels, closes)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn missing_github_or_hub_evidence_refuses_the_gate() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let fx = linked();
        let pr = pr();
        let labels = fx.s.gate_rules(REPO).owner_question_labels;
        assert!(question(&fx, None, &pr, &labels, None).await.is_err());
        let unknown_source = Pr {
            head_repo: None,
            ..pr.clone()
        };
        assert!(
            question(&fx, Some(&bus), &unknown_source, &labels, None)
                .await
                .is_err()
        );

        for (route, status, closes) in [
            ("repos/hhenson/beta/issues/42/timeline", 500, None),
            ("repos/hhenson/beta/issues/42/labels", 200, None),
            ("issues/980/labels", 404, Some(980)),
            ("issues/980/labels", 503, None),
        ] {
            let fx = linked();
            fx.api.state().issue(980);
            fx.api
                .on(Method::Get, route, 1, Hook::Fail(Reply::new(status, "{}")));
            assert!(
                question(&fx, Some(&bus), &pr, &labels, closes)
                    .await
                    .is_err(),
                "{route} {status}"
            );
            assert!(fx.api.calls().iter().any(|c| c.path.ends_with(route)));
        }
        // Forgejo pages the closing evidence. The paged GitHub labels case stays in
        // the provider suite (#1839). A 404 on page two cannot mean an absent issue.
        let fx = linked();
        fx.api.state().issue(980);
        let route = "repos/hhenson/beta/issues/42/timeline";
        {
            let mut beta = fx.api.repo(&fx.s.full("beta"));
            beta.page_size = Some(1);
            beta.issue(42).timeline.push(json!({"id":2}));
        }
        fx.api
            .on(Method::Get, route, 2, Hook::Fail(Reply::new(404, "{}")));
        assert!(question(&fx, Some(&bus), &pr, &labels, None).await.is_err());
        assert_eq!(fx.api.calls().iter().filter(|c| c.path == route).count(), 2);
    }

    fn gate_fixture(pr: &Pr) -> Fixture {
        let mut fx = Fixture::new(&[REPO]);
        fx.s = without_receipts(fx.s, &[REPO]);
        fx.api.set(|r| {
            r.main = MAIN.into();
            r.pull(7, &pr.head).branch = Some(pr.branch.clone());
            r.labels.insert(1, "needs-owner".into());
            r.reviews.push((
                7,
                json!({"id":1,"comments_count":0,"user":{"login":"hhenson"},
                "state":"APPROVED","commit_id":pr.head}),
                json!(null),
            ));
        });
        fx
    }

    #[tokio::test]
    async fn train_waits_on_a_branch_task_only_when_the_owner_bar_is_enabled() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let pr = pr();
        let car: Car = serde_json::from_value(json!({
            "pr":pr.number, "head":pr.head, "own":pr.head, "ready_at":"20261201T000000Z"
        }))
        .unwrap();
        for (owner_bar, expected) in [(true, CarGate::Wait), (false, CarGate::Ready)] {
            let mut fx = gate_fixture(&pr);
            fx.s.gates.get_mut(REPO).unwrap().owner_bar = owner_bar;
            fx.api.set(|r| {
                r.pulls.get_mut(&7).unwrap().body = Some("Closes-task: #42\nCloses #42".into());
                r.issue(42).timeline.push(json!({
                    "id":1, "ref_action":"closes",
                    "ref_issue":{"number":7,"repository":{"full_name":fx.s.full(REPO)}}
                }));
                r.issue(980).labels.push(1);
            });
            let adapter = GateAdapter {
                gh: &fx.gh,
                settings: &fx.s,
                bus: &bus,
                repo: REPO,
                url: "unused",
                builds: None,
            };
            assert_eq!(fx.run(adapter.inspect(&car, MAIN)).await.unwrap(), expected);
            let calls = fx.api.calls();
            for route in ["/issues/42/timeline", "/issues/980/labels"] {
                assert_eq!(
                    calls.iter().any(|call| call.path.ends_with(route)),
                    owner_bar,
                    "{route}"
                );
            }
        }
    }

    #[tokio::test]
    async fn landing_rechecks_explicit_issue_labels_before_merging() {
        let Some(h) = hub() else { return };
        let bus = bus(&h).await;
        let pr = Pr {
            branch: "codex/non-numbered-task".into(),
            ..pr()
        };
        let mut fx = gate_fixture(&pr);
        fx.s.gates.get_mut(REPO).unwrap().owner_bar = true;
        fx.api.state().issue(21);
        let api = std::sync::Arc::downgrade(&fx.api);
        fx.api.on(
            Method::Get,
            "issues/21/labels",
            2,
            Hook::Before(Box::new(move || {
                api.upgrade().unwrap().state().issue(21).labels.push(1);
            })),
        );
        let result = Box::pin(fx.run(gate::evaluate(
            &fx.gh,
            &fx.s,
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
        )))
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
            fx.api
                .calls()
                .iter()
                .filter(|call| call.path.ends_with("/issues/21/labels"))
                .count(),
            2
        );
    }
}

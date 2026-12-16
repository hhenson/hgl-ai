//! A reviewed gate entry interprets an owner answer and pins the exact head.
//! Never infer permission from a PR, a receipt, or a keyword in a conversation.
use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_config::github::NeonFirst as Grant;
use hgl_ai_owner::{Choice, Thread, ThreadKind, ThreadState};
use hgl_ai_proto::{Family, HostRecord, Role, check_head, repo_key};

use super::Model;
use crate::{Result, Settings};

#[derive(Debug, Clone)]
pub(crate) struct NeonFirst {
    head: String,
    model: String,
    pub thread: String,
    revision: u64,
    finals: BTreeMap<String, String>,
}

impl NeonFirst {
    pub async fn read(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> Result<Option<Self>> {
        let Some(grant) = s
            .gates
            .get(&repo_key(repo))
            .and_then(|g| g.neon_first.as_ref())
        else {
            return Ok(None);
        };
        if grant.pr != pr
            || grant.head != head
            || check_head(head).is_err()
            || Model::receipt(Family::Gemini, &grant.model) != Some(Model::Neon)
            || !grant.thread.starts_with("q-")
            || hgl_ai_owner::check_id(&grant.thread).is_err()
        {
            return Ok(None);
        }
        let Some((thread, revision)) = bus.thread_get::<Thread>(&grant.thread).await? else {
            return Ok(None);
        };
        if !confirmed(grant, &thread, repo, s.controller.as_str()) {
            return Ok(None);
        }
        let hosts = bus.dispatch_hosts(chrono::Utc::now()).await?;
        Ok(Some(Self {
            head: head.into(),
            model: grant.model.clone(),
            thread: grant.thread.clone(),
            revision,
            finals: high_astra(&hosts),
        }))
    }

    /// The scoped Land report can depend on a different Astra receipt than
    /// the gate. Preserve every applicable final at the head, ignoring churn
    /// on seats that did not review it.
    pub fn still_covers(
        &self,
        prior: &Self,
        receipts: &[crate::gate::SeenReceipt],
        eligible: &[crate::gate::SeenReceipt],
    ) -> bool {
        self.revision == prior.revision
            && receipts.iter().all(|seen| {
                let r = &seen.receipt;
                r.verdict != hgl_ai_proto::Verdict::Clean
                    || !prior.eligible(&r.head, &seen.sender, r.family, &r.model)
                    || (self.eligible(&r.head, &seen.sender, r.family, &r.model)
                        && eligible.contains(seen))
            })
    }

    pub(super) fn eligible(&self, head: &str, reviewer: &str, family: Family, model: &str) -> bool {
        self.head == head
            && match Model::receipt(family, model) {
                Some(Model::Neon) => self.model == model,
                Some(Model::Astra) => self.finals.get(reviewer).is_some_and(|m| m == model),
                _ => false,
            }
    }
}

fn confirmed(grant: &Grant, thread: &Thread, repo: &str, controller: &str) -> bool {
    thread.id == grant.thread
        && thread.kind == ThreadKind::Question
        && thread.state == ThreadState::Answered
        && thread.seat == controller
        && !thread.cut
        && [&thread.context, &thread.question].into_iter().any(|text| {
            text.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == grant.head)
        })
        && thread
            .issue
            .as_deref()
            .and_then(hgl_ai_owner::parse_issue)
            .is_some_and(|(r, n)| r.eq_ignore_ascii_case(repo) && n == grant.pr)
        && thread.answer.as_ref().is_some_and(|a| {
            a.choice == Choice::Other
                && !a.user.trim().is_empty()
                && a.option.is_none()
                && a.note.is_empty()
                && a.text == grant.owner_answer
                && a.text
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w.eq_ignore_ascii_case("Neon"))
        })
}

// PROTO-19 stamps model but not effort. Require an unambiguous current
// high-effort binding for the final, in addition to normal receipt intake.
fn high_astra(hosts: &[HostRecord]) -> BTreeMap<String, String> {
    let seats = hosts.iter().flat_map(|h| &h.seats);
    seats
        .clone()
        .filter(|r| {
            Model::parse(r.family, &r.model) == Some(Model::Astra)
                && seats.clone().filter(|s| s.seat == r.seat).all(|s| {
                    s.role == Role::Reviewer
                        && s.family == r.family
                        && s.model == r.model
                        && matches!(s.effort.as_deref(), Some("high" | "xhigh"))
                })
        })
        .map(|r| (r.seat.to_string(), r.model.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::policy::{Reviews, Rule};
    use hgl_ai_proto::Verdict;

    const HEAD: &str = "1234567890abcdef1234567890abcdef12345678";
    const NEON: &str = "gemini-4-neon";
    const ASTRA: &str = "gpt-6.3-astra";

    #[test]
    fn neon_requires_the_same_controller_question_head_and_owner_answer() {
        let grant = Grant {
            pr: 7,
            head: HEAD.into(),
            model: NEON.into(),
            thread: "q-1234abcd".into(),
            owner_answer: "Use AGY Neon for this review".into(),
        };
        let thread: Thread = serde_json::from_value(serde_json::json!({
            "id":grant.thread, "kind":"question", "state":"answered", "title":"Review",
            "seat":"controller", "issue":"alpha#7", "seq":2, "context":format!("At {HEAD}."),
            "created_at":"20261201T000000Z", "updated_at":"20261201T000100Z",
            "answer":{"choice":"other","user":"console:test","text":grant.owner_answer,"at":"20261201T000100Z"}
        })).unwrap();
        let valid = |t: &Thread| confirmed(&grant, t, "alpha", "controller");
        assert!(valid(&thread));
        assert!(!confirmed(&grant, &thread, "beta", "controller"));
        assert!(!confirmed(&grant, &thread, "alpha", "other"));
        for change in [
            |t: &mut Thread| t.issue = Some("alpha#8".into()),
            |t: &mut Thread| t.context = format!("{HEAD}0"),
            |t: &mut Thread| t.state = ThreadState::Withdrawn,
            |t: &mut Thread| t.answer = None,
            |t: &mut Thread| t.answer.as_mut().unwrap().user.clear(),
            |t: &mut Thread| t.answer.as_mut().unwrap().choice = Choice::Reject,
            |t: &mut Thread| t.answer.as_mut().unwrap().text = "Do not use Neon".into(),
        ] {
            let mut altered = thread.clone();
            change(&mut altered);
            assert!(!valid(&altered));
        }
    }

    #[test]
    fn neon_first_is_exact_distinct_and_never_sol_only() {
        let approval = NeonFirst {
            head: HEAD.into(),
            model: NEON.into(),
            thread: "q-1234abcd".into(),
            revision: 1,
            finals: BTreeMap::from([("r2".into(), ASTRA.into())]),
        };
        let judge = |family, model, reviewer, eligible| {
            let mut rounds = Reviews::for_pull(Rule::Sol, Some(&approval));
            rounds.record_receipt(HEAD, 2, 1, Verdict::Clean, true, (Family::Gpt, ASTRA, "r2"));
            rounds.record_receipt(
                HEAD,
                1,
                0,
                Verdict::Clean,
                eligible,
                (family, model, reviewer),
            );
            rounds.at(HEAD)
        };
        let clean = judge(Family::Gemini, NEON, "r1", true);
        assert_eq!(clean.clean(), Some(1));
        assert_eq!(clean.sol_only(), None);
        for rejected in [
            judge(Family::Gemini, NEON, "r2", true),
            judge(Family::Gpt, NEON, "r1", true),
            judge(Family::Gemini, "gemini-5-neon", "r1", true),
            judge(Family::Gemini, "gemini-4-carbon", "r1", true),
            judge(Family::Gemini, NEON, "r1", false),
        ] {
            assert_eq!(rejected.clean(), None);
        }
    }
}

//! A reviewed gate entry interprets an owner answer and pins the exact head.
//! Never infer permission from a PR, a receipt, or a keyword in a conversation.
use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_config::github::NeonFirst as Grant;
use hgl_ai_owner::{Choice, Thread, ThreadKind, ThreadState};
use hgl_ai_proto::{Family, HostRecord, Role, Verdict, check_head, repo_key};

use super::Model;
use crate::land::check::Seats;
use crate::{Result, Settings};

#[derive(Debug, Clone)]
pub(crate) struct NeonFirst {
    head: String,
    model: String,
    reviewer: String,
    receipt_seq: u64,
    pub thread: String,
    revision: u64,
    finals: BTreeMap<u64, (String, String)>,
}

impl NeonFirst {
    pub async fn read<'a>(
        bus: &Bus,
        s: &Settings,
        repo: &str,
        pr: u64,
        head: &str,
        candidates: impl Iterator<Item = (u64, &'a str)> + Send,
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
            || grant.receipt_seq == 0
            || hgl_ai_proto::Seat::new(&grant.reviewer).is_err()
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
        let seats = Seats::from_hosts(&hosts);
        let Some((first, _)) = Box::pin(signed_review(
            bus,
            s,
            repo,
            grant,
            grant.receipt_seq,
            &grant.reviewer,
            &seats,
        ))
        .await?
        else {
            return Ok(None);
        };
        if first.family != Family::Gemini || first.model != grant.model {
            return Ok(None);
        }

        let live = high_astra(&hosts);
        let mut finals = BTreeMap::new();
        for (seq, reviewer) in candidates {
            if seq <= grant.receipt_seq || finals.contains_key(&seq) {
                continue;
            }
            let Some(model) = live.get(reviewer) else {
                continue;
            };
            if let Some((r, effort)) =
                Box::pin(signed_review(bus, s, repo, grant, seq, reviewer, &seats)).await?
                && r.family == Family::Gpt
                && r.model == *model
                && matches!(effort.as_deref(), Some("high" | "xhigh"))
            {
                finals.insert(seq, (reviewer.to_owned(), r.model));
            }
        }
        Ok(Some(Self {
            head: head.into(),
            model: grant.model.clone(),
            reviewer: grant.reviewer.clone(),
            receipt_seq: grant.receipt_seq,
            thread: grant.thread.clone(),
            revision,
            finals,
        }))
    }

    /// The scoped Land report can depend on a different Astra receipt than
    /// the gate. Preserve every applicable final at the head, ignoring churn
    /// on seats that did not review it.
    pub fn still_covers(
        &self,
        prior: &Self,
        receipts: &[crate::gate::SeenReceipt],
        refreshed: Option<&[crate::gate::SeenReceipt]>,
    ) -> bool {
        self.revision == prior.revision
            && receipts.iter().all(|seen| {
                let r = &seen.receipt;
                r.verdict != Verdict::Clean
                    || !prior.eligible(&r.head, seen.source_seq, &seen.sender, r.family, &r.model)
                    || (self.eligible(&r.head, seen.source_seq, &seen.sender, r.family, &r.model)
                        && refreshed.is_none_or(|eligible| eligible.contains(seen)))
            })
    }

    pub(super) fn eligible(
        &self,
        head: &str,
        seq: u64,
        reviewer: &str,
        family: Family,
        model: &str,
    ) -> bool {
        self.head == head
            && match Model::receipt(family, model) {
                Some(Model::Neon) => {
                    self.model == model && self.reviewer == reviewer && self.receipt_seq == seq
                }
                Some(Model::Astra) => self
                    .finals
                    .get(&seq)
                    .is_some_and(|(seat, m)| seat == reviewer && m == model),
                _ => false,
            }
    }
}

/// Reopen the original sequence. A live advertisement, a signer hint on
/// the wire or a coordinator copy cannot vouch for the stored receipt.
async fn signed_review(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    grant: &Grant,
    seq: u64,
    reviewer: &str,
    seats: &Seats,
) -> Result<Option<(hgl_ai_proto::ReviewReceipt, Option<String>)>> {
    let Some(key) = grant.reviewer_keys.get(reviewer) else {
        return Ok(None);
    };
    // Preserve the normal inbox, identity and live-seat checks. Shared
    // intake does not authenticate senders, so verify the pinned key too.
    let (notes, _) = bus.read_page(&s.review_inboxes(), seq, 1).await?;
    let Some(item) = notes.first().filter(|item| item.seq == seq) else {
        return Ok(None);
    };
    let note = &item.note;
    let Some(r) =
        crate::state::bound_receipt(s.owner_for(repo), note, note.recipient == s.controller)
    else {
        return Ok(None);
    };
    if r.repo != repo
        || r.pr != grant.pr
        || r.head != grant.head
        || r.reviewer.as_str() != reviewer
        || r.verdict != Verdict::Clean
        || note.receipt_identity.is_none()
        || !seats.accepts_review(item, &r)
        || !seats.live_reviewer(&r)
        || bus
            .signed_note(seq, std::slice::from_ref(key))
            .await?
            .as_ref()
            != Some(note)
    {
        return Ok(None);
    }
    Ok(Some((r, note.receipt_effort.clone())))
}

// The question may also mention a superseded receipt, main and projected
// tree. Require a single head declaration attached to the exact PR.
fn scoped_head<'a>(context: &'a str, repo: &str, pr: u64) -> Option<&'a str> {
    let (scope, rest) = context.split_once(" head is ")?;
    let before = scope
        .strip_suffix(&format!("#{pr}"))?
        .trim_end()
        .strip_suffix(repo)?;
    if (!before.is_empty() && !before.ends_with(char::is_whitespace)) || rest.contains(" head is ")
    {
        return None;
    }
    rest.split_whitespace()
        .next()
        .map(|head| head.trim_end_matches(['.', ',']))
}

fn confirmed(grant: &Grant, thread: &Thread, repo: &str, controller: &str) -> bool {
    let Some(answer) = &thread.answer else {
        return false;
    };
    let Some(label) = answer.option.as_deref() else {
        return false;
    };
    let mut options = thread.options.iter().filter(|o| o.label == label);
    let Some(option) = options.next() else {
        return false;
    };
    // Both console forms name the exact seat and receipt. Pin the entire
    // accepted line and owner note below, including any qualifications.
    let reviewer = &grant.reviewer;
    let seq = grant.receipt_seq;
    let action = option
        .line
        .split_once(", ")
        .map_or(option.line.as_str(), |(action, _)| action);
    let action = action.strip_suffix('.').unwrap_or(action);
    let authorized = action
        == format!("Authorize authenticated {reviewer} Neon receipt {seq} for this exact head")
        || action
            == format!(
                "Authorize AGY Neon {reviewer} receipt {seq} for {repo} #{} at this exact head",
                grant.pr
            );
    thread.id == grant.thread
        && thread.kind == ThreadKind::Question
        && thread.state == ThreadState::Answered
        && thread.seat == controller
        && !thread.cut
        && scoped_head(&thread.context, repo, grant.pr) == Some(grant.head.as_str())
        && thread
            .issue
            .as_deref()
            .and_then(hgl_ai_owner::parse_issue)
            .is_some_and(|(r, n)| r.eq_ignore_ascii_case(repo) && n == grant.pr)
        && answer.choice == Choice::Accept
        && !answer.user.trim().is_empty()
        && answer.text.is_empty()
        && thread.suggested.as_deref() == Some(label)
        && options.next().is_none()
        && authorized
        && thread.answer_content(answer) == grant.owner_answer
}

// The live seat must still agree with the signed high-effort final.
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

    const HEAD: &str = "1234567890abcdef1234567890abcdef12345678";
    const NEON: &str = "gemini-4-neon";
    const ASTRA: &str = "gpt-6.3-astra";

    #[test]
    fn neon_requires_the_same_controller_question_head_and_owner_answer() {
        let option = "Authorize AGY Neon r1 receipt 1 for alpha #7 at this exact head, with Astra and all gates still required.";
        let grant = Grant {
            pr: 7,
            head: HEAD.into(),
            model: NEON.into(),
            reviewer: "r1".into(),
            reviewer_keys: BTreeMap::new(),
            receipt_seq: 1,
            thread: "q-1234abcd".into(),
            owner_answer: format!("accept a: {option} (note: independent review)"),
        };
        let thread: Thread = serde_json::from_value(serde_json::json!({
            "id":grant.thread, "kind":"question", "state":"answered", "title":"Review",
            "seat":"controller", "issue":"alpha#7", "seq":2, "context":format!("The alpha#7 head is {HEAD}."),
            "suggested":"a", "options":[{"label":"a","line":option}],
            "created_at":"20261201T000000Z", "updated_at":"20261201T000100Z",
            "answer":{"choice":"accept","option":"a","user":"console:test","note":"independent review\n","at":"20261201T000100Z"}
        })).unwrap();
        let valid = |t: &Thread| confirmed(&grant, t, "alpha", "controller");
        assert!(valid(&thread));
        assert!(!confirmed(&grant, &thread, "beta", "controller"));
        assert!(!confirmed(&grant, &thread, "alpha", "other"));
        for change in [
            |t: &mut Thread| t.issue = Some("alpha#8".into()),
            |t: &mut Thread| t.context = format!("alpha#7 head is {HEAD}0"),
            |t: &mut Thread| t.context = format!("another-alpha#7 head is {HEAD}"),
            |t: &mut Thread| {
                t.context = format!("alpha#7 head is {} on main {HEAD}", "a".repeat(40))
            },
            |t: &mut Thread| t.suggested = Some("b".into()),
            |t: &mut Thread| t.options.push(t.options[0].clone()),
            |t: &mut Thread| t.options[0].line = "Keep Sol".into(),
            |t: &mut Thread| t.answer.as_mut().unwrap().option = Some("b".into()),
            |t: &mut Thread| t.answer.as_mut().unwrap().note.clear(),
            |t: &mut Thread| t.cut = true,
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
    fn neon_authenticated_option_is_scoped_to_one_receipt_and_one_explicit_head() {
        let option = "Authorize authenticated r1 Neon receipt 18 for this exact head, retaining high-effort Astra and all three exact platform gates.";
        let grant = Grant {
            pr: 7,
            head: HEAD.into(),
            model: NEON.into(),
            reviewer: "r1".into(),
            reviewer_keys: BTreeMap::new(),
            receipt_seq: 18,
            thread: "q-1234abcd".into(),
            owner_answer: format!(
                "accept a: {option} (note: repeat this process for other reviews)"
            ),
        };
        let thread: Thread = serde_json::from_value(serde_json::json!({
            "id":grant.thread, "kind":"question", "state":"answered", "title":"Review",
            "seat":"controller", "issue":"alpha#7", "seq":2,
            "context":format!("The corrected alpha #7 head is {HEAD} on live main {}. Earlier receipt 17 is superseded.", "a".repeat(40)),
            "suggested":"a", "options":[{"label":"a","line":option}],
            "created_at":"20261201T000000Z", "updated_at":"20261201T000100Z",
            "answer":{"choice":"accept","option":"a","user":"console:test","note":"repeat this process for other reviews ","at":"20261201T000100Z"}
        })).unwrap();
        let valid = |g: &Grant, t: &Thread| confirmed(g, t, "alpha", "controller");
        assert!(valid(&grant, &thread));
        for change in [
            |g: &mut Grant| g.receipt_seq = 17,
            |g: &mut Grant| g.reviewer = "r2".into(),
            |g: &mut Grant| g.head = "a".repeat(40),
            |g: &mut Grant| g.thread = "q-00000000".into(),
        ] {
            let mut other = grant.clone();
            change(&mut other);
            assert!(!valid(&other, &thread));
        }
        for context in [
            format!("another-alpha #7 head is {HEAD}."),
            format!("alpha #70 head is {HEAD}."),
            format!("alpha#7 head is {HEAD}. The alpha #7 head is {HEAD}."),
        ] {
            let altered = Thread {
                context,
                ..thread.clone()
            };
            assert!(!valid(&grant, &altered));
        }
    }

    #[test]
    fn neon_first_is_exact_distinct_and_never_sol_only() {
        let approval = NeonFirst {
            head: HEAD.into(),
            model: NEON.into(),
            reviewer: "r1".into(),
            receipt_seq: 1,
            thread: "q-1234abcd".into(),
            revision: 1,
            finals: BTreeMap::from([(2, ("r2".into(), ASTRA.into()))]),
        };
        let judge = |seq, family, model, reviewer, eligible| {
            let mut rounds = Reviews::for_pull(Rule::Sol, Some(&approval));
            rounds.record_receipt(HEAD, 2, 1, Verdict::Clean, true, (Family::Gpt, ASTRA, "r2"));
            rounds.record_receipt(
                HEAD,
                seq,
                0,
                Verdict::Clean,
                eligible,
                (family, model, reviewer),
            );
            rounds.at(HEAD)
        };
        let clean = judge(1, Family::Gemini, NEON, "r1", true);
        assert_eq!(clean.clean(), Some(1));
        assert_eq!(clean.sol_only(), None);
        for rejected in [
            judge(0, Family::Gemini, NEON, "r1", true),
            judge(1, Family::Gemini, NEON, "r3", true),
            judge(1, Family::Gemini, NEON, "r2", true),
            judge(1, Family::Gpt, NEON, "r1", true),
            judge(1, Family::Gemini, "gemini-5-neon", "r1", true),
            judge(1, Family::Gemini, "gemini-4-carbon", "r1", true),
            judge(1, Family::Gemini, NEON, "r1", false),
        ] {
            assert_eq!(rejected.clean(), None);
        }
    }
}

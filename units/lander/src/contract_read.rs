//! The designer's read of a contract change (hgl-ai#2693), judged again here.
//! The coordinator's decision asks one designer for it, by a note. It holds by two
//! statements of one bridge: that designer's done for that step at this head, and
//! the clean end of the turn that took that note in.
//! The final review has to begin after that. The rules are those of
//! units/coordinator/src/dispatch/routing/contract_read.rs, which asks for it.
use crate::{evidence::Target, history::READ_RULE, review_facts::Receipt, schema::accepts};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// The EVT places that the read rests on.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Read {
    step: String,
    /// The coordinator's request.
    asked: u64,
    done: u64,
    ended: u64,
}

/// The host of a bridge that sent an event of this kind and version.
fn bridge<'a>(m: &'a Message, kind: &str, v: u32) -> Option<&'a str> {
    let ok = m.place.stream == hub::EVENTS
        && m.place.seq > 0
        && m.env.kind == kind
        && m.env.v == v
        && m.env.check().is_ok();
    let host = m.env.sender.strip_prefix("bridge.")?;
    (ok && hub::is_host(host)).then_some(host)
}

/// A turn of this seat in this phase: the host that ran it.
fn turn<'a>(m: &'a Message, phase: &str, seat: &Seat) -> Option<&'a str> {
    let host = bridge(m, "evt.bridge.turn", 2)?;
    let of = serde_json::from_value::<Seat>(m.body["seat"].clone()).ok();
    (m.body["phase"] == phase && m.body["host"] == host && of.as_ref() == Some(seat))
        .then_some(host)
}

fn took(m: &Message, is: impl Fn(&Value) -> bool) -> bool {
    m.body["notes"].as_array().is_some_and(|n| n.iter().any(is))
}

/// The coordinator's request for the read of this change at this head. Its id
/// is the step, and it names the designer and the note.
struct Request<'a> {
    m: &'a Message,
    to: &'a str,
}

fn request<'a>(m: &'a Message, t: Target<'_>) -> Option<Request<'a>> {
    let (b, about) = (&m.body, m.env.about.as_ref()?);
    let ours = m.place.stream == hub::EVENTS
        && m.env.kind == "evt.coordinator.decision"
        && m.env.v == 2
        && m.env.sender == "coordinator"
        && m.env.check().is_ok()
        && accepts("evt.coordinator.decision.v2", b)
        && b["rule"] == READ_RULE
        && b["action"] == "forward"
        && b["state"] == "applied"
        && b["note"]["id"] == format!("note-{}", m.env.id)
        && about.repo.as_deref() == Some(t.repo)
        && about.issue == Some(t.issue)
        && about.pr == Some(t.pr)
        && about.head.as_deref() == Some(t.head);
    let to = b["to"].as_str()?;
    ours.then_some(Request { m, to })
}

impl Request<'_> {
    /// Whether this is its note, among those that a turn took in.
    fn is_note(&self, note: &Value) -> bool {
        let sent = &self.m.body["note"];
        note["id"] == sent["id"] && (note["seq"].is_null() || note["seq"] == sent["seq"])
    }
}

/// The designer's word on that request.
struct Word<'a> {
    m: &'a Message,
    seat: Seat,
    objects: bool,
}

fn word<'a>(m: &'a Message, t: Target<'_>, asked: &Request<'_>) -> Option<Word<'a>> {
    let done = bridge(m, "evt.roles.done", 2).is_some() && accepts("evt.roles.done.v2", &m.body);
    let objects =
        bridge(m, "evt.roles.blocked", 1).is_some() && accepts("evt.roles.blocked.v1", &m.body);
    let about = m.env.about.as_ref()?;
    let seat = m.env.from_seat()?;
    let Seat::Topic { name, repo, issue } = &seat else {
        return None;
    };
    let ours = (done || objects)
        && m.env.role.as_deref() == Some("designer")
        && name == asked.to
        && about.step.as_ref() == Some(&asked.m.env.id)
        && repo == t.repo
        && *issue == t.issue
        && about.repo.as_deref() == Some(t.repo)
        && about.issue == Some(t.issue)
        && about.pr == Some(t.pr)
        && about.head.as_deref() == Some(t.head)
        && about
            .note
            .as_ref()
            .is_none_or(|n| asked.m.body["note"]["id"] == **n);
    ours.then_some(Word { m, seat, objects })
}

/// `originals` in the order of their places, and `after` the place that began
/// the head's present visit.
pub(crate) fn check(
    t: Target<'_>,
    originals: &[&Message],
    after: u64,
    revoked: impl Fn(&str, u64) -> bool,
) -> Result<Read> {
    // The newest: a later request of this visit replaces the earlier.
    let asked = originals.iter().filter(|m| m.place.seq > after);
    let asked = asked.filter_map(|m| request(m, t)).next_back();
    let asked = asked.context(
        "missing: the coordinator's request for the designer's read of the contract at this head",
    )?;
    let counts = |m: &Message| m.place.seq > after && !revoked(&m.env.sender, m.place.seq);
    let counted: Vec<&Message> = originals.iter().copied().filter(|m| counts(m)).collect();
    let word = counted
        .iter()
        .filter_map(|m| word(m, t, &asked))
        .next_back();
    let word = word.context("missing: the designer's read of the contract at this head")?;
    let done = word.m.place.seq;
    ensure!(
        !word.objects,
        "the designer does not pass this contract: EVT {done}"
    );
    let wrote = |m: &&Message| {
        let of = serde_json::from_value::<Seat>(m.body["seat"].clone()).ok();
        bridge(m, "evt.bridge.turn", 2).is_some()
            && m.body["can_write"] == true
            && of.as_ref() == Some(&word.seat)
    };
    ensure!(
        !originals.iter().any(wrote),
        "the designer wrote this contract change and cannot read it alone"
    );
    let ended = counted.iter().find(|m| {
        m.place.seq > done
            && m.env.sender == word.m.env.sender
            && turn(m, "ended", &word.seat).is_some()
            && took(m, |note| asked.is_note(note))
    });
    let ended = ended.context("missing: the end of the designer's turn that took the read in")?;
    ensure!(
        ended.body["outcome"] == "clean",
        "the designer's turn did not end clean: EVT {}",
        ended.place.seq
    );
    Ok(Read {
        step: asked.m.env.id.clone(),
        asked: asked.m.place.seq,
        done,
        ended: ended.place.seq,
    })
}

/// The receipts, by EVT place, whose review did not begin after the read: by
/// the last start of the turn that took the receipt's request in.
pub(crate) fn early(
    originals: &[&Message],
    after: u64,
    read: &Read,
    receipts: &[Receipt],
) -> BTreeSet<u64> {
    let late = |seq: u64| {
        let receipt = originals.iter().find(|m| m.place.seq == seq)?;
        let seat = receipt.env.from_seat()?;
        let request = &receipt.body["receipt_checkout"]["request"];
        let began = originals.iter().rfind(|m| {
            (after + 1..seq).contains(&m.place.seq)
                && turn(m, "started", &seat).is_some()
                && took(m, |note| note["seq"] == *request)
        })?;
        (request.is_u64() && began.place.seq > read.ended).then_some(())
    };
    let places = receipts.iter().map(|r| r.seq);
    places.filter(|seq| late(*seq).is_none()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_facts::{Carry, Fact, MainFact, Proof, ProofFact};
    use hgl_ai_kit::Place;
    use serde_json::json;

    const STEP: &str = "read-3-7-demo-12";

    fn target<'a>(head: &'a str, main: &'a str) -> Target<'a> {
        Target {
            repo: "demo",
            issue: 12,
            pr: 34,
            head,
            main,
        }
    }

    fn event(seq: u64, kind: &str, v: u32, env: Value, body: Value) -> Message {
        let mut all = json!({"id":format!("evt-{seq}"),"kind":kind,"v":v,
            "time":"20261219T150000Z","sender":"bridge.host-a"});
        for (key, value) in env.as_object().unwrap() {
            all[key] = value.clone();
        }
        let bytes = serde_json::to_vec(&json!({"env":all,"body":body})).unwrap();
        Message::decode(&bytes, Place::new("EVT", seq)).unwrap()
    }

    fn designer() -> Value {
        json!({"kind":"topic","name":"designer","repo":"demo","issue":12})
    }

    fn reviewer() -> Value {
        json!({"kind":"worker","role":"review","repo":"demo","issue":12})
    }

    fn said(seq: u64, kind: &str, v: u32, head: &str) -> Message {
        let about = json!({"repo":"demo","issue":12,"pr":34,"head":head,"step":STEP});
        let env = json!({"about":about,"seat_parts":designer(),"role":"designer"});
        event(seq, kind, v, env, json!({"text":"read"}))
    }

    fn turned(seq: u64, phase: &str, seat: Value, note: Value) -> Message {
        let body = json!({"phase":phase,"id":"20261219T150000Z-host-a-x-1","host":"host-a",
            "seat":seat,"outcome":"clean","can_write":false,"notes":[note]});
        let env = json!({"about":{"repo":"demo","issue":12}});
        event(seq, "evt.bridge.turn", 2, env, body)
    }

    fn asked(seq: u64, step: &str, head: &str) -> Message {
        let about = json!({"repo":"demo","issue":12,"pr":34,"head":head});
        let env = json!({"id":step,"sender":"coordinator","about":about});
        let note = json!({"stream":"NOTE","seq":19,"id":format!("note-{step}"),
            "time":"20261219T145900Z"});
        let body = json!({"trigger":3,"rule":"contract-read","action":"forward","to":"designer",
            "reason":"a contract change","candidates":[],"state":"applied","note":note});
        event(seq, "evt.coordinator.decision", 2, env, body)
    }

    /// The done, the end of its turn, the start of the final review and its
    /// receipt. Last the request, which came first.
    fn read(head: &str) -> Vec<Message> {
        let note = json!({"id":format!("note-{STEP}"),"seq":19});
        let review = json!({"id":"note-review","seq":20});
        let env = json!({"about":{"repo":"demo","issue":12,"pr":34,"head":head},
            "seat_parts":reviewer(),"role":"reviewer","account":"review-a","model":"gemini-4-neon"});
        let receipt = json!({"receipt_checkout":{"request":20}});
        vec![
            said(10, "evt.roles.done", 2, head),
            turned(11, "ended", designer(), note),
            turned(12, "started", reviewer(), review),
            event(13, "evt.roles.receipt", 2, env, receipt),
            asked(8, STEP, head),
        ]
    }

    fn sorted(events: &[Message]) -> Vec<&Message> {
        let mut originals: Vec<_> = events.iter().collect();
        originals.sort_by_key(|m| m.place.seq);
        originals
    }

    fn judged(events: &[Message], after: u64) -> Result<Read> {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        check(target(&head, &main), &sorted(events), after, |_, _| false)
    }

    /// Whether the receipt at EVT 13 can be the final review.
    fn is_late(events: &[Message]) -> bool {
        let receipt = Receipt {
            seq: 13,
            seat: "worker.review.demo.12".into(),
            family: "gemini".into(),
            model: "gemini-4-neon".into(),
            effort: Fact::Unknown("not recorded".into()),
            runtime: Fact::Unknown("not recorded".into()),
            verdict: "clean".into(),
            proof: ProofFact::Proven {
                kind: Proof::Bridge,
                note: None,
            },
            main: MainFact::Current,
            carry: Carry::Exact,
        };
        let read = judged(events, 7).unwrap();
        let early = early(&sorted(events), 7, &read, &[receipt]);
        early.is_empty()
    }

    #[test]
    fn a_read_holds_by_its_done_its_end_and_a_later_final_review() {
        let head = "a".repeat(40);
        let read_events = read(&head);
        let read = judged(&read_events, 7).unwrap();
        let expected = Read {
            step: STEP.into(),
            asked: 8,
            done: 10,
            ended: 11,
        };
        assert_eq!(read, expected);
        assert!(is_late(&read_events));
    }

    #[test]
    fn a_review_that_did_not_begin_after_the_read_is_not_the_final_one() {
        let head = "a".repeat(40);
        // No start, a start for another request, by another seat, or while the
        // designer still read.
        let mut none = read(&head);
        none.remove(2);
        assert!(!is_late(&none));
        let mut other = read(&head);
        other[2].body["notes"][0]["seq"] = json!(18);
        assert!(!is_late(&other));
        let mut seat = read(&head);
        seat[2].body["seat"]["role"] = json!("review-final");
        assert!(!is_late(&seat));
        let mut soon = read(&head);
        soon[1].place.seq = 12;
        soon[2].place.seq = 11;
        assert!(!is_late(&soon));
    }

    #[test]
    fn a_read_that_is_missing_wrong_or_out_of_order_does_not_hold() {
        let head = "a".repeat(40);
        let whole = || read(&head);
        let without = |seq: u64| {
            let mut events = whole();
            events.retain(|m| m.place.seq != seq);
            events
        };
        let edit = |i: usize, f: &dyn Fn(&mut Message)| {
            let mut events = whole();
            f(&mut events[i]);
            events
        };
        let missing = "the designer's read of the contract";
        let end = "the end of the designer's turn";
        for (events, why) in [
            (without(10), missing),
            (without(11), end),
            // For another head, another pull request, by another role or service.
            (
                edit(0, &|m| {
                    m.env.about.as_mut().unwrap().head = Some("c".repeat(40));
                }),
                missing,
            ),
            (
                edit(0, &|m| m.env.about.as_mut().unwrap().pr = Some(35)),
                missing,
            ),
            (
                edit(0, &|m| m.env.about.as_mut().unwrap().step = None),
                missing,
            ),
            (edit(0, &|m| m.env.role = Some("architect".into())), missing),
            (edit(0, &|m| m.env.sender = "coordinator".into()), missing),
            // Not the turn that took the step's note in, or on another host.
            (
                edit(1, &|m| m.body["notes"][0]["id"] = json!("note-other")),
                end,
            ),
            (
                edit(1, &|m| {
                    m.env.sender = "bridge.host-b".into();
                    m.body["host"] = json!("host-b");
                }),
                end,
            ),
            (edit(1, &|m| m.body["seat"] = reviewer()), end),
            (
                edit(1, &|m| m.body["outcome"] = json!("stopped")),
                "did not end clean",
            ),
            (
                edit(1, &|m| m.body["can_write"] = json!(true)),
                "cannot read it alone",
            ),
        ] {
            let e = judged(&events, 7).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
        // From before the branch's present visit.
        let e = judged(&whole(), 10).unwrap_err().to_string();
        assert!(e.contains(missing), "{e}");
        // The designer's last word counts.
        let mut objects = whole();
        objects.push(said(14, "evt.roles.blocked", 1, &head));
        let e = judged(&objects, 7).unwrap_err().to_string();
        assert!(e.contains("does not pass this contract"), "{e}");
        objects[5].place.seq = 9;
        judged(&objects, 7).unwrap();
    }

    /// Another seat can send the designer a note of any id, and the designer can
    /// name any step. Only the coordinator's own request makes it the read.
    #[test]
    fn only_the_coordinators_request_makes_a_done_the_read() {
        let head = "a".repeat(40);
        let request = "the coordinator's request for the designer's read";
        let word = "missing: the designer's read of the contract";
        let edit = |f: &dyn Fn(&mut Message)| {
            let mut events = read(&head);
            f(&mut events[4]);
            events
        };
        let mut none = read(&head);
        none.pop();
        let mut newer = read(&head);
        newer.push(asked(9, "read-9-7-demo-12", &head));
        let mut other_note = read(&head);
        other_note[1].body["notes"][0]["seq"] = json!(18);
        for (events, why) in [
            (none, request),
            (edit(&|m| m.env.sender = "operator".into()), request),
            (edit(&|m| m.body["rule"] = json!("ready-review")), request),
            (edit(&|m| m.body["action"] = json!("escalate")), request),
            (edit(&|m| m.body["note"]["id"] = json!("note-x")), request),
            (
                edit(&|m| m.env.about.as_mut().unwrap().pr = Some(35)),
                request,
            ),
            (
                edit(&|m| m.env.about.as_mut().unwrap().head = Some("c".repeat(40))),
                request,
            ),
            // For another seat, or replaced by a later one.
            (edit(&|m| m.body["to"] = json!("architect")), word),
            (newer, word),
            (other_note, "the end of the designer's turn"),
        ] {
            let e = judged(&events, 7).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn a_revoked_bridge_gives_no_read() {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        let events = read(&head);
        let e = check(target(&head, &main), &sorted(&events), 7, |_, _| true).unwrap_err();
        assert!(e.to_string().contains("the designer's read"), "{e}");
    }
}

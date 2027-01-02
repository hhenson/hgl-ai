//! The designer's read of a contract change (hgl-ai#2693), and of one that touches
//! the owner's `read_paths` (hgl-ai#5145), judged again here.
//! The coordinator's decision asks one designer for it, by a note. It holds by two
//! statements of one bridge: that designer's done for that step at this head, which
//! answers that note, and the clean end of the read-only turn that took the note in
//! and sent the done.
//! The final review has to be asked for after that. The rules are those of
//! units/coordinator/src/dispatch/routing/contract_read.rs, which asks for it.
use crate::{
    evidence::{Target, earlier, in_visit},
    history::READ_RULE,
    journal::Asked,
    review_facts::Receipt,
    schema::accepts,
    tier::Seen,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// The current request cannot be satisfied by waiting for the designer.
#[derive(Debug)]
pub(crate) struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The EVT places that the read rests on.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Read {
    step: String,
    /// The coordinator's request.
    asked: u64,
    done: u64,
    ended: u64,
}

/// Where the head's present visit begins on EVT, for the designer's read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Present {
    /// The request and the read that answers it count only after this place.
    pub after: u64,
    /// The first place that is proved to be of this visit. What rests on an
    /// earlier one can be of an earlier visit.
    pub began: u64,
    moved: Option<hgl_ai_kit::Time>,
}

impl Present {
    fn contains(self, m: &Message) -> bool {
        in_visit(m, self.after, self.moved)
    }

    /// Timed receivers use the same move and saved floor as receipts.
    /// For legacy receivers keep the first-visit exception (#5682).
    pub fn of(seen: &Seen, asked: Option<&Asked>) -> Self {
        let cutoff = Asked::cutoff(asked, seen.after);
        if let Some((moved, floor)) = asked.and_then(|a| a.moved) {
            return Self {
                after: cutoff.after(),
                began: seen.after.max(floor.saturating_add(1)),
                moved: Some(moved),
            };
        }
        let later = asked.filter(|a| a.began > 0);
        Self {
            after: seen.after.max(later.map_or(0, |a| a.after)),
            moved: None,
            began: seen.after.max(later.map_or(0, |a| a.began)),
        }
    }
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

/// The host of a bridge that told of a turn, in either version.
fn told(m: &Message) -> Option<&str> {
    [2, 3].iter().find_map(|v| bridge(m, "evt.bridge.turn", *v))
}

/// A turn of this seat in this phase: the host that ran it.
fn turn<'a>(m: &'a Message, phase: &str, seat: &Seat) -> Option<&'a str> {
    let host = told(m)?;
    let of = serde_json::from_value::<Seat>(m.body["seat"].clone()).ok();
    (m.body["phase"] == phase && m.body["host"] == host && of.as_ref() == Some(seat))
        .then_some(host)
}

fn took(m: &Message, is: impl Fn(&Value) -> bool) -> bool {
    m.body["notes"].as_array().is_some_and(|n| n.iter().any(is))
}

/// A step that the coordinator took for this change at this head.
pub(crate) fn decided(m: &Message, t: Target<'_>, action: &str) -> bool {
    let b = &m.body;
    m.place.stream == hub::EVENTS
        && m.env.kind == "evt.coordinator.decision"
        && m.env.v == 2
        && m.env.sender == "coordinator"
        && m.env.check().is_ok()
        && accepts("evt.coordinator.decision.v2", b)
        && b["action"] == action
        && b["state"] == "applied"
        && m.env.about.as_ref().is_some_and(|about| {
            about.repo.as_deref() == Some(t.repo)
                && about.issue == Some(t.issue)
                && about.pr == Some(t.pr)
                && about.head.as_deref() == Some(t.head)
        })
}

/// The operator's step that asks for the landing of this head again.
pub(crate) fn by_operator(m: &Message, t: Target<'_>) -> bool {
    m.body["override"].is_object() && decided(m, t, "land")
}

/// The coordinator's request for the read of this change at this head. Its id
/// is the step, and it names the designer and the note.
struct Request<'a> {
    m: &'a Message,
    to: &'a str,
    /// The EVT place that it answers. The note went out after that, and can be
    /// much older than the decision that names it.
    trigger: u64,
}

fn request<'a>(m: &'a Message, t: Target<'_>) -> Option<Request<'a>> {
    let b = &m.body;
    let ours = decided(m, t, "forward")
        && b["rule"] == READ_RULE
        && b["note"]["id"] == format!("note-{}", m.env.id);
    let (to, trigger) = (b["to"].as_str()?, b["trigger"].as_u64()?);
    ours.then_some(Request { m, to, trigger })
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
    objects: bool,
}

fn word<'a>(m: &'a Message, t: Target<'_>, asked: &Request<'_>, seat: &Seat) -> Option<Word<'a>> {
    let done = bridge(m, "evt.roles.done", 2).is_some() && accepts("evt.roles.done.v2", &m.body);
    let objects =
        bridge(m, "evt.roles.blocked", 1).is_some() && accepts("evt.roles.blocked.v1", &m.body);
    let about = m.env.about.as_ref()?;
    // The note is the ask that a done has to answer. A debugger's or a test
    // writer's completion names one of its own.
    let answers = || {
        about.ask.as_deref() == asked.m.body["note"]["id"].as_str()
            && m.body.get("for").is_none()
            && m.body.get("ask").is_none()
    };
    let ours = (objects || (done && answers()))
        && m.env.role.as_deref() == Some("designer")
        && m.env.from_seat().as_ref() == Some(seat)
        && about.step.as_ref() == Some(&asked.m.env.id)
        && about.repo.as_deref() == Some(t.repo)
        && about.issue == Some(t.issue)
        && about.pr == Some(t.pr)
        && about.head.as_deref() == Some(t.head)
        && about
            .note
            .as_ref()
            .is_none_or(|n| asked.m.body["note"]["id"] == **n);
    ours.then_some(Word { m, objects })
}

/// `originals` in the order of their places. `designer`: the only one that the
/// rules of now name. `contract`: the change is one of the contracts, which only the
/// texts tell.
pub(crate) fn check(
    t: Target<'_>,
    originals: &[&Message],
    Present {
        after,
        began,
        moved,
    }: Present,
    designer: Option<&str>,
    contract: bool,
    revoked: impl Fn(&str, u64) -> bool,
) -> Result<Read> {
    let what = if contract { "contract" } else { "change" };
    // The newest: a later request of this visit replaces the earlier. One whose
    // note went out in an earlier visit can be put on record in this one, so its
    // trigger has to be proved of this one.
    let present = || {
        let all = originals.iter().copied();
        all.filter(move |m| in_visit(m, after, moved))
    };
    let requests = || present().filter_map(move |m| request(m, t));
    // Triggers need not themselves be retained facts. A stored fact no
    // later than the trigger proves the note could only follow the move.
    let witness = originals
        .iter()
        .find(|m| m.place.seq >= began && in_visit(m, 0, moved));
    let asked = requests().rfind(|asked| {
        asked.trigger >= began
            && (moved.is_none() || witness.is_some_and(|m| m.place.seq <= asked.trigger))
    });
    let asked = asked.ok_or_else(|| {
        let mut why = format!(
            "missing: the coordinator's request for the designer's read of the {what} at this head"
        );
        let Some(old) = originals.iter().rev().find_map(|m| request(m, t)) else {
            return anyhow::Error::msg(why);
        };
        if let Some(at) = moved {
            why += &format!(
                ": the one at EVT {} answers EVT {}, not proved in the present visit \
                 after EVT {after} and receiver move at {at}",
                old.m.place.seq, old.trigger
            );
        } else if old.m.place.seq > after {
            why += &format!(
                ": the one at EVT {} answers EVT {}, and this visit is proved only from EVT {began}",
                old.m.place.seq, old.trigger
            );
        } else {
            why += &format!(": the one at EVT {} is {}", old.m.place.seq, earlier(after));
        }
        anyhow::Error::msg(Rejected(why))
    })?;
    let designer =
        designer.with_context(|| Rejected("missing: the rules name no single designer".into()))?;
    ensure!(
        asked.to == designer,
        Rejected(format!(
            "missing: a read by {designer}, the designer by the rules of now: {} was asked",
            asked.to
        ))
    );
    // What a revoked bridge says after its cutoff can be a copy of what it said
    // before. Only a request from after the cutoff is one that no copy can name.
    let counts = |m: &Message| {
        let sender = &m.env.sender;
        !revoked(sender, m.place.seq) && !revoked(sender, asked.trigger)
    };
    let counted: Vec<&Message> = present().filter(|m| counts(m)).collect();
    let seat = Seat::Topic {
        name: asked.to.into(),
        repo: t.repo.into(),
        issue: t.issue,
    };
    // An objection stands whoever sent it.
    let word = present()
        .filter_map(|m| word(m, t, &asked, &seat))
        .rfind(|word| word.objects || counts(word.m));
    // A blocked word can be lifted by a done until this turn ends. A
    // failed turn can end without sending either word.
    let ends = || {
        counted.iter().copied().filter(|m| {
            let Some(phase @ ("ended" | "failed")) = m.body["phase"].as_str() else {
                return false;
            };
            m.body.get("role").is_none_or(|role| role == "designer")
                && turn(m, phase, &seat).is_some()
                && took(m, |note| asked.is_note(note))
        })
    };
    let word = match word {
        Some(word) if !word.objects => word,
        other => {
            let why = match other {
                Some(word) => format!(
                    "the designer does not pass this {what}: EVT {}",
                    word.m.place.seq
                ),
                None => format!("missing: the designer's read of the {what} at this head"),
            };
            if let Some(end) = ends().next() {
                return Err(anyhow::Error::msg(Rejected(format!(
                    "{why}. The turn ended without a passing read at EVT {}",
                    end.place.seq
                ))));
            }
            anyhow::bail!(why);
        }
    };
    let done = word.m.place.seq;
    let wrote = |m: &&Message| {
        let of = serde_json::from_value::<Seat>(m.body["seat"].clone()).ok();
        told(m).is_some() && m.body["can_write"] == true && of.as_ref() == Some(&seat)
    };
    ensure!(
        !originals.iter().any(wrote),
        Rejected(format!(
            "the designer wrote this {} and cannot read it alone",
            if contract { "contract change" } else { what }
        ))
    );
    let ended = ends().find(|m| m.place.seq > done && m.env.sender == word.m.env.sender);
    let ended = ended.context("missing: the end of the designer's turn that took the read in")?;
    ensure!(
        ended.body["phase"] == "ended" && ended.body["outcome"] == "clean",
        Rejected(format!(
            "the designer's turn did not end clean: EVT {}",
            ended.place.seq
        ))
    );
    // A seat runs one turn at a time: what it says between the two is that turn's.
    let read_only = counted.iter().any(|m| {
        m.place.seq < done
            && m.env.sender == word.m.env.sender
            && turn(m, "started", &seat).is_some()
            && m.body["id"] == ended.body["id"]
            && m.body["can_write"] == false
            && took(m, |note| asked.is_note(note))
    });
    ensure!(
        read_only && ended.body["can_write"] == false,
        Rejected("missing: the designer's done in the read-only turn that took the read in".into())
    );
    Ok(Read {
        step: asked.m.env.id.clone(),
        asked: asked.m.place.seq,
        done,
        ended: ended.place.seq,
    })
}

/// The reviewer that a review request is for: one that binds names it in its binding.
fn reviewer(m: &Message) -> Option<Seat> {
    let b = &m.body;
    let of = b.get("binding").unwrap_or(b);
    serde_json::from_value(of["worker"].clone()).ok()
}

/// Whether the note of this review request went out after the EVT place `read`.
/// A request's decision is on record before its note goes out. Of a request that
/// is made again the note is first: it is as late as the one that it repeats. The
/// operator's names that one. The controller's (`asked`) names the escalation that
/// it answers, which is no fact here. It repeats the request that stood, and that
/// is the last one of its reviewer.
fn asked_after(
    originals: &[&Message],
    t: Target<'_>,
    step: &str,
    read: u64,
    present: Present,
) -> bool {
    let of = |id: &str, before: u64| {
        let mut all = originals.iter().filter(|m| m.place.seq < before);
        all.find(|m| m.env.id == id && decided(m, t, "review"))
    };
    let last = |seat: Seat, before: u64| {
        let mut all = originals.iter().filter(|m| m.place.seq < before);
        all.rfind(|m| decided(m, t, "review") && reviewer(m).as_ref() == Some(&seat))
    };
    let mut found = of(step, u64::MAX);
    while let Some(m) = found {
        if m.place.seq <= read || !present.contains(m) {
            return false;
        }
        if m.body.get("note").is_none() {
            return true;
        }
        // Each step is to an earlier place, so this ends.
        found = match m.body.get("asked") {
            Some(_) => reviewer(m).and_then(|seat| last(seat, m.place.seq)),
            None => {
                let repeated = m.body["supersedes"].as_str();
                repeated.and_then(|id| of(id, m.place.seq))
            }
        };
    }
    false
}

/// The receipts, by EVT place, whose review is not proved to have been asked for
/// after the read: by the coordinator's decision for the note that the last start
/// of the reviewer's turn took in.
pub(crate) fn early(
    t: Target<'_>,
    originals: &[&Message],
    present: Present,
    read: &Read,
    receipts: &[Receipt],
) -> BTreeSet<u64> {
    let late = |seq: u64| {
        let receipt = originals.iter().find(|m| m.place.seq == seq)?;
        if !present.contains(receipt) {
            return None;
        }
        let seat = receipt.env.from_seat()?;
        let request = &receipt.body["receipt_checkout"]["request"];
        let began = originals.iter().rfind(|m| {
            m.place.seq < seq
                && present.contains(m)
                && turn(m, "started", &seat).is_some()
                && took(m, |note| note["seq"] == *request)
        })?;
        let mut notes = began.body["notes"].as_array()?.iter();
        let note = notes.find(|note| note["seq"] == *request)?;
        let step = note["id"].as_str()?.strip_prefix("note-")?;
        (request.is_u64()
            && began.place.seq > read.ended
            && asked_after(originals, t, step, read.ended, present))
        .then_some(())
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
        let about = json!({"repo":"demo","issue":12,"pr":34,"head":head,"step":STEP,
            "ask":format!("note-{STEP}")});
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
        let body = json!({"trigger":6,"rule":"contract-read","action":"forward","to":"designer",
            "reason":"a contract change","candidates":[],"state":"applied","note":note});
        event(seq, "evt.coordinator.decision", 2, env, body)
    }

    /// A request for a review. `again`: the one that it repeats by the operator's
    /// word, and then its note was sent first.
    fn review(seq: u64, step: &str, again: Option<&str>, head: &str) -> Message {
        let about = json!({"repo":"demo","issue":12,"pr":34,"head":head});
        let env = json!({"id":step,"sender":"coordinator","about":about});
        let mut body = json!({"trigger":11,"rule":"ready-review","action":"review","to":null,
            "reason":"the last stage","candidates":[],"state":"applied"});
        if let Some(old) = again {
            body["trigger"] = json!(0);
            body["rule"] = json!("override");
            body["supersedes"] = json!(old);
            body["override"] = json!({"request":"again-1"});
            body["worker"] = reviewer();
            body["note"] = json!({"stream":"NOTE","seq":20,"id":format!("note-{step}"),
                "time":"20261219T145900Z"});
        } else {
            body["binding"] = json!({"worker":reviewer(),"number":1,"host":"host-a",
                "account":"review-a","model":"gemini-4-neon"});
        }
        event(seq, "evt.coordinator.decision", 2, env, body)
    }

    /// The same by the controller's word. It names the escalation that it answers,
    /// and no fact tells of that one.
    fn review_by_controller(seq: u64, step: &str, head: &str) -> Message {
        let mut m = review(seq, step, Some("halted-12-demo-12"), head);
        let body = m.body.as_object_mut().unwrap();
        body.remove("override");
        body.insert("rule".into(), json!("asked"));
        let seat = json!({"kind":"control","name":"controller"});
        body.insert("asked".into(), json!({"request":"again-1","seat":seat}));
        m
    }

    /// The done, the end of its turn, the start of the final review and its
    /// receipt. Then the request, the start of the designer's turn and the
    /// request for the review.
    fn read(head: &str) -> Vec<Message> {
        let note = json!({"id":format!("note-{STEP}"),"seq":19});
        let taken = json!({"id":"note-review-1","seq":20});
        let env = json!({"about":{"repo":"demo","issue":12,"pr":34,"head":head},
            "seat_parts":reviewer(),"role":"reviewer","account":"review-a","model":"gemini-4-neon"});
        let receipt = json!({"receipt_checkout":{"request":20}});
        vec![
            said(10, "evt.roles.done", 2, head),
            turned(11, "ended", designer(), note.clone()),
            turned(13, "started", reviewer(), taken),
            event(14, "evt.roles.receipt", 2, env, receipt),
            asked(7, STEP, head),
            turned(8, "started", designer(), note),
            review(12, "review-1", None, head),
        ]
    }

    fn sorted(events: &[Message]) -> Vec<&Message> {
        let mut originals: Vec<_> = events.iter().collect();
        originals.sort_by_key(|m| m.place.seq);
        originals
    }

    fn judged(events: &[Message], after: u64) -> Result<Read> {
        judged_by(events, after, Some("designer"), |_, _| false)
    }

    fn judged_by(
        events: &[Message],
        after: u64,
        designer: Option<&str>,
        revoked: impl Fn(&str, u64) -> bool,
    ) -> Result<Read> {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        let originals = sorted(events);
        let present = Present {
            after,
            began: 0,
            moved: None,
        };
        let t = target(&head, &main);
        check(t, &originals, present, designer, true, revoked)
    }

    /// Whether the receipt at EVT 14 can be the final review.
    fn is_late(events: &[Message]) -> bool {
        is_late_at(events, 14)
    }

    fn is_late_at(events: &[Message], seq: u64) -> bool {
        late_with(
            events,
            seq,
            Present {
                after: 5,
                began: 5,
                moved: None,
            },
        )
    }

    fn late_with(events: &[Message], seq: u64, present: Present) -> bool {
        let receipt = Receipt {
            seq,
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
            worst: Default::default(),
            mended: None,
        };
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        let read = judged(events, 5).unwrap();
        let originals = sorted(events);
        let early = early(target(&head, &main), &originals, present, &read, &[receipt]);
        early.is_empty()
    }

    #[test]
    fn the_final_request_turn_and_receipt_share_the_move_bound() {
        let at = |s| hgl_ai_kit::Time::from_timestamp(s, 0).unwrap();
        let present = Present {
            after: 5,
            began: 5,
            moved: Some(at(5)),
        };
        for stale in [None, Some(12), Some(13), Some(14)] {
            let mut events = read(&"a".repeat(40));
            for m in &mut events {
                let time = if Some(m.place.seq) == stale {
                    at(5)
                } else {
                    at(6)
                };
                m.place = m.place.clone().with_accepted_at(time);
            }
            assert_eq!(late_with(&events, 14, present), stale.is_none());
        }
    }

    #[test]
    fn a_read_holds_by_its_done_its_end_and_a_later_final_review() {
        let head = "a".repeat(40);
        let read_events = read(&head);
        let read = judged(&read_events, 5).unwrap();
        let expected = Read {
            step: STEP.into(),
            asked: 7,
            done: 10,
            ended: 11,
        };
        assert_eq!(read, expected);
        assert!(is_late(&read_events));
    }

    #[test]
    fn a_turn_of_v3_is_read_as_one_of_v2() {
        let head = "a".repeat(40);
        let as_v = |events: &[Message], v: u32| {
            let mut events = events.to_vec();
            for m in &mut events {
                if m.env.kind == "evt.bridge.turn" {
                    m.env.v = v;
                }
            }
            events
        };
        let events = read(&head);
        let v3 = as_v(&events, 3);
        assert_eq!(judged(&v3, 5).unwrap(), judged(&events, 5).unwrap());
        assert!(is_late(&v3));
        assert!(judged(&as_v(&events, 4), 5).is_err());

        // A refused end is no clean one, as any other failed end.
        let why = |kind: &str| {
            let mut events = v3.clone();
            events[1].body["phase"] = json!("failed");
            events[1].body["outcome"] = json!("failed");
            events[1].body["ending"] = json!({"kind":kind,"why":"flagged"});
            judged(&events, 5).unwrap_err().to_string()
        };
        assert_eq!(why("refused"), why("crashed"));

        // The designer's turn that could write undoes the read.
        let mut wrote = v3.clone();
        wrote[5].body["can_write"] = json!(true);
        let why = judged(&wrote, 5).unwrap_err().to_string();
        assert!(why.contains("wrote this contract change"), "{why}");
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
        soon[1].place.seq = 13;
        soon[2].place.seq = 11;
        assert!(!is_late(&soon));
    }

    /// The turn of a review can start long after its request went out.
    #[test]
    fn a_review_asked_for_before_the_read_is_not_the_final_one() {
        let head = "a".repeat(40);
        let edit = |f: &dyn Fn(&mut Message)| {
            let mut events = read(&head);
            f(&mut events[6]);
            events
        };
        // Asked for while the designer still read, or before that.
        for seq in [6, 9] {
            assert!(!is_late(&edit(&|m| m.place.seq = seq)), "{seq}");
        }
        // Nothing says when, or only words of another change or sender.
        let mut none = read(&head);
        none.remove(6);
        assert!(!is_late(&none));
        assert!(!is_late(&edit(&|m| m.env.sender = "operator".into())));
        assert!(!is_late(&edit(&|m| {
            m.env.about.as_mut().unwrap().head = Some("c".repeat(40));
        })));
        let mut unnamed = read(&head);
        unnamed[2].body["notes"][0]["id"] = json!("note-other");
        assert!(!is_late(&unnamed));
    }

    /// The note of a request made again is out before its decision, so only the
    /// request that it repeats shows that it is late enough.
    #[test]
    fn a_review_asked_for_again_is_as_late_as_the_first_request() {
        let head = "a".repeat(40);
        for again in [
            review(13, "review-2", Some("review-1"), &head),
            review_by_controller(13, "review-2", &head),
        ] {
            for (first, late) in [(Some(12), true), (Some(9), false), (None, false)] {
                let mut events = read(&head);
                events[2].place.seq = 14;
                events[2].body["notes"][0]["id"] = json!("note-review-2");
                events[3].place.seq = 15;
                events.push(again.clone());
                match first {
                    Some(seq) => events[6].place.seq = seq,
                    None => _ = events.remove(6),
                }
                let by = &again.body["rule"];
                assert_eq!(is_late_at(&events, 15), late, "{by} {first:?}");
            }
        }
    }

    /// The operator repeats the request that the controller repeated. A request to
    /// another reviewer in between is none of theirs.
    #[test]
    fn a_review_asked_for_again_and_again_is_as_late_as_the_first_request() {
        let head = "a".repeat(40);
        for (first, late) in [(12, true), (9, false)] {
            let mut events = read(&head);
            events[2].place.seq = 16;
            events[2].body["notes"][0]["id"] = json!("note-review-3");
            events[3].place.seq = 17;
            events[6].place.seq = first;
            let mut other = review(13, "review-other", None, &head);
            other.body["binding"]["worker"]["role"] = json!("review-final");
            events.push(other);
            events.push(review_by_controller(14, "review-2", &head));
            events.push(review(15, "review-3", Some("review-2"), &head));
            assert_eq!(is_late_at(&events, 17), late, "{first}");
        }
    }

    #[test]
    fn rejected_reads_are_distinct_from_a_pending_word_or_turn_end() {
        let head = "a".repeat(40);
        let rejected = |events: &[Message]| judged(events, 5).unwrap_err().is::<Rejected>();
        let mut events = read(&head);
        events[1].body["can_write"] = json!(true);
        assert!(rejected(&events));
        events[1].body["can_write"] = json!(false);
        events[1].body["outcome"] = json!("stopped");
        assert!(rejected(&events));
        events.remove(1);
        assert!(!rejected(&events));
        events.remove(0);
        assert!(!rejected(&events));
        assert!(judged(&read(&head), 7).unwrap_err().is::<Rejected>());
    }

    #[test]
    fn a_finished_turn_without_a_passing_word_needs_intervention() {
        let head = "a".repeat(40);
        let rejected = |events: &[Message]| judged(events, 5).unwrap_err().is::<Rejected>();
        for (phase, outcome) in [
            ("ended", "stopped"),
            ("failed", "failed"),
            ("ended", "clean"),
        ] {
            let mut events = read(&head);
            events.remove(0); // No done. Keep the end and the start.
            events[0].body["phase"] = json!(phase);
            events[0].body["outcome"] = json!(outcome);
            assert!(rejected(&events));
            events.push(said(10, "evt.roles.blocked", 1, &head));
            assert!(rejected(&events));
            events[0].body["notes"][0]["id"] = json!("note-other");
            assert!(!rejected(&events));
            events.remove(0);
            assert!(!rejected(&events));
        }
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
            let e = judged(&events, 5).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
        // From before the branch's present visit.
        let e = judged(&whole(), 10).unwrap_err().to_string();
        assert!(e.contains(missing), "{e}");
        let older = "the one at EVT 7 is from before the branch's present visit";
        assert!(e.contains(older), "{e}");
        // The designer's last word counts.
        let mut objects = whole();
        objects.push(said(15, "evt.roles.blocked", 1, &head));
        let e = judged(&objects, 5).unwrap_err().to_string();
        assert!(e.contains("does not pass this contract"), "{e}");
        objects[7].place.seq = 9;
        judged(&objects, 5).unwrap();
    }

    /// Of a change that `read_paths` names, the same is asked in other words.
    #[test]
    fn the_texts_name_a_contract_only_where_there_is_one() {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        let without = |seq: u64| {
            let mut events = read(&head);
            events.retain(|m| m.place.seq != seq);
            events
        };
        let mut objects = read(&head);
        objects.push(said(15, "evt.roles.blocked", 1, &head));
        let mut wrote = read(&head);
        wrote[1].body["can_write"] = json!(true);
        for (events, contract, change) in [
            (
                without(7),
                "read of the contract at",
                "read of the change at",
            ),
            (
                without(10),
                "read of the contract at",
                "read of the change at",
            ),
            (objects, "pass this contract:", "pass this change:"),
            (
                wrote,
                "wrote this contract change and",
                "wrote this change and",
            ),
        ] {
            for (of, why) in [(true, contract), (false, change)] {
                let present = Present {
                    after: 5,
                    began: 0,
                    moved: None,
                };
                let (t, originals) = (target(&head, &main), sorted(&events));
                let e = check(t, &originals, present, Some("designer"), of, |_, _| false);
                let e = e.unwrap_err().to_string();
                assert!(e.contains(why), "{why}: {e}");
            }
        }
    }

    /// The done has to answer the note, in the turn that took the note in.
    #[test]
    fn a_done_of_another_ask_or_turn_is_not_the_read() {
        let head = "a".repeat(40);
        let edit = |i: usize, f: &dyn Fn(&mut Message)| {
            let mut events = read(&head);
            f(&mut events[i]);
            events
        };
        let ask = |ask: Option<&str>| {
            let ask = ask.map(str::to_owned);
            edit(0, &|m| m.env.about.as_mut().unwrap().ask = ask.clone())
        };
        let missing = "missing: the designer's read of the contract";
        let turn = "in the read-only turn that took the read in";
        let mut no_start = read(&head);
        no_start.remove(5);
        for (events, why) in [
            (ask(None), missing),
            (ask(Some("evt-other")), missing),
            (ask(Some(STEP)), missing),
            // A helper's completion.
            (
                edit(0, &|m| {
                    m.body["for"] = json!("debug");
                    m.body["ask"] = json!(format!("note-{STEP}"));
                }),
                missing,
            ),
            // Sent by an earlier turn, which did not take the note in.
            (no_start, turn),
            (edit(0, &|m| m.place.seq = 6), turn),
            (
                edit(5, &|m| m.body["id"] = json!("20261219T150000Z-host-a-x-0")),
                turn,
            ),
            (
                edit(5, &|m| m.body["notes"][0]["id"] = json!("note-other")),
                turn,
            ),
            (
                edit(5, &|m| {
                    m.env.sender = "bridge.host-b".into();
                    m.body["host"] = json!("host-b");
                }),
                turn,
            ),
            // Not said to be read-only.
            (
                edit(1, &|m| {
                    m.body.as_object_mut().unwrap().remove("can_write");
                }),
                turn,
            ),
        ] {
            let e = judged(&events, 5).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    /// The present visit began at EVT 6. The decision for a note of the earlier
    /// one is put on record only then. `tier/tests.rs` has the events.
    #[test]
    fn a_request_of_an_earlier_visit_is_not_one_of_this() {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        for (trigger, holds) in [(2, false), (5, false), (6, true)] {
            let mut events = read(&head);
            events[4].body["trigger"] = json!(trigger);
            let present = Present {
                after: 6,
                began: 6,
                moved: None,
            };
            let (t, originals) = (target(&head, &main), sorted(&events));
            match check(t, &originals, present, Some("designer"), true, |_, _| false) {
                Ok(_) => assert!(holds, "{trigger}"),
                Err(e) => {
                    let e = e.to_string();
                    assert!(!holds && e.contains("the coordinator's request"), "{e}");
                    let why = format!("EVT 7 answers EVT {trigger}, and this visit");
                    assert!(e.contains(&why), "{e}");
                }
            }
        }
    }

    /// The lander asked the receiver of a first visit only after the event that
    /// the request answers. The coordinator does not ask again.
    #[test]
    fn a_request_can_answer_an_event_from_before_the_lander_saw_the_visit() {
        let mut events = read(&"a".repeat(40));
        judged(&events, 6).unwrap();
        events[4].body["trigger"] = json!(3);
        judged(&events, 6).unwrap();
        // What was said by then still does not count.
        judged(&events, 10).unwrap_err();
    }

    /// hgl-ai#5682: on a first visit the coordinator can ask for (and the designer
    /// can complete) the read before the lander notes the visit. On a later visit
    /// that request does not count.
    #[test]
    fn a_first_visit_counts_a_request_before_after_and_a_later_visit_does_not() {
        let (head, main) = ("a".repeat(40), "b".repeat(40));
        let t = target(&head, &main);
        let events = read(&head);
        let originals = sorted(&events);
        let seen = |after| Seen {
            high: crate::risk::Issues::new(),
            sensitive: crate::risk::Issues::new(),
            stay: crate::risk::Stay::Opened,
            after,
        };
        let visit = |after, first| Asked {
            receiver: "e".repeat(32),
            visit: "d".repeat(64),
            facts: "f".repeat(64),
            issues: vec![],
            after,
            trail: Vec::new(),
            moved: None,
            began: if first { 0 } else { after + 1 },
        };
        let run = |p| check(t, &originals, p, Some("designer"), true, |_, _| false);
        // Request at EVT 7, read ends at EVT 11; lander noted the visit at EVT 12.
        let first = Present::of(&seen(0), Some(&visit(12, true)));
        assert_eq!((first.after, first.began), (0, 0));
        let done = run(first).unwrap();
        assert_eq!(done.asked, 7);
        // A push before the request still lets it count; one at or after it does not.
        assert!(run(Present::of(&seen(5), Some(&visit(12, true)))).is_ok());
        assert!(run(Present::of(&seen(7), Some(&visit(12, true)))).is_err());
        // On a later visit the same request before `after` is refused.
        let later = Present::of(&seen(0), Some(&visit(12, false)));
        assert_eq!((later.after, later.began), (12, 13));
        let e = run(later).unwrap_err().to_string();
        let want = "the one at EVT 7 is from before the branch's present visit, \
                    which counts after EVT 12";
        assert!(e.contains(want), "{e}");
        // On a first visit a review started after the read (EVT 13) and received after
        // `asked.after` (EVT 14) is not marked early when `asked.after` is EVT 13.
        let receipt = Receipt {
            seq: 14,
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
            worst: Default::default(),
            mended: None,
        };
        let first_late = Present::of(&seen(0), Some(&visit(13, true)));
        assert!(early(t, &originals, first_late, &done, &[receipt]).is_empty());
    }

    /// The rules can name another designer, two or none while the gate runs.
    #[test]
    fn only_the_present_designers_read_holds() {
        let events = read(&"a".repeat(40));
        for (designer, why) in [
            (Some("drafts"), "a read by drafts"),
            (None, "no single designer"),
        ] {
            let e = judged_by(&events, 5, designer, |_, _| false).unwrap_err();
            assert!(e.to_string().contains(why), "{why}: {e}");
        }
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
        none.remove(4);
        let mut newer = read(&head);
        newer.push(asked(9, "read-6-8-demo-12", &head));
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
            (
                edit(&|m| m.body["to"] = json!("architect")),
                "a read by designer",
            ),
            (newer, word),
            (other_note, "the end of the designer's turn"),
        ] {
            let e = judged(&events, 5).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn a_revoked_bridge_gives_no_read() {
        let events = read(&"a".repeat(40));
        let e = judged_by(&events, 5, Some("designer"), |_, _| true).unwrap_err();
        assert!(e.to_string().contains("the designer's read"), "{e}");
    }

    /// The request answers EVT 6. A done after the cutoff can be a copy of one
    /// from before it, unless the request is later than the cutoff.
    #[test]
    fn a_bridge_revoked_since_the_request_gives_no_read() {
        let head = "a".repeat(40);
        let through =
            |cutoff: u64| move |who: &str, seq: u64| who == "bridge.host-a" && seq <= cutoff;
        let events = read(&head);
        judged_by(&events, 5, Some("designer"), through(5)).unwrap();
        for cutoff in [6, 7] {
            let e = judged_by(&events, 5, Some("designer"), through(cutoff)).unwrap_err();
            assert!(e.to_string().contains("the designer's read"), "{e}");
        }
        // What it objected to stays.
        let mut objects = read(&head);
        objects.push(said(15, "evt.roles.blocked", 1, &head));
        let e = judged_by(&objects, 5, Some("designer"), through(20)).unwrap_err();
        assert!(e.to_string().contains("does not pass"), "{e}");
    }
}

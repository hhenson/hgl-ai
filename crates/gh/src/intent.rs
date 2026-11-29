//! The landing record's states (hgl-ai#123, part 2: the architect's intent table on #123,
//! its addendum, and rows 5a, 18 and 19 of the landing verdict design). The record
//! `landing.<repo>.<pr>` ([`progress`]) is written and deleted here only, each transition
//! under the landing lock, on the verdict ([`crate::landing`]) of a pull request read in
//! the same invocation.
//!
//! States: none; **Intent, new** (written this attempt, no request of it left without a
//! refusal); **Intent, sent** (a request got no answer or was accepted, `uuid` once GitHub
//! gives one; never cleared); **Merged** (`merge` set from a [`LandedMerge`], then the steps
//! after it). The owner is `by`: only it sends the request, writes Merged and runs the
//! steps. An obsolete intent may be deleted by any lander, since nothing can merge from it.
//!
//! | # | State | Event | Next | Record |
//! | --- | --- | --- | --- | --- |
//! | 1 | none | gate allows; hold read; about to PUT | Intent, new | write; no PUT if it fails. A record there keeps `sent`, `uuid` |
//! | 2 | Intent, new | PUT refused (4xx), verdict REFUSED | none | delete |
//! | 2a | Intent, sent | a later PUT refused | Intent, sent | keep; Auth, RateLimited to the caller |
//! | 3 | Intent | PUT no answer (EOF, timeout, 5xx, did not start) | Intent, sent | keep; set `sent` |
//! | 4 | Intent | PUT accepted | Intent, sent + uuid | keep |
//! | 5 | Intent | verdict CONFIRMED | Merged | write `merge` (owner); another lander: BLOCKED |
//! | 5a | Intent | verdict WAIT, rule 3 | same | keep, whatever the PUT said |
//! | 6 | Intent + uuid | its poll failed, verdict REFUSED | none | delete |
//! | 7 | Intent | poll pending at the deadline | Intent | keep; WAIT |
//! | 8 | Intent | verdict OBSOLETE (rule 2, 7, `C` empty), or open at another head | none | delete (any lander) |
//! | 9 | Intent | open at its head, gate allows | Intent | the owner PUTs again (a pending request of ours is adopted) |
//! | 10 | Intent | open at its head, gate does not allow | Intent | keep |
//! | 11 | Intent | opt-out | Intent | the coordinator's (part 4): no PUT; 5 to 8 apply |
//! | 12 | Intent, the coordinator's | the controller lands the same head | same, `by` controller | rewrite `by` only; never the reverse |
//! | 13 | any | hold active | same | untouched: no read, no PUT, no step |
//! | 14 | Merged | a step done / failed | Merged | mark / keep, PARTIAL |
//! | 15 | Merged | every step done | none | delete; a failed delete is PARTIAL |
//! | 16 | Merged | another lander | Merged | untouched; BLOCKED, no GitHub call |
//! | 17, 18 | unreadable, or the hub and GitHub disagree (rules 1, 5, 6) | any | same | BLOCKED; no tool deletes or rewrites it |
//! | 19 | any | a read failed (rules 0a, 0b) | same | untouched |

#[path = "progress.rs"]
pub mod progress;

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::gate::{Kind, Outcome};
use crate::landing::{Found, LandedMerge, Verdict};
use crate::merge::Merge;
use crate::table::hold_active;
use crate::{Result, short, state};
use progress::Progress;

/// Who lands: the owner a record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lander {
    /// `gh land`, `gh merge-if-clean`, `gh pins sync`: the controller's commands.
    #[default]
    Controller,
    /// The coordinator's own landing (`coordinator_lands`, hgl-ai#123 part 4).
    Coordinator,
}

impl Lander {
    pub fn name(self) -> &'static str {
        match self {
            Lander::Controller => "controller",
            Lander::Coordinator => "coordinator",
        }
    }
}

/// A record's state, from its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    None,
    /// Intent, new: no request of it may be in.
    New,
    /// Intent, sent: a request of it may be in.
    Sent,
    Merged,
    /// No head: unreadable (row 17).
    Unreadable,
}

pub fn state_of(r: Option<&Progress>) -> State {
    match r {
        None => State::None,
        Some(p) if hgl_ai_proto::check_head(&p.head).is_err() => State::Unreadable,
        Some(p) if p.merge().is_some() => State::Merged,
        Some(p) if p.sent => State::Sent,
        Some(_) => State::New,
    }
}

fn is_intent(r: Option<&Progress>) -> bool {
    matches!(state_of(r), State::New | State::Sent)
}

/// What a transition does to the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Keep,
    Write(Progress),
    Delete,
}

/// The one place the record is written or deleted.
pub async fn apply(bus: &Bus, repo: &str, number: u64, c: &Change) -> Result<()> {
    match c {
        Change::Keep => Ok(()),
        Change::Write(p) => progress::write(bus, repo, number, p).await,
        Change::Delete => progress::delete(bus, repo, number).await,
    }
}

/// Row 13: the hold, read now. `Some(until)` while it holds. Called under the lock right
/// before each GitHub call that starts a transition: the entry read, the merge request
/// and the read after it.
pub async fn hold_now(bus: &Bus) -> Result<Option<String>> {
    Ok(bus
        .state_get(state::KEY_HOLD)
        .await?
        .filter(|h| hold_active(&h.value, chrono::Utc::now()))
        .map(|h| bounded(h.value.trim())))
}

/// The HOLD outcome of row 13: nothing read, nothing changed. Tried again: `gh land`
/// waits for the hold to pass, up to its deadline.
pub fn held(repo: &str, number: u64, head: &str, until: &str) -> Outcome {
    Outcome::new(
        Kind::Hold,
        format!("{repo} #{number}: hold until {until}; the landing record is left as it is HOLD"),
        true,
        head,
    )
}

/// A hub value shown in a line, bounded.
fn bounded(t: &str) -> String {
    t.chars().take(80).collect()
}

/// Row 16, before any GitHub call: a record merged, the landing of another lander, is
/// untouched: BLOCKED. A failed read is the error (row 19).
pub async fn owned_elsewhere(
    bus: &Bus,
    repo: &str,
    number: u64,
    by: Lander,
    head: &str,
) -> Result<Option<Outcome>> {
    let r = progress::read(bus, repo, number).await?;
    Ok(match r {
        Some(p) if state_of(Some(&p)) == State::Merged && p.by != by => Some(Outcome::new(
            Kind::Blocked,
            format!(
                "{repo} #{number}: merged at {}, its landing is the {}'s; left to it BLOCKED",
                short(&p.head),
                p.by.name()
            ),
            false,
            head,
        )),
        _ => None,
    })
}

/// What an entry verdict leaves `by`, with the record it was made on: pure, so the dry run
/// says what the run does. Rows 5 (another's intent merged), 8 (obsolete), 12 (the
/// coordinator never takes the controller's intent) and 16.
pub fn resolve(by: Lander, v: Verdict, record: Option<&Progress>) -> (Verdict, Change) {
    match (v, record) {
        // Row 8: nothing can merge from it; any lander.
        (v @ Verdict::Obsolete(_), r) if is_intent(r) => (v, Change::Delete),
        (Verdict::Merge(pr), Some(p))
            if is_intent(Some(p)) && !p.head.eq_ignore_ascii_case(&pr.head) =>
        {
            (Verdict::Merge(pr), Change::Delete)
        }
        // Row 12, never the reverse.
        (Verdict::Merge(_), Some(p))
            if is_intent(Some(p)) && p.by == Lander::Controller && by != Lander::Controller =>
        {
            (
                Verdict::Blocked(format!(
                    "the controller's landing at {} is in flight; the {} never takes it over",
                    short(&p.head),
                    by.name()
                )),
                Change::Keep,
            )
        }
        // Rows 5 and 16: merged, another lander's landing.
        (Verdict::Confirmed(m, Found::Recorded(p)), _) if p.by != by => (
            Verdict::Blocked(format!(
                "merged at {} as {}, its landing is the {}'s; left to it",
                short(m.head()),
                short(m.merge()),
                p.by.name()
            )),
            Change::Keep,
        ),
        (v, _) => (v, Change::Keep),
    }
}

/// Rows 1, 8 and 12: the record to write right before the merge request, from the one read
/// at the point before it (the verdict there was MERGE: open, nothing claimed). `Err`: why
/// `by` may not send it.
pub fn begin(
    by: Lander,
    head: &str,
    record: Option<&Progress>,
) -> std::result::Result<Change, String> {
    match (state_of(record), record) {
        (State::None, _) => Ok(Change::Write(Progress::intent_by(head, by))),
        (State::New | State::Sent, Some(p)) if p.head.eq_ignore_ascii_case(head) => {
            if p.by == by {
                // Row 1: no fresh record; `sent` and `uuid` stay.
                Ok(Change::Keep)
            } else if by == Lander::Controller {
                // Row 12: `by` only; `sent` and `uuid` stay, so row 2a holds for it too.
                let mut p = p.clone();
                p.by = by;
                p.updated_at = hgl_ai_proto::utc_now_stamp();
                Ok(Change::Write(p))
            } else {
                Err(format!(
                    "the {}'s landing at {} is in flight; the {} never takes it over",
                    p.by.name(),
                    short(&p.head),
                    by.name()
                ))
            }
        }
        // Row 8: an intent at another head, the pull request open at this one: obsolete.
        (State::New | State::Sent, Some(_)) => Ok(Change::Write(Progress::intent_by(head, by))),
        // Not after a MERGE verdict (rules 1, 6); never rewritten (row 18).
        (s, _) => Err(format!("its landing record is {s:?}; left as it is")),
    }
}

/// Rows 3 and 4: the merge request may be in: `sent`, and the id GitHub gave.
pub fn sent(p: &Progress, res: &Merge) -> Change {
    if !res.may_be_in() {
        return Change::Keep;
    }
    let uuid = res.uuid().map(String::from).or_else(|| p.uuid.clone());
    if p.sent && uuid == p.uuid {
        return Change::Keep;
    }
    let mut p = p.clone();
    p.sent = true;
    p.uuid = uuid;
    p.updated_at = hgl_ai_proto::utc_now_stamp();
    Change::Write(p)
}

/// Rows 2, 2a and 6, on the verdict REFUSED only (rule 9: open, nothing claimed): the
/// intent goes when no request of it may be in, or when GitHub failed the request it
/// accepted; a refusal of a later request says nothing about an earlier one.
pub fn refused(p: &Progress, res: &Merge) -> Change {
    match res {
        Merge::Failed { .. } => Change::Delete,
        _ if !p.sent => Change::Delete,
        _ => Change::Keep,
    }
}

/// Row 5: the merge GitHub shows as intended, recorded by its owner.
pub fn merged(p: Option<&Progress>, m: &LandedMerge, by: Lander) -> Change {
    let mut rec = Progress::merged(m, by);
    if let Some(p) = p {
        rec.sent = p.sent;
        rec.uuid = p.uuid.clone();
    }
    Change::Write(rec)
}

/// Row 14: a step after the merge done (or the notes' time chosen).
pub async fn step(bus: &Bus, repo: &str, number: u64, p: &Progress) -> Result<()> {
    apply(bus, repo, number, &Change::Write(p.clone())).await
}

/// Row 15: every step done; the record goes.
pub async fn retire(bus: &Bus, repo: &str, number: u64) -> Result<()> {
    apply(bus, repo, number, &Change::Delete).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Pr;
    use crate::testutil::json;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    const M: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";

    fn open_at(head: &str) -> Pr {
        Pr {
            merged: false,
            state: "open".into(),
            head: head.into(),
            ..Pr::from_rest(&json("pr-open.json")).unwrap()
        }
    }
    fn intent(by: Lander, sent: bool) -> Progress {
        let mut p = Progress::intent_by(HEAD, by);
        p.sent = sent;
        p
    }
    fn word(v: &Verdict) -> &'static str {
        match v {
            Verdict::Merge(_) => "MERGE",
            Verdict::Blocked(_) => "BLOCKED",
            Verdict::Obsolete(_) => "OBSOLETE",
            Verdict::Confirmed(..) => "CONFIRMED",
            _ => "OTHER",
        }
    }
    const C: Lander = Lander::Controller;
    const K: Lander = Lander::Coordinator;

    #[test]
    fn states() {
        assert_eq!(state_of(None), State::None);
        assert_eq!(state_of(Some(&intent(C, false))), State::New);
        assert_eq!(state_of(Some(&intent(C, true))), State::Sent);
        assert_eq!(
            state_of(Some(&Progress::recorded(HEAD, Some(M)))),
            State::Merged
        );
        assert_eq!(state_of(Some(&Progress::default())), State::Unreadable);
    }

    /// The entry rows, each lander, each state: what the verdict leaves and what the record
    /// gets.
    #[test]
    fn the_entry_rows() {
        let other = "b".repeat(40);
        let m = LandedMerge::for_test(HEAD, M);
        let merged_rec = Progress::recorded(HEAD, Some(M)).of(K);
        type Case = (
            &'static str,
            Lander,
            Verdict,
            Option<Progress>,
            &'static str,
            Change,
        );
        let cases: Vec<Case> = vec![
            // Row 8: obsolete, any lander, new or sent.
            (
                "8 obsolete new, controller",
                C,
                Verdict::Obsolete("x".into()),
                Some(intent(K, false)),
                "OBSOLETE",
                Change::Delete,
            ),
            (
                "8 obsolete sent, coordinator",
                K,
                Verdict::Obsolete("x".into()),
                Some(intent(C, true)),
                "OBSOLETE",
                Change::Delete,
            ),
            (
                "8 obsolete, no record",
                C,
                Verdict::Obsolete("x".into()),
                None,
                "OBSOLETE",
                Change::Keep,
            ),
            (
                "8 open at another head",
                K,
                Verdict::Merge(open_at(&other)),
                Some(intent(C, true)),
                "MERGE",
                Change::Delete,
            ),
            // Row 18: a merged record is never deleted as obsolete.
            (
                "18 obsolete merged record",
                C,
                Verdict::Obsolete("x".into()),
                Some(merged_rec.clone()),
                "OBSOLETE",
                Change::Keep,
            ),
            // Row 12, never the reverse.
            (
                "12 the controller, the coordinator's intent",
                C,
                Verdict::Merge(open_at(HEAD)),
                Some(intent(K, true)),
                "MERGE",
                Change::Keep,
            ),
            (
                "12 the coordinator, the controller's intent",
                K,
                Verdict::Merge(open_at(HEAD)),
                Some(intent(C, false)),
                "BLOCKED",
                Change::Keep,
            ),
            (
                "9 the owner's own intent",
                K,
                Verdict::Merge(open_at(HEAD)),
                Some(intent(K, true)),
                "MERGE",
                Change::Keep,
            ),
            // Rows 5 and 16: merged, another's landing.
            (
                "5 confirmed, the coordinator's intent",
                C,
                Verdict::Confirmed(m.clone(), Found::Recorded(intent(K, true))),
                Some(intent(K, true)),
                "BLOCKED",
                Change::Keep,
            ),
            (
                "16 confirmed, the coordinator's merged record",
                C,
                Verdict::Confirmed(m.clone(), Found::Recorded(merged_rec.clone())),
                Some(merged_rec.clone()),
                "BLOCKED",
                Change::Keep,
            ),
            (
                "5 confirmed, its own",
                K,
                Verdict::Confirmed(m.clone(), Found::Recorded(merged_rec.clone())),
                Some(merged_rec.clone()),
                "CONFIRMED",
                Change::Keep,
            ),
            (
                "adoption, no record",
                C,
                Verdict::Confirmed(m.clone(), Found::Unrecorded),
                None,
                "CONFIRMED",
                Change::Keep,
            ),
        ];
        for (what, by, v, r, want, change) in cases {
            let (v, c) = resolve(by, v, r.as_ref());
            assert_eq!((word(&v), c), (want, change), "{what}");
        }
    }

    /// Rows 1, 8 and 12 at the merge request.
    #[test]
    fn the_intent_written_before_the_request() {
        let w = |c: std::result::Result<Change, String>| match c {
            Ok(Change::Write(p)) => Some((p.head.clone(), p.by, p.sent, p.uuid.clone())),
            Ok(Change::Keep) => None,
            other => panic!("{other:?}"),
        };
        // Row 1.
        assert_eq!(w(begin(C, HEAD, None)), Some((HEAD.into(), C, false, None)));
        // A record there, the owner's: kept as it is, `sent` and `uuid` with it.
        let mut sent = intent(K, true);
        sent.uuid = Some("u-1".into());
        assert_eq!(w(begin(K, HEAD, Some(&sent))), None);
        // Row 12: the controller rewrites `by` only.
        assert_eq!(
            w(begin(C, HEAD, Some(&sent))),
            Some((HEAD.into(), C, true, Some("u-1".into())))
        );
        // Never the reverse.
        assert!(begin(K, HEAD, Some(&intent(C, false))).is_err());
        // Row 8: at another head, a fresh intent.
        let other = "b".repeat(40);
        assert_eq!(
            w(begin(K, &other, Some(&intent(C, true)))),
            Some((other.clone(), K, false, None))
        );
        // Row 18: a merged or unreadable record is not rewritten.
        assert!(begin(C, HEAD, Some(&Progress::recorded(HEAD, Some(M)))).is_err());
        assert!(begin(C, HEAD, Some(&Progress::default())).is_err());
    }

    /// Rows 2, 2a, 3, 4 and 6 after the request.
    #[test]
    fn the_request_rows() {
        let refused = Merge::Refused {
            why: "x".into(),
            stop: None,
        };
        let none = Merge::NoAnswer {
            why: "EOF".into(),
            stop: None,
        };
        let accepted = Merge::Pending {
            uuid: Some("u-2".into()),
            why: "x".into(),
        };
        let failed = Merge::Failed {
            uuid: "u-2".into(),
            why: "x".into(),
        };
        let new = intent(C, false);
        let mut was_sent = intent(C, true);
        was_sent.uuid = Some("u-1".into());
        // Row 3: no answer sets `sent`; row 4: accepted, its uuid too.
        match sent(&new, &none) {
            Change::Write(p) => assert!(p.sent && p.uuid.is_none()),
            c => panic!("{c:?}"),
        }
        match sent(&was_sent, &accepted) {
            Change::Write(p) => assert_eq!((p.sent, p.uuid.as_deref()), (true, Some("u-2"))),
            c => panic!("{c:?}"),
        }
        assert_eq!(sent(&was_sent, &none), Change::Keep, "the uuid stays");
        assert_eq!(sent(&new, &refused), Change::Keep);
        // Row 2: refused, new: deleted. Row 2a: sent: kept. Row 6: its poll failed: deleted.
        assert_eq!(super::refused(&new, &refused), Change::Delete);
        assert_eq!(super::refused(&was_sent, &refused), Change::Keep);
        assert_eq!(super::refused(&was_sent, &failed), Change::Delete);
        // Row 5: the merge recorded by its owner.
        match merged(Some(&was_sent), &LandedMerge::for_test(HEAD, M), K) {
            Change::Write(p) => assert_eq!((p.merge(), p.by), (Some(M), K)),
            c => panic!("{c:?}"),
        }
    }
}

//! The landing record's states (hgl-ai#123, part 2: the architect's intent table on #123,
//! its addendum, and rows 5a, 18 and 19 of the landing verdict design). The record
//! `landing.<repo>.<pr>` ([`progress`]) is written and deleted here only, each transition
//! under the landing lock, on the verdict ([`crate::landing`]) of a pull request read in
//! the same invocation.
//!
//! States: none; **Intent, new** (written this attempt, no request of it left without a
//! refusal); **Intent, sent** (a request got no answer or was accepted, `uuid` once GitHub
//! gives one; never cleared); **Closed** (both mains advanced without a forge acknowledgement);
//! **Merged** (`merge` set from a [`LandedMerge`], then the steps
//! after it). The owner is `by`: only it sends the request, writes Merged and runs the
//! steps. An obsolete intent may be deleted by any lander, since nothing can merge from it.
//! Every change is made on the revision the attempt last read or wrote ([`apply`]), the
//! landing lock confirmed right before it; a record changed meanwhile is left as it is.
//!
//! | # | State | Event | Next | Record |
//! | --- | --- | --- | --- | --- |
//! | 1 | none | gate allows; hold read; about to PUT | Intent, new | write; no PUT if it fails. A record there keeps `sent`, `uuid` |
//! | 2 | Intent, new (this attempt's) | PUT refused (4xx), verdict REFUSED | none | delete |
//! | 2a | Intent, sent | a later PUT refused | Intent, sent | keep; Auth, RateLimited to the caller |
//! | 3 | Intent | PUT no answer (EOF, timeout, 5xx, did not start) | Intent, sent | keep; set `sent` |
//! | 4 | Intent | PUT accepted | Intent, sent + uuid | write before the poll; the first uuid stays |
//! | 5 | Intent | verdict CONFIRMED | Merged | write `merge` (owner); another lander: BLOCKED |
//! | 5a | Intent | verdict WAIT, rule 3 | same | keep, whatever the PUT said |
//! | PC-10 | Intent | both mains confirmed, original head closed or retargeted unmerged | Closed | retain the staged SHA across ask retirement |
//! | PC-10 | Closed | forge confirms that SHA at the original head into main | Merged | keep the closure otherwise |
//! | PC-10 | Closed | reopened on main at another reviewed head | Intent, new | archive the old push before replacing the record |
//! | 6 | Intent + uuid | the poll of that uuid failed, verdict REFUSED | none active | retain the failed intent for diagnosis |
//! | 7 | Intent | poll pending at the deadline | Intent | keep; WAIT |
//! | 8 | Intent | verdict OBSOLETE (rule 2, 7, `C` empty), or open at another head, on entry or at the read back | none | delete (any lander) |
//! | 9 | Intent | open at its head, gate allows | Intent | the owner PUTs again (a pending request of ours is adopted) |
//! | 10 | Intent | open at its head, gate does not allow | Intent | keep |
//! | 11 | Intent | opt-out | Intent | the coordinator's (part 4): no PUT; 5 to 8 apply |
//! | 12 | Intent, the coordinator's | the controller lands the same head | same, `by` controller | rewrite `by` only, on entry before the gate; never the reverse |
//! | 13 | any | hold active | same | untouched: no read, update, PUT, poll or step; read before each |
//! | 14 | Merged | a step done / failed | Merged | mark / keep, PARTIAL |
//! | 15 | Merged | every step done | none | delete; a failed delete is PARTIAL |
//! | 16 | Merged | another lander | Merged | untouched; BLOCKED, no GitHub call |
//! | 17, 18 | unreadable, or the hub and GitHub disagree (rules 1, 5, 6) | any | same | BLOCKED; no tool deletes or rewrites it |
//! | 19 | any | a read failed (rules 0a, 0b; `state` or `merged` missing) | same | untouched |

#[path = "progress.rs"]
pub mod progress;

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::gate::{Kind, Outcome};
use crate::landing::{Found, LandedMerge, Verdict};
use crate::lock::LandLock;
use crate::merge::Merge;
use crate::{Result, short};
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
    /// Only service reconciliation can establish whether this push took effect.
    Dispatched,
    /// Both mains advanced but the forge never acknowledged the push.
    Closed,
    Merged,
    /// No head: unreadable (row 17).
    Unreadable,
}

pub fn state_of(r: Option<&Progress>) -> State {
    match r {
        None => State::None,
        Some(p) if hgl_ai_proto::check_head(&p.head).is_err() => State::Unreadable,
        Some(p) if p.merge().is_some() => State::Merged,
        Some(p) if p.verified_closure().is_some() => State::Closed,
        Some(p) if p.closed_stage.is_some() => State::Unreadable,
        Some(p) if p.pending_dispatch() => State::Dispatched,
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
    Write(Box<Progress>),
    /// A poll diagnostic alone. The verdict does not depend on storing it.
    Diagnostic(Box<Progress>),
    Delete,
}

/// Row 13: the hold, read now. `Some(until)` while it holds. Called under the lock right
/// before each GitHub call that starts a transition: the entry read, the merge request
/// and the read after it.
pub use crate::guard::hold_now;

/// Whether an active landing record exists for `repo` #`number`: an intent, a merged record or
/// one that cannot be read. Reads that key only and changes nothing; a train refuses to
/// remove a car while a landing of it may be in flight.
pub async fn record_exists(bus: &Bus, repo: &str, number: u64) -> Result<bool> {
    progress::record_exists(bus, repo, number).await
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

/// Row 16, before any GitHub call: a record merged, the landing of another lander, is
/// untouched: BLOCKED. A record that cannot be read is not decided here: the entry read
/// point reads it again with the pull request, so a merge GitHub shows still gives PARTIAL
/// (rule 0a) and anything else the error (rule 0b, row 19).
pub async fn owned_elsewhere(
    bus: &Bus,
    repo: &str,
    number: u64,
    by: Lander,
    head: &str,
) -> Result<Option<Outcome>> {
    let r = match progress::read(bus, repo, number).await {
        Ok(r) => r,
        Err(e @ crate::Error::Bus(hgl_ai_bus::BusError::Unreachable { .. })) => return Err(e),
        Err(_) => None,
    };
    Ok(r.as_ref()
        .and_then(|p| foreign_merge(repo, number, by, head, p)))
}

/// Row 16 for one record: merged, another lander's: BLOCKED.
pub fn foreign_merge(
    repo: &str,
    number: u64,
    by: Lander,
    head: &str,
    p: &Progress,
) -> Option<Outcome> {
    (state_of(Some(p)) == State::Merged && p.by != by).then(|| {
        Outcome::new(
            Kind::Blocked,
            format!(
                "{repo} #{number}: merged at {}, its landing is the {}'s; left to it BLOCKED",
                short(&p.head),
                p.by.name()
            ),
            false,
            head,
        )
    })
}

/// Rows 13 and 16 before any GitHub call of a command: the hold, then another lander's
/// merged landing. `Some`: the outcome, nothing read from GitHub.
pub async fn preflight(
    bus: &Bus,
    repo: &str,
    number: u64,
    by: Lander,
    head: &str,
) -> Result<Option<Outcome>> {
    if let Some(until) = hold_now(bus).await? {
        return Ok(Some(held(repo, number, head, &until)));
    }
    owned_elsewhere(bus, repo, number, by, head).await
}

/// What an entry verdict leaves `by`, with the record it was made on: pure, so the dry run
/// says what the run does. Rows 5 (another's intent merged), 8 (obsolete), 12 (the
/// controller takes over the coordinator's intent at the head asked for before its gate;
/// the coordinator never takes the controller's) and 16; a merge with no landing of its own
/// is adopted by the controller's commands only.
/// `takeover`: the head this command lands, when it lands this pull request (row 12 is
/// for it only; a scan of records takes nothing over).
pub fn resolve(
    by: Lander,
    v: Verdict,
    record: Option<&Progress>,
    takeover: Option<&str>,
) -> (Verdict, Change) {
    match (v, record) {
        // Row 8: nothing can merge from it; any lander.
        (v @ Verdict::Obsolete(_), r) if is_intent(r) => (v, Change::Delete),
        (Verdict::Merge(pr), Some(p))
            if is_intent(Some(p)) && !p.head.eq_ignore_ascii_case(&pr.head) =>
        {
            (Verdict::Merge(pr), Change::Delete)
        }
        // Row 12: before the gate, so a gate that does not allow (a draft, checks) leaves
        // the intent the controller's; `by` only, `sent` and `uuid` stay.
        (Verdict::Merge(pr), Some(p))
            if is_intent(Some(p))
                && p.by == Lander::Coordinator
                && by == Lander::Controller
                && takeover.is_some_and(|h| p.head.eq_ignore_ascii_case(h)) =>
        {
            let mut p = p.clone();
            p.by = by;
            p.updated_at = hgl_ai_proto::utc_now_stamp();
            (Verdict::Merge(pr), Change::Write(Box::new(p)))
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
        // Adoption (no record, no `landed.log` line) is the controller's commands' only.
        (Verdict::Confirmed(m, Found::Unrecorded), _) if by != Lander::Controller => (
            Verdict::Blocked(format!(
                "merged at {} as {} with no landing record; adopting it is the controller's",
                short(m.head()),
                short(m.merge())
            )),
            Change::Keep,
        ),
        (v, _) => (v, Change::Keep),
    }
}

/// The record to send a merge request under ([`begin`]): the change, and whether the
/// intent is fresh (written by this attempt, so no earlier request of it can be in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub change: Change,
    /// Written by this attempt. A recovered intent can still prove no earlier
    /// request went out if it retains its pre-dispatch marker.
    pub fresh: bool,
}

/// Rows 1, 8 and 12: the record to write right before the merge request, from the one read
/// at the point before it (the verdict there was MERGE: open, nothing claimed). `Err`: why
/// `by` may not send it.
/// `pins`: the repository is a pin source, so the intent owes the wrapper's pins (the
/// fencing design, section 4), from configuration, whatever the command.
pub fn begin(
    by: Lander,
    head: &str,
    branch: &str,
    pins: bool,
    same_patch: bool,
    record: Option<&Progress>,
) -> std::result::Result<Begun, String> {
    let fresh = |mut p: Progress| {
        // The branch, so a scan of records can tell a pin landing without GitHub.
        p.branch = Some(branch.to_string()).filter(|b| !b.is_empty());
        p.pins = pins;
        p.same_patch = same_patch;
        Begun {
            change: Change::Write(Box::new(p)),
            fresh: true,
        }
    };
    let kept = |change| Begun {
        change,
        fresh: false,
    };
    match (state_of(record), record) {
        (State::None, _) => Ok(fresh(Progress::intent_by(head, by))),
        (State::Closed, Some(p)) if !p.head.eq_ignore_ascii_case(head) => {
            Ok(fresh(Progress::intent_by(head, by)))
        }
        (State::New | State::Sent, Some(p)) if p.head.eq_ignore_ascii_case(head) => {
            if p.by != by && by != Lander::Controller {
                return Err(format!(
                    "the {}'s landing at {} is in flight; the {} never takes it over",
                    p.by.name(),
                    short(&p.head),
                    by.name()
                ));
            }
            // Row 1: no fresh record; `sent` and `uuid` stay. Row 12: `by` only, so row 2a
            // holds for it too. A pin source's obligation, when the record does not carry it
            // (an intent written before it was configured), is written before the request,
            // with the rest as it was (r5's finding 9 on #257).
            let mut n = p.clone();
            n.by = by;
            n.pins |= pins;
            // A crash can leave sent=false after the forge accepted a request.
            // Only replace the evidence while dispatch is known not to have begun.
            if p.pre_dispatch && !p.sent {
                n.same_patch = same_patch;
            }
            if n == *p {
                return Ok(kept(Change::Keep));
            }
            n.updated_at = hgl_ai_proto::utc_now_stamp();
            Ok(kept(Change::Write(Box::new(n))))
        }
        // Row 8: an intent at another head, the pull request open at this one: obsolete.
        (State::New | State::Sent, Some(_)) => Ok(fresh(Progress::intent_by(head, by))),
        // Not after a MERGE verdict (rules 1, 6); never rewritten (row 18).
        (s, _) => Err(format!("its landing record is {s:?}; left as it is")),
    }
}

/// Write before replacing the closed record. Losing the lease between the
/// two fenced writes leaves both copies and a retry can safely repeat this.
pub(crate) async fn archive_closure(
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    pr: u64,
    prior: &Progress,
) -> Result<bool> {
    let closed = prior
        .verified_closure()
        .ok_or_else(|| crate::invalid("invalid closed landing"))?;
    if Box::pin(crate::land::service::dispatch_active(
        bus,
        repo,
        pr,
        &prior.head,
        &closed.ask,
    ))
    .await?
    {
        return Ok(false);
    }
    let mut pushes = Box::pin(progress::closed_pushes(bus, repo, pr)).await?;
    if let Some(merge) = pushes.get(&prior.head) {
        if !merge.eq_ignore_ascii_case(&closed.merge) {
            return Err(crate::invalid("conflicting closed landing history"));
        }
        return Ok(true);
    }
    pushes.insert(prior.head.clone(), closed.merge.clone());
    let text = serde_json::to_string(&pushes).expect("closed push history encodes");
    Box::pin(lock.record_write(bus, &progress::closed_key(repo, pr), Some(&text))).await?;
    Ok(true)
}

/// Fence the last point before submission. Once this write succeeds, even
/// losing the acknowledgement cannot let a retry change the carry marker.
pub(crate) fn dispatch(p: &Progress, service: Option<(String, progress::Staged)>) -> Change {
    if p.sent || (!p.pre_dispatch && service.is_none()) {
        return Change::Keep;
    }
    let mut p = p.clone();
    p.pre_dispatch = false;
    if let Some((ask, staged)) = service {
        p.service_ask = Some(ask);
        p.staged = Some(Box::new(staged));
    }
    p.updated_at = hgl_ai_proto::utc_now_stamp();
    Change::Write(Box::new(p))
}

/// A bare failed status can complete an earlier answer for the same request.
pub(crate) fn restore_failure(p: &Progress, uuid: Option<&str>, why: &mut String) {
    if why == crate::merge::FAILED
        && let Some(id) = uuid
        && let Some(saved) = &p.last_failure
        && saved.uuid.as_deref() == Some(id)
        && crate::merge::is_displayable_failure(&saved.why)
    {
        why.clone_from(&saved.why);
    }
}

/// Rows 3 and 4: the merge request may be in: `sent`, and the id GitHub gave. Written as
/// soon as GitHub accepts it, before it is polled. The id is recorded only for the
/// intent's first request (`first_request`, pre-dispatch and not sent before): only then does
/// that request's own failure say no request of the intent is in (row 6). After an earlier
/// request got no answer, or one of an earlier attempt, a later id is never recorded, so its
/// failure leaves the earlier uncertainty as it is.
pub fn sent(
    p: &Progress,
    res: &Merge,
    first_request: bool,
    failure: Option<&mut String>,
) -> Change {
    if !res.may_be_in() {
        return Change::Keep;
    }
    let first = first_request && p.pre_dispatch && !p.sent;
    let uuid = if first {
        res.uuid().map(String::from)
    } else {
        p.uuid.clone()
    };
    let failure = failure.and_then(|why| {
        restore_failure(p, res.uuid(), why);
        (!p.has_failure(res.uuid(), why)).then_some(why)
    });
    if p.sent && uuid == p.uuid && failure.is_none() {
        return Change::Keep;
    }
    let mut p = p.clone();
    p.sent = true;
    p.pre_dispatch = false;
    p.uuid = uuid;
    if let Some(why) = failure {
        p.record_failure(res.uuid(), why);
    }
    p.updated_at = hgl_ai_proto::utc_now_stamp();
    Change::Write(Box::new(p))
}

/// Record a failed poll. Only a refusal confirmed by read-back can retire
/// the intent, and only for its recorded UUID.
pub(crate) fn failed_poll(p: &Progress, res: &Merge, refused: bool) -> Change {
    let Merge::Failed {
        uuid,
        why,
        polled: true,
    } = res
    else {
        return Change::Keep;
    };
    let retire = refused && p.uuid.as_deref() == Some(uuid);
    if !p.sent || (!retire && p.has_failure(Some(uuid), why)) {
        return Change::Keep;
    }
    let mut p = p.clone();
    p.record_failure(Some(uuid), why);
    p.retired = retire;
    p.updated_at = hgl_ai_proto::utc_now_stamp();
    if retire {
        Change::Write(Box::new(p))
    } else {
        Change::Diagnostic(Box::new(p))
    }
}

/// Rows 2, 2a and 6, after read-back confirms refusal. A definitive refusal
/// retires the first submission even if a prior attempt wrote the intent.
/// An uncertain earlier submission still needs its own recorded poll result.
pub fn refused(p: &Progress, res: &Merge, first_request: bool) -> Change {
    match res {
        // Row 6: a poll of the recorded request said it failed (and the read after it shows
        // the pull request open: this verdict). A PUT's answer naming that id is not a poll.
        Merge::Failed { .. } => failed_poll(p, res, true),
        // Row 2: this invocation's own first request refused (HTTP 4xx): nothing of the
        // intent is in. A success that says `failed` is no refusal: its id is recorded and
        // only its poll's failure retires the intent (row 6; r5's finding 8 on #257).
        Merge::Refused { .. } if first_request && !p.sent => Change::Delete,
        _ => Change::Keep,
    }
}

/// Row 5: the merge GitHub shows as intended, recorded by its owner.
pub fn merged(p: Option<&Progress>, m: &LandedMerge, by: Lander) -> Change {
    let mut rec = Progress::merged(m, by);
    if let Some(p) = p {
        rec.sent = p.sent;
        rec.uuid = p.uuid.clone();
        rec.branch = p.branch.clone();
        rec.pins = p.pins;
        rec.hosted_advisory = p.hosted_advisory.clone();
        rec.same_patch = p.same_patch;
    }
    Change::Write(Box::new(rec))
}

/// A record change, fenced by the landing lock: `Keep` writes nothing.
pub async fn change(bus: &Bus, lock: &LandLock, repo: &str, number: u64, c: &Change) -> Result<()> {
    match c {
        Change::Keep => Ok(()),
        Change::Write(p) => progress::write(bus, lock, repo, number, p).await,
        Change::Diagnostic(p) => {
            if progress::write(bus, lock, repo, number, p).await.is_err() {
                tracing::warn!("{repo} #{number}: could not save the failed poll diagnostic");
            }
            Ok(())
        }
        Change::Delete => progress::delete(bus, lock, repo, number).await,
    }
}

/// Row 14: a step after the merge done (or the notes' time chosen), fenced.
pub async fn step(bus: &Bus, lock: &LandLock, repo: &str, number: u64, p: &Progress) -> Result<()> {
    #[cfg(test)]
    progress::fault(bus, "step").await?;
    progress::write(bus, lock, repo, number, p).await
}

/// The steps a merged record must show done before it goes (row 15).
pub const STEPS: [&str; 5] = [
    progress::LANDED_LOG,
    progress::MAIN,
    progress::CONFIG,
    progress::NOTES,
    progress::COMMENT,
];

/// Whether a stored record may be retired (the fencing design, section 4): its merge set,
/// every step done, and the pins done when it owes them. A pure function of the record: no
/// caller can assert what the record does not say.
/// Only a valid Merged record (a head and a merge commit of 40 hex digits) may go: an
/// unreadable one is never deleted by a tool (row 17; r5's finding 3 on #257).
pub fn retirable(p: &Progress) -> bool {
    finished_but_pins(p) && (!p.pins || p.has(progress::PINS))
}

/// A valid Merged record with every step done ([`STEPS`]); the pins aside.
pub fn finished_but_pins(p: &Progress) -> bool {
    state_of(Some(p)) == State::Merged
        && p.merge()
            .is_some_and(|m| hgl_ai_proto::check_head(m).is_ok())
        && STEPS.iter().all(|s| p.has(s))
}

/// What [`retire`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retired {
    Deleted,
    /// No record there.
    Gone,
    /// Left as it is: why.
    Left(String),
}

/// Row 15: the record read under this lock's epoch, and deleted (fenced) only when it is
/// [`retirable`]. A record that owes its pins is left: "pins owed".
pub async fn retire(bus: &Bus, lock: &LandLock, repo: &str, number: u64) -> Result<Retired> {
    let Some(p) = progress::read(bus, repo, number).await? else {
        return Ok(Retired::Gone);
    };
    if !retirable(&p) {
        let why = if finished_but_pins(&p) {
            "pins owed: `hgl-ai gh pins sync` or `hgl-ai gh land` raises them, then deletes it"
        } else {
            "its landing is not finished"
        };
        return Ok(Retired::Left(why.into()));
    }
    progress::delete(bus, lock, repo, number).await?;
    Ok(Retired::Deleted)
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
            // Before the gate (r5 on #241, finding 6): `by` only, `sent` kept.
            (
                "12 the controller, the coordinator's intent",
                C,
                Verdict::Merge(open_at(HEAD)),
                Some(intent(K, true)),
                "MERGE",
                Change::Write(Box::new({
                    let mut p = intent(C, true);
                    p.updated_at = String::new();
                    p
                })),
            ),
            // An adoption is the controller's commands' only (finding 6).
            (
                "adoption, the coordinator",
                K,
                Verdict::Confirmed(m.clone(), Found::Unrecorded),
                None,
                "BLOCKED",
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
                Verdict::Confirmed(m.clone(), Found::Recorded(Box::new(intent(K, true)))),
                Some(intent(K, true)),
                "BLOCKED",
                Change::Keep,
            ),
            (
                "16 confirmed, the coordinator's merged record",
                C,
                Verdict::Confirmed(m.clone(), Found::Recorded(Box::new(merged_rec.clone()))),
                Some(merged_rec.clone()),
                "BLOCKED",
                Change::Keep,
            ),
            (
                "5 confirmed, its own",
                K,
                Verdict::Confirmed(m.clone(), Found::Recorded(Box::new(merged_rec.clone()))),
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
            let (v, mut c) = resolve(by, v, r.as_ref(), Some(HEAD));
            if let Change::Write(p) = &mut c {
                p.updated_at = String::new();
            }
            assert_eq!((word(&v), c), (want, change), "{what}");
        }
    }

    #[test]
    fn same_patch_marker_follows_the_unsent_attempt_after_restart() {
        for carried in [true, false] {
            let mut prior = intent(C, false);
            prior.same_patch = carried;
            let retry = |record: &Progress| {
                begin(C, HEAD, "codex/b", false, !carried, Some(record)).unwrap()
            };
            let begun = retry(&prior);
            assert!(!begun.fresh);
            let Change::Write(updated) = begun.change else {
                panic!("retry must persist the changed proof")
            };
            assert_eq!(updated.same_patch, !carried);
            // Dispatch accepted, acknowledgement write interrupted. The
            // durable record still has sent=false, as do legacy intents.
            let Change::Write(in_flight) = dispatch(&prior, None) else {
                panic!("dispatch must be durable before submission")
            };
            assert!(!in_flight.sent && !in_flight.pre_dispatch);
            assert_eq!(retry(&in_flight).change, Change::Keep);
            assert_eq!(in_flight.same_patch, carried);
            prior.sent = true;
            assert_eq!(retry(&prior).change, Change::Keep);
        }
    }

    /// Rows 1, 8 and 12 at the merge request.
    #[test]
    fn the_intent_written_before_the_request() {
        let w = |c: std::result::Result<Begun, String>| match c.map(|b| b.change) {
            Ok(Change::Write(p)) => Some((p.head.clone(), p.by, p.sent, p.uuid.clone())),
            Ok(Change::Keep) => None,
            other => panic!("{other:?}"),
        };
        let fresh = |c: std::result::Result<Begun, String>| c.unwrap().fresh;
        // The pins a pin source owes, from configuration, in the fresh intent (the fencing
        // design, section 4).
        match begin(C, HEAD, "codex/b", true, false, None).map(|b| b.change) {
            Ok(Change::Write(p)) => assert!(p.pins),
            c => panic!("{c:?}"),
        }
        // Row 1: written now, fresh.
        assert_eq!(
            w(begin(C, HEAD, "codex/b", false, false, None)),
            Some((HEAD.into(), C, false, None))
        );
        assert!(fresh(begin(C, HEAD, "codex/b", false, false, None)));
        // An intent found there, not sent: a previous attempt's, never fresh (finding 4 of
        // r5 on #241: its request may be in).
        assert!(!fresh(begin(
            C,
            HEAD,
            "codex/b",
            false,
            false,
            Some(&intent(C, false))
        )));
        assert!(!fresh(begin(
            C,
            HEAD,
            "codex/b",
            false,
            false,
            Some(&intent(K, false))
        )));
        // A record there, the owner's: kept as it is, `sent` and `uuid` with it.
        let mut sent = intent(K, true);
        sent.uuid = Some("u-1".into());
        assert_eq!(
            w(begin(K, HEAD, "codex/b", false, false, Some(&sent))),
            None
        );
        // Row 12: the controller rewrites `by` only.
        assert_eq!(
            w(begin(C, HEAD, "codex/b", false, false, Some(&sent))),
            Some((HEAD.into(), C, true, Some("u-1".into())))
        );
        // Never the reverse.
        assert!(begin(K, HEAD, "codex/b", false, false, Some(&intent(C, false))).is_err());
        // Row 8: at another head, a fresh intent.
        let other = "b".repeat(40);
        assert_eq!(
            w(begin(
                K,
                &other,
                "codex/b",
                false,
                false,
                Some(&intent(C, true))
            )),
            Some((other.clone(), K, false, None))
        );
        // Row 18: a merged or unreadable record is not rewritten.
        assert!(
            begin(
                C,
                HEAD,
                "codex/b",
                false,
                false,
                Some(&Progress::recorded(HEAD, Some(M)))
            )
            .is_err()
        );
        assert!(begin(C, HEAD, "codex/b", false, false, Some(&Progress::default())).is_err());
    }

    #[test]
    fn bare_failure_recovers_only_safe_detail_for_a_known_request() {
        let mut p = intent(C, true);
        let bare = crate::merge::FAILED;
        // As `failure_reason` renders it: quotes and the combining mark escaped.
        let detail = format!(
            "{bare}: {}",
            hgl_ai_proto::redact::single_line("\"l'équipe\" rejected path\\name e\u{301}", 200)
        );
        assert_eq!(
            detail,
            r#"asynchronous merge failed: \"l\'équipe\" rejected path\\name e\u{301}"#
        );
        p.record_failure(Some("u-1"), &detail);
        let mut why = bare.to_owned();
        restore_failure(&p, Some("u-2"), &mut why);
        assert_eq!(why, bare);
        restore_failure(&p, Some("u-1"), &mut why);
        assert_eq!(why, detail);
        let mut newer = format!("{bare}: newer reason");
        restore_failure(&p, Some("u-1"), &mut newer);
        assert_eq!(newer, format!("{bare}: newer reason"));

        for unsafe_text in [
            "token=synthetic",
            "line\nbreak",
            "\u{2028}",
            "\u{202e}",
            "e\u{301}",
            "\u{301}",
            "\u{feff}",
            &"x".repeat(201),
        ] {
            p.record_failure(Some("u-1"), &format!("{bare}: {unsafe_text}"));
            let mut why = bare.to_owned();
            restore_failure(&p, Some("u-1"), &mut why);
            assert_eq!(why, bare);
        }
        p.record_failure(None, &detail);
        let mut why = bare.to_owned();
        restore_failure(&p, None, &mut why);
        assert_eq!(why, bare);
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
            stop: None,
        };
        // A poll's answer (row 6), and the merge request's own (not a poll).
        let failed = Merge::Failed {
            uuid: "u-2".into(),
            why: "x".into(),
            polled: true,
        };
        let failed_put = Merge::Failed {
            uuid: "u-2".into(),
            why: "x".into(),
            polled: false,
        };
        let new = intent(C, false);
        let mut was_sent = intent(C, true);
        was_sent.uuid = Some("u-1".into());
        // Row 3: no answer sets `sent`; row 4: accepted, its uuid too.
        match sent(&new, &none, true, None) {
            Change::Write(p) => assert!(p.sent && p.uuid.is_none()),
            c => panic!("{c:?}"),
        }
        match sent(&new, &accepted, true, None) {
            Change::Write(p) => assert_eq!((p.sent, p.uuid.as_deref()), (true, Some("u-2"))),
            c => panic!("{c:?}"),
        }
        assert_eq!(
            sent(&was_sent, &none, false, None),
            Change::Keep,
            "the uuid stays"
        );
        assert_eq!(sent(&new, &refused, true, None), Change::Keep);
        // r5 on #241, finding 7: a sent intent tracking u-1 keeps u-1 when a retry is
        // accepted as u-2, and only u-1's own failure retires it.
        assert_eq!(
            sent(&was_sent, &accepted, false, None),
            Change::Keep,
            "the first id stays"
        );
        assert!(
            matches!(super::refused(&was_sent, &failed, false), Change::Diagnostic(p) if !p.retired && p.uuid == was_sent.uuid && p.has_failure(Some("u-2"), "x"))
        );
        let failed_1 = |polled| Merge::Failed {
            uuid: "u-1".into(),
            why: "x".into(),
            polled,
        };
        assert!(
            matches!(super::refused(&was_sent, &failed_1(true), false), Change::Write(p) if p.retired)
        );
        // The fencing design, section 2: a retry PUT that names the recorded id as failed is
        // a PUT's answer, not a poll: kept (r5's finding 6).
        assert_eq!(
            super::refused(&was_sent, &failed_1(false), false),
            Change::Keep
        );
        // r5 on #241, round 2, finding 2: after a request with no answer (sent, no id), a
        // later request's id is never recorded, so its failure keeps the intent.
        let mut unanswered = intent(C, false);
        if let Change::Write(p) = sent(&unanswered, &none, true, None) {
            unanswered = *p;
        }
        assert_eq!((unanswered.sent, unanswered.uuid.as_deref()), (true, None));
        assert_eq!(sent(&unanswered, &accepted, false, None), Change::Keep);
        assert_eq!(sent(&unanswered, &accepted, true, None), Change::Keep);
        assert!(
            matches!(super::refused(&unanswered, &failed, false), Change::Diagnostic(p) if !p.retired && p.uuid.is_none() && p.has_failure(Some("u-2"), "x"))
        );
        // A recovered pre-dispatch intent records the UUID on its first actual submission.
        match sent(&new, &accepted, true, None) {
            Change::Write(p) => assert_eq!((p.sent, p.uuid.as_deref()), (true, Some("u-2"))),
            c => panic!("{c:?}"),
        }
        // A dispatch that may have reached the forge never records a later UUID.
        let Change::Write(in_flight) = dispatch(&new, None) else {
            panic!("dispatch clears pre_dispatch")
        };
        match sent(&in_flight, &accepted, true, None) {
            Change::Write(p) => assert_eq!((p.sent, p.uuid), (true, None)),
            c => panic!("{c:?}"),
        }
        // A legacy or unconfirmed recovery (first_request=false) never records its id either.
        match sent(&new, &accepted, false, None) {
            Change::Write(p) => assert_eq!((p.sent, p.uuid), (true, None)),
            c => panic!("{c:?}"),
        }
        // Row 2: first request refused, including after a confirmed unsent restart.
        // Row 2a: sent: kept. Row 6: its own poll failed: retired.
        assert_eq!(super::refused(&new, &refused, true), Change::Delete);
        // r5's finding 8 on #257: an answer to the request (not a poll) that says `failed`
        // is no refusal, fresh or not: kept, for its poll to decide.
        assert_eq!(super::refused(&new, &failed_put, true), Change::Keep);
        assert_eq!(super::refused(&new, &failed_put, false), Change::Keep);
        assert_eq!(super::refused(&new, &failed, false), Change::Keep);
        assert_eq!(super::refused(&new, &refused, false), Change::Keep);
        assert_eq!(super::refused(&was_sent, &refused, true), Change::Keep);
        let mut accepted_2 = intent(C, true);
        accepted_2.uuid = Some("u-2".into());
        assert!(
            matches!(super::refused(&accepted_2, &failed, true), Change::Write(p) if p.retired)
        );
        // Row 5: the merge recorded by its owner.
        match merged(Some(&was_sent), &LandedMerge::for_test(HEAD, M), K) {
            Change::Write(p) => assert_eq!((p.merge(), p.by), (Some(M), K)),
            c => panic!("{c:?}"),
        }
    }
}

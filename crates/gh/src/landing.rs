//! One landing verdict (hgl-ai#123; the architect's design on #123, "One landing
//! verdict"). GitHub's pull request, the hub's landing record and `landed.log` are read at
//! three points under the landing lock (on entry, right before the intent is written, and
//! after the merge request), and one pure function, `verdict_with_history`, decides what
//! the landing may do. [`Verdict::outcome`] is the only mapping from a verdict to an
//! outcome; no call site reads the claims or decides from them itself.
//!
//! Rules, the first that matches wins (`I` is the head intended: the record's, else the
//! head asked for; `C` the distinct merge commits the hub claims: the record's `merge` and
//! every `landed.log` line for the pull request):
//!
//! | # | GitHub | Hub | Merge request | Verdict |
//! | --- | --- | --- | --- | --- |
//! | 0a | a read failed, and a merge is evidenced (reported merged, or read merged as intended) | | | PARTIAL |
//! | 0b | a read failed, otherwise | | | the error |
//! | 1 | any | record unreadable, or `C` has two commits | | BLOCKED |
//! | 1a | same head without exact acknowledgement or same merge at another head | archived push | | BLOCKED |
//! | 1b | no exact acknowledgement of the staged merge into main | recorded closure | | BLOCKED except a new open head into main at gate entry |
//! | 2 | merged at another head or base | | | BLOCKED (OBSOLETE with `C` empty) |
//! | 3 | merged as intended, no merge commit shown | | any, refused too | WAIT |
//! | 4 | merged as intended at `m` | `C` empty or `{m}` | | CONFIRMED |
//! | 5 | merged as intended at `m` | `C` names another | | BLOCKED |
//! | 6 | not merged | `C` not empty | | BLOCKED |
//! | 7 | closed, not merged | `C` empty | | BLOCKED (OBSOLETE) |
//! | 8 | open | `C` empty | not sent | MERGE |
//! | 9 | open | `C` empty | refused | REFUSED (BLOCKED; its intent goes) |
//! | 10 | open | `C` empty | no answer, accepted, reported merged | WAIT |
//!
//! Every verdict but CONFIRMED, MERGE, REFUSED and OBSOLETE keeps every record as it is;
//! what those do to the record is [`crate::intent`]'s (OBSOLETE: nothing can merge from an
//! intent, so any lander deletes it, the intent's row 8).

use hgl_ai_bus::Bus;

use crate::exec::Gh;
use crate::forge::{self, Forge};
use crate::gate::{Kind, Outcome, Pr};
use crate::progress::{self, Progress};
use crate::{Error, Result, Settings, short, state};

/// A merge GitHub shows as a landing intended it, every claim on the hub agreeing (rule 4):
/// its head into `main`, with its merge commit. Only [`verdict`] builds one, and every step
/// after a merge (`landed.log`, `main`, the notes, the comment) and every landed outcome
/// needs one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedMerge {
    head: String,
    merge: String,
    pub(crate) review_tier: Option<u8>,
    pub(crate) same_patch: bool,
    pub(crate) merged_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl LandedMerge {
    pub fn head(&self) -> &str {
        &self.head
    }
    pub fn merge(&self) -> &str {
        &self.merge
    }
    /// One as a test needs it.
    #[cfg(test)]
    pub(crate) fn for_test(head: &str, merge: &str) -> LandedMerge {
        LandedMerge {
            head: head.into(),
            merge: merge.into(),
            review_tier: None,
            same_patch: false,
            merged_at: None,
        }
    }
}

/// What the merge request (the PUT) did, at the read point after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Put {
    /// No merge request in this attempt (the entry and the point before the intent).
    NotSent,
    /// GitHub answered the request with a refusal: why.
    Refused(String),
    /// No answer read (the request may be in).
    NoAnswer,
    /// Accepted, not done yet.
    Accepted(Option<String>),
    /// GitHub reported it merged.
    ReportedMerged,
    /// The service journal verified both main refs and the forge read-back.
    Replicated,
}

/// How a confirmed merge stands on the hub: what is left of its landing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Its landing record: the steps it does not show done are left (Resumed).
    Recorded(Box<Progress>),
    /// No record, its `landed.log` line there: landed earlier (AlreadyMerged).
    Logged,
    /// Neither: merged at the head asked for with no landing of its own (adopted).
    Unrecorded,
}

/// The one landing verdict.
#[derive(Debug)]
pub enum Verdict {
    /// Not merged and nothing claimed: the gate may go on to a merge request (rule 8),
    /// deciding on this pull request read, the one the verdict was made on.
    Merge(Pr),
    /// Not yet: tried again (rules 3, 10).
    Wait(String),
    /// GitHub has reported or shown the merge at this head, but confirmation is pending.
    WaitAfterMerge { head: String, why: String },
    /// GitHub and the hub disagree, or merged otherwise with a merge claimed: every record
    /// kept (rules 1, 2, 5, 6).
    Blocked(String),
    /// Merged otherwise, or closed, nothing claimed (rules 2, 7): BLOCKED, and nothing can
    /// merge from an intent at it (the intent's row 8).
    Obsolete(String),
    /// The merge request was refused, the pull request open, nothing claimed: its intent
    /// goes (rule 9).
    Refused(String),
    /// Merged as intended, every claim agreeing (rule 4).
    Confirmed(LandedMerge, Found),
    /// A read failed with a merge evidenced: the landing is not finished (rule 0a). The head
    /// the evidence is about (the one GitHub shows merged, else the one the request named)
    /// and the merge commit if shown.
    Partial {
        error: Error,
        head: String,
        merge: Option<String>,
    },
    /// A read failed, nothing evidenced: the error itself (rule 0b).
    Unread(Error),
}

impl Verdict {
    /// The outcome of a verdict that ends the attempt, the only mapping. `Merge` ends none
    /// (an error to ask); `Confirmed` is the caller's (finish, or landed earlier); `Unread`
    /// is the error.
    pub fn outcome(self, repo: &str, number: u64, head: &str) -> Result<Outcome> {
        self.outcome_with(repo, number, head, "its landing is")
    }

    /// [`Verdict::outcome`], a `PARTIAL` naming what is `left` ("main and the comment are").
    pub fn outcome_with(self, repo: &str, number: u64, head: &str, left: &str) -> Result<Outcome> {
        let line = |why: &str, word: &str| format!("{repo} #{number}: {why} {word}");
        match self {
            Verdict::Wait(why) => Ok(Outcome::new(Kind::Wait, line(&why, "WAIT"), true, head)),
            Verdict::WaitAfterMerge { head, why } => {
                let mut o = Outcome::new(Kind::Wait, line(&why, "WAIT"), true, &head);
                o.waiting_after_merge = true;
                Ok(o)
            }
            Verdict::Blocked(why) | Verdict::Obsolete(why) => Ok(Outcome::new(
                Kind::Blocked,
                line(&why, "BLOCKED"),
                false,
                head,
            )),
            Verdict::Refused(why) => Ok(Outcome::new(
                Kind::Blocked,
                line(&format!("merge refused ({why})"), "BLOCKED"),
                false,
                head,
            )),
            Verdict::Confirmed(m, _) => Ok(Outcome::landed(
                Kind::AlreadyMerged,
                format!("{repo} #{number} already MERGED"),
                &m,
            )),
            // The head the evidence is about, not the caller's.
            Verdict::Partial {
                error,
                head: evidenced,
                merge,
            } => Outcome::partial(repo, number, &evidenced, merge.as_deref(), left, error),
            Verdict::Unread(e) => Err(e),
            Verdict::Merge(_) => Err(Error::Invalid(format!(
                "{repo} #{number}: a merge may be asked for; no outcome yet"
            ))),
        }
    }
}

/// The entry read point: the pull request, the record and `landed.log`, then the verdict.
/// Also the pull request read, when it could be.
pub async fn assess<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
) -> Assessed {
    match forge::for_repo(gh, s, repo) {
        Ok(forge) => assess_with_forge(&forge, bus, repo, number, asked).await,
        Err(error) => {
            let (verdict, record) =
                assess_read(bus, repo, number, asked, Err(error), Put::NotSent).await;
            Assessed {
                verdict,
                pr: None,
                record,
            }
        }
    }
}

/// The entry read point over any [`Forge`] implementation (FORGE-2).
pub async fn assess_with_forge<F: Forge>(
    forge: &F,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
) -> Assessed {
    let pr = forge.fetch_pr(repo, number).await;
    let shown = pr.as_ref().ok().cloned();
    let (verdict, record) = assess_read(bus, repo, number, asked, pr, Put::NotSent).await;
    Assessed {
        verdict,
        pr: shown,
        record,
    }
}

/// A read point given the pull request read there (or its error): the record and
/// `landed.log` read now, then the verdict, nothing between. Without the hub (a dry run
/// without it), nothing claimed is known. Also the record the verdict was made on, when it
/// could be read. A change decided on it is fenced by the landing lock: a record another
/// holder wrote since makes the change fail, not apply to it.
pub async fn assess_read(
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    asked: &str,
    pr: Result<Pr>,
    put: Put,
) -> (Verdict, Option<Progress>) {
    let (record, logged) = match bus {
        Some(b) => (
            progress::read(b, repo, number).await,
            tokio::try_join!(
                Box::pin(logged(b, repo, number)),
                Box::pin(progress::closed_pushes(b, repo, number))
            ),
        ),
        None => (Ok(None), Ok(Default::default())),
    };
    let read = record.as_ref().ok().cloned().flatten();
    (verdict_with_history(pr, record, logged, asked, put), read)
}

/// [`assess`]'s verdict, the pull request it read, if it could, and the record.
#[derive(Debug)]
pub struct Assessed {
    pub verdict: Verdict,
    pub pr: Option<Pr>,
    pub record: Option<Progress>,
}

/// The merge commits of `landed.log`'s lines for `repo #number`, oldest first.
async fn logged(bus: &Bus, repo: &str, number: u64) -> Result<Vec<String>> {
    Ok(bus
        .state_get(state::KEY_LANDED)
        .await?
        .map(|e| progress::log_merges_of(&e.value, repo, number))
        .unwrap_or_default())
}

fn merged_as_intended(pr: &Pr, intended: &str) -> bool {
    pr.merged && pr.base == "main" && pr.head.eq_ignore_ascii_case(intended)
}

/// The verdict for a PR without archived closed pushes.
pub fn verdict(
    pr: Result<Pr>,
    record: Result<Option<Progress>>,
    logged: Result<Vec<String>>,
    asked: &str,
    put: Put,
) -> Verdict {
    verdict_with_history(
        pr,
        record,
        logged.map(|log| (log, progress::ClosedPushes::new())),
        asked,
        put,
    )
}

fn verdict_with_history(
    pr: Result<Pr>,
    record: Result<Option<Progress>>,
    logged: Result<(Vec<String>, progress::ClosedPushes)>,
    asked: &str,
    put: Put,
) -> Verdict {
    let intended_of = |r: &Option<Progress>| -> String {
        r.as_ref()
            .map(|p| p.head.clone())
            .filter(|h| hgl_ai_proto::check_head(h).is_ok())
            .unwrap_or_else(|| asked.to_string())
    };
    // Rules 0a, 0b: a read failed.
    let (pr, record, (logged, history)) = match (pr, record, logged) {
        (Ok(pr), Ok(r), Ok(l)) => (pr, r, l),
        (pr, r, l) => {
            let intended = r
                .as_ref()
                .ok()
                .map(intended_of)
                .unwrap_or(asked.to_string());
            let evidence = match &pr {
                Ok(pr) if merged_as_intended(pr, &intended) => {
                    Some((pr.head.clone(), pr.merge_commit.clone()))
                }
                _ if put == Put::ReportedMerged => Some((intended.clone(), None)),
                _ => None,
            };
            let e = [pr.err(), r.err(), l.err()]
                .into_iter()
                .flatten()
                .next()
                .expect("one read failed");
            return match evidence {
                Some((head, merge)) => Verdict::Partial {
                    error: e,
                    head,
                    merge: merge.filter(|m| !m.is_empty()),
                },
                None => Verdict::Unread(e),
            };
        }
    };
    // Rule 1: the hub disagrees with itself, or its record cannot be read.
    if record
        .as_ref()
        .is_some_and(|p| hgl_ai_proto::check_head(&p.head).is_err())
    {
        return Verdict::Blocked("its landing record is unreadable; left as it is".into());
    }
    let mut claimed: Vec<String> = Vec::new();
    for m in record
        .as_ref()
        .and_then(|p| p.merge().map(String::from))
        .into_iter()
        .chain(logged.iter().cloned())
    {
        if !claimed.iter().any(|c| c.eq_ignore_ascii_case(&m)) {
            claimed.push(m);
        }
    }
    let names = |cs: &[String]| cs.iter().map(|c| short(c)).collect::<Vec<_>>().join(", ");
    if claimed.len() > 1 {
        return Verdict::Blocked(format!(
            "the hub has it merged as {} at once",
            names(&claimed)
        ));
    }
    let intended = intended_of(&record);
    // Entry (including direct Land) cannot infer replication from a PR
    // response. Only the provider's checkpoint may advance this intent.
    if let Some(p) = &record
        && p.pending_dispatch()
        && !(put == Put::Replicated
            && merged_as_intended(&pr, &intended)
            && p.staged.as_ref().is_some_and(|s| {
                pr.merge_commit
                    .as_ref()
                    .is_some_and(|m| m.eq_ignore_ascii_case(&s.merge))
            }))
    {
        return Verdict::Blocked("awaiting service reconciliation of the dispatched merge".into());
    }
    // An archived push constrains only its head and its merge. It never
    // supplies a merge claim, a review receipt or eligibility for a new head.
    for (head, merge) in &history {
        let same_head = pr.head.eq_ignore_ascii_case(head);
        let same_merge = pr.merged
            && pr
                .merge_commit
                .as_ref()
                .is_some_and(|m| m.eq_ignore_ascii_case(merge));
        if (same_head || same_merge) && !(same_head && same_merge && pr.base == "main") {
            return Verdict::Blocked(format!(
                "pull request conflicts with the recorded push of {} as {}",
                short(head),
                short(merge)
            ));
        }
    }
    // The same proof applies before and after the service closes the ask.
    // Direct Land may finish the recorded push only if the forge confirms it.
    let merge = if let Some(p) = &record
        && p.closed_stage.is_some()
    {
        let Some(closed) = p.verified_closure() else {
            return Verdict::Blocked("invalid closed landing checkpoint".into());
        };
        if put == Put::NotSent
            && claimed.is_empty()
            && !pr.merged
            && pr.state == "open"
            && pr.base == "main"
            && pr.head.eq_ignore_ascii_case(asked)
            && !pr.head.eq_ignore_ascii_case(&intended)
        {
            return Verdict::Merge(pr);
        }
        if !merged_as_intended(&pr, &intended)
            || !pr
                .merge_commit
                .as_ref()
                .is_some_and(|m| m.eq_ignore_ascii_case(&closed.merge))
        {
            return Verdict::Blocked(format!(
                "recorded push to both mains at {} lacks a matching forge acknowledgement",
                short(&closed.merge)
            ));
        }
        Some(closed.merge.clone())
    } else {
        pr.merge_commit.clone().filter(|m| !m.is_empty())
    };
    if pr.merged {
        // Rule 2: merged, but not as intended. Nothing claimed: an intent at it is
        // obsolete.
        if !merged_as_intended(&pr, &intended) {
            let why = format!(
                "merged at {} into {}, not as intended at {} into main",
                short(&pr.head),
                pr.base,
                short(&intended)
            );
            return if claimed.is_empty() {
                Verdict::Obsolete(why)
            } else {
                Verdict::Blocked(format!("{why}; the hub has it as {}", names(&claimed)))
            };
        }
        let Some(m) = merge else {
            // Rule 3: merged as intended, its merge commit not shown yet; whatever the
            // merge request said.
            return Verdict::WaitAfterMerge {
                why: format!(
                    "merged at {}, its merge commit not shown yet",
                    short(&pr.head)
                ),
                head: pr.head,
            };
        };
        // Rule 5: another merge claimed.
        if claimed.iter().any(|c| !c.eq_ignore_ascii_case(&m)) {
            return Verdict::Blocked(format!(
                "merged at {} as {}, but the hub has it as {}",
                short(&pr.head),
                short(&m),
                names(&claimed)
            ));
        }
        // Rule 4.
        let same_patch = record.as_ref().is_some_and(|p| p.same_patch);
        let found = match (record, claimed.is_empty()) {
            (Some(p), _) => Found::Recorded(Box::new(p)),
            (None, false) => Found::Logged,
            (None, true) => Found::Unrecorded,
        };
        return Verdict::Confirmed(
            LandedMerge {
                head: pr.head.clone(),
                merge: m,
                review_tier: pr.review_tier,
                same_patch,
                merged_at: pr.merged_at,
            },
            found,
        );
    }
    // Rule 6: not merged, a merge claimed.
    if !claimed.is_empty() {
        return Verdict::Blocked(format!(
            "GitHub shows it {} and not merged, but the hub has it merged as {}",
            pr.state,
            names(&claimed)
        ));
    }
    // Rule 7: closed, not merged; GitHub says so (a state it does not give is no
    // evidence: the read failed, rule 0b).
    if pr.state == "closed" {
        return Verdict::Obsolete("closed and not merged".into());
    }
    if pr.state != "open" {
        return Verdict::Unread(Error::Response {
            what: "pull request".into(),
            msg: format!(
                "state {:?}, neither open nor closed",
                pr.state.chars().take(20).collect::<String>()
            ),
        });
    }
    // After a merge request: open at another head than the one intended, the request (for
    // the intended head) cannot merge it: obsolete (the intent's row 8 at the read back).
    if put != Put::NotSent && !pr.head.eq_ignore_ascii_case(&intended) {
        return Verdict::Obsolete(format!(
            "open at {}, not at the intended {}",
            short(&pr.head),
            short(&intended)
        ));
    }
    match put {
        // Rule 8.
        Put::NotSent => Verdict::Merge(pr),
        // Rule 9.
        Put::Refused(why) => Verdict::Refused(why),
        // Rule 10.
        Put::Accepted(failure) => {
            let mut why = format!(
                "merge accepted, not done yet; still open at {}",
                short(&pr.head)
            );
            if let Some(failure) = failure {
                why.push_str(&format!("; request reported {failure}"));
            }
            Verdict::Wait(why)
        }
        Put::ReportedMerged | Put::Replicated => Verdict::WaitAfterMerge {
            why: format!(
                "merge reported done, pull request not merged yet at {}",
                short(&pr.head)
            ),
            head: pr.head,
        },
        Put::NoAnswer => Verdict::Wait(format!(
            "the merge request got no answer; still open at {}",
            short(&pr.head)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::json;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    const M: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";

    fn pr(merged: bool, state: &str, head: &str, base: &str, merge: Option<&str>) -> Pr {
        Pr {
            merged,
            state: state.into(),
            head: head.into(),
            base: base.into(),
            merge_commit: merge.map(String::from),
            ..Pr::from_rest(&json("pr-merged.json")).unwrap()
        }
    }
    fn merged(merge: Option<&str>) -> Pr {
        pr(true, "closed", HEAD, "main", merge)
    }
    fn open() -> Pr {
        pr(false, "open", HEAD, "main", None)
    }
    fn fail() -> Error {
        Error::Invalid("read failed".into())
    }
    fn rec(merge: Option<&str>) -> Option<Progress> {
        Some(Progress::recorded(HEAD, merge))
    }
    fn word(v: &Verdict) -> String {
        match v {
            Verdict::Merge(_) => "MERGE".into(),
            Verdict::Wait(_) | Verdict::WaitAfterMerge { .. } => "WAIT".into(),
            Verdict::Blocked(_) => "BLOCKED".into(),
            Verdict::Obsolete(_) => "OBSOLETE".into(),
            Verdict::Refused(_) => "REFUSED".into(),
            Verdict::Confirmed(_, Found::Recorded(_)) => "CONFIRMED recorded".into(),
            Verdict::Confirmed(_, Found::Logged) => "CONFIRMED logged".into(),
            Verdict::Confirmed(_, Found::Unrecorded) => "CONFIRMED unrecorded".into(),
            Verdict::Partial { .. } => "PARTIAL".into(),
            Verdict::Unread(_) => "UNREAD".into(),
        }
    }

    #[test]
    fn pending_closure_requires_the_recorded_merge_and_matching_ask() {
        let mut p = Progress::intent(HEAD);
        p.pre_dispatch = false;
        let ask = format!("{}123.7", hgl_ai_proto::LANDER_ASK_PREFIX);
        p.service_ask = Some(ask.clone());
        p.closed_stage = Some(progress::ClosedStage {
            ask,
            merge: M.into(),
            retargeted: false,
        });
        let check = |p: &Progress, pr, log| {
            verdict(Ok(pr), Ok(Some(p.clone())), Ok(log), HEAD, Put::NotSent)
        };
        for shown in [
            open(),
            merged(None),
            merged(Some(HEAD)),
            pr(true, "closed", M, "main", Some(M)),
            pr(true, "closed", HEAD, "release", Some(M)),
        ] {
            assert_eq!(word(&check(&p, shown, vec![])), "BLOCKED");
        }
        assert_eq!(
            word(&check(&p, merged(Some(M)), vec![HEAD.into()])),
            "BLOCKED"
        );
        let exact = check(&p, merged(Some(&M.to_uppercase())), vec![]);
        assert!(matches!(exact, Verdict::Confirmed(m, Found::Recorded(_)) if m.merge() == M));
        p.service_ask = None;
        assert_eq!(word(&check(&p, merged(Some(M)), vec![])), "BLOCKED");
    }

    #[test]
    fn archived_push_binds_only_the_original_head_and_merge() {
        let other = "b".repeat(40);
        let check = |shown: Pr| {
            let asked = shown.head.clone();
            let history = progress::ClosedPushes::from([(HEAD.into(), M.into())]);
            word(&verdict_with_history(
                Ok(shown),
                Ok(None),
                Ok((vec![], history)),
                &asked,
                Put::NotSent,
            ))
        };
        for shown in [
            open(),
            merged(None),
            merged(Some(&other)),
            pr(true, "closed", HEAD, "release", Some(M)),
            pr(true, "closed", &other, "main", Some(M)),
        ] {
            assert_eq!(check(shown), "BLOCKED");
        }
        assert_eq!(check(merged(Some(M))), "CONFIRMED unrecorded");
        assert_eq!(check(pr(false, "open", &other, "main", None)), "MERGE");
    }

    /// Every rule, and each adjacent pair in the order (the earlier rule wins).
    #[test]
    fn every_rule_in_its_order() {
        let x = "c".repeat(40);
        let other_head = "b".repeat(40);
        type Case = (
            &'static str,
            Result<Pr>,
            Result<Option<Progress>>,
            Result<Vec<String>>,
            Put,
            &'static str,
        );
        let cases: Vec<Case> = vec![
            // 0a: a read failed, a merge evidenced.
            (
                "0a reported merged, PR read failed",
                Err(fail()),
                Ok(None),
                Ok(vec![]),
                Put::ReportedMerged,
                "PARTIAL",
            ),
            (
                "0a PR merged as intended, log read failed",
                Ok(merged(Some(M))),
                Ok(None),
                Err(fail()),
                Put::NotSent,
                "PARTIAL",
            ),
            // 0b before 1: a failed read is the error even with a disagreeing hub.
            (
                "0b PR open, claims read failed, refused",
                Ok(open()),
                Err(fail()),
                Ok(vec![x.clone()]),
                Put::Refused("refused".into()),
                "UNREAD",
            ),
            (
                "0b PR read failed, not sent",
                Err(fail()),
                Ok(rec(Some(M))),
                Ok(vec![x.clone()]),
                Put::NotSent,
                "UNREAD",
            ),
            // 1 before 3 and 4: record and log disagree, whatever GitHub shows.
            (
                "1 record and log disagree, merged no commit",
                Ok(merged(None)),
                Ok(rec(Some(M))),
                Ok(vec![x.clone()]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "1 record and log disagree, merged as M",
                Ok(merged(Some(M))),
                Ok(rec(Some(M))),
                Ok(vec![x.clone()]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "1 unreadable record",
                Ok(merged(Some(M))),
                Ok(Some(Progress::default())),
                Ok(vec![]),
                Put::NotSent,
                "BLOCKED",
            ),
            // 2: merged at another head, or into another base; nothing claimed: obsolete.
            (
                "2 another head",
                Ok(pr(true, "closed", &other_head, "main", Some(M))),
                Ok(None),
                Ok(vec![]),
                Put::NotSent,
                "OBSOLETE",
            ),
            (
                "2 another base",
                Ok(pr(true, "closed", HEAD, "release", Some(M))),
                Ok(None),
                Ok(vec![]),
                Put::NotSent,
                "OBSOLETE",
            ),
            (
                "2 the record's head, not the asked one",
                Ok(merged(Some(M))),
                Ok(Some(Progress::intent(&other_head))),
                Ok(vec![]),
                Put::NotSent,
                "OBSOLETE",
            ),
            (
                "2 another head, a merge logged",
                Ok(pr(true, "closed", &other_head, "main", Some(M))),
                Ok(Some(Progress::intent(HEAD))),
                Ok(vec![M.into()]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "2 another base, a merge recorded",
                Ok(pr(true, "closed", HEAD, "release", Some(M))),
                Ok(rec(Some(M))),
                Ok(vec![]),
                Put::NotSent,
                "BLOCKED",
            ),
            // 3 before 9: merged as intended with no commit is WAIT, refused or not.
            (
                "3 no commit, refused",
                Ok(merged(None)),
                Ok(rec(None)),
                Ok(vec![]),
                Put::Refused("refused".into()),
                "WAIT",
            ),
            (
                "3 no commit, a merge recorded",
                Ok(merged(None)),
                Ok(rec(Some(M))),
                Ok(vec![]),
                Put::NotSent,
                "WAIT",
            ),
            (
                "3 no commit, a merge logged",
                Ok(merged(None)),
                Ok(None),
                Ok(vec![M.into()]),
                Put::NotSent,
                "WAIT",
            ),
            // 4.
            (
                "4 recorded",
                Ok(merged(Some(M))),
                Ok(rec(Some(M))),
                Ok(vec![M.into()]),
                Put::NotSent,
                "CONFIRMED recorded",
            ),
            (
                "4 intent only",
                Ok(merged(Some(M))),
                Ok(rec(None)),
                Ok(vec![]),
                Put::ReportedMerged,
                "CONFIRMED recorded",
            ),
            (
                "4 logged",
                Ok(merged(Some(M))),
                Ok(None),
                Ok(vec![M.to_uppercase()]),
                Put::NotSent,
                "CONFIRMED logged",
            ),
            (
                "4 adopted at the asked head",
                Ok(merged(Some(M))),
                Ok(None),
                Ok(vec![]),
                Put::NotSent,
                "CONFIRMED unrecorded",
            ),
            // 5: merged as M, another claimed.
            (
                "5 logged X",
                Ok(merged(Some(M))),
                Ok(rec(None)),
                Ok(vec![x.clone()]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "5 recorded X",
                Ok(merged(Some(M))),
                Ok(rec(Some(&x))),
                Ok(vec![]),
                Put::NotSent,
                "BLOCKED",
            ),
            // 6 before 8: open with a claim, no merge request.
            (
                "6 open, logged",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![x.clone()]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "6 open, recorded",
                Ok(open()),
                Ok(rec(Some(M))),
                Ok(vec![]),
                Put::NotSent,
                "BLOCKED",
            ),
            (
                "6 closed, logged",
                Ok(pr(false, "closed", HEAD, "main", None)),
                Ok(None),
                Ok(vec![M.into()]),
                Put::NotSent,
                "BLOCKED",
            ),
            // 7.
            (
                "7 closed",
                Ok(pr(false, "closed", HEAD, "main", None)),
                Ok(rec(None)),
                Ok(vec![]),
                Put::NotSent,
                "OBSOLETE",
            ),
            // 8, 9, 10.
            (
                "8 open, not sent",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![]),
                Put::NotSent,
                "MERGE",
            ),
            (
                "9 open, refused",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![]),
                Put::Refused("refused".into()),
                "REFUSED",
            ),
            (
                "10 open, no answer",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![]),
                Put::NoAnswer,
                "WAIT",
            ),
            (
                "10 open, accepted",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![]),
                Put::Accepted(None),
                "WAIT",
            ),
            (
                "10 open, reported merged",
                Ok(open()),
                Ok(rec(None)),
                Ok(vec![]),
                Put::ReportedMerged,
                "WAIT",
            ),
        ];
        for (what, pr, record, logged, put, want) in cases {
            let v = verdict(pr, record, logged, HEAD, put);
            assert_eq!(word(&v), want, "{what}: {v:?}");
        }
    }

    /// Rule 0a reports the head the evidence is about (r6 at 8b13d48e): asked with another
    /// head, the record and GitHub agreeing on HEAD merged as M, the log read failing.
    #[test]
    fn a_partial_names_the_evidenced_head() {
        let other = "a".repeat(40);
        let v = verdict(
            Ok(merged(Some(M))),
            Ok(rec(Some(M))),
            Err(fail()),
            &other,
            Put::NotSent,
        );
        match &v {
            Verdict::Partial { head, merge, .. } => {
                assert_eq!((head.as_str(), merge.as_deref()), (HEAD, Some(M)))
            }
            v => panic!("{v:?}"),
        }
        let o = v.outcome("alpha", 7, &other).unwrap();
        assert_eq!((o.head(), o.merge_commit()), (HEAD, Some(M)));
        // Evidenced by the merge request alone: the head it named.
        let v = verdict(
            Err(fail()),
            Ok(rec(None)),
            Ok(vec![]),
            &other,
            Put::ReportedMerged,
        );
        assert!(
            matches!(&v, Verdict::Partial { head, merge: None, .. } if head == HEAD),
            "{v:?}"
        );
    }

    /// The outcome is the one mapping: WAIT retries, BLOCKED and REFUSED do not, the error
    /// is the error, CONFIRMED is landed on its merge.
    #[test]
    fn the_one_mapping() {
        let o = |v: Verdict| v.outcome("alpha", 7, HEAD);
        let w = o(Verdict::Wait("x".into())).unwrap();
        assert_eq!((w.kind(), w.retry), (Kind::Wait, true));
        let b = o(Verdict::Blocked("x".into())).unwrap();
        assert_eq!((b.kind(), b.retry), (Kind::Blocked, false));
        let r = o(Verdict::Refused("x".into())).unwrap();
        assert!(r.line.contains("merge refused") && r.kind() == Kind::Blocked);
        assert!(o(Verdict::Unread(fail())).is_err());
        assert!(o(Verdict::Merge(open())).is_err());
        // The head the evidence is about, not the one the caller asked with (r6 at 8b13d48e).
        let p = o(Verdict::Partial {
            error: fail(),
            head: "b".repeat(40),
            merge: Some(M.into()),
        })
        .unwrap();
        assert_eq!(
            (p.kind(), p.head(), p.merge_commit()),
            (Kind::Partial, "b".repeat(40).as_str(), Some(M))
        );
        let c = o(Verdict::Confirmed(
            LandedMerge::for_test(HEAD, M),
            Found::Logged,
        ))
        .unwrap();
        assert!(c.satisfied() && c.landed_merge().is_some());
    }
}

//! The proofs of the cut, the reviews of its landings and the blockers (hgl-ai#4352; the
//! design on hgl-ai#4341, sections 3 and 6). All three are looked at each time, so that two
//! causes are asked for at once.
//!
//! What is missing is asked of the agents, by one issue for each cause, and the run waits.
//! It goes on at the same cut once that is there. A landing after the cut that closed such
//! an issue is a change: the cut moves there, and is proven from the start. So is a blocker
//! that was closed by hand after something landed, since nothing records whose task mended it:
//! the cut is then the newest landing.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, HubError, Message, Time,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::json;

use super::{Held, Preparer, question::withdraw_in_doc, rehearse::REHEARSAL, set_step};
use crate::{
    ask::{self, Refused},
    cut,
    figures::Figures,
    heard::{self, Said},
    issue::{self, Issue},
    list::{Cut, Entry, Next},
    proof::{self, Judged},
    redact::line,
    reviews::{self, Closed, Filing, Follow, Review, Rows, Unread},
    revoked::Revoked,
    run::{self, Proof, ProofState, Run, State, StepState},
    sources::{Landing, wrong},
    waits::{self, Asked, Cause, Ended, How, IssueHistory, Note, Waits},
};

pub(super) const STEPS: [&str; 3] = ["proof", "reviews", "blockers"];

/// The issues that hold a release: those with this label, and the P1 bugs.
pub(super) const BLOCKER: &str = "release-blocker";
pub(super) const BUG: &str = "bug";

/// How far a look came.
pub(super) enum Looked {
    /// The run's document has changed: go on from it.
    On,
    /// When to look again. `None`: at the next event, or after `look_every`.
    Waits(Option<Time>),
}

/// Something that is missing at this look.
pub(super) struct Missing {
    pub key: String,
    pub step: &'static str,
    pub what: String,
    /// One that is there already, so none is filed.
    pub issue: Option<u64>,
    pub title: String,
    /// What the issue says beside its cause.
    pub body: String,
    /// Nothing that an agent does brings it.
    pub never: bool,
    pub landing: Option<Landed>,
}

/// Of a review: what landed.
pub(super) struct Landed {
    pr: Option<u64>,
    commit: String,
    /// The head that a receipt can name.
    head: Option<String>,
}

/// What the events of issues are folded into, as it was before they were read.
struct Before {
    history: waits::HeldIssues,
    /// The open run and what it waits for.
    waiting: Option<(Run, waits::Held)>,
    /// Why the run or its waits cannot be read.
    unread: Option<anyhow::Error>,
}

/// The open issues with a label that can make a blocker.
#[derive(Default)]
pub(super) struct Open {
    /// The blockers, with their titles.
    pub(super) holding: BTreeMap<u64, String>,
    /// The others, such as a bug that is no P1.
    pub(super) other: BTreeSet<u64>,
    pub(super) blocker_label: BTreeSet<u64>,
    pub(super) bug_label: BTreeSet<u64>,
    pub(super) p1_title: BTreeSet<u64>,
}

/// Record issues seen with blocker/bug labels or P1 titles on persistent per-repo history so an
/// edit or reopen followed by a close between looks (or across runs) still leaves a blocker cause.
pub(super) fn remember_blockers(history: &mut IssueHistory, open: &Open) {
    history.blockers.extend(&open.blocker_label);
    history.bugs.extend(&open.bug_label);
    history.p1.extend(&open.p1_title);
    for number in &open.other {
        history.p1.remove(number);
    }
}

/// What became of an ended issue.
pub(super) enum Closer {
    /// The place on `main` of the landing that counts as its mend.
    At(usize),
    Nothing,
    /// The lander, or the forge, has until then to say.
    Until(Time),
}

/// `P1 …` or `[P1] …`.
pub(super) fn is_p1(title: &str) -> bool {
    let title = title.trim_start();
    let word = title.strip_prefix("P1");
    title.starts_with("[P1]")
        || word.is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric()))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

pub(super) fn earlier(next: &mut Option<Time>, at: Time) {
    *next = Some(next.map_or(at, |next| next.min(at)));
}

impl Preparer {
    /// Look at all three once. `step` is the one that an error is of.
    pub(super) async fn prove(
        &self,
        r: &Entry,
        held: &mut Held,
        figures: &Figures,
        step: &mut &'static str,
    ) -> Result<Looked> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        let cut = held.run.commit.clone();
        let cut = cut.ok_or_else(|| wrong("the run has no cut"))?;
        let mut w = waits::of(hub, &held.run).await?;
        w.waits.take_up(&cut, &utc_stamp(self.now()));
        let aside = |name: &str| {
            held.run
                .step(name)
                .is_some_and(|s| s.state == StepState::SetAside)
        };
        let (proof_aside, reviews_aside, blockers_aside) =
            (aside("proof"), aside("reviews"), aside("blockers"));
        let mut notes = Vec::new();
        *step = "proof";
        let mut proofs = if proof_aside {
            held.run.proofs.clone()
        } else {
            let wanted = figures.gate(r).map(|gate| proof::wanted(r, gate));
            let by_status = |rows: &Vec<Proof>| rows.iter().any(|p| p.status.is_some());
            let unset = match &wanted {
                None => Some((
                    format!("gate.{repo}"),
                    format!(
                        "`gate.{repo}` of [release.prepare] does not say on which platforms {repo} \
                         is proven. Nothing is asked for until it does."
                    ),
                )),
                Some(rows) if by_status(rows) && figures.status_by.is_empty() => Some((
                    "status_by".into(),
                    "`status_by` of [release.prepare] does not say whose commit statuses count. \
                     Nothing is asked for until it does."
                        .into(),
                )),
                Some(_) => None,
            };
            if let Some((key, reason)) = unset {
                // This look goes no further. What one before found stays until another comes there.
                let gate = format!("gate.{repo}");
                w.waits.notes.retain(|n| {
                    let stop = n.stop.as_ref();
                    stop.is_some_and(|(cause, of)| cause != "setting" || *of != gate && *of != key)
                });
                for note in &mut w.waits.notes {
                    note.kept = true;
                }
                w.waits
                    .notes
                    .insert(0, note("proof", reason, Some(("setting", &key))));
                w.save(hub).await?;
                self.steps(held, [false; 3]).await?;
                return Ok(Looked::Waits(None));
            }
            let mut proofs = wanted.unwrap_or_default();
            for row in &mut proofs {
                let same = |p: &&Proof| p.same_source(row);
                if let Some(known) = held.run.proofs.iter().find(same) {
                    *row = known.clone();
                }
            }
            proofs
        };

        // Before `main` is read: the change that mended one that is gone here is there then.
        *step = "blockers";
        let blockers = if blockers_aside {
            // Verify persistent issue history is readable even under a `blockers` waiver.
            let _ = waits::issues_of(hub, repo).await?;
            None
        } else {
            let mut history = waits::issues_of(hub, repo).await?;
            let found = self.blockers(repo, figures, &mut notes).await?;
            if let Some(open) = &found {
                for number in open.other.iter().chain(open.holding.keys()) {
                    w.waits.unverified_blockers.remove(number);
                }
                if !open.blocker_label.is_empty()
                    || !open.bug_label.is_empty()
                    || !open.p1_title.is_empty()
                    || !open.other.is_empty()
                {
                    remember_blockers(&mut history.history, open);
                    history.save(hub).await?;
                }
            }
            found
        };
        *step = "proof";
        let forge = self.forge.as_ref();
        let seen = forge.look(repo).await;
        let seen = seen.context("the forge cannot be read")?;
        let main = forge.line(repo, &seen.main).await?;
        let place = |commit: &str| main.iter().position(|l| l.commit == commit);
        let at = place(&cut).ok_or_else(|| wrong("the cut is not on the forge's main"))?;
        if let Some(after) = w.waits.after.as_deref().and_then(place)
            && after > at
        {
            // It was stopped between the two writes.
            self.cut_anew(r, held).await?;
            return Ok(Looked::On);
        }

        *step = "reviews";
        let mut next = None;
        let revoked = match self.rules.now() {
            Ok(rows) => Revoked::Rows(rows),
            Err(_) => Revoked::Unknown,
        };
        let rows = self.rows(repo).await?;
        let (mut missing, reviewed) = if reviews_aside {
            (Vec::new(), true)
        } else {
            self.unreviewed(
                &rows,
                &held.run,
                &w.waits,
                &main,
                (figures, &revoked),
                (&mut notes, &mut next),
            )
            .await?
        };
        *step = "proof";
        // The rows that are neither there nor missing yet.
        let mut open = Vec::new();
        let empty = BTreeMap::new();
        if !proof_aside {
            let holding = match blockers_aside {
                true => Some(&empty),
                false => blockers.as_ref().map(|open| &open.holding),
            };
            self.judge(
                &held.run,
                &w.waits,
                &mut proofs,
                holding,
                figures,
                &mut (&mut missing, &mut open, &mut notes, &mut next),
            )
            .await?;
        }
        for (number, title) in blockers.iter().flat_map(|open| &open.holding) {
            missing.push(Missing {
                key: format!("issue:{number}"),
                step: "blockers",
                what: format!("\"{}\" is open", line(title)),
                issue: Some(*number),
                title: String::new(),
                body: String::new(),
                never: false,
                landing: None,
            });
        }

        let after = &main[at + 1..];
        let newest = main.last().map(|l| l.commit.clone());
        // The causes that were known.
        let mut closer = None;
        for mut cause in std::mem::take(&mut w.waits.causes) {
            if cause.step == REHEARSAL {
                // Looked into once every check holds again.
                w.waits.causes.push(cause);
                continue;
            }
            let blocks = cause.step == "blockers";
            if blocks && blockers_aside && cause.ended.is_none() {
                w.waits.causes.push(cause);
                continue;
            }
            let here = missing.iter().position(|m| m.key == cause.key);
            let undecided = match blocks {
                true => blockers.is_none(),
                false => open.contains(&cause.key),
            };
            if let Some(here) = here {
                let m = &missing[here];
                cause.what.clone_from(&m.what);
                cause.never = m.never;
                if blocks {
                    cause.ended = None;
                    (cause.open_at, cause.reopened) = (newest.clone(), false);
                }
                // One that names it has come since. Or the landing has its issue, and the unit
                // stopped before it was written here.
                if cause.issue.is_none() && (cause.asked.is_none() || m.step == "reviews") {
                    let known = self.cause(m);
                    (cause.issue, cause.ended) = (known.issue, known.ended);
                }
            } else if !undecided {
                if !blocks {
                    // It is there now, at the same commit.
                    if let (Some(issue), Some(_), None) = (cause.issue, &cause.asked, &cause.ended)
                        && !w.waits.words.contains(&issue)
                    {
                        w.waits.words.push(issue);
                    }
                    continue;
                }
                // Only the forge's own list says that it is open and holds nothing. An event
                // of its title does not: it can be closed by now.
                let other = blockers.as_ref().map(|open| &open.other);
                let open = other.zip(cause.issue).is_some_and(|(o, i)| o.contains(&i));
                match &mut cause.ended {
                    None => {
                        let how = if open { How::Unlabelled } else { How::Gone };
                        cause.ended = Some(self.ended(how));
                    }
                    Some(ended) if open && ended.how == How::Gone => ended.how = How::Unlabelled,
                    Some(_) => {}
                }
            }
            let (Some(ended), Some(issue)) = (cause.ended.clone(), cause.issue) else {
                w.waits.causes.push(cause);
                continue;
            };
            let found = self.closer(&rows, after, issue, &ended, &cause, figures);
            let found = found.await?;
            if cause.step == "reviews" && !matches!(found, Closer::Until(_)) {
                // The landing has this one issue, so its cause stays until it is reviewed.
                cause.ended = Some(Ended {
                    how: How::Settled,
                    ..ended.clone()
                });
                w.waits.causes.push(cause.clone());
            }
            match found {
                Closer::At(n) => closer = closer.max(Some(at + 1 + n)),
                Closer::Until(until) => {
                    earlier(&mut next, until);
                    if blocks {
                        cause.what = format!(
                            "A blocker is not in the forge's list of open ones any more, and no \
                             event has said why. The unit waits for that until {}, and then \
                             takes it as closed",
                            utc_stamp(until)
                        );
                    }
                    w.waits.causes.push(cause);
                }
                Closer::Nothing if cause.step != "proof" => {}
                Closer::Nothing => {
                    let row = proofs
                        .iter_mut()
                        .find(|p| cause.key == format!("proof:{}", p.platform));
                    if let Some(row) = row
                        && row.status.is_none()
                    {
                        // Closed with no change: the same commit is built again, unless
                        // someone has begun that.
                        if here.is_some() {
                            self.anew(repo, &cut, row);
                            missing.retain(|m| m.key != cause.key);
                        }
                        continue;
                    }
                    // The status may still be on its way. Then it is asked for again.
                    let until = parse_stamp(&ended.at).map(|at| at + figures.status_wait);
                    match until.filter(|until| *until > self.now()) {
                        Some(until) => earlier(&mut next, until),
                        None => {
                            // One that names it may have come since.
                            let issue = here.and_then(|here| missing[here].issue);
                            (cause.issue, cause.asked, cause.ended) = (issue, None, None);
                        }
                    }
                    w.waits.causes.push(cause);
                }
            }
        }
        // Also before a new cut: a blocker that is seen now can be closed before the next look.
        for m in missing.iter().filter(|m| m.step == "blockers") {
            if !w.waits.causes.iter().any(|c| c.key == m.key) {
                w.waits.causes.push(Cause {
                    open_at: newest.clone(),
                    ..self.cause(m)
                });
            }
        }
        if let Some(closer) = closer {
            w.waits.after = Some(main[closer].commit.clone());
            w.save(hub).await?;
            self.cut_anew(r, held).await?;
            return Ok(Looked::On);
        }
        for m in &missing {
            if !w.waits.causes.iter().any(|c| c.key == m.key) {
                w.waits.causes.push(self.cause(m));
            }
        }
        w.waits.notes = notes;

        // Each build is asked for by an id that is written first. So is that of one whose
        // issue was closed, before its cause goes: or else it would be a new cause.
        if !proof_aside {
            for row in &mut proofs {
                if row.status.is_none() && row.build.is_none() {
                    self.anew(repo, &cut, row);
                }
            }
        }
        if held.run.proofs != proofs {
            held.value["proofs"] = json!(proofs);
            self.save(held).await?;
        }
        w.save(hub).await?;
        *step = "proof";
        let mut asked = Ok(());
        if !proof_aside {
            for row in proofs.iter().filter(|p| p.status.is_none()) {
                if !proof::is_asked(hub, row).await? {
                    let ask = proof::ask_build(hub, repo, &cut, row, figures.ask_wait).await;
                    asked = asked.and(ask);
                }
            }
        }
        self.file_issues(&held.run, &mut w, &missing, figures, step)
            .await?;
        *step = "reviews";
        self.ask_reviews(
            repo,
            &mut w,
            &missing,
            (&main, &revoked),
            figures,
            &mut next,
        )
        .await?;
        *step = "proof";
        asked?;

        let none = |step: &str| !w.waits.causes.iter().any(|c| c.step == step);
        let done = [
            proof_aside || proofs.iter().all(|p| p.state == ProofState::Passed),
            reviews_aside || reviewed,
            blockers_aside || (blockers.is_some() && none("blockers")),
        ];
        self.steps(held, done).await?;
        Ok(match done {
            [true, true, true] => Looked::On,
            _ => Looked::Waits(next),
        })
    }

    /// The open issues that hold the release. `None`: that cannot be known, and a note says
    /// why. It is never read as "none".
    pub(super) async fn blockers(
        &self,
        repo: &str,
        figures: &Figures,
        notes: &mut Vec<Note>,
    ) -> Result<Option<Open>> {
        let mut found = Some(Open::default());
        for label in [BLOCKER, BUG] {
            let asked = ask::open_issues(self.hub.as_ref(), repo, label, figures.ask_wait).await;
            match asked {
                Ok(issues) => {
                    let Some(found) = &mut found else { continue };
                    for i in issues {
                        if label == BLOCKER {
                            found.blocker_label.insert(i.issue);
                            found.holding.insert(i.issue, i.title);
                        } else {
                            found.bug_label.insert(i.issue);
                            if is_p1(&i.title) {
                                found.p1_title.insert(i.issue);
                                found.holding.insert(i.issue, i.title);
                            } else {
                                found.other.insert(i.issue);
                            }
                        }
                    }
                }
                Err(e) => {
                    let Refused(why) = e.downcast()?;
                    let reason = format!(
                        "The open issues of {repo} with the label `{label}` are not known: {}. \
                         A label that the repository does not have has to be made there.",
                        line(why.trim_end_matches('.'))
                    );
                    notes.push(note("blockers", reason, Some(("setting", label))));
                    found = None;
                }
            }
        }
        if let Some(Open { holding, other, .. }) = &mut found {
            other.retain(|number| !holding.contains_key(number));
        }
        Ok(found)
    }

    /// Each landing of the range that has no review, and whether every one has.
    async fn unreviewed(
        &self,
        rows: &Rows<'_>,
        run: &Run,
        waits: &Waits,
        main: &[Landing],
        (figures, revoked): (&Figures, &Revoked),
        (notes, next): (&mut Vec<Note>, &mut Option<Time>),
    ) -> Result<(Vec<Missing>, bool)> {
        let repo = run.repo.as_str();
        let since = parse_stamp(&waits.since).unwrap_or_else(|| self.now());
        let until = since + figures.landed_wait;
        let (mut missing, mut unheard) = (Vec::new(), 0);
        for change in &run.changes {
            let landing = main.iter().find(|l| l.commit == change.commit);
            let landing = landing.ok_or_else(|| wrong("a landing is not on the forge's main"))?;
            let key = format!("review:{}", change.commit);
            let of = reviews::review(rows, change.pr, landing, revoked).await?;
            // It has no second one, also where the first is closed or an earlier run's.
            let (review, issue) = (of.review, of.issue);
            if review == Review::Clean {
                continue;
            }
            if let (Review::Findings(_, at), Some(issue)) = (&review, issue)
                && reviews::mended(rows, &run.changes, issue, *at).await?
            {
                continue;
            }
            let mut causes = waits.causes.iter();
            let asked = causes.any(|c| c.key == key && c.asked.is_some());
            if !of.heard && issue.is_none() && !asked && self.now() < until {
                // The lander may yet say that it landed on its review.
                earlier(next, until);
                unheard += 1;
                continue;
            }
            let commit = short(&change.commit);
            let named = match change.pr {
                Some(pr) => format!("{repo}#{pr} ({commit})"),
                None => format!("the commit {commit}, which has no pull request,"),
            };
            let mut what = format!("{named} landed without a clean review of its head");
            let mut named = None;
            let (title, body) = match (&review, change.pr) {
                (Review::Findings(head, _) | Review::Missing(head), Some(pr)) => {
                    named = Some(head.clone());
                    what = format!("{what} {head}");
                    if matches!(review, Review::Findings(..)) {
                        what.push_str(", and its newest receipt has findings");
                    }
                    let title = format!("review #{pr}, which landed without one");
                    let body = format!(
                        "Wanted: a reviewer's clean receipt for the head of #{pr} that landed, \
                         {head}, with this issue as its task. No other receipt counts. It \
                         counts also after this issue is closed, but the review runs only while \
                         it is open. The unit asks the coordinator for that review, so this \
                         issue needs no author now.\n\nWhere the \
                         review finds something, the unit writes it here. Then this issue needs \
                         an author: land the change that mends it, reviewed as any other, with \
                         this issue as its task. The two together stand for the clean \
                         receipt.\n\nNo other issue \
                         is filed for this landing."
                    );
                    (title, body)
                }
                _ => {
                    what.push_str(
                        ", and no receipt can name that: only `override publish` passes it",
                    );
                    let title = format!("the landing {commit} can have no review");
                    let body = "No agent can bring what is missing. Only the operator's `hgl-ai \
                                release override publish` passes it, which asks the owner \
                                without it. For their decision, read the change and say here \
                                what you find. Then close this issue: no other is filed for \
                                this landing."
                        .to_owned();
                    (title, body)
                }
            };
            missing.push(Missing {
                never: !matches!(review, Review::Findings(..) | Review::Missing(_)),
                landing: Some(Landed {
                    pr: change.pr,
                    commit: change.commit.clone(),
                    head: named,
                }),
                key,
                step: "reviews",
                what,
                issue,
                title,
                body,
            });
        }
        if unheard > 0 {
            let reason = format!(
                "The lander has not said yet how {unheard} of the landings came in. The unit \
                 waits for that until {}, and then asks for a review of each.",
                utc_stamp(until)
            );
            notes.push(note("reviews", reason, None));
        }
        // At a new cut the lander may have to say anew what landed. The file is no better then.
        let landing = |n: &Note| n.stop.as_ref().is_some_and(|(_, of)| of == "landing");
        let known = waits.notes.iter().any(landing);
        if (known || !missing.is_empty()) && *revoked == Revoked::Unknown {
            let why = self.rules.now().err();
            let why = why.map_or_else(|| "they could not be read".into(), |e| format!("{e:#}"));
            let reason = format!(
                "It is not known which bridges the owner has revoked: {}. Until it is, no \
                 receipt for a landing counts, and no review is asked for.",
                line(&why)
            );
            notes.push(note("reviews", reason, Some(("setting", "landing"))));
        }
        let reviewed = missing.is_empty() && unheard == 0;
        Ok((missing, reviewed))
    }

    /// Set each row's state, and say what is missing.
    async fn judge(
        &self,
        run: &Run,
        waits: &Waits,
        proofs: &mut [Proof],
        blockers: Option<&BTreeMap<u64, String>>,
        figures: &Figures,
        (missing, open, notes, next): &mut (
            &mut Vec<Missing>,
            &mut Vec<String>,
            &mut Vec<Note>,
            &mut Option<Time>,
        ),
    ) -> Result<()> {
        let (hub, repo) = (self.hub.as_ref(), run.repo.as_str());
        let cut = waits.cut.as_str();
        let mut statuses = None;
        if proofs.iter().any(|p| p.status.is_some()) {
            match ask::statuses(hub, repo, cut, figures.ask_wait).await {
                Ok(found) => statuses = Some(found),
                Err(e) => {
                    let Refused(why) = e.downcast()?;
                    let why = line(&why);
                    let reason = format!("The commit statuses of the cut are not known: {why}");
                    let stop = ("unread", "commit-statuses");
                    notes.push(note("proof", reason, Some(stop)));
                }
            }
        }
        for row in proofs {
            let key = format!("proof:{}", row.platform);
            let on = row.platform.clone();
            let Some(context) = row.status.clone() else {
                let mut judged = proof::judge(hub, &self.records, repo, cut, row).await?;
                if let Judged::AskAnew(why) = &judged {
                    tracing::info!(%repo, platform = %on, %why, "built again");
                    self.anew(repo, cut, row);
                    judged = Judged::NotAsked;
                }
                match (row.state, judged) {
                    (ProofState::Passed, _) => {}
                    (ProofState::Failed, Judged::Is(why)) => missing.push(Missing {
                        key,
                        step: "proof",
                        what: format!("the proof on {on} failed: {}", line(&why)),
                        issue: None,
                        title: format!("the proof on {on} failed"),
                        body: format!(
                            "{}\n\nWhere a change mends it, land that with this issue as its \
                             task. Where none is needed, close this issue: the same commit is \
                             then built and tested again.",
                            logs(row)
                        ),
                        never: false,
                        landing: None,
                    }),
                    _ => open.push(key),
                }
                continue;
            };
            let Some(statuses) = &statuses else {
                // What it was at the last look is not what it is now.
                row.state = ProofState::Open;
                open.push(key);
                continue;
            };
            let since = parse_stamp(&waits.since).unwrap_or_else(|| self.now());
            let until = since + figures.status_wait;
            let late = self.now() >= until;
            let why = proof::by_status(row, statuses, &figures.status_by, late);
            match row.state {
                ProofState::Passed => {}
                ProofState::Failed | ProofState::NotRun => {
                    // Without the open bugs it is not known whether one is there already.
                    let Some(blockers) = blockers else {
                        open.push(key);
                        continue;
                    };
                    let known = blockers.iter().find(|(_, t)| names(t, &context));
                    missing.push(Missing {
                        key,
                        step: "proof",
                        what: format!("the proof on {on} is missing: {}", line(&why)),
                        issue: known.map(|(number, _)| *number),
                        title: format!("the proof on {on} is missing"),
                        body: format!(
                            "Wanted: the commit status `{context}` with `success` on that commit. \
                             Where a change is needed, land it with this issue as its task."
                        ),
                        never: false,
                        landing: None,
                    });
                }
                _ => {
                    earlier(next, until);
                    open.push(key);
                }
            }
        }
        Ok(())
    }

    fn ended(&self, how: How) -> Ended {
        let at = utc_stamp(self.now());
        Ended { at, how }
    }

    /// A new build for the row.
    fn anew(&self, repo: &str, cut: &str, row: &mut Proof) {
        let id = proof::new_build(self.now(), repo, cut, &row.platform);
        (row.state, row.build, row.run) = (ProofState::Open, Some(id), None);
    }

    /// Say on each issue that the unit filed and waits for no more that nothing does. The unit
    /// has no right to close one. No release waits for this: one that the forge adaptor did
    /// not answer is said again after `look_every`, under its same key. One that the run waits
    /// for again, as after a newer receipt with findings, is not said meanwhile.
    pub(super) async fn say(&self, repo: &str, figures: &Figures) -> Result<Option<Time>> {
        let hub = self.hub.as_ref();
        let Ok(Some(run)) = self.run(repo).await else {
            return Ok(None);
        };
        let mut w = match waits::of(hub, &run).await {
            Ok(w) => w,
            Err(e) if e.is::<HubError>() => return Err(e),
            // The look at the run says so.
            Err(_) => return Ok(None),
        };
        for issue in w.waits.words.clone() {
            if w.waits.causes.iter().any(|c| c.issue == Some(issue)) {
                continue;
            }
            let key = format!("over:{repo}:{issue}");
            let body = "The release does not wait for this issue any more: what it asks for is \
                        there, or is not asked for now. It can be closed.";
            if let Err(e) = issue::comment(hub, repo, issue, &key, body, figures.ask_wait).await {
                if e.is::<HubError>() {
                    return Err(e);
                }
                let why = line(&format!("{e:#}"));
                tracing::warn!(%repo, issue, %why, "no comment on it");
                if !e.is::<Refused>() {
                    return Ok(Some(self.now() + figures.look_every));
                }
            }
            w.waits.words.retain(|word| *word != issue);
            w.save(hub).await?;
        }
        Ok(None)
    }

    pub(super) fn cause(&self, m: &Missing) -> Cause {
        Cause {
            key: m.key.clone(),
            step: m.step.into(),
            what: m.what.clone(),
            stands: None,
            issue: m.issue,
            asked: None,
            // One of a review that is known was closed, for all that is known here.
            ended: (m.step == "reviews" && m.issue.is_some()).then(|| self.ended(How::Settled)),
            open_at: None,
            reopened: false,
            never: m.never,
        }
    }

    /// Which of the landings after the cut closed the issue. The last one that did, since
    /// an issue can be opened again. One of which that is not known counts, once nothing
    /// more can be heard of it: a new cut too many is only slower.
    ///
    /// Of a blocker, no landing is known to have mended one that was closed by hand, so the
    /// newest counts, whatever the lander says of it (hgl-ai#4341). So it does where the one
    /// that closed it can have come before it was last open.
    pub(super) async fn closer(
        &self,
        rows: &Rows<'_>,
        after: &[Landing],
        issue: u64,
        ended: &Ended,
        cause: &Cause,
        figures: &Figures,
    ) -> Result<Closer> {
        let blocks = cause.step == "blockers";
        let before = after
            .iter()
            .position(|l| cause.open_at.as_ref() == Some(&l.commit));
        let (mut closed, mut maybe, mut unheard) = (None, None, false);
        for (at, landing) in after.iter().enumerate() {
            let pr = cut::headline(&landing.subject).1;
            let by = match reviews::closed(rows, pr, &landing.commit, issue).await {
                Err(e) if e.is::<Unread>() => {
                    // All of them at once: each stop costs the operator a run.
                    let all = after.iter();
                    let all = all.map(|l| (cut::headline(&l.subject).1, l.commit.as_str()));
                    let all: Vec<_> = all.collect();
                    let mut unread: Unread = e.downcast()?;
                    unread.join(reviews::unread(rows, &all).await?);
                    return Err(unread.into());
                }
                by => by?,
            };
            match by {
                Closed::Yes => closed = Some(at),
                Closed::No => {}
                Closed::Unknown => maybe = Some(at),
                Closed::Unheard => (maybe, unheard) = (Some(at), true),
            }
        }
        let answers = |at: &usize| !cause.reopened && before.is_none_or(|before| *at > before);
        if let Some(at) = closed.filter(answers) {
            return Ok(Closer::At(at));
        }
        let until = parse_stamp(&ended.at).map(|at| at + figures.landed_wait);
        let until = until.filter(|until| *until > self.now());
        if blocks {
            (maybe, unheard) = (after.len().checked_sub(1), false);
            if let (How::Gone, Some(until)) = (ended.how, until) {
                // Also where nothing has landed yet: that can come before the word does.
                return Ok(Closer::Until(until));
            }
        }
        let known = matches!(ended.how, How::Unlabelled | How::Settled);
        let Some(maybe) = maybe.filter(|_| !known) else {
            return Ok(Closer::Nothing);
        };
        Ok(match until {
            Some(until) if unheard => Closer::Until(until),
            _ => Closer::At(maybe),
        })
    }

    /// File an issue for each cause that has none, at most `max_issues` open at once.
    pub(super) async fn file_issues(
        &self,
        run: &Run,
        w: &mut waits::Held,
        missing: &[Missing],
        figures: &Figures,
        step: &mut &'static str,
    ) -> Result<()> {
        for at in 0..w.waits.causes.len() {
            let causes = w.waits.causes.iter();
            let open = |c: &&Cause| c.issue.is_some() && c.ended.is_none();
            let filed = causes.filter(|c| c.step != "blockers").filter(open);
            let full = filed.count() >= figures.max_issues;
            let cause = &mut w.waits.causes[at];
            let Some(m) = missing.iter().find(|m| m.key == cause.key) else {
                continue;
            };
            if cause.issue.is_some() || full {
                continue;
            }
            *step = m.step;
            let mut asked = match &cause.asked {
                Some(asked) => asked.clone(),
                None => {
                    let n = w.waits.filed.entry(m.key.clone()).or_default();
                    *n += 1;
                    let key = format!("{}:{}:{}:{n}", m.key, run.repo, run.started_at);
                    let asked = words(run, m, key);
                    cause.asked = Some(asked.clone());
                    w.save(self.hub.as_ref()).await?;
                    asked
                }
            };
            let mut first = run.started_at.clone();
            if let Some(Landed { pr, commit, .. }) = &m.landing {
                let new = Filing {
                    commit: commit.clone(),
                    issue: asked,
                    first,
                };
                let filing = reviews::filing(self.hub.as_ref(), &run.repo, *pr, new).await?;
                (asked, first) = (filing.issue, filing.first);
            }
            let issue = Issue {
                key: asked.key,
                repo: &run.repo,
                title: asked.title,
                body: asked.body,
                first: parse_stamp(&first).context("the run has no start")?,
            };
            let number = issue::file(self.hub.as_ref(), &issue, figures.ask_wait).await?;
            w.waits.causes[at].issue = Some(number);
            if let Some(Landed { pr, commit, .. }) = &m.landing {
                let of = (commit.as_str(), asked.head.as_ref());
                reviews::asked(self.hub.as_ref(), &run.repo, *pr, of, number).await?;
            }
            w.save(self.hub.as_ref()).await?;
        }
        Ok(())
    }

    /// Ask for the review of each landing that has its issue, and write there what one found.
    /// Nothing here fails the run: what was not answered is asked again. Once the coordinator
    /// is silent, the others wait for a later look, so the unit waits for it once.
    async fn ask_reviews(
        &self,
        repo: &str,
        w: &mut waits::Held,
        missing: &[Missing],
        (main, revoked): (&[Landing], &Revoked),
        figures: &Figures,
        next: &mut Option<Time>,
    ) -> Result<()> {
        let mut ask = true;
        for cause in &mut w.waits.causes {
            let landed = missing.iter().find(|m| m.key == cause.key);
            let landed = landed.and_then(|m| m.landing.as_ref());
            let (Some(issue), Some(Landed { pr, commit, head })) = (cause.issue, landed) else {
                continue;
            };
            let at = main.iter().position(|l| l.commit == *commit);
            let (Some(pr), Some(_), Some(at)) = (*pr, head, at) else {
                continue;
            };
            let ended = cause.ended.as_ref();
            let follow = Follow {
                repo,
                pr,
                issue,
                landing: &main[at],
                before: main[..at].last().map(|l| l.commit.as_str()),
                revoked,
                settled: ended.is_none_or(|ended| ended.how == How::Settled),
                wait: figures.ask_wait,
                every: figures.look_every,
                ask,
            };
            let followed = reviews::follow(self.hub.as_ref(), &follow).await?;
            ask &= !followed.silent;
            if let Some(at) = followed.next {
                earlier(next, at);
            }
            cause.stands = Some(followed.stands);
        }
        w.save(self.hub.as_ref()).await?;
        Ok(())
    }

    /// Take the run back to its version, for a cut at or after the landing that its waits
    /// name.
    pub(super) async fn cut_anew(&self, r: &Entry, held: &mut Held) -> Result<()> {
        if r.how.next() == Next::File && r.cut == Cut::BeforeVersionLanding {
            // The number of the old cut is behind that landing.
            let abandoned = held.run.abandoned.iter().map(|a| a.version.clone());
            let abandoned: Vec<_> = abandoned.collect();
            let view = self.view_of(r, &held.run).await?;
            let on_main = view.held(self.forge.as_ref(), r).await?;
            let scheme = cut::scheme(r)?;
            let free = scheme.after(view.version(), &on_main) && !abandoned.contains(&on_main);
            let used = view.tagged.iter().chain(&abandoned).chain([&on_main]);
            let version = match free {
                true => on_main.clone(),
                false => scheme.next(used.map(String::as_str), self.now().date_naive())?,
            };
            held.value["version"] = json!(version);
        }
        let at = utc_stamp(self.now());
        withdraw_in_doc(&mut held.value, &at, "a new cut is being prepared");
        held.value["state"] = json!("preparing");
        let run = held.value.as_object_mut().context("the run is no object")?;
        for of_the_cut in [
            "commit", "note", "needs", "proofs", "issue", "steps", "answer", "approval", "missing",
            "override",
        ] {
            run.remove(of_the_cut);
        }
        let open = json!({ "state": "open", "at": at });
        set_step(&mut held.value, "version", open);
        tracing::info!(repo = %r.repo, "a landing may mend what was missing: a new cut");
        self.save(held).await?;
        self.flush_withdraw(&held.run).await
    }

    /// Write the state of the three steps.
    async fn steps(&self, held: &mut Held, done: [bool; 3]) -> Result<()> {
        let mut changed = false;
        for (name, done) in STEPS.into_iter().zip(done) {
            let state = match done {
                true => StepState::Done,
                false => StepState::Open,
            };
            let old = held.run.step(name);
            if old.is_some_and(|s| s.state == StepState::SetAside) {
                continue;
            }
            if old.is_none_or(|s| s.state != state || s.tries.is_some()) {
                let word = if done { "done" } else { "open" };
                let step = json!({ "state": word, "at": utc_stamp(self.now()) });
                set_step(&mut held.value, name, step);
                changed = true;
            }
        }
        if changed {
            self.save(held).await?;
        }
        Ok(())
    }

    // --- What the events say ------------------------------------------------------------

    /// Keep what the lander says of a landing in a released repository. One in any other can
    /// be what a run needs.
    pub async fn landed(&self, msg: &Message) -> Result<()> {
        if self.releases(msg) {
            reviews::landed(self.hub.as_ref(), msg).await?;
        }
        self.wake();
        Ok(())
    }

    /// Keep a reviewer's receipt for a released repository.
    pub async fn receipt(&self, msg: &Message) -> Result<()> {
        if self.releases(msg) {
            let most = self.figures().max_findings;
            reviews::receipt(self.hub.as_ref(), msg, most).await?;
            self.wake();
        }
        Ok(())
    }

    /// Keep what the coordinator decided about a review that the unit asked for.
    pub async fn decided(&self, msg: &Message) -> Result<()> {
        if self.releases(msg) && reviews::decided(self.hub.as_ref(), msg).await? {
            self.wake();
        }
        Ok(())
    }

    fn releases(&self, msg: &Message) -> bool {
        let repo = msg.env.about.as_ref().and_then(|a| a.repo.as_deref());
        repo.is_some_and(|repo| self.list.release(repo).is_some())
    }

    /// Keep what the forge says of an issue: one that a run waits for has ended, or was opened
    /// again, or another may hold the run. It waits for no look, which can take minutes: the
    /// next one takes it ([`Self::take_issues`]).
    pub async fn issue(&self, repo: &str, msg: &Message) -> Result<()> {
        let (hub, body) = (self.hub.as_ref(), &msg.body);
        if self.list.release(repo).is_none() {
            return Ok(());
        }
        let Some(said) = Said::of(msg, is_p1, BLOCKER, BUG) else {
            return Ok(());
        };
        // Of a review it is kept with the landing: no run may be open now.
        let closed_at = match said.kind.as_str() {
            "issue-closed" => body["closed_at"].as_str().map(Some),
            "issue-opened" => Some(None),
            _ => None,
        };
        let of_review = match closed_at {
            Some(closed_at) => {
                reviews::closing(hub, repo, said.number, closed_at, said.seq).await?
            }
            None => false,
        };
        if let Err(e) = heard::keep(hub, repo, &said).await {
            if !e.is::<HubError>() {
                // The look says it.
                self.wake();
            }
            return Err(e);
        }
        if of_review || said.p1 == Some(true) || said.blocker || said.bug {
            self.wake();
        }
        self.told.notify_one();
        Ok(())
    }

    /// Take what the forge said of the issues of each repository since the last look. When to
    /// try again what could not be taken. Who wants a repository meanwhile does not wait for
    /// that: it is left to the next look there.
    pub(super) async fn take_told(&self) -> Option<Time> {
        let figures = self.figures();
        let mut again = None;
        for r in &self.list.releases {
            let Some(turn) = self.turns.get(&r.repo) else {
                continue;
            };
            let _turn = turn.look().await;
            let took = tokio::select! {
                biased;
                // Also where it was all taken: what came of it is not known here.
                () = turn.is_wanted() => Ok(true),
                took = self.take_issues(r, &figures) => took,
            };
            match took {
                Ok(true) => self.wake(),
                Ok(false) => {}
                // The look says it.
                Err(e) if !e.is::<HubError>() => self.wake(),
                Err(e) => again = Some(self.held_up(&r.repo, &e, &figures)),
            }
        }
        again
    }

    /// Take what [`Self::issue`] kept of the repository's issues, in its order. Whether what
    /// a run waits for has changed, or can have. More can be there again after it. After an error of the hub it is all taken again. A run, its waits or a
    /// history that cannot be read is not mended by that, so what was said is passed by. Any other
    /// error is that what was said cannot be read.
    pub(super) async fn take_issues(&self, r: &Entry, figures: &Figures) -> Result<bool> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        let mut told = false;
        loop {
            let first = heard::all(hub, repo).await?;
            if first.is_empty() {
                return Ok(told);
            }
            // Two processes can be here at once while the unit is replaced, and the slower one
            // must not put an old closing over a later opening. So what is written over is read
            // between two reads of what was said. What the other one takes after them changes the
            // revision, and the write is refused; what it took before is not in the second. What
            // came after the first can be for a later run than the one that is read here.
            let doc = run::of(hub, repo).await?;
            let revision = doc.as_ref().map(|doc| doc.revision);
            let before = match self.before(repo, doc).await {
                Err(e) if e.is::<HubError>() => return Err(e),
                before => before,
            };
            // The waits are one document for each repository. Read after another run had started,
            // they would be that one's, and be written over with those of the run above.
            let now = async || anyhow::Ok(run::of(hub, repo).await?.map(|doc| doc.revision));
            if now().await? != revision {
                continue;
            }
            let mut said = heard::all(hub, repo).await?;
            said.retain(|said| first.contains(said));
            if said.is_empty() {
                // The other one has taken them, and what it wrote is to be looked at.
                return Ok(true);
            }
            let folded = match before {
                Ok(before) => self.fold(figures, &said, before).await,
                Err(e) => Err(e),
            };
            told |= match folded {
                Err(e) if !e.is::<HubError>() => {
                    let why = line(&format!("{e:#}"));
                    tracing::warn!(%repo, %why, "what the forge said of issues is passed by");
                    false
                }
                told => told?,
            };
            // It is not off the list before the run that is there now has it.
            if now().await? == revision {
                heard::taken(hub, repo, &said).await?;
                return Ok(told);
            }
        }
    }

    /// What [`Self::fold`] writes over. `doc`: the run.
    async fn before(&self, repo: &str, doc: Option<run::Doc>) -> Result<Before> {
        let hub = self.hub.as_ref();
        let history = waits::issues_of(hub, repo).await?;
        let waiting = async {
            let run = doc.map(|doc| doc.run).transpose();
            let run = run.with_context(|| format!("the run of {repo} cannot be read"))?;
            let Some(run) = run.filter(|run| !run.state.over() && !run.done("tag")) else {
                return Ok(None);
            };
            let w = waits::of(hub, &run).await?;
            anyhow::Ok(Some((run, w)))
        };
        // The history is kept also where the run cannot be read.
        let (waiting, unread) = match waiting.await {
            Ok(waiting) => (waiting, None),
            Err(e) if e.is::<HubError>() => return Err(e),
            Err(e) => (None, Some(e)),
        };
        Ok(Before {
            history,
            waiting,
            unread,
        })
    }

    async fn fold(&self, figures: &Figures, said: &[Said], before: Before) -> Result<bool> {
        let hub = self.hub.as_ref();
        let Before {
            mut history,
            mut waiting,
            unread,
        } = before;
        let (mut told, mut list) = (false, None);
        for said in said {
            history.history.take(said);
            if let Some((run, w)) = &mut waiting {
                let history = &mut history.history;
                told |= self
                    .heed(said, run, &mut w.waits, history, figures, &mut list)
                    .await?;
            }
        }
        history.save(hub).await?;
        if let Some((_, w)) = &mut waiting {
            told |= w.save(hub).await?;
        }
        unread.map_or(Ok(told), Err)
    }

    /// The open issues for [`Self::heed`]. `None`: they are not known.
    async fn listed(&self, repo: &str, figures: &Figures) -> Result<Option<Open>> {
        if !figures.serves(repo) {
            return Ok(None);
        }
        match self.blockers(repo, figures, &mut Vec::new()).await {
            Err(e) if !e.is::<HubError>() => {
                let why = line(&format!("{e:#}"));
                tracing::warn!(%repo, %why, "blocker lookup failed; preserving unresolved issues");
                Ok(None)
            }
            open => open,
        }
    }

    /// Take one event into what the run waits for. Whether the run is to be looked at for it.
    /// `list`: the forge's list, once an event needed it. It is read after all of them came, so
    /// it is as new as each.
    async fn heed(
        &self,
        said: &Said,
        run: &Run,
        waits: &mut Waits,
        history: &mut IssueHistory,
        figures: &Figures,
        list: &mut Option<Option<Open>>,
    ) -> Result<bool> {
        let (repo, num, kind) = (run.repo.as_str(), said.number, said.kind.as_str());
        let p1 = said.p1 == Some(true);
        let holds = |waits: &Waits| {
            let mut causes = waits.causes.iter();
            causes.any(|c| c.step == "blockers" && c.issue == Some(num))
        };
        let blocker = |what: &str, ended: Option<Ended>| Cause {
            key: format!("issue:{num}"),
            step: "blockers".into(),
            what: format!("issue {repo}#{num} {what}"),
            stands: None,
            issue: Some(num),
            asked: None,
            ended,
            open_at: None,
            reopened: true,
            never: false,
        };
        let mut told = false;
        // Any blocker that appears or is reopened before the tag is recorded, even under
        // a `blockers` waiver, so if it is closed by hand after a newer landing, the run moves
        // the cut to present `main` (hgl-ai#4524, point A). Where a potential blocker event
        // cannot be ruled out (for example a bare `issue-opened` for a previously unseen issue
        // already closed on the forge, or a live lookup timeout), keep it in
        // `unverified_blockers` so a subsequent `issue-closed` still holds safely.
        if let Some(cut) = &run.commit {
            let now = utc_stamp(self.now());
            if kind == "issue-closed" && waits.unverified_blockers.remove(&num) && !holds(waits) {
                waits.take_up(cut, &now);
                let ended = self.ended(How::Closed);
                let cause = blocker("may have blocked the release", Some(ended));
                waits.causes.push(cause);
                told = true;
            }
            if !holds(waits) {
                let mut is_blocker = match kind {
                    "issue-labelled" => said.blocker || (said.bug && history.p1.contains(&num)),
                    "issue-edited" => p1 && history.bugs.contains(&num),
                    "issue-opened" => {
                        history.blockers.contains(&num)
                            || (history.bugs.contains(&num) && history.p1.contains(&num))
                    }
                    _ => false,
                };
                let maybe_blocker = kind == "issue-opened"
                    || (kind == "issue-edited" && p1)
                    || (kind == "issue-labelled" && said.bug);
                if !is_blocker && maybe_blocker {
                    if list.is_none() {
                        *list = Some(self.listed(repo, figures).await?);
                    }
                    let open = list.as_ref().and_then(Option::as_ref);
                    if let Some(open) = open {
                        remember_blockers(history, open);
                    }
                    if open.is_some_and(|open| open.holding.contains_key(&num)) {
                        is_blocker = true;
                    } else if open.is_some_and(|open| open.other.contains(&num)) {
                        waits.unverified_blockers.remove(&num);
                    } else {
                        waits.take_up(cut, &now);
                        waits.unverified_blockers.insert(num);
                    }
                }
                if is_blocker {
                    waits.unverified_blockers.remove(&num);
                    waits.take_up(cut, &now);
                    waits.causes.push(blocker("blocks the release", None));
                    told = true;
                }
            }
        }
        for cause in waits.causes.iter_mut().filter(|c| c.issue == Some(num)) {
            match kind {
                "issue-closed" => match &mut cause.ended {
                    // It was opened again since.
                    Some(ended) if ended.how == How::Settled => *ended = self.ended(How::Closed),
                    Some(ended) => ended.how = How::Closed,
                    None => cause.ended = Some(self.ended(How::Closed)),
                },
                // Also one that was opened again.
                "issue-opened" => {
                    cause.ended = None;
                    cause.reopened = cause.step == "blockers";
                }
                // An issue that the unit filed has no label or title that counts.
                kind if cause.step == "blockers" => {
                    told = true;
                    if kind != "issue-labelled" {
                        // Whether a title still makes it one, the look finds in the list.
                        continue;
                    }
                    let off = !said.blocker && !said.bug;
                    match &mut cause.ended {
                        Some(ended) if ended.how == How::Closed => {}
                        Some(ended) if off => ended.how = How::Unlabelled,
                        None if off => cause.ended = Some(self.ended(How::Unlabelled)),
                        Some(ended) if ended.how == How::Unlabelled => cause.ended = None,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(told)
    }

    /// Keep which run of tests is of which build, by the tester's word that one has ended. The
    /// records still say what came of it.
    pub async fn tested(&self, msg: &Message) -> Result<()> {
        let word = |key: &str| msg.body[key].as_str();
        if let (Some(repo), Some(build), Some(run)) = (word("repo"), word("build"), word("id"))
            && self.list.release(repo).is_some()
        {
            proof::tested(self.hub.as_ref(), repo, build, run).await?;
        }
        self.wake();
        Ok(())
    }
}

/// What a run waits for, as `status` shows it. Once its tag is there, only the workflows on the tag
/// count. The step that needs them stops where they cannot be read, so that is not said twice.
pub async fn waits_of(hub: &dyn Hub, run: &Run) -> Result<Waits> {
    match run.state {
        State::Preparing | State::Asked => Ok(waits::of(hub, run).await?.waits),
        State::Publishing if !run.done("tag") => Ok(waits::of(hub, run).await?.waits),
        State::Publishing => match waits::of(hub, run).await {
            Ok(held) => Ok(Waits {
                run: held.waits.run,
                awaited: held.waits.awaited,
                ..Waits::default()
            }),
            Err(e) if e.is::<HubError>() => Err(e),
            Err(_) => Ok(Waits::default()),
        },
        _ => Ok(Waits::default()),
    }
}

/// `stop`: the cause that a person has to put right, and what it names.
pub(super) fn note(step: &str, reason: String, stop: Option<(&str, &str)>) -> Note {
    let step = step.into();
    let stop = stop.map(|(cause, of)| (cause.to_owned(), of.to_owned()));
    Note {
        step,
        reason,
        stop,
        kept: false,
    }
}

/// Whether an issue's title names the commit status.
fn names(title: &str, context: &str) -> bool {
    let (title, context) = (title.to_lowercase(), context.to_lowercase());
    let mut words = title.split(|c: char| !(c.is_alphanumeric() || "-_/.".contains(c)));
    words.any(|word| word == context)
}

fn logs(row: &Proof) -> String {
    let mut text = String::new();
    if let Some(id) = &row.build {
        text = format!("The build: `hgl-ai build status {id}`.");
    }
    if let Some(id) = &row.run {
        text = format!("{text} Its tests: `hgl-ai test status {id}`.");
    }
    text
}

/// The issue for a cause: made once, and then kept as it is.
fn words(run: &Run, m: &Missing, key: String) -> Asked {
    // A name in a title or a reason is not to be notified.
    let plain = |s: &str| s.replace('@', "@<!-- -->");
    let version = run.version.as_deref().unwrap_or_default();
    let commit = run.commit.as_deref().unwrap_or_default();
    let repo = &run.repo;
    let title = format!("Release {version}: {}", m.title);
    let goes_on = match m.never {
        true => "",
        false => {
            "The unit goes on by itself. Once what is missing is there, the release stays at \
             that commit. "
        }
    };
    let body = format!(
        "The release unit prepares {repo} {version} at {commit}, and waits: {}.\n\n{}\n\n\
         {goes_on}A landing that closes this issue is a change: the release is then cut there or \
         later, and proven from the start. Closing it does not set the check aside. How it \
         stands: `hgl-ai release status`.\n",
        plain(&m.what),
        m.body
    );
    let head = m.landing.as_ref().and_then(|l| l.head.clone());
    Asked {
        head,
        key,
        title,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_p1_is_told_by_the_start_of_its_title() {
        for title in [
            "P1 the hub stops",
            "[P1] it stops",
            "P1: it stops",
            "[P1]it",
        ] {
            assert!(is_p1(title), "{title}");
        }
        for title in ["P10 it stops", "P2 it stops", "A P1 stops", "[P10] it", ""] {
            assert!(!is_p1(title), "{title}");
        }
    }

    #[test]
    fn a_title_names_a_status_by_a_whole_word() {
        assert!(names("[P1] Windows fails on main: tests", "windows"));
        assert!(!names("[P1] WindowServer fails", "windows"));
    }
}

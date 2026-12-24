//! The proofs of the cut, the reviews of its landings and the blockers (hgl-ai#4352; the
//! design on hgl-ai#4341, sections 3 and 6). All three are looked at each time, so that two
//! causes are asked for at once.
//!
//! What is missing is asked of the agents, by one issue for each cause, and the run waits.
//! It goes on at the same cut once that is there. A landing after the cut that closed such
//! an issue is a change: the cut moves there, and is proven from the start.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, Message, Time,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::json;

use super::{Held, Preparer, set_step};
use crate::{
    ask::{self, Refused},
    cut,
    figures::Figures,
    issue::{self, Issue},
    list::{Cut, Entry, Next},
    proof::{self, Judged},
    redact::line,
    reviews::{self, Closed, Review},
    run::{Proof, ProofState, Run, State, StepState},
    sources::{Landing, wrong},
    waits::{self, Asked, Cause, Ended, How, Note, Waits},
};

pub(super) const STEPS: [&str; 3] = ["proof", "reviews", "blockers"];

/// The issues that hold a release: those with this label, and the P1 bugs.
const BLOCKER: &str = "release-blocker";
const BUG: &str = "bug";

/// How far a look came.
pub(super) enum Looked {
    /// The run's document has changed: go on from it.
    On,
    /// When to look again. `None`: at the next event, or after `look_every`.
    Waits(Option<Time>),
}

/// Something that is missing at this look.
struct Missing {
    key: String,
    step: &'static str,
    what: String,
    /// One that is there already, so none is filed.
    issue: Option<u64>,
    title: String,
    /// What the issue says beside its cause.
    body: String,
    /// Nothing that an agent does brings it.
    never: bool,
}

/// What became of an ended issue.
enum Closer {
    /// The place on `main` of the landing that closed it.
    At(usize),
    Nothing,
    /// The lander, or the forge, has until then to say.
    Until(Time),
}

/// `P1 …` or `[P1] …`.
fn is_p1(title: &str) -> bool {
    let title = title.trim_start();
    let word = title.strip_prefix("P1");
    title.starts_with("[P1]")
        || word.is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric()))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn earlier(next: &mut Option<Time>, at: Time) {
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
        let mut notes = Vec::new();
        *step = "proof";
        let wanted = figures.gate(r).map(|gate| proof::wanted(r, gate));
        let by_status = |rows: &Vec<Proof>| rows.iter().any(|p| p.status.is_some());
        let unset = match &wanted {
            None => Some(format!(
                "`gate.{repo}` of [release.prepare] does not say on which platforms {repo} is \
                 proven. Nothing is asked for until it does."
            )),
            Some(rows) if by_status(rows) && figures.status_by.is_empty() => Some(
                "`status_by` of [release.prepare] does not say whose commit statuses count. \
                 Nothing is asked for until it does."
                    .into(),
            ),
            Some(_) => None,
        };
        if let Some(reason) = unset {
            w.waits.notes = vec![note("proof", reason)];
            w.save(hub).await?;
            self.steps(held, [false; 3]).await?;
            return Ok(Looked::Waits(None));
        }
        let mut proofs = wanted.unwrap_or_default();
        for row in &mut proofs {
            let same = |p: &&Proof| p.platform == row.platform && p.status == row.status;
            if let Some(known) = held.run.proofs.iter().find(same) {
                *row = known.clone();
            }
        }

        // Before `main` is read: the landing that closed one that is gone here is there then.
        *step = "blockers";
        let blockers = self.blockers(repo, figures, &mut notes).await?;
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
        let mut missing = self.unreviewed(&held.run, &w.waits, &main).await?;
        let reviewed = missing.is_empty();
        *step = "proof";
        let mut next = None;
        // The rows that are neither there nor missing yet.
        let mut open = Vec::new();
        self.judge(
            &held.run,
            &w.waits,
            &mut proofs,
            blockers.as_ref(),
            figures,
            &mut (&mut missing, &mut open, &mut notes, &mut next),
        )
        .await?;
        for (number, title) in blockers.iter().flatten() {
            missing.push(Missing {
                key: format!("issue:{number}"),
                step: "blockers",
                what: format!("\"{}\" is open", line(title)),
                issue: Some(*number),
                title: String::new(),
                body: String::new(),
                never: false,
            });
        }

        // The causes that were known.
        let mut closer = None;
        for mut cause in std::mem::take(&mut w.waits.causes) {
            let blocks = cause.step == "blockers";
            let here = missing.iter().position(|m| m.key == cause.key);
            let undecided = match blocks {
                true => blockers.is_none(),
                false => open.contains(&cause.key),
            };
            if let Some(here) = here {
                cause.what.clone_from(&missing[here].what);
                if blocks {
                    cause.ended = None;
                }
            } else if !undecided {
                if !blocks {
                    // It is there now, at the same commit.
                    continue;
                }
                cause.ended.get_or_insert_with(|| self.ended(How::Gone));
            }
            let (Some(ended), Some(issue)) = (cause.ended.clone(), cause.issue) else {
                w.waits.causes.push(cause);
                continue;
            };
            let found = self.closer(repo, &main[at + 1..], issue, &ended, figures);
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
                        None => (cause.issue, cause.asked, cause.ended) = (None, None, None),
                    }
                    w.waits.causes.push(cause);
                }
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
                w.waits.causes.push(Cause {
                    key: m.key.clone(),
                    step: m.step.into(),
                    what: m.what.clone(),
                    issue: m.issue,
                    asked: None,
                    // One of a review that is known was closed, for all that is known here.
                    ended: (m.step == "reviews" && m.issue.is_some())
                        .then(|| self.ended(How::Settled)),
                });
            }
        }
        w.waits.notes = notes;

        // Each build is asked for by an id that is written first. So is that of one whose
        // issue was closed, before its cause goes: or else it would be a new cause.
        for row in &mut proofs {
            if row.status.is_none() && row.build.is_none() {
                self.anew(repo, &cut, row);
            }
        }
        if held.run.proofs != proofs {
            held.value["proofs"] = json!(proofs);
            self.save(held).await?;
        }
        w.save(hub).await?;
        *step = "proof";
        let mut asked = Ok(());
        for row in proofs.iter().filter(|p| p.status.is_none()) {
            if !proof::is_asked(hub, row).await? {
                let ask = proof::ask_build(hub, repo, &cut, row, figures.ask_wait).await;
                asked = asked.and(ask);
            }
        }
        self.file_issues(&held.run, &mut w, &missing, figures, step)
            .await?;
        *step = "proof";
        asked?;

        let none = |step: &str| !w.waits.causes.iter().any(|c| c.step == step);
        let done = [
            proofs.iter().all(|p| p.state == ProofState::Passed),
            reviewed,
            blockers.is_some() && none("blockers"),
        ];
        self.steps(held, done).await?;
        Ok(match done {
            [true, true, true] => Looked::On,
            _ => Looked::Waits(next),
        })
    }

    /// The open issues that hold the release. `None`: that cannot be known, and a note says
    /// why. It is never read as "none".
    async fn blockers(
        &self,
        repo: &str,
        figures: &Figures,
        notes: &mut Vec<Note>,
    ) -> Result<Option<BTreeMap<u64, String>>> {
        let mut found = Some(BTreeMap::new());
        for label in [BLOCKER, BUG] {
            let asked = ask::open_issues(self.hub.as_ref(), repo, label, figures.ask_wait).await;
            match asked {
                Ok(issues) => {
                    let holds = |i: &ask::OpenIssue| label == BLOCKER || is_p1(&i.title);
                    let issues = issues.into_iter().filter(holds);
                    if let Some(found) = &mut found {
                        found.extend(issues.map(|i| (i.issue, i.title)));
                    }
                }
                Err(e) => {
                    let Refused(why) = e.downcast()?;
                    let reason = format!(
                        "The open issues of {repo} with the label `{label}` are not known: {}. \
                         A label that the repository does not have has to be made there.",
                        line(why.trim_end_matches('.'))
                    );
                    notes.push(note("blockers", reason));
                    found = None;
                }
            }
        }
        Ok(found)
    }

    /// Each landing of the range that has no review.
    async fn unreviewed(&self, run: &Run, waits: &Waits, main: &[Landing]) -> Result<Vec<Missing>> {
        let (hub, repo) = (self.hub.as_ref(), run.repo.as_str());
        let mut missing = Vec::new();
        for change in &run.changes {
            let landing = main.iter().find(|l| l.commit == change.commit);
            let landing = landing.ok_or_else(|| wrong("a landing is not on the forge's main"))?;
            let key = format!("review:{}", change.commit);
            // It has no second one, also where the first is closed.
            let issue = waits.reviews.get(&key).copied();
            let review = reviews::review(hub, repo, change.pr, landing).await?;
            if review == Review::Clean {
                continue;
            }
            if let (Review::Findings(_, at), Some(issue)) = (&review, issue)
                && reviews::mended(hub, repo, &run.changes, issue, *at).await?
            {
                continue;
            }
            let commit = short(&change.commit);
            let named = match change.pr {
                Some(pr) => format!("{repo}#{pr} ({commit})"),
                None => format!("the commit {commit}, which has no pull request,"),
            };
            let mut what = format!("{named} landed without a clean review of its head");
            let (title, body) = match (&review, change.pr) {
                (Review::Findings(head, _) | Review::Missing(head), Some(pr)) => {
                    if matches!(review, Review::Findings(..)) {
                        what.push_str(", and its newest receipt has findings");
                    }
                    let title = format!("review #{pr}, which landed without one");
                    let body = format!(
                        "Wanted: a reviewer's clean receipt for the head of #{pr} that landed, \
                         {head}. It counts also after this issue is closed.\n\nWhere the review \
                         finds something, send the receipt with the findings first. Then land \
                         the change that mends them, reviewed as any other, with this issue as \
                         its task: the two together stand for the clean receipt.\n\nNo other \
                         issue is filed for this landing."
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
                key,
                step: "reviews",
                what,
                issue,
                title,
                body,
            });
        }
        Ok(missing)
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
                    notes.push(note("proof", reason));
                }
            }
        }
        for row in proofs {
            let key = format!("proof:{}", row.platform);
            let on = row.platform.clone();
            let Some(context) = row.status.clone() else {
                let mut judged = proof::judge(hub, repo, cut, row).await?;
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

    /// Which of the landings after the cut closed the issue. The last one that did, since
    /// an issue can be opened again. One of which that is not known counts, once nothing
    /// more can be heard of it: a new cut too many is only slower.
    async fn closer(
        &self,
        repo: &str,
        after: &[Landing],
        issue: u64,
        ended: &Ended,
        figures: &Figures,
    ) -> Result<Closer> {
        let hub = self.hub.as_ref();
        let (mut closed, mut maybe, mut unheard) = (None, None, false);
        for (at, landing) in after.iter().enumerate() {
            let pr = cut::headline(&landing.subject).1;
            match reviews::closed(hub, repo, pr, &landing.commit, issue).await? {
                Closed::Yes => closed = Some(at),
                Closed::No => {}
                Closed::Unknown => maybe = Some(at),
                Closed::Unheard => (maybe, unheard) = (Some(at), true),
            }
        }
        if let Some(at) = closed {
            return Ok(Closer::At(at));
        }
        let known = matches!(ended.how, How::Unlabelled | How::Settled);
        let Some(maybe) = maybe.filter(|_| !known) else {
            return Ok(Closer::Nothing);
        };
        let until = parse_stamp(&ended.at).map(|at| at + figures.landed_wait);
        let until = until.filter(|until| *until > self.now());
        Ok(match until {
            Some(until) if unheard || ended.how == How::Gone => Closer::Until(until),
            _ => Closer::At(maybe),
        })
    }

    /// File an issue for each cause that has none, at most `max_issues` open at once.
    async fn file_issues(
        &self,
        run: &Run,
        w: &mut waits::Held,
        missing: &[Missing],
        figures: &Figures,
        step: &mut &'static str,
    ) -> Result<()> {
        let started = parse_stamp(&run.started_at).context("the run has no start")?;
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
            let asked = match &cause.asked {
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
            let issue = Issue {
                key: asked.key,
                repo: &run.repo,
                title: asked.title,
                body: asked.body,
                first: started,
            };
            let number = issue::file(self.hub.as_ref(), &issue, figures.ask_wait).await?;
            w.waits.causes[at].issue = Some(number);
            if m.step == "reviews" {
                w.waits.reviews.insert(m.key.clone(), number);
            }
            w.save(self.hub.as_ref()).await?;
        }
        Ok(())
    }

    /// Take the run back to its version, for a cut at or after the landing that its waits
    /// name.
    async fn cut_anew(&self, r: &Entry, held: &mut Held) -> Result<()> {
        if r.how.next() == Next::File && r.cut == Cut::BeforeVersionLanding {
            // The number of the old cut is behind that landing.
            let abandoned = held.run.abandoned.iter().map(|a| a.version.clone());
            let abandoned: Vec<_> = abandoned.collect();
            let since = held.run.since.as_ref().map(|s| s.tag.as_str());
            let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
            let view = cut::view(forge, github, r, since, &abandoned).await?;
            let on_main = view.held(forge, r).await?;
            let scheme = cut::scheme(r)?;
            let free = scheme.after(view.version(), &on_main) && !abandoned.contains(&on_main);
            let used = view.tagged.iter().chain(&abandoned).chain([&on_main]);
            let version = match free {
                true => on_main.clone(),
                false => scheme.next(used.map(String::as_str), self.now().date_naive())?,
            };
            held.value["version"] = json!(version);
        }
        let run = held.value.as_object_mut().context("the run is no object")?;
        for of_the_cut in ["commit", "note", "needs", "proofs", "issue", "steps"] {
            run.remove(of_the_cut);
        }
        let open = json!({ "state": "open", "at": utc_stamp(self.now()) });
        set_step(&mut held.value, "version", open);
        tracing::info!(repo = %r.repo, "a landing mended what was missing: a new cut");
        self.save(held).await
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
            reviews::receipt(self.hub.as_ref(), msg).await?;
            self.wake();
        }
        Ok(())
    }

    fn releases(&self, msg: &Message) -> bool {
        let repo = msg.env.about.as_ref().and_then(|a| a.repo.as_deref());
        repo.is_some_and(|repo| self.list.release(repo).is_some())
    }

    /// Take what the forge says of an issue: one that a run waits for has ended, or another
    /// may hold the run.
    pub async fn issue(&self, repo: &str, body: &serde_json::Value) -> Result<()> {
        let Some(r) = self.list.release(repo) else {
            return Ok(());
        };
        let names = body["names"].as_array();
        let labelled = |label: &str| names.is_some_and(|n| n.iter().any(|n| n == label));
        let how = match body["kind"].as_str() {
            Some("issue-closed") => How::Closed,
            Some("issue-labelled") if !labelled(BLOCKER) && !labelled(BUG) => How::Unlabelled,
            Some("issue-labelled") => {
                self.wake();
                return Ok(());
            }
            _ => {
                if body["title"].as_str().is_some_and(is_p1) {
                    self.wake();
                }
                return Ok(());
            }
        };
        let _busy = self.busy.lock().await;
        let Some(run) = self.run(&r.repo).await? else {
            return Ok(());
        };
        if run.state != State::Preparing {
            return Ok(());
        }
        let mut w = waits::of(self.hub.as_ref(), &run).await?;
        let mut told = false;
        for cause in &mut w.waits.causes {
            // An issue that the unit filed has no label that counts.
            let counts = how == How::Closed || cause.step == "blockers";
            if cause.issue.is_some() && cause.issue == body["number"].as_u64() && counts {
                told = true;
                match &mut cause.ended {
                    // It was opened again since.
                    Some(ended) if ended.how == How::Settled => *ended = self.ended(how),
                    Some(ended) if ended.how != How::Closed => ended.how = how,
                    Some(_) => {}
                    None => cause.ended = Some(self.ended(how)),
                }
            }
        }
        if told {
            w.save(self.hub.as_ref()).await?;
            self.wake();
        }
        Ok(())
    }
}

/// What a run waits for, as `status` shows it.
pub async fn waits_of(hub: &dyn Hub, run: &Run) -> Result<Waits> {
    match run.state {
        State::Preparing => Ok(waits::of(hub, run).await?.waits),
        _ => Ok(Waits::default()),
    }
}

fn note(step: &str, reason: String) -> Note {
    let step = step.into();
    Note { step, reason }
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
    Asked { key, title, body }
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

//! The recheck before publication, the setting `approval`, and the question to the owner
//! where one is needed (hgl-ai#4354; the design on hgl-ai#4341, sections 3, 6 and 7).
//!
//! Once every preparation step holds, the unit checks again that the cut is on `main`, the
//! proofs and reviews are still in force, no P1 bug or `release-blocker` is open (or appeared
//! since), and the version is free. With `approval` `none` and nothing missing or waived, the run moves
//! to `publishing` with `approval` `none` written before anything else is done. With `owner`,
//! or with something missing under `override publish`, the unit stores the question with its
//! version and commit before publishing `evt.release.question`, and takes a `yes` only from
//! the owner's page in a session opened by passkey.

use std::{
    collections::BTreeSet,
    hash::{DefaultHasher, Hash as _, Hasher as _},
};

use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{
    Draft, Message, Time,
    clock::utc_stamp,
    hub::{About, new_id},
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    Held, Preparer, on_github,
    prove::{BLOCKER, BUG, Closer, is_p1, remember_blockers},
    publish::{TAG, is_let_out},
    rehearse::SYNC,
    set_step,
};
use crate::{
    ask::{self, Refused},
    figures::{Approval, Figures},
    list::{Entry, Rehearsal},
    proof,
    redact::line,
    reviews::{self, Review},
    revoked::Revoked,
    run::{self, Choice, Proof, ProofState, Run, State, StepState},
    schema,
    sources::wrong,
    waits::{self, AskedQuestion, Cause, Ended, How, WithdrawEvent},
};

pub(super) const QUESTION: &str = "question";
pub(super) const RECHECK: &str = "recheck";
const QUESTION_KIND: &str = "evt.release.question";
const QUESTION_CONTRACT: &str = "evt.release.question.v1";
const ASIDE_PREFIX: &str = "Step set aside: ";
const REHEARSAL_PREFIX: &str = "Rehearsal set aside: ";
const UNREAD_BUGS: &str = "The known open P1 bugs could not be read.";
const UNREAD_BLOCKERS: &str = "The open release-blockers could not be read.";
const WAIVED_BLOCKERS: &str = "Blockers were set aside by override.";
const OPEN_BLOCKER_PREFIX: &str = "Open release-blocker: ";
const UNREVIEWED_PREFIX: &str = "Unreviewed landing: ";
const UNREAD_STATUSES_PREFIX: &str = "The commit statuses of the cut are not known: ";
const UNSET_STATUS_BY: &str = "`status_by` of [release.prepare] is not set.";
const UNSET_GATE_PREFIX: &str = "`gate.";
const UNSET_GATE_SUFFIX: &str = "` of [release.prepare] is not set.";

fn is_proof_line(m: &str) -> bool {
    m.starts_with("The proof on ")
        || m.starts_with("Proof on ")
        || m == "Proofs were set aside by override."
}

/// What the decision step did.
pub(super) enum Decided {
    /// The run is in its state (`asked` or `publishing`) and waits for the next event or step.
    Done,
    /// A check no longer held or a question did not match the cut: the run went back to
    /// `preparing` and the loop runs `prove` or `on_github` at once.
    Reopened,
}

#[derive(Clone, Debug, Serialize)]
struct Bug {
    repo: String,
    issue: u64,
    title: String,
}

enum Recheck {
    Ready {
        proofs: Vec<Proof>,
        known_bugs: Option<Vec<Bug>>,
        missing: Vec<String>,
    },
    /// The tag is on GitHub at the cut. The unit has not recorded it as its own, also where it had
    /// begun to make it, so who made it and when is not known.
    Found,
    Reopen {
        step: &'static str,
        reason: String,
    },
    Wrong(String),
}

/// Run::read requires the missing list and the override together.
pub(super) fn is_overridden(run: &Run) -> bool {
    run.override_id.is_some()
}

/// Whether the run has a `yes` that counts for its current version and commit.
pub(super) fn valid_yes(run: &Run) -> bool {
    run.answer
        .as_ref()
        .is_some_and(|answer| answer.choice == Choice::Yes)
        && run.question.as_ref().is_some_and(|q| {
            q.withdrawn.is_none()
                && run.version.as_deref() == Some(q.version.as_str())
                && run.commit.as_deref() == Some(q.commit.as_str())
        })
}

/// Mark an open, unanswered question in `doc` as withdrawn. Whether one was marked.
pub(super) fn withdraw_in_doc(doc: &mut Value, at: &str, reason: &str) -> bool {
    if !doc["question"].is_object()
        || !doc["question"]["withdrawn"].is_null()
        || !doc["answer"].is_null()
    {
        return false;
    }
    let cleaned = line(reason);
    let reason = if cleaned.is_empty() {
        "withdrawn"
    } else {
        cleaned.as_str()
    };
    doc["question"]["withdrawn"] = json!({ "at": at, "reason": reason });
    true
}

pub(super) fn remove_step(doc: &mut Value, name: &str) {
    if let Some(steps) = doc["steps"].as_array_mut() {
        steps.retain(|step| step["name"] != name);
    }
}

/// If a transient error during recheck left `reviews` open with retry state, mark it done again.
fn restore_reviews(held: &mut Held, at: &str) -> bool {
    let reviews = held.run.step("reviews");
    if reviews.is_some_and(|s| s.state == StepState::Open) {
        let done = json!({ "state": "done", "at": at });
        set_step(&mut held.value, "reviews", done);
        return true;
    }
    false
}

/// Apply rechecked proof rows, restored reviews, and persisted missing items onto `held.value`.
fn apply_rechecked(
    held: &mut Held,
    proofs: &[Proof],
    missing: &[String],
    overridden: bool,
    at: &str,
) -> bool {
    let mut changed = restore_reviews(held, at);
    if held.run.proofs != proofs {
        held.value["proofs"] = json!(proofs);
        changed = true;
    }
    if overridden && held.run.missing != missing {
        held.value["missing"] = json!(missing);
        changed = true;
    }
    changed
}

/// A fresh thread id matching `^q-[0-9a-f]{8}$`, distinct from `previous`.
fn new_question_id(
    now: Time,
    repo: &str,
    version: &str,
    commit: &str,
    previous: Option<&str>,
) -> String {
    loop {
        let mut hash = DefaultHasher::new();
        (
            repo,
            version,
            commit,
            now.timestamp_nanos_opt(),
            previous,
            new_id(),
        )
            .hash(&mut hash);
        let id = format!("q-{:08x}", hash.finish() as u32);
        if previous != Some(id.as_str()) {
            return id;
        }
    }
}

fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

fn proof_state_word(state: ProofState) -> &'static str {
    match state {
        ProofState::Open => "open",
        ProofState::Passed => "passed",
        ProofState::Failed => "failed",
        ProofState::NotRun => "not run",
        ProofState::Replaced => "replaced",
    }
}

fn add_missing(missing: &mut Vec<String>, item: String) {
    if !missing.iter().any(|existing| existing == &item) {
        missing.push(item);
    }
}

fn question_body(
    r: &Entry,
    run: &Run,
    checked_proofs: &[Proof],
    known_bugs: Option<Vec<Bug>>,
    missing: &[String],
) -> Result<Value> {
    let version = run.version.as_deref().context("the run has no version")?;
    let commit = run.commit.as_deref().context("the run has no cut")?;
    let mut title = line(&format!("Release {} {version}", run.repo));
    if title.chars().count() > 200 {
        title = title.chars().take(199).collect();
        title.push('…');
    }
    let mut proofs = Vec::new();
    for p in checked_proofs {
        let state = match p.state {
            ProofState::Passed => "passed",
            ProofState::Failed => "failed",
            ProofState::Open | ProofState::NotRun | ProofState::Replaced => "missing",
        };
        let mut row = json!({
            "name": "platform",
            "platform": p.platform,
            "state": state,
        });
        let text = match (&p.status, &p.build, &p.run) {
            (Some(status), ..) => Some(format!("commit status {}", line(status))),
            (None, Some(build), Some(test_run)) => Some(format!("build {build}, run {test_run}")),
            (None, Some(build), None) => Some(format!("build {build}")),
            (None, None, _) => None,
        };
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            row["text"] = json!(text);
        }
        if let Some(url) = &p.url {
            row["url"] = json!(url);
        }
        proofs.push(row);
    }
    let (reviews_state, reviews_text) = match run.step("reviews").map(|s| s.state) {
        Some(StepState::SetAside) => ("missing", "set aside by override".to_owned()),
        _ => {
            let text = match (run.since.is_none(), run.changes.len()) {
                (true, _) => "first release".to_owned(),
                (false, 1) => "1 landing, reviewed".to_owned(),
                (false, n) => format!("{n} landings, reviewed"),
            };
            ("passed", text)
        }
    };
    proofs.push(json!({
        "name": "reviews",
        "state": reviews_state,
        "text": reviews_text,
    }));
    let (blockers_state, blockers_text) = match run.step("blockers").map(|s| s.state) {
        Some(StepState::SetAside) => ("missing", "set aside by override"),
        _ => ("passed", "no open P1 bug or release-blocker"),
    };
    proofs.push(json!({
        "name": "blockers",
        "state": blockers_state,
        "text": blockers_text,
    }));
    if r.rehearsal == Rehearsal::Branch {
        let state = match run.step("rehearsal").map(|s| s.state) {
            Some(StepState::SetAside) => "missing",
            _ => "passed",
        };
        let mut row = json!({ "name": "rehearsal", "state": state });
        if let Some(url) = run.step("rehearsal").and_then(|s| s.url.as_deref()) {
            row["url"] = json!(url);
        }
        proofs.push(row);
    }
    let mut release = json!({
        "version": version,
        "commit": commit,
        "changes": run.changes,
        "proofs": proofs,
    });
    if let Some(since) = &run.since {
        release["since"] = json!(since.tag);
    }
    if let Some(note) = &run.note {
        release["note"] = json!(note);
    }
    if let Some(bugs) = known_bugs {
        release["known_bugs"] = json!(bugs);
    }
    ensure!(
        run.override_id.is_none() == missing.is_empty(),
        "the question's missing items and override disagree"
    );
    if let Some(ov) = &run.override_id {
        release["missing"] = json!(missing);
        release["override"] = json!(ov);
    }
    Ok(json!({
        "type": "ask",
        "title": title,
        "priority": "p2",
        "question": format!("Release {} {version} at {}?", run.repo, short(commit)),
        "options": [
            { "label": "yes", "line": format!("Release {version}") },
            { "label": "not_now", "line": "Not now" },
        ],
        "release": release,
    }))
}

impl Preparer {
    /// Whether `doc.release.waits.REPO` holds any blocker cause from after the proofs passed
    /// (for example a `release-blocker` or P1 bug that appeared and was closed by hand).
    pub(super) async fn has_blocker_cause(&self, run: &Run) -> Result<bool> {
        let w = waits::of(self.hub.as_ref(), run).await?;
        Ok(w.waits.causes.iter().any(|c| c.step == "blockers"))
    }

    /// Publish any withdrawal recorded on the run's question (including by `withdraw` or
    /// `abandon`), once, under its saved event id.
    pub(super) async fn flush_withdraw(&self, run: &Run) -> Result<()> {
        let Some(q) = run.question.as_ref().filter(|q| q.withdrawn.is_some()) else {
            return Ok(());
        };
        let hub = self.hub.as_ref();
        let mut w = match waits::of(hub, run).await {
            Ok(w) => w,
            // An ended run's waits may be unreadable; nothing to flush then.
            Err(e) if !e.is::<hgl_ai_kit::HubError>() && run.state.over() => return Ok(()),
            Err(e) => return Err(e),
        };
        if let Some(asked) = &mut w.waits.question
            && q.id == asked.id
            && let Some(withdrawn) = &q.withdrawn
            && asked.withdraw.is_none()
        {
            asked.withdraw = Some(WithdrawEvent {
                event: new_id(),
                reason: withdrawn.reason.clone(),
                sent: false,
            });
            w.save(hub).await?;
        }
        let Some(asked) = &w.waits.question else {
            return Ok(());
        };
        let Some(withdraw) = &asked.withdraw else {
            return Ok(());
        };
        if withdraw.sent {
            return Ok(());
        }
        let cleaned = line(&withdraw.reason);
        let reason = if cleaned.is_empty() {
            "withdrawn"
        } else {
            cleaned.as_str()
        };
        let body = json!({
            "type": "withdraw",
            "reason": reason,
        });
        ensure!(
            schema::accepts(QUESTION_CONTRACT, &body),
            "the withdrawal of a question does not match its contract"
        );
        let about = About {
            repo: Some(run.repo.clone()),
            ask: Some(asked.id.clone()),
            ..About::default()
        };
        let event = Draft::new(QUESTION_KIND, body)
            .id(&withdraw.event)
            .about(about);
        hub.publish(event).await?;
        if let Some(asked) = &mut w.waits.question
            && let Some(withdraw) = &mut asked.withdraw
        {
            withdraw.sent = true;
        }
        w.save(hub).await?;
        Ok(())
    }

    /// Publish `evt.release.question` (`type: "ask"`) for the question already stored on `run`,
    /// once, under its saved event id and body.
    async fn ensure_asked(&self, run: &Run, body: Value) -> Result<()> {
        let hub = self.hub.as_ref();
        let q = run.question.as_ref().context("the run has no question")?;
        let mut w = waits::of(hub, run).await?;
        if w.waits
            .question
            .as_ref()
            .is_some_and(|asked| asked.id == q.id && asked.sent)
        {
            return Ok(());
        }
        let (ask_event, to_send) = match &w.waits.question {
            Some(asked) if asked.id == q.id => {
                (asked.ask_event.clone(), asked.body.clone().unwrap_or(body))
            }
            _ => {
                ensure!(
                    schema::accepts(QUESTION_CONTRACT, &body),
                    "the question does not match its contract"
                );
                let ask_event = new_id();
                w.waits.question = Some(AskedQuestion {
                    id: q.id.clone(),
                    ask_event: ask_event.clone(),
                    sent: false,
                    body: Some(body.clone()),
                    withdraw: None,
                });
                w.save(hub).await?;
                (ask_event, body)
            }
        };
        ensure!(
            schema::accepts(QUESTION_CONTRACT, &to_send),
            "the question does not match its contract"
        );
        let about = About {
            repo: Some(run.repo.clone()),
            ask: Some(q.id.clone()),
            ..About::default()
        };
        let event = Draft::new(QUESTION_KIND, to_send)
            .id(&ask_event)
            .about(about);
        hub.publish(event).await?;
        if let Some(asked) = &mut w.waits.question
            && asked.id == q.id
        {
            asked.sent = true;
        }
        w.save(hub).await?;
        Ok(())
    }

    /// Recheck the cut, the version, the proofs, the reviews and the blockers, then act by the
    /// current `approval` setting and any `override publish`.
    pub(super) async fn decide(
        &self,
        r: &Entry,
        held: &mut Held,
        step: &mut &'static str,
    ) -> Result<Decided> {
        *step = RECHECK;
        let mut figures = self.figures();
        if !self.figures.taken() {
            return Ok(Decided::Done);
        }
        // A question whose version or commit is not the run's counts for nothing and is withdrawn.
        if let Some(q) = &held.run.question
            && q.withdrawn.is_none()
            && (held.run.version.as_deref() != Some(q.version.as_str())
                || held.run.commit.as_deref() != Some(q.commit.as_str()))
        {
            let at = utc_stamp(self.now());
            let reason = "the run moved to another version or commit";
            withdraw_in_doc(&mut held.value, &at, reason);
            held.value["state"] = json!("preparing");
            if let Some(obj) = held.value.as_object_mut() {
                obj.remove("answer");
                obj.remove("approval");
            }
            remove_step(&mut held.value, QUESTION);
            remove_step(&mut held.value, RECHECK);
            self.save(held).await?;
            self.flush_withdraw(&held.run).await?;
            return Ok(Decided::Reopened);
        }

        // Re-read settings after remote recheck reads: if `gate` or `status_by` changed while
        // recheck was in flight, re-run recheck against the current requirements before saving.
        let mut found = false;
        let checked = loop {
            let checked = self.recheck(r, &held.run, &figures, found, step).await?;
            *step = RECHECK;
            if matches!(checked, Recheck::Found) && is_let_out(&held.run) {
                // It would go on to write: what else the recheck looks at has to hold for that.
                found = true;
                continue;
            }
            let Recheck::Ready { .. } = &checked else {
                break checked;
            };
            let current = self.figures();
            if !self.figures.taken() {
                return Ok(Decided::Done);
            }
            if current.gate(r) != figures.gate(r) || current.status_by != figures.status_by {
                figures = current;
                continue;
            }
            figures = current;
            break checked;
        };
        if found {
            let stands = self.stands(r, &held.run, &figures, checked).await?;
            return self.adopt(held, stands).await;
        }
        match checked {
            Recheck::Found => self.adopt(held, false).await,
            Recheck::Wrong(reason) => {
                // Let `Preparer::failed` persist both the withdrawal and the stop in one write,
                // then flush the withdrawal.
                Err(wrong(reason))
            }
            Recheck::Reopen {
                step: reopen,
                reason,
            } => {
                let at = utc_stamp(self.now());
                if held.run.answer.is_some() {
                    // Already answered in unit owner: drop the stale answer and question so a
                    // fresh yes is required once everything holds again.
                    if let Some(obj) = held.value.as_object_mut() {
                        obj.remove("question");
                        obj.remove("answer");
                    }
                } else {
                    withdraw_in_doc(&mut held.value, &at, &reason);
                }
                held.value["state"] = json!("preparing");
                if let Some(obj) = held.value.as_object_mut() {
                    obj.remove("approval");
                }
                remove_step(&mut held.value, QUESTION);
                remove_step(&mut held.value, RECHECK);
                // Recheck confirmed the tag is not on GitHub yet.
                remove_step(&mut held.value, "tag");
                if held
                    .run
                    .step(reopen)
                    .is_some_and(|s| s.state == StepState::SetAside)
                {
                    // A missing closure event can reopen blockers without moving the cut.
                    // Keep the waiver after the check passes, without the old open issues.
                    let mut missing = held.run.missing.clone();
                    missing.retain(|m| !m.starts_with(OPEN_BLOCKER_PREFIX));
                    add_missing(&mut missing, format!("Step previously set aside: {reopen}"));
                    held.value["missing"] = json!(missing);
                }
                set_step(
                    &mut held.value,
                    reopen,
                    json!({ "state": "open", "at": at }),
                );
                self.save(held).await?;
                self.flush_withdraw(&held.run).await?;
                tracing::info!(repo = %r.repo, step = reopen, %reason, "recheck reopened step");
                Ok(Decided::Reopened)
            }
            Recheck::Ready {
                proofs,
                known_bugs,
                missing,
            } => {
                let approval = figures.approval(&r.repo);
                let overridden = is_overridden(&held.run);
                let needs_yes = overridden || approval == Approval::Owner;
                let has_yes = valid_yes(&held.run);
                let at = utc_stamp(self.now());
                if !needs_yes {
                    let changed = apply_rechecked(held, &proofs, &missing, overridden, &at);
                    if held.run.state == State::Publishing
                        && held.run.approval == Some(Approval::None)
                        && held.run.done(RECHECK)
                        && !changed
                    {
                        return Ok(Decided::Done);
                    }
                    let reason = "the repository's approval setting is now none";
                    if held.run.answer.is_none() && withdraw_in_doc(&mut held.value, &at, reason) {
                        remove_step(&mut held.value, QUESTION);
                    }
                    held.value["state"] = json!("publishing");
                    held.value["approval"] = json!(Approval::None.word());
                    let done = json!({ "state": "done", "at": at });
                    set_step(&mut held.value, RECHECK, done);
                    self.save(held).await?;
                    self.flush_withdraw(&held.run).await?;
                    tracing::info!(
                        repo = %r.repo,
                        version = ?held.run.version,
                        approval = "none",
                        "recheck passed; publishing without a question"
                    );
                    return Ok(Decided::Done);
                }

                let body = question_body(r, &held.run, &proofs, known_bugs, &missing)?;
                let card_changed = self.card_changed(&held.run, &body).await?;

                if has_yes && !card_changed {
                    let changed = apply_rechecked(held, &proofs, &missing, overridden, &at);
                    if held.run.state == State::Publishing
                        && held.run.approval == Some(approval)
                        && held.run.done(RECHECK)
                        && !changed
                    {
                        return Ok(Decided::Done);
                    }
                    held.value["state"] = json!("publishing");
                    held.value["approval"] = json!(approval.word());
                    let done = json!({ "state": "done", "at": at });
                    set_step(&mut held.value, RECHECK, done);
                    self.save(held).await?;
                    tracing::info!(
                        repo = %r.repo,
                        version = ?held.run.version,
                        approval = approval.word(),
                        "recheck passed after the owner's yes"
                    );
                    return Ok(Decided::Done);
                }

                if held.run.state == State::Asked
                    && held
                        .run
                        .question
                        .as_ref()
                        .is_some_and(|q| q.withdrawn.is_none())
                    && !card_changed
                {
                    let mut changed = apply_rechecked(held, &proofs, &missing, overridden, &at);
                    if held.run.step(RECHECK).is_some() {
                        remove_step(&mut held.value, RECHECK);
                        changed = true;
                    }
                    if changed {
                        self.save(held).await?;
                    }
                    self.ensure_asked(&held.run, body).await?;
                    return Ok(Decided::Done);
                }

                if card_changed
                    && held.run.answer.is_none()
                    && withdraw_in_doc(&mut held.value, &at, "what the question shows has changed")
                {
                    remove_step(&mut held.value, QUESTION);
                    self.save(held).await?;
                }
                self.flush_withdraw(&held.run).await?;
                let version = held.run.version.clone().context("the run has no version")?;
                let commit = held.run.commit.clone().context("the run has no cut")?;
                let previous = held.run.question.as_ref().map(|q| q.id.as_str());
                let qid = new_question_id(self.now(), &r.repo, &version, &commit, previous);
                apply_rechecked(held, &proofs, &missing, overridden, &at);
                held.value["state"] = json!("asked");
                if let Some(obj) = held.value.as_object_mut() {
                    obj.remove("approval");
                    obj.remove("answer");
                }
                remove_step(&mut held.value, RECHECK);
                remove_step(&mut held.value, "tag");
                held.value["question"] = json!({
                    "id": qid,
                    "version": version,
                    "commit": commit,
                    "stored_at": at,
                });
                let open = json!({ "state": "open", "at": at });
                set_step(&mut held.value, QUESTION, open);
                self.save(held).await?;
                self.ensure_asked(&held.run, body).await?;
                tracing::info!(repo = %r.repo, %qid, "asked the owner");
                Ok(Decided::Done)
            }
        }
    }

    /// Whether the open question shows something else than `body` would.
    async fn card_changed(&self, run: &Run, body: &Value) -> Result<bool> {
        let w = waits::of(self.hub.as_ref(), run).await?;
        let current_qid = run.question.as_ref().map(|q| q.id.as_str());
        // Compare against the saved body even when `sent` is false (publication may have
        // succeeded before the post-publish `waits` write was cut off).
        let saved_body = w
            .waits
            .question
            .as_ref()
            .filter(|a| Some(a.id.as_str()) == current_qid)
            .and_then(|a| a.body.as_ref());
        Ok(saved_body.is_some_and(|prev| prev != body))
    }

    /// Whether what let the run out still holds, by a recheck that passed over the tag.
    async fn stands(
        &self,
        r: &Entry,
        run: &Run,
        figures: &Figures,
        checked: Recheck,
    ) -> Result<bool> {
        let Recheck::Ready {
            proofs,
            known_bugs,
            missing,
        } = checked
        else {
            return Ok(false);
        };
        if !is_overridden(run) && figures.approval(&r.repo) == Approval::None {
            return Ok(true);
        }
        let body = question_body(r, run, &proofs, known_bugs, &missing)?;
        Ok(valid_yes(run) && !self.card_changed(run, &body).await?)
    }

    /// Go on from a tag that is there. Without `stands` nothing lets the run change GitHub any
    /// more: neither a yes nor `approval` stays on its record, and it only reads.
    async fn adopt(&self, held: &mut Held, stands: bool) -> Result<Decided> {
        let at = utc_stamp(self.now());
        let mut tag = json!({ "state": "done", "at": at });
        // One that the unit had begun and that lets it write no more counts as found too: the
        // contract knows a run without a yes and without `approval` by that alone.
        if held.run.step(TAG).is_none() || !stands {
            tag["found"] = json!(true);
            if withdraw_in_doc(&mut held.value, &at, "the tag is on GitHub already") {
                remove_step(&mut held.value, QUESTION);
            }
        }
        if !stands && let Some(doc) = held.value.as_object_mut() {
            doc.remove("approval");
            if doc.remove("answer").is_some() {
                doc.remove("question");
            }
        }
        restore_reviews(held, &at);
        if !held.run.done(RECHECK) || !stands {
            remove_step(&mut held.value, RECHECK);
        }
        held.value["state"] = json!("publishing");
        set_step(&mut held.value, TAG, tag);
        self.save(held).await?;
        self.flush_withdraw(&held.run).await?;
        let (repo, version) = (&held.run.repo, &held.run.version);
        tracing::info!(%repo, ?version, stands, "the tag is there");
        Ok(Decided::Done)
    }

    /// `found`: the tag is there, so all else is looked at.
    async fn recheck(
        &self,
        r: &Entry,
        run: &Run,
        figures: &Figures,
        found: bool,
        step: &mut &'static str,
    ) -> Result<Recheck> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        self.hold(r, run).await?;
        let Some(cut) = run.commit.as_deref() else {
            return Ok(Recheck::Wrong("the run has no cut".into()));
        };
        let Some(version) = run.version.as_deref() else {
            return Ok(Recheck::Wrong("the run has no version".into()));
        };
        let seen = self.forge.look(repo).await;
        let seen = seen.context("the forge cannot be read")?;
        let main = self.forge.line(repo, &seen.main).await?;
        let Some(cut_at) = main.iter().position(|l| l.commit == cut) else {
            return Ok(Recheck::Wrong("the cut is not on the forge's main".into()));
        };
        let public = self.github.tags(repo).await;
        let public = public.context("GitHub's tags cannot be read")?;
        let tag_name = public
            .iter()
            .find(|tag| r.how.version_of(tag) == Some(version));
        ensure!(
            !found || tag_name.is_some(),
            "GitHub showed the tag of {version}, and does not any more"
        );
        if let Some(tag_name) = tag_name {
            let tagged = self
                .github
                .tagged(repo, tag_name)
                .await
                .context("the tag on GitHub cannot be read")?;
            let at = &tagged.commit;
            if at != cut {
                let why = format!(
                    "the version {version} is no longer free: the tag {tag_name} on GitHub is at \
                     {at}, not at the cut {cut}"
                );
                // The next look stops at it.
                ensure!(!found, why);
                return Ok(Recheck::Wrong(why));
            }
            if !found {
                return Ok(Recheck::Found);
            }
        }
        let taken = seen
            .tags
            .iter()
            .any(|tag| r.how.version_of(tag) == Some(version))
            || run.abandoned.iter().any(|a| a.version == version);
        if taken {
            return Ok(Recheck::Wrong(format!(
                "the version {version} is no longer free"
            )));
        }

        let check_step = |name: &str| run.step(name).map(|s| s.state) != Some(StepState::SetAside);

        let mut unreviewed_missing = Vec::new();
        if check_step("reviews") {
            *step = "reviews";
            let rows = self.rows(repo).await?;
            let revoked = self.rules.now().map_or(Revoked::Unknown, Revoked::Rows);
            for change in &run.changes {
                let Some(landing) = main.iter().find(|l| l.commit == change.commit) else {
                    *step = RECHECK;
                    return Ok(Recheck::Wrong(
                        "a landing is not on the forge's main".into(),
                    ));
                };
                let of = reviews::review(&rows, change.pr, landing, &revoked).await?;
                if of.review == Review::Clean {
                    continue;
                }
                if let (Review::Findings(_, at), Some(issue)) = (&of.review, of.issue)
                    && reviews::mended(&rows, &run.changes, issue, *at).await?
                {
                    continue;
                }
                *step = RECHECK;
                return Ok(Recheck::Reopen {
                    step: "reviews",
                    reason: "a landing no longer has a clean review".into(),
                });
            }
            *step = RECHECK;
        } else {
            // Keep `*step = RECHECK` when `reviews` is waived so a transient landing-row read
            // failure never overwrites `reviews = set_aside` with `open`.
            let rows = self.rows(repo).await?;
            let revoked = self.rules.now().map_or(Revoked::Unknown, Revoked::Rows);
            for change in &run.changes {
                let Some(landing) = main.iter().find(|l| l.commit == change.commit) else {
                    return Ok(Recheck::Wrong(
                        "a landing is not on the forge's main".into(),
                    ));
                };
                let of = reviews::review(&rows, change.pr, landing, &revoked).await?;
                if of.review == Review::Clean {
                    continue;
                }
                if let (Review::Findings(_, at), Some(issue)) = (&of.review, of.issue)
                    && reviews::mended(&rows, &run.changes, issue, *at).await?
                {
                    continue;
                }
                let item = match change.pr {
                    Some(pr) => {
                        format!("{UNREVIEWED_PREFIX}{repo}#{pr} ({})", short(&change.commit))
                    }
                    None => format!(
                        "{UNREVIEWED_PREFIX}{} (no pull request)",
                        short(&change.commit)
                    ),
                };
                unreviewed_missing.push(item);
            }
        }

        let mut proof_waiver_missing = Vec::new();
        let proofs = if check_step("proof") {
            let Some(gate) = figures.gate(r) else {
                return Ok(Recheck::Reopen {
                    step: "proof",
                    reason: format!("`gate.{repo}` of [release.prepare] is not set"),
                });
            };
            let wanted = proof::wanted(r, gate);
            let needs_status = wanted.iter().any(|p| p.status.is_some());
            if needs_status && figures.status_by.is_empty() {
                return Ok(Recheck::Reopen {
                    step: "proof",
                    reason: "`status_by` of [release.prepare] is not set".into(),
                });
            }
            let statuses = match needs_status {
                false => Vec::new(),
                true => match ask::statuses(hub, repo, cut, figures.ask_wait).await {
                    Ok(statuses) => statuses,
                    Err(e) => {
                        let Refused(why) = e.downcast()?;
                        return Ok(Recheck::Reopen {
                            step: "proof",
                            reason: format!(
                                "the commit statuses of the cut are not known: {}",
                                line(&why)
                            ),
                        });
                    }
                },
            };
            let mut checked = Vec::with_capacity(wanted.len());
            for row in wanted {
                let same = |p: &&Proof| p.same_source(&row);
                let Some(existing) = run.proofs.iter().find(same) else {
                    return Ok(Recheck::Reopen {
                        step: "proof",
                        reason: format!("the proof on {} is missing", row.platform),
                    });
                };
                let mut current = existing.clone();
                if current.status.is_none() {
                    let judged = proof::judge(hub, &self.records, repo, cut, &mut current).await?;
                    if current.state != ProofState::Passed {
                        let why = match judged {
                            proof::Judged::AskAnew(why) | proof::Judged::Is(why) => {
                                format!(
                                    "the proof on {} is no longer in force: {}",
                                    current.platform,
                                    line(&why)
                                )
                            }
                            proof::Judged::NotAsked => {
                                format!("the proof on {} is missing", current.platform)
                            }
                        };
                        return Ok(Recheck::Reopen {
                            step: "proof",
                            reason: why,
                        });
                    }
                    if current.build != existing.build || current.run != existing.run {
                        return Ok(Recheck::Reopen {
                            step: "proof",
                            reason: format!("the proof on {} was replaced", current.platform),
                        });
                    }
                } else {
                    let why = proof::by_status(&mut current, &statuses, &figures.status_by, false);
                    if current.state != ProofState::Passed {
                        return Ok(Recheck::Reopen {
                            step: "proof",
                            reason: format!(
                                "the proof on {} is no longer in force: {}",
                                current.platform,
                                line(&why)
                            ),
                        });
                    }
                }
                checked.push(current);
            }
            checked
        } else {
            let mut rows = match figures.gate(r) {
                Some(gate) => {
                    let wanted = proof::wanted(r, gate);
                    let mut required = Vec::with_capacity(wanted.len());
                    for mut row in wanted {
                        let same = |p: &&Proof| p.same_source(&row);
                        if let Some(existing) = run.proofs.iter().find(same) {
                            row = existing.clone();
                        } else {
                            row.state = ProofState::NotRun;
                        }
                        required.push(row);
                    }
                    required
                }
                None => {
                    proof_waiver_missing
                        .push(format!("`gate.{repo}` of [release.prepare] is not set."));
                    run.proofs.clone()
                }
            };
            // Rejudge every waived row with evidence (status or build) on each look so a
            // transient status refusal, a replaced build/run, or a recovered status failure
            // updates the card and regenerates `missing` cleanly.
            let needs_status = rows.iter().any(|p| p.status.is_some());
            let statuses = if !needs_status {
                None
            } else if figures.status_by.is_empty() {
                proof_waiver_missing.push(UNSET_STATUS_BY.into());
                None
            } else {
                match ask::statuses(hub, repo, cut, figures.ask_wait).await {
                    Ok(found) => Some(found),
                    Err(e) => {
                        let Refused(why) = e.downcast()?;
                        proof_waiver_missing
                            .push(format!("{UNREAD_STATUSES_PREFIX}{}", line(&why)));
                        None
                    }
                }
            };
            for row in &mut rows {
                if row.status.is_none() {
                    if row.build.is_some() {
                        let _ = proof::judge(hub, &self.records, repo, cut, row).await?;
                    }
                } else if let Some(statuses) = &statuses {
                    let _ = proof::by_status(row, statuses, &figures.status_by, true);
                } else {
                    row.state = ProofState::NotRun;
                }
            }
            rows
        };

        for gh_step in on_github(r) {
            if *gh_step == SYNC {
                let synced = run.step(SYNC).is_some_and(|s| s.state == StepState::Done);
                let on_main = self
                    .github
                    .on_main(repo, cut)
                    .await
                    .context("GitHub's main cannot be read")?;
                if !synced || !on_main {
                    return Ok(Recheck::Reopen {
                        step: SYNC,
                        reason: "the cut is not on GitHub's main".into(),
                    });
                }
            } else if !run.done(gh_step) {
                return Ok(Recheck::Reopen {
                    step: gh_step,
                    reason: format!("the step {gh_step} is not done"),
                });
            }
        }

        let overridden = is_overridden(run);
        let mut missing: Vec<String> = run
            .missing
            .iter()
            .filter(|m| {
                !matches!(
                    m.as_str(),
                    "proof"
                        | "reviews"
                        | "blockers"
                        | "rehearsal"
                        | "Checks were set aside by override."
                ) && m.as_str() != UNREAD_BUGS
                    && m.as_str() != UNREAD_BLOCKERS
                    && m.as_str() != WAIVED_BLOCKERS
                    && m.as_str() != UNSET_STATUS_BY
                    && !m.starts_with(ASIDE_PREFIX)
                    && !m.starts_with(REHEARSAL_PREFIX)
                    && !m.starts_with(OPEN_BLOCKER_PREFIX)
                    && !m.starts_with(UNREVIEWED_PREFIX)
                    && !m.starts_with(UNREAD_STATUSES_PREFIX)
                    && !(m.starts_with(UNSET_GATE_PREFIX) && m.ends_with(UNSET_GATE_SUFFIX))
                    && !is_proof_line(m)
            })
            .cloned()
            .collect();

        if overridden {
            if !check_step("proof") {
                if proof_waiver_missing.is_empty()
                    && proofs.iter().all(|p| p.state == ProofState::Passed)
                {
                    add_missing(&mut missing, "Proofs were set aside by override.".into());
                }
                for note in proof_waiver_missing {
                    add_missing(&mut missing, note);
                }
                for p in &proofs {
                    if p.state != ProofState::Passed
                        && !missing.iter().any(|m| m.contains(&p.platform))
                    {
                        add_missing(
                            &mut missing,
                            format!(
                                "The proof on {} is {}.",
                                p.platform,
                                proof_state_word(p.state)
                            ),
                        );
                    }
                }
            }
            if !check_step("reviews") {
                for item in unreviewed_missing {
                    add_missing(&mut missing, item);
                }
                if !missing.iter().any(|m| m.to_lowercase().contains("review")) {
                    add_missing(&mut missing, "Reviews were set aside by override.".into());
                }
            }
            if r.rehearsal == Rehearsal::Branch && !check_step("rehearsal") {
                let w = waits::of(hub, run).await?;
                let rehearsal = w.waits.rehearsal.filter(|of| of.cut == cut);
                for name in r.how.workflows() {
                    let passed = rehearsal.as_ref().is_some_and(|of| {
                        of.flows
                            .iter()
                            .any(|f| f.workflow == name && f.state == waits::Stage::Passed)
                    });
                    if !passed {
                        add_missing(&mut missing, format!("{REHEARSAL_PREFIX}{}", line(name)));
                    }
                }
            }
        }

        let known_bugs = if check_step("blockers") {
            if self.has_blocker_cause(run).await? {
                return Ok(Recheck::Reopen {
                    step: "blockers",
                    reason: "a blocker appeared after the proofs".into(),
                });
            }
            let mut history = waits::issues_of(hub, repo).await?;
            let mut notes = Vec::new();
            let blockers = self.blockers(repo, figures, &mut notes).await?;
            let Some(open) = blockers else {
                return Ok(Recheck::Reopen {
                    step: "blockers",
                    reason: "the open blockers could not be read".into(),
                });
            };
            if !open.blocker_label.is_empty()
                || !open.bug_label.is_empty()
                || !open.p1_title.is_empty()
                || !open.other.is_empty()
            {
                remember_blockers(&mut history.history, &open);
                history.save(hub).await?;
            }
            if !open.other.is_empty() {
                let mut w = waits::of(hub, run).await?;
                let mut removed = false;
                for number in &open.other {
                    removed |= w.waits.unverified_blockers.remove(number);
                }
                if removed {
                    w.save(hub).await?;
                }
            }
            if let Some((number, title)) = open.holding.iter().next() {
                return Ok(Recheck::Reopen {
                    step: "blockers",
                    reason: format!(
                        "an open issue blocks the release: {repo}#{number} ({})",
                        line(title)
                    ),
                });
            }
            Some(Vec::new())
        } else {
            let mut open_holding = BTreeSet::new();
            let mut open_other = BTreeSet::new();
            let mut history = waits::issues_of(hub, repo).await?;
            let mut blockers_readable = true;
            match ask::open_issues(hub, repo, BLOCKER, figures.ask_wait).await {
                Ok(mut issues) => {
                    issues.sort_by_key(|i| i.issue);
                    for i in issues {
                        history.history.blockers.insert(i.issue);
                        open_holding.insert(i.issue);
                        add_missing(
                            &mut missing,
                            format!(
                                "{OPEN_BLOCKER_PREFIX}{repo}#{} ({})",
                                i.issue,
                                line(&i.title)
                            ),
                        );
                    }
                }
                Err(e) => {
                    let Refused(_) = e.downcast()?;
                    blockers_readable = false;
                    add_missing(&mut missing, UNREAD_BLOCKERS.into());
                }
            }
            let mut bugs_readable = true;
            let known_bugs = match ask::open_issues(hub, repo, BUG, figures.ask_wait).await {
                Ok(mut issues) => {
                    issues.sort_by_key(|i| i.issue);
                    let mut bugs = Vec::new();
                    for i in issues {
                        history.history.bugs.insert(i.issue);
                        if is_p1(&i.title) {
                            history.history.p1.insert(i.issue);
                            open_holding.insert(i.issue);
                            bugs.push(Bug {
                                repo: repo.to_owned(),
                                issue: i.issue,
                                title: line(&i.title),
                            });
                        } else {
                            history.history.p1.remove(&i.issue);
                            open_other.insert(i.issue);
                        }
                    }
                    Some(bugs)
                }
                Err(e) => {
                    let Refused(_) = e.downcast()?;
                    bugs_readable = false;
                    add_missing(&mut missing, UNREAD_BUGS.into());
                    None
                }
            };
            history.save(hub).await?;
            open_other.retain(|number| !open_holding.contains(number));

            // Point A of hgl-ai#4524 holds until the tag even under a `blockers` waiver: a
            // blocker closed by hand after a newer landing moves the cut to present `main`.
            let after = &main[cut_at + 1..];
            let newest = main.last().map(|l| l.commit.clone());
            let mut w = waits::of(hub, run).await?;
            let both_readable = blockers_readable && bugs_readable;
            let rows = self.rows(repo).await?;
            let mut move_cut = false;
            let mut kept = Vec::with_capacity(w.waits.causes.len());
            for mut cause in std::mem::take(&mut w.waits.causes) {
                if cause.step != "blockers" {
                    kept.push(cause);
                    continue;
                }
                let still_open = cause.issue.is_some_and(|n| open_holding.contains(&n));
                if still_open {
                    cause.ended = None;
                    (cause.open_at, cause.reopened) = (newest.clone(), false);
                    kept.push(cause);
                    continue;
                }
                if both_readable && cause.ended.is_none() {
                    let unlabelled = cause.issue.is_some_and(|n| open_other.contains(&n));
                    let how = if unlabelled {
                        How::Unlabelled
                    } else {
                        How::Gone
                    };
                    cause.ended = Some(Ended {
                        at: utc_stamp(self.now()),
                        how,
                    });
                }
                if let (Some(ended), Some(issue)) = (&cause.ended, cause.issue) {
                    match self
                        .closer(&rows, after, issue, ended, &cause, figures)
                        .await?
                    {
                        Closer::At(_) | Closer::Until(_) => {
                            move_cut = true;
                            kept.push(cause);
                        }
                        Closer::Nothing => {}
                    }
                } else {
                    kept.push(cause);
                }
            }
            for num in &open_holding {
                if !kept
                    .iter()
                    .any(|c| c.step == "blockers" && c.issue == Some(*num))
                {
                    kept.push(Cause {
                        key: format!("issue:{num}"),
                        step: "blockers".into(),
                        what: format!("issue {repo}#{num} blocks the release"),
                        stands: None,
                        issue: Some(*num),
                        asked: None,
                        ended: None,
                        open_at: newest.clone(),
                        reopened: false,
                        never: false,
                    });
                }
            }
            for number in &open_holding {
                w.waits.unverified_blockers.remove(number);
            }
            if both_readable {
                for number in &open_other {
                    w.waits.unverified_blockers.remove(number);
                }
            }
            // Include event-recorded unended blockers not yet returned by a refused list so
            // a new `release-blocker` arriving during a list refusal still invalidates the card.
            let mut event_only: Vec<u64> = kept
                .iter()
                .filter(|c| c.step == "blockers" && c.ended.is_none())
                .filter_map(|c| c.issue)
                .filter(|n| !open_holding.contains(n))
                .collect();
            event_only.sort_unstable();
            event_only.dedup();
            for num in event_only {
                add_missing(
                    &mut missing,
                    format!("{OPEN_BLOCKER_PREFIX}{repo}#{num} (reported by forge event)"),
                );
            }
            if !kept.is_empty() {
                w.waits.take_up(cut, &utc_stamp(self.now()));
            }
            w.waits.causes = kept;
            w.save(hub).await?;
            if move_cut {
                return Ok(Recheck::Reopen {
                    step: "blockers",
                    reason: "a blocker was closed by hand after a newer landing".into(),
                });
            }
            // A closed blocker can leave the waiver as the only reason to ask.
            if missing.is_empty() {
                missing.push(WAIVED_BLOCKERS.into());
            }
            known_bugs
        };

        // Even when the evidence recovered, the override still requires the owner's yes.
        if overridden && missing.is_empty() {
            for step in &run.steps {
                if step.state == StepState::SetAside && !step.name.starts_with("check-") {
                    missing.push(format!("{ASIDE_PREFIX}{}", step.name));
                }
            }
            // Older runs can lack the step history. Never restore obsolete evidence.
            if missing.is_empty() {
                missing.push("Checks were set aside by override.".into());
            }
        }
        Ok(Recheck::Ready {
            proofs,
            known_bugs,
            missing,
        })
    }

    /// Take the owner's answer to a release's question (`evt.owner.answer`).
    ///
    /// A `yes` counts only for the question's stored version and commit, only from the owner's
    /// page in a session opened by passkey (`session` present, not `relayed`), and only from
    /// `owner`. Any other `yes` (relayed, Slack, wrong commit, withdrawn) is ignored and
    /// publishes nothing.
    pub async fn answer(&self, msg: &Message) -> Result<()> {
        let (env, body) = (&msg.env, &msg.body);
        if env.sender != "owner" {
            tracing::warn!(
                id = %env.id,
                sender = %env.sender,
                "an answer from another unit is ignored"
            );
            return Ok(());
        }
        let Some(thread) = body["id"].as_str() else {
            return Ok(());
        };
        let about_repo = env.about.as_ref().and_then(|a| a.repo.as_deref());
        let repos: Vec<String> = match about_repo {
            Some(repo) if self.list.release(repo).is_some() => vec![repo.to_owned()],
            Some(_) => return Ok(()),
            None => self.list.releases.iter().map(|r| r.repo.clone()).collect(),
        };
        let hub = self.hub.as_ref();
        // Most answers are to no question of a release, and end no look.
        let waits = |run: &Run| {
            run.state == State::Asked
                && run.answer.is_none()
                && matches!(&run.question, Some(q) if q.id == thread && q.withdrawn.is_none())
        };
        for repo in repos {
            let doc = run::of(hub, &repo).await?;
            if !doc.is_some_and(|doc| doc.run.as_ref().is_ok_and(waits)) {
                continue;
            }
            let _turn = self.take(&repo).await;
            let Some(doc) = run::of(hub, &repo).await? else {
                continue;
            };
            let Ok(run) = doc.run else { continue };
            // By now.
            let Some(q) = run.question.as_ref().filter(|_| waits(&run)) else {
                continue;
            };
            if run.version.as_deref() != Some(q.version.as_str())
                || run.commit.as_deref() != Some(q.commit.as_str())
            {
                tracing::warn!(
                    %repo,
                    id = %env.id,
                    thread,
                    "an answer to a question for another version or commit is ignored"
                );
                return Ok(());
            }
            let choice = body["choice"].as_str().unwrap_or_default();
            let option = body["option"].as_str();
            let relayed = body["relayed"] == json!(true);
            let session = body["session"].as_str().filter(|s| !s.is_empty());
            let mut held = Held {
                value: doc.value,
                revision: doc.revision,
                run,
            };
            let now = utc_stamp(self.now());
            let at = utc_stamp(env.time);
            match (choice, option) {
                ("option", Some("yes")) => {
                    if relayed {
                        tracing::warn!(%repo, id = %env.id, thread, "a relayed yes is ignored");
                        return Ok(());
                    }
                    if session.is_none() {
                        tracing::warn!(
                            %repo,
                            id = %env.id,
                            thread,
                            "a yes without a passkey session is ignored"
                        );
                        return Ok(());
                    }
                    held.value["answer"] = json!({ "id": env.id, "choice": "yes", "at": at });
                    let done = json!({ "state": "done", "at": now });
                    set_step(&mut held.value, QUESTION, done);
                    self.save(&mut held).await?;
                    tracing::info!(%repo, id = %env.id, thread, "the owner said yes");
                    self.wake();
                    return Ok(());
                }
                ("option", Some("not_now")) | ("reject", _) => {
                    held.value["state"] = json!("declined");
                    held.value["ended_at"] = json!(now);
                    held.value["answer"] = json!({ "id": env.id, "choice": "not_now", "at": at });
                    let done = json!({ "state": "done", "at": now });
                    set_step(&mut held.value, QUESTION, done);
                    self.save(&mut held).await?;
                    tracing::info!(%repo, id = %env.id, thread, "the owner declined the release");
                    self.wake();
                    return Ok(());
                }
                _ => {
                    tracing::warn!(
                        %repo,
                        id = %env.id,
                        thread,
                        choice,
                        "an answer that is neither yes nor not_now is ignored"
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

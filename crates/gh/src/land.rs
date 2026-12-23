//! `gh land REPO PR HEAD`: one landing at a time per repository, on any host (the landing
//! lock, a hub lease: [`crate::lock`]). Delegated attempts return the first gate deferral.
//! Direct attempts retry while they wait for checks, a review or an update. After the merge, still
//! under the lock: `landed.log` and `main` (docs/protocol.md §8), the `landed` notes (to the
//! author's seat and to `all`; the bridges remove the task's worktrees on them), one GitHub
//! comment for the note (PROTO-1). Then, without it, the wrapper's pins when the repository
//! is one they follow (ROLE-12).
//!
//! Each step is recorded on the hub as it is done ([`crate::progress`]): a retry that finds
//! the pull request merged finishes the steps an earlier attempt left, rather than report
//! success with them undone.

pub mod check;
pub mod citations;
pub(crate) mod history;
pub mod owner;
pub mod queue;
pub mod service;

use std::time::{Duration, Instant};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind as NoteKind, Note, Seat, utc_now_stamp};

use crate::bot::{Comment, by_note_authors, ready_signers};
use crate::exec::{self, Gh};
use crate::forge::{self, Forge};
use crate::gate::{self, Kind, LandedMerge, Opts, Outcome};
use crate::guard::{Checked, Guard};
use crate::intent::{self, Lander};
use crate::landing::{self, Found, Verdict};
use crate::lock::{LandLock, holder};
use crate::progress::{self, Progress};
use crate::table::{self, TableWord};
use crate::{
    Error, Result, Settings, pins, precheck, repo_config, review_record, short, state, store,
};

#[derive(Debug, Clone)]
pub struct LandOpts {
    pub gate: Opts,
    /// Override the registered PR task for landed notes and their comment.
    pub closes: Option<u64>,
    /// What `main` gained, for the note and the pin pull request; else the title.
    pub what: Option<String>,
    /// Author seats to tell; else found from the trees, the branch and the `Ready` comment.
    pub seats: Vec<Seat>,
    pub timeout: Duration,
    pub interval: Duration,
    pub lock_wait: Duration,
    /// Post the `landed` note's GitHub comment.
    pub comment: bool,
    /// Send `landed` notes.
    pub notify: bool,
    /// Raise the wrapper's pins after a merge in a repository they follow.
    pub sync_pins: bool,
    /// Extra lines for a pin commit and pull request (attribution).
    pub trailer: Option<String>,
    pub footer: Option<String>,
    /// Ask builders for the local build verdicts the gate lacks (BUILD-15); `None`: only
    /// read them.
    pub builds: Option<std::sync::Arc<gate::GateBuilds>>,
}

impl Default for LandOpts {
    fn default() -> Self {
        LandOpts {
            gate: Opts::default(),
            closes: None,
            what: None,
            seats: Vec::new(),
            timeout: Duration::from_secs(50 * 60),
            interval: Duration::from_secs(240),
            lock_wait: Duration::from_secs(2 * 3600),
            comment: true,
            notify: true,
            sync_pins: true,
            trailer: None,
            footer: None,
            builds: None,
        }
    }
}

impl LandOpts {
    /// A delegated attempt reports the first deferral. Its process deadline still
    /// bounds active work and cleanup, independently of gate retries.
    fn retry_deadline(&self) -> Instant {
        let now = Instant::now();
        if self.gate.pinned_main.is_some() {
            now
        } else {
            now + self.timeout
        }
    }
}

/// What a landing did.
#[derive(Debug, Clone)]
pub struct Landing {
    pub outcome: Outcome,
    /// One line for each thing done (or, in a dry run, to be done) after the merge.
    pub after: Vec<String>,
}

/// A single terminal-safe diagnostic. Redact before truncation to avoid printing a
/// prefix of a credential at the boundary.
pub fn status_line(text: &str) -> String {
    crate::precheck::redact(text)
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(512)
        .collect()
}

/// Report a slow delegated read once, while continuing the original future.
pub(crate) fn report_wait<F: Future>(
    work: F,
    delegated: bool,
    stage: impl std::fmt::Debug,
) -> impl Future<Output = F::Output> {
    // Keep the fenced gate future off the caller's stack, including while it
    // races the status timer.
    let mut work = Box::pin(work);
    async move {
        if delegated {
            tokio::select! {
                result = &mut work => return result,
                _ = tokio::time::sleep(Duration::from_secs(2)) => eprintln!("landing helper waiting for {stage:?}"),
            }
        }
        work.await
    }
}

/// Consult the shared table for failed hosted checks before running the gate.
async fn wait_for_table(
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    opts: &gate::Opts,
    require_hosted_checks: bool,
    deadline: Instant,
) -> Result<Option<Outcome>> {
    let mut shown = String::new();
    loop {
        let text = bus.state_get(state::KEY_PRS).await?.map(|e| e.value);
        match table::table_word(
            text.as_deref(),
            repo,
            number,
            head,
            require_hosted_checks,
            chrono::Utc::now(),
        ) {
            TableWord::Ask(_) => return Ok(None),
            TableWord::NotYet(why) if opts.pinned_main.is_some() => {
                return Ok(Some(Outcome::new(
                    Kind::Wait,
                    format!("{repo} #{number}: the table reports {why} WAIT"),
                    true,
                    head,
                )));
            }
            TableWord::NotYet(why) => {
                if Instant::now() + TABLE_POLL >= deadline {
                    return Ok(None);
                }
                if why != shown {
                    eprintln!("{repo} #{number}: the table says not yet ({why}); waiting");
                    shown = why;
                }
                tokio::time::sleep(TABLE_POLL).await;
            }
        }
    }
}

/// How often the shared table is read while it says not yet (it costs no GitHub call).
const TABLE_POLL: Duration = Duration::from_secs(60);

/// Wait while `HGL_STATE/hold` holds (ROLE-19), but not past `deadline`: `Some(value)`
/// when the hold is still active at the deadline.
async fn wait_for_hold(bus: &Bus, deadline: Instant) -> Result<Option<String>> {
    loop {
        let Some(until) = crate::guard::hold_now(bus).await? else {
            return Ok(None);
        };
        if Instant::now() >= deadline {
            return Ok(Some(until));
        }
        eprintln!("hold until {}: waiting", status_line(&until));
        tokio::time::sleep(
            Duration::from_secs(60).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

/// The gate until it is decided: merged, or refused in a way waiting does not change, or
/// the time is up. A pull request merged by an earlier attempt whose steps after the merge
/// are not all done has them finished instead (its record, [`crate::progress`]).
pub async fn land<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
) -> Result<Landing> {
    hgl_ai_proto::check_head(head)?;
    let repo = &s.repo_name(crate::tier::landing_repo(repo)?);
    let who = holder(s, &format!("land {repo}#{number}"));
    let lock = LandLock::acquire(bus, repo, &who, o.lock_wait).await?;
    land_acquired(gh, s, bus, repo, number, head, o, lock, None).await
}

/// The caller that selected a front revalidates it under the landing lock
/// on every open-PR attempt, after reconciliation and before the gate.
pub(crate) trait FrontCheck: Sync {
    /// A service ask still owns its recovery notice after withdrawal.
    fn service_dispatch(&self) -> Option<(&str, &std::sync::OnceLock<String>)> {
        None
    }

    fn current<'a>(
        &'a self,
        lock: &'a LandLock,
        pr: &'a gate::Pr,
        main: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<bool>>;
}

/// Complete gh land with the lock under which the target was selected.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn land_acquired<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: LandLock,
    front: Option<&dyn FrontCheck>,
) -> Result<Landing> {
    let held = land_locked(gh, s, bus, repo, number, head, o, &lock, front).await;
    // Row 15 under this lock: the record goes when it says it may (a pin source's owes its
    // pins until they are raised).
    let mut kept = None;
    let held = match held {
        Ok((l, what)) if l.outcome.is_landed() => {
            match drop_record(bus, repo, number, l.outcome, l.after, &lock).await {
                Ok((l, why)) => {
                    kept = why;
                    Ok((l, what))
                }
                Err(e) => Err(e),
            }
        }
        other => other,
    };
    let pinned = o.sync_pins && s.pin_sources().contains(&repo);
    // A delegated land can drain its final pin purge on exit. The train
    // must wait for that purge before reacquiring the lock to advance.
    let final_source = (lock.tracked() && front.is_none()).then_some(repo);
    // Pin sync and train advancement can reacquire this lock. Wait before
    // continuing those operations, but let the helper drain the final release.
    if held.as_ref().is_ok_and(|(l, _)| l.outcome.is_landed())
        && (pinned || front.is_some() || o.gate.tool_made)
    {
        lock.release().await;
    } else {
        lock.release_on_exit().await;
    }
    let (Landing { outcome, mut after }, what) = held?;
    let approved = outcome.approved();
    // What is said of the record is said when this returns, after the pins (r5's finding
    // 16 on #257).
    let kept_line =
        |why: &str| format!("its record {} is kept: {why}", progress::key(repo, number));
    if !pinned && let Some(why) = &kept {
        after.push(kept_line(why));
    }
    if outcome.kind() == Kind::Partial && pinned {
        after.push(format!(
            "the {} pins are not raised: the same command raises them once the landing is finished",
            s.wrapper
        ));
    }
    if !outcome.is_landed() || !pinned {
        return Ok(Landing { outcome, after });
    }
    let merge = outcome.merge_commit();
    let po = pins::PinOpts {
        what: format!("{what} ({}#{number})", s.full(repo)),
        trailer: o.trailer.clone(),
        footer: o.footer.clone(),
        ..pins::PinOpts::default()
    };
    // Boxed: a pin pull request is landed by `land` itself. The sync, once the pins are
    // current or landed, marks `PINS` on the evidence and retires the records that owe them
    // ([`pins::discharge`]), this one included.
    let (r, source_lock) = match Box::pin(pins::sync_holding_source(
        gh,
        s,
        Some(bus),
        &po,
        false,
        final_source,
    ))
    .await
    {
        Ok(r) => r,
        Err(e) => {
            if let Error::Unsupported(ref op) = e {
                gate::alert_unsupported_once(s, bus, repo, number, outcome.head(), op).await;
            }
            let left = format!("the {} pins are", s.wrapper);
            let outcome = Outcome::partial(repo, number, outcome.head(), merge, &left, e)?
                .approved_as(approved);
            if let Some(why) = &kept {
                after.push(kept_line(why));
            }
            return Ok(Landing { outcome, after });
        }
    };
    after.push(r.line());
    let at = merge
        .filter(|m| !m.is_empty())
        .map(|m| format!(" at {}", short(m)))
        .unwrap_or_default();
    if !r.ok() {
        // The record stays, owing the pins: the same command finishes them.
        let outcome = outcome.into_partial(format!(
            "{repo} #{number} is merged{at}, but the {} pins are not raised ({}); run the same `hgl-ai gh land` again to finish PARTIAL",
            s.wrapper,
            r.line()
        ));
        if let Some(why) = &kept {
            after.push(kept_line(why));
        }
        return Ok(Landing { outcome, after });
    }
    let owes_pins = progress::record_exists(bus, repo, number).await;
    if let Some(lock) = source_lock {
        lock.release_on_exit().await;
    }
    if owes_pins? {
        let outcome = outcome.into_partial(format!(
            "{repo} #{number} is merged{at} and the {} pins are synced, but its record {} still owes them; run the same `hgl-ai gh land` again to finish PARTIAL",
            s.wrapper,
            progress::key(repo, number)
        ));
        return Ok(Landing { outcome, after });
    }
    Ok(Landing { outcome, after })
}

/// Row 15: delete the landing's record under the landing lock when the stored record says
/// it may go ([`intent::retire`]: merged, every step done, the pins when it owes them). A
/// record that owes the pins is kept and said so; that is no failure. A failed delete is
/// `PARTIAL`, so a retry deletes it rather than leave it for a later run to find.
/// Also why the record is kept, when it is: the caller says it when it is still so.
async fn drop_record(
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: Outcome,
    after: Vec<String>,
    lock: &LandLock,
) -> Result<(Landing, Option<String>)> {
    let mut kept = None;
    match intent::retire(bus, lock, repo, number).await {
        Ok(intent::Retired::Deleted | intent::Retired::Gone) => {}
        Ok(intent::Retired::Left(why)) => kept = Some(why),
        Err(err) => {
            let approved = outcome.approved();
            let outcome = Outcome::partial(
                repo,
                number,
                outcome.head(),
                outcome.merge_commit(),
                &format!("deleting its record {}", progress::key(repo, number)),
                err,
            )?
            .approved_as(approved);
            return Ok((Landing { outcome, after }, None));
        }
    }
    Ok((Landing { outcome, after }, kept))
}

/// The repository's forge for a landing: its configured provider, given the hub for the
/// provider's own records (FORGE-5's finding records: without them a Forgejo thread that
/// `thread resolve` closed would read open and block the landing).
pub(crate) fn landing_forge<'a, G: Gh>(
    gh: &'a G,
    s: &'a Settings,
    repo: &str,
    bus: Option<&'a Bus>,
) -> Result<forge::Adapter<'a, G>> {
    Ok(forge::for_repo(gh, s, repo)?.with_hub(bus))
}

/// `land` under the landing lock: the gate until it decides, and after a merge the records,
/// notes and comment; also returns what `main` gained.
#[allow(clippy::too_many_arguments)]
async fn land_locked<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
    front: Option<&dyn FrontCheck>,
) -> Result<(Landing, String)> {
    let gh = &Checked::new(gh, Guard::new(Some(bus), Some(lock)));
    let journal = front
        .and_then(FrontCheck::service_dispatch)
        .map(|(ask, primary)| service::Journal {
            bus,
            lock,
            ask,
            primary,
            recovery: None,
        });
    let forge = match landing_forge(gh, s, repo, Some(bus)) {
        Ok(f) => match &journal {
            Some(journal) => f.with_landing_journal(journal),
            None => f,
        },
        Err(Error::Unsupported(op)) => {
            gate::alert_unsupported_once(s, bus, repo, number, head, &op).await;
            return Err(Error::Unsupported(op));
        }
        Err(e) => return Err(e),
    };
    land_locked_with_forge(&forge, gh, s, bus, repo, number, head, o, lock, front).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn land_locked_with_forge<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
    front: Option<&dyn FrontCheck>,
) -> Result<(Landing, String)> {
    let result = land_locked_inner(forge, gh, s, bus, repo, number, head, o, lock, front).await;
    if let Err(Error::Unsupported(ref op)) = result {
        gate::alert_unsupported_once(s, bus, repo, number, head, op).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn land_locked_inner<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
    front: Option<&dyn FrontCheck>,
) -> Result<(Landing, String)> {
    let deadline = o.retry_deadline();
    let gate_opts = gate_options(s, repo, o);
    let mut updating_head: Option<String> = None;
    let mut table_read = false;
    let mut resumed_once = false;
    let mut shown = String::new();
    // What the last read showed that a hold does not take back: the gate's approval, and a
    // merge GitHub showed as intended (rule 0a) with its commit not shown yet (r5's
    // findings 12 and 13 on #257).
    let mut approved = false;
    // A WAIT can outlive the read that saw the merge. Keep its head and gate approval
    // until a new PR read decides the landing.
    let mut seen: Option<Outcome> = None;
    let failed_read = |seen: Option<&Outcome>, e: Error| -> Result<(Landing, String)> {
        let Some(seen) = seen else { return Err(e) };
        let left = left_of(s, repo, None, o);
        let outcome = Outcome::partial(repo, number, seen.head(), None, &left, e)?
            .approved_as(seen.approved());
        Ok((
            Landing {
                outcome,
                after: Vec::new(),
            },
            String::new(),
        ))
    };
    let outcome = loop {
        // No GitHub call while `hold` holds (ROLE-19), the entry read included.
        let hold = match wait_for_hold(bus, deadline).await {
            Ok(hold) => hold,
            Err(e) => return failed_read(seen.as_ref(), e),
        };
        if let Some(until) = hold {
            if let Some(seen) = &seen {
                let e = Error::Held {
                    until,
                    before: "reading the merge commit".into(),
                };
                return failed_read(Some(seen), e);
            }
            let outcome = Outcome::new(
                Kind::Hold,
                if gate_opts.pinned_main.is_some() {
                    format!("{repo} #{number}: hold active ({until}) HOLD")
                } else {
                    format!(
                        "{repo} #{number}: hold still active at the deadline (hold until {until}) HOLD"
                    )
                },
                false,
                head,
            )
            .approved_as(approved);
            let after = Vec::new();
            return Ok((Landing { outcome, after }, String::new()));
        }
        // Row 16: another lander's merged landing, before any GitHub call.
        if let Some(outcome) = intent::owned_elsewhere(bus, repo, number, o.gate.by, head).await? {
            return Ok((
                Landing {
                    outcome,
                    after: Vec::new(),
                },
                String::new(),
            ));
        }
        // Read point 1, each attempt: what the forge and the hub say together. The gate decides
        // on this pull request read, the one the verdict was MERGE on.
        let a = report_wait(
            landing::assess_with_forge(forge, Some(bus), repo, number, head),
            gate_opts.pinned_main.is_some(),
            "pull request and landing record",
        )
        .await;
        // PC-10: our earlier attempt stopped after `main` moved: finished, then read again.
        if !resumed_once {
            match resumed(forge, s, bus, lock, repo, number, o.gate.by, &a).await {
                Ok(true) => {
                    resumed_once = true;
                    continue;
                }
                Ok(false) => {}
                Err(Error::Held { .. }) => continue,
                Err(e) => return failed_read(seen.as_ref(), e),
            }
        }
        let verdict = resolved(bus, repo, number, o.gate.by, head, a, lock).await;
        let pr = match verdict {
            Verdict::Confirmed(m, _) if front.is_some() && m.head() != head => {
                break Outcome::new(
                    Kind::Blocked,
                    "confirmed landing belongs to another train head BLOCKED".into(),
                    false,
                    head,
                );
            }
            Verdict::Confirmed(m, found) => {
                return confirmed(forge, gh, s, bus, repo, number, m, found, o, lock).await;
            }
            Verdict::Merge(pr) => {
                seen = None;
                pr
            }
            // The hold began during the read: waited for at the top, the read made again.
            Verdict::Unread(Error::Held { .. }) => continue,
            Verdict::Unread(Error::RateLimited(m)) if Instant::now() + o.interval < deadline => {
                eprintln!(
                    "{repo} #{number}: GitHub rate limit ({}); trying again",
                    status_line(&m)
                );
                tokio::time::sleep(o.interval).await;
                continue;
            }
            // A read that failed after a merge was seen: the merge is still evidence.
            Verdict::Unread(e) => {
                if let Error::Unsupported(ref op) = e {
                    gate::alert_unsupported_once(s, bus, repo, number, head, op).await;
                }
                return failed_read(seen.as_ref(), e);
            }
            v => {
                let out = v.outcome(repo, number, head)?;
                approved = out.waiting_after_merge
                    && seen
                        .as_ref()
                        .is_some_and(|prior| prior.approved() && prior.head() == out.head());
                let out = out.approved_as(approved);
                if !out.retry || Instant::now() + o.interval >= deadline {
                    break out;
                }
                if out.line != shown {
                    eprintln!("{}", status_line(&out.line));
                    shown = out.line.clone();
                }
                seen = out.waiting_after_merge.then_some(out);
                tokio::time::sleep(o.interval).await;
                continue;
            }
        };
        if !table_read {
            table_read = true;
            // The table has no build verdicts. Let the gate check the exact pair and
            // request missing builds when hosted checks can become advisory.
            let require_hosted_checks = !s.gate_rules(repo).hosted_advisory_after_builds();
            if let Some(outcome) = wait_for_table(
                bus,
                repo,
                number,
                head,
                &gate_opts,
                require_hosted_checks,
                deadline,
            )
            .await?
            {
                let after = Vec::new();
                return Ok((Landing { outcome, after }, String::new()));
            }
            // The table may have taken a while: the hold and the entry read again, so the
            // gate decides on a read just made.
            continue;
        }
        if let Some(front) = front {
            let pin = gate_opts.pinned_main.as_ref().expect("train main pinned");
            let main = std::str::from_utf8(pin).expect("validated SHA");
            if !front.current(lock, &pr, main).await? {
                break Outcome::new(
                    Kind::Blocked,
                    "train front changed before landing BLOCKED".into(),
                    false,
                    head,
                );
            }
        }
        // GitHub accepted the update but may still show the old head. Poll without
        // submitting it twice; the original requested head still identifies its receipts.
        let result = if updating_head.as_deref() == Some(pr.head.as_str()) {
            Ok(Outcome::new(
                Kind::Wait,
                format!("{repo} #{number} waiting for branch update WAIT"),
                true,
                head,
            ))
        } else {
            updating_head = None;
            Box::pin(gate::evaluate_with_forge(
                forge,
                s,
                Some(bus),
                repo,
                number,
                head,
                pr,
                &gate_opts,
                true,
                Some(lock),
                o.builds.as_deref(),
            ))
            .await
        };
        let out = match result {
            // A hold before a read the approved gate needed: waited for at the top, the
            // approval kept for the outcome at the deadline.
            Ok(out) if out.kind() == Kind::Hold => {
                approved = out.approved();
                continue;
            }
            // The latest gate's word on approval, whatever came before.
            Ok(out) => {
                approved = out.approved();
                out
            }
            // The hold began during the gate's reads: waited for at the top.
            Err(Error::Held { .. }) => {
                approved = false;
                continue;
            }
            Err(Error::RateLimited(m)) if Instant::now() + o.interval < deadline => {
                eprintln!(
                    "{repo} #{number}: GitHub rate limit ({}); trying again",
                    status_line(&m)
                );
                tokio::time::sleep(o.interval).await;
                continue;
            }
            Err(e) => return Err(e),
        };
        if out.kind() == Kind::Updated && gate_opts.pinned_main.is_some() {
            // An accepted update can already be visible. Check once without waiting.
            updating_head = Some(out.head().to_owned());
            continue;
        }
        if front.is_none() && out.line != shown {
            eprintln!("{}", status_line(&out.line));
            shown = out.line.clone();
        }
        if !out.retry || Instant::now() + o.interval >= deadline {
            break out;
        }
        seen = out.waiting_after_merge.then_some(out);
        tokio::time::sleep(o.interval).await;
    };
    settle(forge, gh, s, bus, repo, number, outcome, o, lock).await
}

/// Whether an earlier attempt of `by`'s, which wrote its intent at the open pull request's
/// head and asked the forge to merge it, left a landing the provider has now finished
/// ([`Forge::resume_landing`]): the entry is then read again. Asked only of that intent: a
/// record with a merge, another lander's, or another head is not ours to finish here.
#[allow(clippy::too_many_arguments)]
async fn resumed<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    number: u64,
    by: Lander,
    a: &landing::Assessed,
) -> Result<bool> {
    let (Some(pr), Some(record)) = (&a.pr, &a.record) else {
        return Ok(false);
    };
    if !matches!(a.verdict, Verdict::Merge(_))
        || record.merge().is_some()
        || record.by != by
        || !record.head.eq_ignore_ascii_case(&pr.head)
    {
        return Ok(false);
    }
    let target = forge::LandingTarget::new(s, repo, number, &record.head)?;
    forge
        .resume_landing(&target, Guard::new(Some(bus), Some(lock)))
        .await
}

/// The entry verdict as the record leaves `by` ([`intent::resolve`]), and its change made:
/// an obsolete intent deleted (row 8), the coordinator's intent taken over (row 12). The
/// change goes through the guard (the lease confirmed and the hold read after the read,
/// which may have been slow) and only on the revision assessed. A change that is not made
/// (another lander's record, a lost lease, the hold, a failed write) is not acted on: the
/// verdict is that error, so no gate runs on an owner the record does not name.
#[allow(clippy::too_many_arguments)]
async fn resolved(
    bus: &Bus,
    repo: &str,
    number: u64,
    by: Lander,
    asked: &str,
    a: landing::Assessed,
    lock: &LandLock,
) -> Verdict {
    let (v, change) = intent::resolve(by, a.verdict, a.record.as_ref(), Some(asked));
    match intent::change(bus, lock, repo, number, &change).await {
        Ok(()) => v,
        Err(e) => Verdict::Unread(e),
    }
}

/// The landing of a merge the verdict confirmed ([`landing::Found`]): its record's steps
/// left are finished (Resumed); with no record and its `landed.log` line, it landed earlier
/// (AlreadyMerged); with neither, merged at the head asked for, its landing is adopted.
#[allow(clippy::too_many_arguments)]
async fn confirmed<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    m: LandedMerge,
    found: Found,
    o: &LandOpts,
    lock: &LandLock,
) -> Result<(Landing, String)> {
    let (line, prog) = match found {
        Found::Recorded(p) if p.merge().is_some() => (
            format!(
                "{repo} #{number} was merged at {} by an earlier attempt; finishing its landing MERGED",
                short(m.merge())
            ),
            Some(*p),
        ),
        // Only the intent recorded, or nothing: merged, its landing not finished.
        Found::Recorded(p) => (
            format!(
                "{repo} #{number} is merged at {} and its landing was not finished; finishing it MERGED",
                short(m.merge())
            ),
            Some(*p),
        ),
        Found::Unrecorded => (
            format!(
                "{repo} #{number} is merged at {} and its landing was not finished; finishing it MERGED",
                short(m.merge())
            ),
            None,
        ),
        Found::Logged => {
            let outcome = Outcome::landed(
                Kind::AlreadyMerged,
                format!(
                    "{repo} #{number} at {} landed earlier at {} already MERGED",
                    short(m.head()),
                    short(m.merge())
                ),
                &m,
            );
            let after = vec![format!(
                "landed earlier: {repo} #{number} is in {}",
                state::KEY_LANDED
            )];
            return Ok((Landing { outcome, after }, String::new()));
        }
    };
    let outcome = Outcome::landed(Kind::Resumed, line, &m);
    eprintln!("{}", status_line(&outcome.line));
    finish(
        forge,
        gh,
        s,
        bus,
        repo,
        number,
        outcome,
        o,
        lock,
        Some(prog),
    )
    .await
}

/// An accepted merge uses the helper's absolute deadline, or the landing timeout
/// for a direct call. The lock's lease also bounds polling ([`crate::merge::until`]).
fn gate_options(s: &Settings, repo: &str, o: &LandOpts) -> gate::Opts {
    gate::Opts {
        merge_until: Some(
            o.gate
                .merge_until
                .unwrap_or_else(|| tokio::time::Instant::now() + o.timeout),
        ),
        after: steps(s, repo, o),
        ..o.gate
    }
}

/// The steps after a merge that a landing with `o` does in `repo`.
fn steps(s: &Settings, repo: &str, o: &LandOpts) -> gate::AfterSteps {
    gate::AfterSteps {
        notes: o.notify,
        comment: o.comment,
        pins: o.sync_pins && s.pin_sources().contains(&repo),
    }
}

/// What a landing with `o` has left in `repo`, from its record `p`.
fn left_of(s: &Settings, repo: &str, p: Option<&Progress>, o: &LandOpts) -> String {
    gate::left_of(p, steps(s, repo, o), &s.wrapper)
}

/// After the gate decided, under the lock: a merge's steps (the record the gate just wrote
/// holds the merge); anything else as it is.
#[allow(clippy::too_many_arguments)]
async fn settle<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: Outcome,
    o: &LandOpts,
    lock: &LandLock,
) -> Result<(Landing, String)> {
    match outcome.kind() {
        Kind::Merged => finish(forge, gh, s, bus, repo, number, outcome, o, lock, None).await,
        _ => Ok((
            Landing {
                outcome,
                after: Vec::new(),
            },
            String::new(),
        )),
    }
}

/// One gate attempt under the landing lock (`gh merge-if-clean`), and after a merge the same
/// records, notes and comment as `land`, still under the lock; the pins are left to
/// `gh pins sync` or `gh land`.
pub async fn merge_once<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
) -> Result<Landing> {
    hgl_ai_proto::check_head(head)?;
    let repo = &s.repo_name(crate::tier::landing_repo(repo)?);
    let who = holder(s, &format!("merge-if-clean {repo}#{number}"));
    let lock = LandLock::acquire(bus, repo, &who, o.lock_wait).await?;
    let held = merge_locked(gh, s, bus, repo, number, head, o, &lock).await;
    lock.release_on_exit().await;
    held
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn merge_locked<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
) -> Result<Landing> {
    // Rows 13 and 16: no GitHub call while `hold` holds, the entry read included, nor for
    // another lander's merged landing.
    if let Some(outcome) = intent::preflight(bus, repo, number, o.gate.by, head).await? {
        return Ok(Landing {
            outcome,
            after: Vec::new(),
        });
    }
    // Every forge call under the lock, reads included, after the lease and hold check.
    let gh = &Checked::new(gh, Guard::new(Some(bus), Some(lock)));
    let forge = match landing_forge(gh, s, repo, Some(bus)) {
        Ok(f) => f,
        Err(Error::Unsupported(op)) => {
            gate::alert_unsupported_once(s, bus, repo, number, head, &op).await;
            return Err(Error::Unsupported(op));
        }
        Err(e) => return Err(e),
    };
    merge_locked_with_forge(&forge, gh, s, bus, repo, number, head, o, lock).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn merge_locked_with_forge<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
) -> Result<Landing> {
    let result = merge_locked_inner(forge, gh, s, bus, repo, number, head, o, lock).await;
    if let Err(Error::Unsupported(ref op)) = result {
        gate::alert_unsupported_once(s, bus, repo, number, head, op).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn merge_locked_inner<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
    lock: &LandLock,
) -> Result<Landing> {
    // The pins are not this command's: a `PARTIAL` does not name them.
    let o = &LandOpts {
        sync_pins: false,
        ..o.clone()
    };
    let early = |outcome: Outcome| {
        Ok(Landing {
            outcome,
            after: Vec::new(),
        })
    };
    // Rows 13 and 16: no forge call while `hold` holds, the entry read included, nor for
    // another lander's merged landing.
    if let Some(outcome) = intent::preflight(bus, repo, number, o.gate.by, head).await? {
        return early(outcome);
    }
    let mut a = landing::assess_with_forge(forge, Some(bus), repo, number, head).await;
    // PC-10: our earlier attempt stopped after `main` moved: finished, then read again.
    match resumed(forge, s, bus, lock, repo, number, o.gate.by, &a).await {
        Ok(true) => a = landing::assess_with_forge(forge, Some(bus), repo, number, head).await,
        Ok(false) => {}
        Err(Error::Held { until, .. }) => return early(intent::held(repo, number, head, &until)),
        Err(e) => return Err(e),
    }
    let verdict = resolved(bus, repo, number, o.gate.by, head, a, lock).await;
    let (Landing { outcome, after }, _) = match verdict {
        Verdict::Unread(Error::Held { until, .. }) => {
            return early(intent::held(repo, number, head, &until));
        }
        Verdict::Confirmed(m, found) => {
            confirmed(forge, gh, s, bus, repo, number, m, found, o, lock).await?
        }
        Verdict::Merge(pr) => {
            let gate_opts = gate_options(s, repo, o);
            let outcome = match Box::pin(gate::evaluate_with_forge(
                forge,
                s,
                Some(bus),
                repo,
                number,
                head,
                pr,
                &gate_opts,
                true,
                Some(lock),
                o.builds.as_deref(),
            ))
            .await
            {
                Ok(o) => o,
                // A hold before one of the gate's reads: a failed read, nothing merged.
                Err(Error::Held { until, .. }) => intent::held(repo, number, head, &until),
                Err(e) => return Err(e),
            };
            settle(forge, gh, s, bus, repo, number, outcome, o, lock).await?
        }
        v => (
            Landing {
                outcome: v.outcome(repo, number, head)?,
                after: Vec::new(),
            },
            String::new(),
        ),
    };
    if outcome.is_landed() {
        // A pin source's record owes the pins and is kept, "pins owed": `gh pins sync` or
        // `gh land` raises them and retires it.
        let (mut l, kept) = drop_record(bus, repo, number, outcome, after, lock).await?;
        if let Some(why) = kept {
            l.after.push(format!(
                "its record {} is kept: {why}",
                progress::key(repo, number)
            ));
        }
        return Ok(l);
    }
    Ok(Landing { outcome, after })
}

/// The steps after a merge ([`after_merge`]) for `outcome`, from the record `prog` the
/// entry verdict was made on (`Some(None)`: none, an adoption; `None`: the gate's merge,
/// whose record it just wrote). The record is read again under the lock and must still be
/// that one, this landing's; Merged is written to it before the first step. A step that
/// fails gives `PARTIAL` naming the steps left and the lines of those done, the record
/// kept for the same command to finish them; an unreachable hub stays the error.
#[allow(clippy::too_many_arguments)]
async fn finish<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: Outcome,
    o: &LandOpts,
    lock: &LandLock,
    prog: Option<Option<Progress>>,
) -> Result<(Landing, String)> {
    // No step after a merge without a merge GitHub showed as intended.
    let Some(m) = outcome.landed_merge().cloned() else {
        return Err(Error::Invalid(format!(
            "{repo} #{number}: no confirmed merge to finish ({})",
            outcome.line
        )));
    };
    let merge = m.merge().to_string();
    let by = o.gate.by;
    let mut after = Vec::new();
    // The approval of the gate that merged it stays on a PARTIAL (r5 on #241, round 2).
    let approved = outcome.approved();
    let partial = |p: Option<&Progress>, e: Error, after: Vec<String>| {
        let left = left_of(s, repo, p, o);
        let outcome = Outcome::partial(repo, number, outcome.head(), Some(&merge), &left, e)?
            .approved_as(approved);
        Ok((Landing { outcome, after }, String::new()))
    };
    // A pin source's record owes the pins, whatever the command (the fencing design,
    // section 4): recorded before any step, so no command retires it before they are raised.
    let pins_due = s.pin_sources().contains(&repo);
    let cur = match progress::read(bus, repo, number).await {
        Ok(r) => r,
        Err(e) => return partial(prog.flatten().as_ref(), e, after),
    };
    let ours = |c: &Progress| {
        c.by == by
            && match c.merge() {
                Some(x) => x.eq_ignore_ascii_case(&merge),
                None => c.head.eq_ignore_ascii_case(m.head()),
            }
    };
    let unchanged = match (&prog, &cur) {
        (Some(before), cur) => before == cur,
        // The gate's merge: its own Merged record.
        (None, Some(c)) => ours(c) && c.merge().is_some(),
        (None, None) => false,
    };
    if !unchanged || cur.as_ref().is_some_and(|c| !ours(c)) {
        let e = Error::LeaseLost(format!(
            "the landing record {} changed since it was read (another lander's); left as it is",
            progress::key(repo, number)
        ));
        return partial(cur.as_ref(), e, after);
    }
    let mut p = match cur {
        Some(c) if c.merge().is_some() && (c.pins || !pins_due) => c,
        // An intent, or nothing (an adoption): Merged recorded before any step, so a step
        // done is never left without a record that says the landing is to be finished;
        // with the pins due, when they are.
        c => {
            let mut n = match intent::merged(c.as_ref(), &m, by) {
                intent::Change::Write(n) => *n,
                _ => unreachable!("merged writes"),
            };
            if let Some(c) = c.as_ref().filter(|c| c.merge().is_some()) {
                n = c.clone();
            }
            n.pins |= pins_due;
            match intent::change(
                bus,
                lock,
                repo,
                number,
                &intent::Change::Write(Box::new(n.clone())),
            )
            .await
            {
                Ok(()) => n,
                Err(e) => return partial(c.as_ref(), e, after),
            }
        }
    };
    match after_merge_with_forge(
        forge, gh, s, bus, repo, number, &outcome, &m, o, lock, &mut p, &mut after,
    )
    .await
    {
        Ok(what) => Ok((Landing { outcome, after }, what)),
        Err(e) => {
            if let Error::Unsupported(ref op) = e {
                gate::alert_unsupported_once(s, bus, repo, number, outcome.head(), op).await;
            }
            partial(Some(&p), e, after)
        }
    }
}

/// The steps after a merge, each through the guard (the landing lock confirmed and the hold
/// read right before it) and recorded as done in the landing's record as it is done:
/// `landed.log`, `main`, the `landed` notes and their comment. Steps the record (`prog`)
/// shows done are skipped; on a resume the line is not appended twice, the notes carry
/// their first `created_at` (so the hub drops copies) and a comment already posted is not
/// posted again. Also returns what `main` gained.
#[allow(clippy::too_many_arguments)]
#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn after_merge<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: &Outcome,
    m: &LandedMerge,
    o: &LandOpts,
    lock: &LandLock,
    p: &mut Progress,
    after: &mut Vec<String>,
) -> Result<String> {
    let forge = landing_forge(gh, s, repo, Some(bus))?;
    after_merge_with_forge(
        &forge, gh, s, bus, repo, number, outcome, m, o, lock, p, after,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn after_merge_with_forge<F: Forge, G: Gh>(
    forge: &F,
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: &Outcome,
    m: &LandedMerge,
    o: &LandOpts,
    lock: &LandLock,
    p: &mut Progress,
    after: &mut Vec<String>,
) -> Result<String> {
    // Every forge call of the steps, reads included, after the hold and the lease (ROLE-19),
    // whichever provider answers.
    let forge = &forge::Guarded::new(forge, Guard::new(Some(bus), Some(lock)));
    let merge = m.merge().to_string();
    let resumed = outcome.kind() == Kind::Resumed;
    p.set_merged(m);
    let mut recorded = false;
    if !p.has(progress::LANDED_LOG) {
        if !progress::landed(bus, repo, number, Some(&merge)).await? {
            let line = review_record::landed_line(forge, s, bus, repo, number, m, lock).await?;
            lock.confirm("recording the reviewed landing in landed.log")
                .await?;
            append_landed(bus, repo, number, &merge, &line).await?;
        }
        p.mark(progress::LANDED_LOG);
        intent::step(bus, lock, repo, number, p).await?;
        recorded = true;
    }
    if !p.has(progress::MAIN) {
        // The key's revision, then GitHub, then a compare-and-set: no older reading
        // overwrites a newer one.
        store::put_fresh(bus, state::KEY_MAIN, || {
            main_text_with(gh, s, Some((repo, forge)))
        })
        .await?;
        p.mark(progress::MAIN);
        p.recipe_writes_started = Some(false);
        intent::step(bus, lock, repo, number, p).await?;
        recorded = true;
    }
    if recorded {
        after.push(format!(
            "recorded {repo} #{number} at {} in {} and {}",
            short(&merge),
            state::KEY_LANDED,
            state::KEY_MAIN
        ));
    }
    if !p.has(progress::CONFIG) {
        let landing = repo_config::Landing {
            lock,
            number,
            progress: p,
        };
        let (recipes, release) = repo_config::activate(forge, s, bus, landing, repo, m).await?;
        #[cfg(test)]
        progress::fault(bus, "config-imported").await?;
        match recipes {
            repo_config::LandingRecipes::Activated(revisions) => p.config_revisions = revisions,
            repo_config::LandingRecipes::Unchanged => {}
            repo_config::LandingRecipes::Deferred(lines) => p.deferred_recipes = lines,
        }
        p.config_revisions.extend(release);
        p.recipe_writes_started = None;
        p.mark(progress::CONFIG);
        intent::step(bus, lock, repo, number, p).await?;
    }
    let config_lines: Vec<_> = match &p.landed_body {
        // On retry, display the saved configuration paragraph between the
        // status line and the blank line before any hosted checks.
        Some(body) => body
            .lines()
            .skip(1)
            .take_while(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        None => p
            .config_revisions
            .iter()
            .map(|(key, revision)| format!("Imported {key} revision {revision}."))
            .chain(p.deferred_recipes.iter().cloned())
            .collect(),
    };
    after.extend(config_lines.iter().cloned());
    // Steps this landing does not take are done as far as its record goes: the record says
    // what is left, and a record with nothing left may be retired.
    if (!o.notify && !p.has(progress::NOTES)) || (!o.comment && !p.has(progress::COMMENT)) {
        if !o.notify {
            p.mark(progress::NOTES);
        }
        if !o.comment {
            p.mark(progress::COMMENT);
        }
        intent::step(bus, lock, repo, number, p).await?;
    }
    if p.has(progress::NOTES) && p.has(progress::COMMENT) {
        return Ok(o.what.clone().unwrap_or_default());
    }
    let pr = forge.fetch_pr(repo, number).await?;
    let what = status_line(o.what.as_deref().unwrap_or(&pr.title));
    let task = p.task.or(o.closes);
    let trees = if task.is_none() || (!p.has(progress::NOTES) && o.seats.is_empty()) {
        bus.trees().await?
    } else {
        Vec::new()
    };
    let task =
        task.unwrap_or_else(|| state::pr_task(&trees, repo, &pr.branch, number, &s.branch_prefix));
    // The body and the notes' stamp, recorded before the first note or the comment: a
    // resend carries both as first made (the same message ids, the same first line).
    let body = match &p.landed_body {
        Some(b) => b.clone(),
        None => {
            let closed_task = if task != number {
                forge.is_closed_issue(repo, task).await?.then_some(task)
            } else {
                None
            };
            let mut b = state::landed_body(
                &s.controller_runtime,
                repo,
                number,
                &merge,
                &what,
                closed_task,
            );
            for line in &config_lines {
                b.push_str(line);
                b.push('\n');
            }
            if let Some(report) = &p.hosted_advisory {
                b.push('\n');
                b.push_str(report);
                b.push('\n');
            }
            p.task = Some(task);
            p.landed_body = Some(b.clone());
            // The same checkpoint transfers the report to the frozen body.
            p.deferred_recipes.clear();
            if !p.has(progress::NOTES) && p.notes_at.is_none() {
                p.notes_at = Some(utc_now_stamp());
            }
            intent::step(bus, lock, repo, number, p).await?;
            b
        }
    };
    if !p.has(progress::NOTES) {
        let seats = if o.seats.is_empty() {
            author_seats_with_forge(
                forge,
                s,
                bus,
                &trees,
                repo,
                &pr.branch,
                number,
                Some(task),
                false,
            )
            .await?
        } else {
            o.seats.clone()
        };
        let at = match &p.notes_at {
            Some(at) => at.clone(),
            None => {
                let at = utc_now_stamp();
                p.notes_at = Some(at.clone());
                intent::step(bus, lock, repo, number, p).await?;
                at
            }
        };
        lock.confirm("sending the landed notes").await?;
        after.extend(
            send_landed(
                s,
                bus,
                repo,
                number,
                task,
                outcome.head(),
                &pr.branch,
                &merge,
                &body,
                &seats,
                &at,
            )
            .await?,
        );
        // A test's checkpoint failure after the notes are out, before they are marked.
        #[cfg(test)]
        progress::fault(bus, "notes-done").await?;
        p.mark(progress::NOTES);
        intent::step(bus, lock, repo, number, p).await?;
    }
    if !p.has(progress::COMMENT) {
        let first = body.lines().next().unwrap_or_default();
        if resumed && commented(forge, s, repo, number, first).await? {
            after.push(format!("commented on {repo}#{number} earlier"));
        } else {
            Guard::new(Some(bus), Some(lock))
                .check(&format!("commenting on {repo}#{number}"))
                .await?;
            forge.post_comment(repo, number, &body).await?;
            after.push(format!("commented on {repo}#{number}"));
        }
        p.mark(progress::COMMENT);
        intent::step(bus, lock, repo, number, p).await?;
    }
    Ok(what)
}

/// Whether the pull request has a comment whose first line is `first`.
async fn commented<F: Forge>(
    forge: &F,
    s: &Settings,
    repo: &str,
    number: u64,
    first: &str,
) -> Result<bool> {
    let comments = forge.issue_comments(repo, number).await?;
    Ok(has_first_line(&comments, &s.note_authors, first))
}

/// Whether a note author's comment has the first line `first`; a stranger's copy of the
/// line does not count, or it could stop the landing's comment.
fn has_first_line(comments: &[Comment], authors: &[String], first: &str) -> bool {
    by_note_authors(comments, authors)
        .iter()
        .any(|c| c.body.lines().next().map(str::trim) == Some(first.trim()))
}

/// The seats that signed a note author's `Ready` comment; a stranger's
/// `[codex] (w1) Ready` names no seat.
fn note_signers(comments: &[Comment], authors: &[String]) -> Vec<String> {
    ready_signers(&by_note_authors(comments, authors))
}

/// Append the landing to `landed.log`, unless the line is there already (a resumed landing).
async fn append_landed(bus: &Bus, repo: &str, number: u64, merge: &str, line: &str) -> Result<()> {
    // One write: the line and the trim together, or nothing when the line is there. The
    // line comes from a confirmed merge, so it is true whoever writes it.
    store::append_once(bus, state::KEY_LANDED, line, state::LANDED_KEEP, |log| {
        progress::log_has(log, repo, number, Some(merge))
    })
    .await?;
    Ok(())
}

/// What `land` would do now, without changing anything: the gate's dry run and the steps
/// that would follow a merge. With the hub, the local build verdicts and review receipts are
/// read, and a pull request merged with its landing not finished says what would be resumed.
pub async fn plan<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    head: &str,
    o: &LandOpts,
) -> Result<Landing> {
    // The head as the run takes it: 40 hex, before any read.
    hgl_ai_proto::check_head(head)?;
    let repo = &s.repo_name(crate::tier::landing_repo(repo)?);
    // The verdict the run would have on entry, then (on MERGE) the gate's dry run.
    let mut after = Vec::new();
    // Rows 13 and 16 as the run has them, before any GitHub call.
    if let Some(b) = bus
        && let Some(outcome) = intent::preflight(b, repo, number, o.gate.by, head).await?
    {
        return Ok(Landing { outcome, after });
    }
    // The hold read before every forge call, as the run's (r5's finding 10 on #257).
    let gh = &Checked::new(gh, Guard::new(bus, None));
    let forge = landing_forge(gh, s, repo, bus)?;
    let held = |until: &str| {
        Ok(Landing {
            outcome: intent::held(repo, number, head, until),
            after: Vec::new(),
        })
    };
    let a = landing::assess_with_forge(&forge, bus, repo, number, head).await;
    let read = a.pr.clone();
    // What the record leaves this lander, as the run judges it; nothing changed here.
    let (verdict, _) = intent::resolve(o.gate.by, a.verdict, a.record.as_ref(), Some(head));
    let outcome = match verdict {
        Verdict::Unread(Error::Held { until, .. }) => return held(&until),
        Verdict::Merge(pr) => {
            match gate::evaluate_with_forge(
                &forge, s, bus, repo, number, head, pr, &o.gate, false, None, None,
            )
            .await
            {
                Ok(out) => out,
                Err(Error::Held { until, .. }) => return held(&until),
                Err(e) => return Err(e),
            }
        }
        Verdict::Confirmed(m, found) => {
            match &found {
                Found::Logged => after.push(format!(
                    "landed earlier: {repo} #{number} is in {}",
                    state::KEY_LANDED
                )),
                Found::Recorded(_) | Found::Unrecorded => {
                    let done = |step| matches!(&found, Found::Recorded(p) if p.has(step));
                    let mut left: Vec<String> = intent::STEPS
                        .into_iter()
                        .filter(|s| !done(s))
                        .map(String::from)
                        .collect();
                    // The pins its record owes, or a pin source's (r5's finding 16 on #257).
                    let owes = match &found {
                        Found::Recorded(p) => p.pins || s.pin_sources().contains(&repo.as_str()),
                        _ => s.pin_sources().contains(&repo.as_str()),
                    };
                    if owes && !done(progress::PINS) {
                        left.push(format!("the {} pins", s.wrapper));
                    }
                    after.push(format!(
                        "would finish its landing: {}",
                        if left.is_empty() {
                            "nothing left but the record".to_string()
                        } else {
                            left.join(", ")
                        }
                    ));
                }
            }
            Verdict::Confirmed(m, found).outcome(repo, number, head)?
        }
        v => v.outcome(repo, number, head)?,
    };
    if outcome.kind() == Kind::WouldMerge
        && let Some(pr) = read
    {
        after.push(format!(
            "would append {repo} #{number} to {} and rewrite {}",
            state::KEY_LANDED,
            state::KEY_MAIN
        ));
        after.push("would import changed repository configuration".into());
        if o.notify {
            let to = if o.seats.is_empty() {
                "the author's seat (from the trees, branch or Ready comment)".to_string()
            } else {
                o.seats
                    .iter()
                    .map(Seat::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let task = match (o.closes, bus) {
                (Some(task), _) => task,
                (None, Some(bus)) => state::pr_task(
                    &bus.trees().await?,
                    repo,
                    &pr.branch,
                    number,
                    &s.branch_prefix,
                ),
                (None, None) => number,
            };
            after.push(format!(
                "would send landed for {repo}-{task} to {to} and to all"
            ));
        }
        if o.comment {
            after.push(format!("would comment on {repo}#{number}"));
        }
        if o.sync_pins && s.pin_sources().contains(&repo.as_str()) {
            after.push(format!("would raise the {} pins", s.wrapper));
        }
    }
    Ok(Landing { outcome, after })
}

/// Append the landing to `landed.log` (unless it is there) and rewrite `main`. Under the
/// landing lock, the lock is confirmed ours right before each write; a lost lock stops with
/// what is left undone.
pub async fn record<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    merge: &str,
    lock: Option<&LandLock>,
) -> Result<String> {
    let repo = &s.repo_name(repo);
    if let Some(l) = lock {
        l.confirm(&format!(
            "recording {repo} #{number} in {}",
            state::KEY_LANDED
        ))
        .await?;
    }
    let line = state::landed_line(&utc_now_stamp(), repo, number, merge);
    append_landed(bus, repo, number, merge, &line).await?;
    // Every GitHub request for `main`, a retry's included, after the hold and (under a
    // landing lock) the lease check (r6's finding 8 on #254).
    let gh = &Checked::new(gh, Guard::new(Some(bus), lock.map(|l| l as _)));
    store::put_fresh(bus, state::KEY_MAIN, || main_text(gh, s)).await?;
    Ok(format!(
        "recorded {repo} #{number} at {} in {} and {}",
        short(merge),
        state::KEY_LANDED,
        state::KEY_MAIN
    ))
}

/// Tries of a read of `main` that failed for a reason a retry may cure.
const MAIN_TRIES: u32 = 3;

/// The heads of `main` of every configured repository and the wrapper's pins, as text. A
/// repository whose `main` cannot be read is never left out: a read that fails (HTTP 5xx,
/// a timeout, an unreadable answer) is tried again, then the whole text fails. Only a
/// repository with no `main` at all (HTTP 404) is left out, with a warning.
pub async fn main_text<G: Gh>(gh: &G, s: &Settings) -> Result<String> {
    main_text_with::<G, forge::Adapter<'_, G>>(gh, s, None).await
}

/// [`main_text`], the `landed` repository's `main` read through `forge`, the provider its
/// landing used (the one its configuration names, with the landing's context).
async fn main_text_with<G: Gh, F: Forge>(
    gh: &G,
    s: &Settings,
    landed: Option<(&str, &F)>,
) -> Result<String> {
    let mut mains = Vec::new();
    for repo in &s.repos {
        let sha = match landed {
            Some((r, forge)) if s.repo_name(r) == s.repo_name(repo) => {
                main_with(forge, s, repo).await?
            }
            _ => main_of(gh, s, repo).await?,
        };
        if let Some(sha) = sha {
            mains.push((repo.clone(), sha));
        }
    }
    let mut pinned = Vec::new();
    for p in &s.pins {
        if let Some(sha) = pins::submodule_at(gh, s, &s.wrapper, &p.path, "main").await? {
            pinned.push((p.path.clone(), sha));
        }
    }
    Ok(state::render_main(
        &utc_now_stamp(),
        &mains,
        &s.wrapper,
        &pinned,
    ))
}

async fn main_of<G: Gh>(gh: &G, s: &Settings, repo: &str) -> Result<Option<String>> {
    main_with(&forge::for_repo(gh, s, repo)?, s, repo).await
}

async fn main_with<F: Forge>(forge: &F, s: &Settings, repo: &str) -> Result<Option<String>> {
    let mut pause = s.api_retry;
    let mut tries = 0;
    loop {
        tries += 1;
        match forge.main_head_if_present(repo).await {
            Ok(Some(sha)) => return Ok(Some(sha)),
            Ok(None) => {
                eprintln!(
                    "{repo}: no main (HTTP 404); left out of {}",
                    state::KEY_MAIN
                );
                return Ok(None);
            }
            Err(e @ (Error::RateLimited(_) | Error::Auth(_) | Error::Unsupported(_))) => {
                return Err(e);
            }
            Err(_) if tries < MAIN_TRIES => {
                eprintln!("{repo}: reading main failed; trying again in {pause:?}");
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The author's seats: the trees registry, the branch name, or the `Ready` comment's signer
/// (a seat some host advertises).
/// The seats for `landed` (every implementor tree of the task), or with `current` for a
/// verdict (only the task's current seat, [`state::current_seats`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn author_seats<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    trees: &[hgl_ai_proto::TreeRecord],
    repo: &str,
    branch: &str,
    number: u64,
    issue: Option<u64>,
    current: bool,
) -> Result<Vec<Seat>> {
    let forge = forge::for_repo(gh, s, repo)?;
    author_seats_with_forge(&forge, s, bus, trees, repo, branch, number, issue, current).await
}

#[allow(clippy::too_many_arguments)]
async fn author_seats_with_forge<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: &Bus,
    trees: &[hgl_ai_proto::TreeRecord],
    repo: &str,
    branch: &str,
    number: u64,
    issue: Option<u64>,
    current: bool,
) -> Result<Vec<Seat>> {
    let known: Vec<String> = bus
        .hosts()
        .await?
        .iter()
        .flat_map(|h| h.seats.iter().map(|r| r.seat.to_string()))
        .collect();
    let comments = forge.issue_comments(repo, number).await?;
    let pick = if current {
        state::current_seats
    } else {
        state::author_seats
    };
    Ok(pick(
        trees,
        repo,
        branch,
        issue.unwrap_or(number),
        &known,
        &note_signers(&comments, &s.note_authors),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_landed(
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    task: u64,
    head: &str,
    branch: &str,
    merge: &str,
    body: &str,
    seats: &[Seat],
    created_at: &str,
) -> Result<Vec<String>> {
    let mut sent = Vec::new();
    let mut merged = None;
    // The issue's worktrees, and the review trees named by the pull request's number.
    let mut tasks = vec![task];
    if task != number {
        tasks.push(number);
    }
    for (i, task) in tasks.iter().enumerate() {
        let mut to: Vec<Seat> = if i == 0 { seats.to_vec() } else { Vec::new() };
        to.push(Seat::broadcast());
        for seat in to {
            let mut n = Note::new(s.controller.clone(), seat.clone(), NoteKind::Landed, body);
            // The same stamp on a resend: the same message id, so the hub drops the copy.
            n.created_at = created_at.to_string();
            n.repo = Some(repo.to_string());
            n.issue = *task;
            n.head = Some(head.to_string()).filter(|h| hgl_ai_proto::check_head(h).is_ok());
            n.branch = Some(branch.to_string());
            n.pr = Some(number);
            n.base = Some(merge.to_string());
            // Not held: the notes record what GitHub did; their fixed ids drop a copy.
            bus.send(&n).await?;
            if merged.is_none() {
                merged = hgl_ai_proto::Event::for_note(&n);
            }
            sent.push(format!("sent landed for {repo}-{task} to {seat}"));
        }
    }
    // All recipients and the review-tree cleanup note are confirmed; one merge has one event.
    if let Some(event) = merged {
        bus.publish_hub_event_best_effort(&event).await;
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closure_claim_requires_a_closed_issue() {
        let fx = Fixture::new(&["alpha"]);
        fx.api.set(|r| {
            r.issue(7).closed = true;
            r.issue(8);
            r.pull(9, HEAD).merged = Some("c".repeat(40));
        });
        fx.api.on(
            Method::Get,
            "issues/10",
            1,
            Hook::Fail(Reply::new(200, "{}")),
        );
        fx.run(async {
            let forge = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
            for (n, expected) in [(7, true), (8, false), (9, false), (10, false)] {
                assert_eq!(forge.is_closed_issue("alpha", n).await.unwrap(), expected);
            }
        })
        .await;
    }

    #[test]
    fn only_note_authors_comments_name_seats_or_count_as_posted() {
        let c = |login: &str, body: &str| Comment {
            author: login.into(),
            body: body.into(),
            created_at: "x".into(),
            updated_at: String::new(),
        };
        let fleet = vec!["fleet".to_string(), "owner".to_string()];
        let first = "[claude] Landed: o/r#7 at 11111111 as 22222222";
        let stranger = [
            c("stranger", "[codex] (w1) Ready: o/r#7 at 11111111"),
            c("stranger", first),
        ];
        assert!(note_signers(&stranger, &fleet).is_empty());
        assert!(!has_first_line(&stranger, &fleet, first));
        let own = [
            c("fleet", "[codex] (w2) Ready: o/r#7 at 11111111"),
            c("owner", first),
        ];
        assert_eq!(note_signers(&own, &fleet), ["w2"]);
        assert!(has_first_line(&own, &fleet, first));
        let both: Vec<_> = stranger.iter().chain(&own).cloned().collect();
        assert_eq!(note_signers(&both, &fleet), ["w2"]);
    }
    use crate::forge::http::{Method, Reply};
    use crate::testutil::{
        forgejo::{Fixture, Hook},
        without_receipts,
    };

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    /// `main` never leaves a repository out on a failure a retry may cure (Carbon's #5): it
    /// is read again, then the whole text fails; only a repository with no `main` is left out.
    #[tokio::test(start_paused = true)]
    async fn main_is_whole_or_not_written() {
        let failing = |count, status| {
            let mut fx = Fixture::new(&["alpha", "beta"]);
            fx.s.pins.clear();
            fx.api.repo(&fx.s.full("beta")).main = "b".repeat(40);
            for n in 1..=count {
                fx.api.on(
                    Method::Get,
                    &format!("repos/{}/branches/main", fx.s.full("beta")),
                    n,
                    Hook::Fail(Reply::new(status, "{}")),
                );
            }
            fx
        };
        let fx = failing(1, 502);
        let t = fx.run(main_text(&fx.gh, &fx.s)).await.unwrap();
        assert!(t.contains(&format!("alpha main {}", "a".repeat(40))), "{t}");
        assert!(t.contains(&format!("beta main {}", "b".repeat(40))), "{t}");
        let fx = failing(3, 502);
        let e = fx.run(main_text(&fx.gh, &fx.s)).await.unwrap_err();
        assert!(e.to_string().contains("HTTP 502"), "{e}");
        assert_eq!(
            fx.api
                .calls()
                .iter()
                .filter(|c| c.path.contains("beta/"))
                .count(),
            3,
            "tried three times"
        );
        let fx = failing(1, 404);
        let t = fx.run(main_text(&fx.gh, &fx.s)).await.unwrap();
        assert!(!t.contains("beta"), "{t}");
    }

    /// hgl-ai#7: what a `PARTIAL` names as left, and an unreachable hub that stays the
    /// error (exit 10).
    #[test]
    fn a_partial_names_what_is_left() {
        let o = LandOpts::default();
        let s = crate::testutil::settings();
        let left_of = |p: Option<&Progress>, o: &LandOpts| left_of(&s, "alpha", p, o);
        assert_eq!(
            left_of(None, &o),
            "landed.log, main, repository configuration, the landed notes and the comment are"
        );
        let mut p = Progress::recorded(HEAD, Some("m"));
        p.mark(progress::LANDED_LOG);
        p.mark(progress::MAIN);
        assert_eq!(
            left_of(Some(&p), &o),
            "repository configuration, the landed notes and the comment are"
        );
        p.mark(progress::CONFIG);
        p.mark(progress::NOTES);
        assert_eq!(left_of(Some(&p), &o), "the comment is");
        p.mark(progress::COMMENT);
        assert_eq!(left_of(Some(&p), &o), "its record is");
        let quiet = LandOpts {
            notify: false,
            comment: false,
            ..LandOpts::default()
        };
        assert_eq!(
            left_of(None, &quiet),
            "landed.log, main and repository configuration are"
        );
        // The gate's `PARTIAL` right after the merge names the same steps.
        let g = gate_options(&s, "alpha", &quiet).after;
        assert_eq!(
            gate::left_of(None, g, &s.wrapper),
            "landed.log, main and repository configuration are"
        );
        // A repository the wrapper's pins follow: `gh land` raises them too.
        assert_eq!(
            super::left_of(&s, "hgl-compiler", Some(&p), &o),
            "the hgl-project pins are"
        );
        assert_eq!(
            super::left_of(&s, "hgl-compiler", None, &quiet),
            "landed.log, main, repository configuration and the hgl-project pins are"
        );

        let merge = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";
        let e = Error::Response {
            what: "x".into(),
            msg: "HTTP 502".into(),
        };
        let out = Outcome::partial("alpha", 7, HEAD, Some(merge), "main is", e).unwrap();
        assert_eq!(out.kind(), Kind::Partial);
        assert!(!out.satisfied() && !out.is_landed() && !out.retry);
        assert_eq!(out.merge_commit(), Some(merge));
        assert_eq!(
            out.line,
            "alpha #7 is merged at 01e99ea5, but main is not done (unexpected GitHub response from x: HTTP 502); run the same command again to finish PARTIAL"
        );
        let out = Outcome::partial(
            "alpha",
            7,
            HEAD,
            Some(""),
            "main is",
            Error::Invalid("e".into()),
        )
        .unwrap();
        assert!(
            out.line.starts_with("alpha #7 is merged, but"),
            "{}",
            out.line
        );
        assert_eq!(out.merge_commit(), None);
        let gone = Error::Bus(hgl_ai_bus::BusError::Unreachable {
            url: "nats://hub".into(),
            reason: "refused".into(),
        });
        let e = Outcome::partial("alpha", 7, HEAD, Some(merge), "main is", gone).unwrap_err();
        assert!(
            matches!(e, Error::Bus(hgl_ai_bus::BusError::Unreachable { .. })),
            "{e}"
        );
    }

    #[tokio::test]
    async fn plan_lists_the_steps_after_a_merge() {
        let fx = Fixture::new(&["hgl_spec", "hgl-compiler"]);
        for repo in &fx.s.repos {
            fx.api.repo(&fx.s.full(repo)).gate_pull();
        }
        let gh = &fx.gh;
        fx.run(async {
            // Without a hub, no receipt can be read: blocked, saying so.
            let l = plan(gh, &fx.s, None, "hgl_spec", 7, HEAD, &LandOpts::default())
                .await
                .unwrap();
            assert_eq!(l.outcome.kind(), Kind::Blocked, "{}", l.outcome.line);
            assert!(
                l.outcome
                    .line
                    .contains("the authors' families not read (no hub connection)"),
                "{}",
                l.outcome.line
            );
            let s = without_receipts(fx.s.clone(), &["hgl_spec", "hgl-compiler"]);
            let l = plan(gh, &s, None, "hgl_spec", 7, HEAD, &LandOpts::default())
                .await
                .unwrap();
            assert_eq!(l.outcome.kind(), Kind::WouldMerge, "{}", l.outcome.line);
            assert_eq!(l.after.len(), 4, "{:?}", l.after);
            assert_eq!(l.after[1], "would import changed repository configuration");
            assert!(
                l.after[2].contains("landed for hgl_spec-7"),
                "{:?}",
                l.after
            );
            let l = plan(
                gh,
                &s,
                None,
                "hgl-compiler",
                7,
                HEAD,
                &LandOpts {
                    gate: Opts::default(),
                    ..LandOpts::default()
                },
            )
            .await
            .unwrap();
            // The compiler needs its local build verdicts, which a dry run does not read.
            assert_eq!(l.outcome.kind(), Kind::Wait, "{}", l.outcome.line);
            assert!(l.after.is_empty());
        })
        .await;
        fx.api.assert_read_only();
    }
}

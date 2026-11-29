//! `gh land REPO PR HEAD`: one landing at a time per repository, on any host (the landing
//! lock, a hub lease: [`crate::lock`]). The gate runs until it merges or refuses for good: it
//! is tried again while it waits for checks, a review or an update. After the merge, still
//! under the lock: `landed.log` and `main` (docs/protocol.md §8), the `landed` notes (to the
//! author's seat and to `all`; the bridges remove the task's worktrees on them), one GitHub
//! comment for the note (PROTO-1). Then, without it, the wrapper's pins when the repository
//! is one they follow (ROLE-12).
//!
//! Each step is recorded on the hub as it is done ([`crate::progress`]): a retry that finds
//! the pull request merged finishes the steps an earlier attempt left, rather than report
//! success with them undone.

use std::time::{Duration, Instant};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind as NoteKind, Note, Seat, utc_now_stamp};

use crate::bot::{Comment, by_note_authors, ready_signers};
use crate::exec::{self, Gh};
use crate::gate::{self, Kind, LandedMerge, Opts, Outcome};
use crate::landing::{self, Found, Verdict};
use crate::lock::{LandLock, holder};
use crate::progress::{self, Progress};
use crate::table::{self, TableWord, hold_active};
use crate::{Error, Result, Settings, pins, review_record, short, state, store};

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
pub(crate) async fn report_wait<F: Future>(
    work: F,
    delegated: bool,
    stage: impl std::fmt::Debug,
) -> F::Output {
    tokio::pin!(work);
    if delegated {
        tokio::select! {
            result = &mut work => return result,
            _ = tokio::time::sleep(Duration::from_secs(2)) => eprintln!("landing helper waiting for {stage:?}"),
        }
    }
    work.await
}

/// Wait on the shared table until it says the pull request can land, before any GitHub
/// call (the shell `land-when-ready`). `Some` is a decision without GitHub: the bot's limit.
async fn wait_for_table(
    bus: &Bus,
    repo: &str,
    number: u64,
    head: &str,
    opts: &gate::Opts,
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
            opts.triaged,
            chrono::Utc::now(),
        ) {
            TableWord::Ask(_) => return Ok(None),
            TableWord::Limit => {
                let line =
                    format!("{repo} #{number}: the review bot reports its usage limit BOTLIMIT");
                return Ok(Some(Outcome::new(Kind::BotLimit, line, false, head)));
            }
            TableWord::NotYet(why) if opts.pinned_main.is_some() => {
                // A fresh verdict cannot change an unresolved thread in the advisory
                // table. Read the live gate now and return its decision to the caller.
                eprintln!("landing helper checking GitHub after table reported {why}");
                return Ok(None);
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
        let Some(h) = bus.state_get(state::KEY_HOLD).await? else {
            return Ok(None);
        };
        if !hold_active(&h.value, chrono::Utc::now()) {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(Some(h.value.trim().to_string()));
        }
        eprintln!("hold until {}: waiting", status_line(h.value.trim()));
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
    let repo = crate::tier::landing_repo(repo)?;
    let who = holder(s, &format!("land {repo}#{number}"));
    let lock = LandLock::acquire(bus, repo, &who, o.lock_wait).await?;
    let pinned = o.sync_pins && s.pin_sources().contains(&repo);
    let held = match land_locked(gh, s, bus, repo, number, head, o, &lock).await {
        // No pins: nothing needs the lock released, so the record goes under it, not
        // under a second wait for it (r6's finding 10 on #254).
        Ok((l, what)) if !pinned && l.outcome.is_landed() => {
            drop_record(bus, repo, number, l.outcome, l.after, &lock)
                .await
                .map(|l| (l, what))
        }
        other => other,
    };
    lock.release().await;
    let (Landing { outcome, mut after }, what) = held?;
    if !pinned {
        return Ok(Landing { outcome, after });
    }
    if outcome.kind() == Kind::Partial {
        after.push(format!(
            "the {} pins are not raised: the same command raises them once the landing is finished",
            s.wrapper
        ));
    }
    if !outcome.is_landed() {
        return Ok(Landing { outcome, after });
    }
    let merge = outcome.merge_commit();
    let po = pins::PinOpts {
        what: format!("{what} ({}#{number})", s.full(repo)),
        trailer: o.trailer.clone(),
        footer: o.footer.clone(),
        ..pins::PinOpts::default()
    };
    // Boxed: a pin pull request is landed by `land` itself.
    let r = match Box::pin(pins::sync(gh, s, Some(bus), &po, false)).await {
        Ok(r) => r,
        Err(e) => {
            let left = format!("the {} pins are", s.wrapper);
            let approved = outcome.approved();
            let outcome = Outcome::partial(repo, number, outcome.head(), merge, &left, e)?
                .approve_if(approved);
            return Ok(Landing { outcome, after });
        }
    };
    after.push(r.line());
    if !r.ok() {
        // The record stays with the pins not done: the same command finishes them.
        let at = merge
            .filter(|m| !m.is_empty())
            .map(|m| format!(" at {}", short(m)))
            .unwrap_or_default();
        let outcome = outcome.into_partial(format!(
            "{repo} #{number} is merged{at}, but the {} pins are not raised ({}); run the same `hgl-ai gh land` again to finish PARTIAL",
            s.wrapper,
            r.line()
        ));
        return Ok(Landing { outcome, after });
    }
    // The pins ran without the landing lock: it is taken again (a new epoch), so the record
    // is deleted under the fence, and only while it is still this landing's.
    let who = holder(s, &format!("land {repo}#{number}: finishing"));
    let lock = match LandLock::acquire(bus, repo, &who, o.lock_wait).await {
        Ok(l) => l,
        Err(e @ (Error::Locked(_) | Error::LeaseLost(_))) => {
            let outcome = Outcome::partial(
                repo,
                number,
                outcome.head(),
                merge,
                &format!("its record {} is", progress::key(repo, number)),
                e,
            )?
            .approve_if(outcome.approved());
            return Ok(Landing { outcome, after });
        }
        Err(e) => return Err(e),
    };
    let r = drop_record(bus, repo, number, outcome, after, &lock).await;
    lock.release().await;
    r
}

/// Every step after the merge is done: delete the landing's record. A failed delete is
/// `PARTIAL`, so a retry deletes it rather than leave it for a later run to find.
async fn drop_record(
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: Outcome,
    mut after: Vec<String>,
    lock: &LandLock,
) -> Result<Landing> {
    // Read under this lock's epoch: a record of another landing (another merge) is left.
    let gone = match progress::read(bus, repo, number).await {
        Ok(None) => Ok(()),
        Ok(Some(p)) if p.merge() != outcome.merge_commit() => {
            after.push(format!(
                "its record {} is another landing's now; left to it",
                progress::key(repo, number)
            ));
            return Ok(Landing { outcome, after });
        }
        Ok(Some(_)) => progress::delete(bus, lock, repo, number).await,
        Err(e) => Err(e),
    };
    if let Err(e) = gone {
        let outcome = Outcome::partial(
            repo,
            number,
            outcome.head(),
            outcome.merge_commit(),
            &format!("its record {} is", progress::key(repo, number)),
            e,
        )?
        .approve_if(outcome.approved());
        return Ok(Landing { outcome, after });
    }
    Ok(Landing { outcome, after })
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
) -> Result<(Landing, String)> {
    let deadline = Instant::now() + o.timeout;
    let gate_opts = with_deadline(s, repo, o, deadline);
    let mut updating_head: Option<String> = None;
    let mut table_read = false;
    let mut shown = String::new();
    let outcome = loop {
        // No GitHub call while `hold` holds (ROLE-19), the entry read included.
        if let Some(until) = wait_for_hold(bus, deadline).await? {
            let outcome = Outcome::new(
                Kind::Hold,
                format!(
                    "{repo} #{number}: hold still active at the deadline (hold until {until}) HOLD"
                ),
                false,
                head,
            );
            let after = Vec::new();
            return Ok((Landing { outcome, after }, String::new()));
        }
        // Read point 1, each attempt: what GitHub and the hub say together. The gate decides
        // on this pull request read, the one the verdict was MERGE on.
        let a = report_wait(
            landing::assess(gh, s, Some(bus), repo, number, head),
            gate_opts.pinned_main.is_some(),
            "pull request and landing record",
        )
        .await;
        let pr = match a.verdict {
            Verdict::Confirmed(m, found) => {
                return confirmed(gh, s, bus, repo, number, m, found, o, lock).await;
            }
            Verdict::Merge(pr) => pr,
            Verdict::Unread(Error::RateLimited(m)) if Instant::now() + o.interval < deadline => {
                eprintln!(
                    "{repo} #{number}: GitHub rate limit ({}); trying again",
                    status_line(&m)
                );
                tokio::time::sleep(o.interval).await;
                continue;
            }
            v => {
                let out = v.outcome(repo, number, head)?;
                if !out.retry || Instant::now() + o.interval >= deadline {
                    break out;
                }
                if out.line != shown {
                    eprintln!("{}", status_line(&out.line));
                    shown = out.line.clone();
                }
                tokio::time::sleep(o.interval).await;
                continue;
            }
        };
        if !table_read {
            table_read = true;
            if let Some(outcome) =
                wait_for_table(bus, repo, number, head, &o.gate, deadline).await?
            {
                let after = Vec::new();
                return Ok((Landing { outcome, after }, String::new()));
            }
            // The table may have taken a while: the hold and the entry read again, so the
            // gate decides on a read just made.
            continue;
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
            gate::evaluate(
                gh,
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
            )
            .await
        };
        let out = match result {
            Ok(out) => out,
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
            updating_head = Some(out.head().to_owned());
        }
        if out.line != shown {
            eprintln!("{}", status_line(&out.line));
            shown = out.line.clone();
        }
        if !out.retry || Instant::now() >= deadline {
            break out;
        }
        if let Some(main) = gate_opts.pinned_main.filter(|_| out.waiting_for_verdict) {
            let main =
                std::str::from_utf8(&main).map_err(|_| crate::invalid("invalid pinned main"))?;
            crate::builds::wait_for_verdicts(
                bus,
                repo,
                number,
                out.head(),
                main,
                &s.gate_rules(repo).verdicts,
                deadline.min(Instant::now() + o.interval).into(),
            )
            .await?;
        } else if Instant::now() + o.interval >= deadline {
            break out;
        } else {
            tokio::time::sleep(o.interval).await;
        }
    };
    settle(gh, s, bus, repo, number, outcome, o, lock).await
}

/// The landing of a merge the verdict confirmed ([`landing::Found`]): its record's steps
/// left are finished (Resumed); with no record and its `landed.log` line, it landed earlier
/// (AlreadyMerged); with neither, merged at the head asked for, its landing is adopted.
#[allow(clippy::too_many_arguments)]
async fn confirmed<G: Gh>(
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
            Some(p),
        ),
        // Only the intent recorded, or nothing: merged, its landing not finished.
        Found::Recorded(p) => (
            format!(
                "{repo} #{number} is merged at {} and its landing was not finished; finishing it MERGED",
                short(m.merge())
            ),
            Some(p),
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
    finish(gh, s, bus, repo, number, outcome, o, lock, prog).await
}

/// The gate's options with the landing's `deadline`, which bounds the poll of an accepted
/// merge (with the lock's lease, taken at the merge: [`crate::merge::until`]).
fn with_deadline(s: &Settings, repo: &str, o: &LandOpts, deadline: Instant) -> gate::Opts {
    gate::Opts {
        merge_until: Some(tokio::time::Instant::from_std(deadline)),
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
async fn settle<G: Gh>(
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
        Kind::Merged => finish(gh, s, bus, repo, number, outcome, o, lock, None).await,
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
    let repo = crate::tier::landing_repo(repo)?;
    let who = holder(s, &format!("merge-if-clean {repo}#{number}"));
    let lock = LandLock::acquire(bus, repo, &who, o.lock_wait).await?;
    let held = merge_locked(gh, s, bus, repo, number, head, o, &lock).await;
    lock.release().await;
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
    // The pins are not this command's: a `PARTIAL` does not name them.
    let o = &LandOpts {
        sync_pins: false,
        ..o.clone()
    };
    let a = landing::assess(gh, s, Some(bus), repo, number, head).await;
    let (Landing { outcome, mut after }, _) = match a.verdict {
        Verdict::Confirmed(m, found) => {
            confirmed(gh, s, bus, repo, number, m, found, o, lock).await?
        }
        Verdict::Merge(pr) => {
            let gate_opts = with_deadline(s, repo, o, Instant::now() + o.timeout);
            let outcome = gate::evaluate(
                gh,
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
            )
            .await?;
            settle(gh, s, bus, repo, number, outcome, o, lock).await?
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
        if s.pin_sources().contains(&repo) {
            after.push(format!(
                "the {} pins are not raised: run `hgl-ai gh pins sync`",
                s.wrapper
            ));
        }
        return drop_record(bus, repo, number, outcome, after, lock).await;
    }
    Ok(Landing { outcome, after })
}

/// The steps after a merge ([`after_merge`]) for `outcome`, from the record `prog`. A step
/// that fails gives `PARTIAL` naming the steps left and the lines of those done, the record
/// kept for the same command to finish them; an unreachable hub stays the error.
#[allow(clippy::too_many_arguments)]
async fn finish<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    outcome: Outcome,
    o: &LandOpts,
    lock: &LandLock,
    prog: Option<Progress>,
) -> Result<(Landing, String)> {
    // No step after a merge without a merge GitHub showed as intended.
    let Some(m) = outcome.landed_merge().cloned() else {
        return Err(Error::Invalid(format!(
            "{repo} #{number}: no confirmed merge to finish ({})",
            outcome.line
        )));
    };
    let merge = m.merge().to_string();
    let mut p = prog.unwrap_or_else(|| Progress::merged(&m));
    let mut after = Vec::new();
    match after_merge(
        gh, s, bus, repo, number, &outcome, &m, o, lock, &mut p, &mut after,
    )
    .await
    {
        Ok(what) => Ok((Landing { outcome, after }, what)),
        Err(e) => {
            let left = left_of(s, repo, Some(&p), o);
            let outcome = Outcome::partial(repo, number, outcome.head(), Some(&merge), &left, e)?
                .approve_if(outcome.approved());
            Ok((Landing { outcome, after }, String::new()))
        }
    }
}

/// The steps after a merge, each under the landing lock and recorded as done in the
/// landing's record as it is done: `landed.log`, `main`, the `landed` notes and their
/// comment. Steps the record (`prog`) shows done are skipped; on a resume the line is not
/// appended twice, the notes carry their first `created_at` (so the hub drops copies) and
/// a comment already posted is not posted again. Also returns what `main` gained.
#[allow(clippy::too_many_arguments)]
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
    let merge = m.merge().to_string();
    let resumed = outcome.kind() == Kind::Resumed;
    p.set_merged(m);
    let merged = format!("{repo} #{number} is merged at {}", short(&merge));
    let mut recorded = false;
    if !p.has(progress::LANDED_LOG) {
        if !progress::landed(bus, repo, number, Some(&merge)).await? {
            let line = review_record::landed_line(gh, s, bus, repo, number, m).await?;
            lock.confirm(&format!(
                "writing {}: {merged}; {}, {} and the landed notes are not written",
                state::KEY_LANDED,
                state::KEY_LANDED,
                state::KEY_MAIN
            ))
            .await?;
            append_landed(bus, repo, number, &merge, &line).await?;
        }
        p.mark(progress::LANDED_LOG);
        progress::write(bus, lock, repo, number, p).await?;
        recorded = true;
    }
    if !p.has(progress::MAIN) {
        let step = format!(
            "writing {}: {merged} and in {}; {} and the landed notes are not written",
            state::KEY_MAIN,
            state::KEY_LANDED,
            state::KEY_MAIN
        );
        // The key's revision, then GitHub (the lease confirmed before each request), then
        // a compare-and-set: no older reading overwrites a newer one.
        put_main(gh, s, bus, Some(lock), &step).await?;
        p.mark(progress::MAIN);
        progress::write(bus, lock, repo, number, p).await?;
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
    let pr = gate::fetch_pr(gh, s, repo, number).await?;
    let what = o.what.clone().unwrap_or_else(|| pr.title.clone());
    let notify = o.notify && !p.has(progress::NOTES);
    let comment = o.comment && !p.has(progress::COMMENT);
    if !notify && !comment {
        return Ok(what);
    }
    let task = p.task.or(o.closes);
    let trees = if task.is_none() || (notify && o.seats.is_empty()) {
        bus.trees().await?
    } else {
        Vec::new()
    };
    let task = task.unwrap_or_else(|| state::pr_task(&trees, repo, &pr.branch, number));
    let body = state::landed_body(
        &s.controller_runtime,
        repo,
        number,
        &merge,
        &what,
        (task != number).then_some(task),
    );
    if notify {
        let seats = if o.seats.is_empty() {
            author_seats(
                gh,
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
        let at = p.notes_at.clone().unwrap_or_else(utc_now_stamp);
        if p.task.is_none() || p.notes_at.is_none() {
            lock.confirm("recording the task for the landed notes")
                .await?;
            p.task = Some(task);
            p.notes_at = Some(at.clone());
            progress::write(bus, lock, repo, number, p).await?;
        }
        lock.confirm(&format!(
            "sending the landed notes: {merged} and recorded in {} and {}",
            state::KEY_LANDED,
            state::KEY_MAIN
        ))
        .await?;
        after.extend(
            send_landed(
                s,
                bus,
                repo,
                number,
                task,
                outcome.head(),
                &merge,
                &body,
                &seats,
                &at,
            )
            .await?,
        );
        p.mark(progress::NOTES);
        progress::write(bus, lock, repo, number, p).await?;
    }
    if comment {
        let first = body.lines().next().unwrap_or_default();
        if resumed && commented(gh, s, repo, number, first).await? {
            after.push(format!("commented on {repo}#{number} earlier"));
        } else {
            let path = format!("repos/{}/issues/{number}/comments", s.full(repo));
            exec::write(gh, "POST", &path, &[("body", &body)]).await?;
            after.push(format!("commented on {repo}#{number}"));
        }
        p.mark(progress::COMMENT);
        progress::write(bus, lock, repo, number, p).await?;
    }
    Ok(what)
}

/// Whether the pull request has a comment whose first line is `first`.
async fn commented<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    number: u64,
    first: &str,
) -> Result<bool> {
    let list = exec::get_list(
        gh,
        &format!(
            "repos/{}/issues/{number}/comments?per_page=100",
            s.full(repo)
        ),
    )
    .await?;
    Ok(has_first_line(&list, &s.note_authors, first))
}

/// Whether a note author's comment among the REST `comments` has the first line `first`; a
/// stranger's copy of the line does not count, or it could stop the landing's comment.
fn has_first_line(comments: &[serde_json::Value], authors: &[String], first: &str) -> bool {
    let comments: Vec<Comment> = comments.iter().map(Comment::from_rest).collect();
    by_note_authors(&comments, authors)
        .iter()
        .any(|c| c.body.lines().next().map(str::trim) == Some(first.trim()))
}

/// The seats that signed a note author's `Ready` comment among the REST `comments`; a
/// stranger's `[codex] (w1) Ready` names no seat.
fn note_signers(comments: &[serde_json::Value], authors: &[String]) -> Vec<String> {
    let comments: Vec<Comment> = comments.iter().map(Comment::from_rest).collect();
    ready_signers(&by_note_authors(&comments, authors))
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
    let repo = crate::tier::landing_repo(repo)?;
    // The verdict the run would have on entry, then (on MERGE) the gate's dry run.
    let mut after = Vec::new();
    let a = landing::assess(gh, s, bus, repo, number, head).await;
    let read = a.pr.clone();
    let outcome = match a.verdict {
        Verdict::Merge(pr) => {
            gate::evaluate(
                gh, s, bus, repo, number, head, pr, &o.gate, false, None, None,
            )
            .await?
        }
        Verdict::Confirmed(m, found) => {
            match &found {
                Found::Logged => after.push(format!(
                    "landed earlier: {repo} #{number} is in {}",
                    state::KEY_LANDED
                )),
                Found::Recorded(_) | Found::Unrecorded => {
                    let done = match &found {
                        Found::Recorded(p) => p.done.clone(),
                        _ => Vec::new(),
                    };
                    let left: Vec<&str> = [
                        progress::LANDED_LOG,
                        progress::MAIN,
                        progress::NOTES,
                        progress::COMMENT,
                    ]
                    .into_iter()
                    .filter(|s| !done.iter().any(|d| d == s))
                    .collect();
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
                (None, Some(bus)) => state::pr_task(&bus.trees().await?, repo, &pr.branch, number),
                (None, None) => number,
            };
            after.push(format!(
                "would send landed for {repo}-{task} to {to} and to all"
            ));
        }
        if o.comment {
            after.push(format!("would comment on {repo}#{number}"));
        }
        if o.sync_pins && s.pin_sources().contains(&repo) {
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
    let merged = format!("{repo} #{number} is merged at {}", short(merge));
    if let Some(l) = lock {
        l.confirm(&format!(
            "writing {}: {merged}; {}, {} and the landed notes are not written",
            state::KEY_LANDED,
            state::KEY_LANDED,
            state::KEY_MAIN
        ))
        .await?;
    }
    let line = state::landed_line(&utc_now_stamp(), repo, number, merge);
    append_landed(bus, repo, number, merge, &line).await?;
    let step = format!(
        "writing {}: {merged} and in {}; {} and the landed notes are not written",
        state::KEY_MAIN,
        state::KEY_LANDED,
        state::KEY_MAIN
    );
    put_main(gh, s, bus, lock, &step).await?;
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
    main_text_guarded(gh, s, &async || Ok(())).await
}

/// [`main_text`], with `guard` passed before each GitHub request, a retry's included.
async fn main_text_guarded<G: Gh>(
    gh: &G,
    s: &Settings,
    guard: &impl AsyncFn() -> Result<()>,
) -> Result<String> {
    let mut mains = Vec::new();
    for repo in &s.repos {
        if let Some(sha) = main_of(gh, s, repo, guard).await? {
            mains.push((repo.clone(), sha));
        }
    }
    let mut pinned = Vec::new();
    for p in &s.pins {
        guard().await?;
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

/// Write `main` from GitHub ([`store::put_fresh`]) under the landing's guard: before each
/// GitHub request, a retry's included, no hold (ROLE-19) and, under a landing lock, the
/// lease still ours (r6's finding 8 on #254). A hold or a lost lease stops the step.
async fn put_main<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lock: Option<&LandLock>,
    step: &str,
) -> Result<u64> {
    let guard = async || {
        if let Some(h) = bus.state_get(state::KEY_HOLD).await?
            && hold_active(&h.value, chrono::Utc::now())
        {
            return Err(Error::Hold(format!(
                "hold until {}: no GitHub request; stopped before {step}",
                h.value.trim().chars().take(64).collect::<String>()
            )));
        }
        if let Some(l) = lock {
            l.confirm(step).await?;
        }
        Ok(())
    };
    store::put_fresh(bus, state::KEY_MAIN, || main_text_guarded(gh, s, &guard)).await
}

async fn main_of<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    guard: &impl AsyncFn() -> Result<()>,
) -> Result<Option<String>> {
    let mut pause = s.api_retry;
    let mut tries = 0;
    loop {
        tries += 1;
        guard().await?;
        match gate::main_head(gh, s, repo).await {
            Ok(sha) => return Ok(Some(sha)),
            Err(e @ (Error::RateLimited(_) | Error::Auth(_))) => return Err(e),
            Err(e) if exec::is_not_found(&e) => {
                eprintln!(
                    "{repo}: no main ({}); left out of {}",
                    status_line(&e.to_string()),
                    state::KEY_MAIN
                );
                return Ok(None);
            }
            Err(e) if tries < MAIN_TRIES => {
                eprintln!(
                    "{repo}: reading main: {}; trying again in {pause:?}",
                    status_line(&e.to_string())
                );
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
    let known: Vec<String> = bus
        .hosts()
        .await?
        .iter()
        .flat_map(|h| h.seats.iter().map(|r| r.seat.to_string()))
        .collect();
    let list = exec::get_list(
        gh,
        &format!(
            "repos/{}/issues/{number}/comments?per_page=100",
            s.full(repo)
        ),
    )
    .await?;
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
        &note_signers(&list, &s.note_authors),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn send_landed(
    s: &Settings,
    bus: &Bus,
    repo: &str,
    number: u64,
    task: u64,
    head: &str,
    merge: &str,
    body: &str,
    seats: &[Seat],
    created_at: &str,
) -> Result<Vec<String>> {
    let mut sent = Vec::new();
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
            n.base = Some(merge.to_string());
            bus.send(&n).await?;
            sent.push(format!("sent landed for {repo}-{task} to {seat}"));
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_note_authors_comments_name_seats_or_count_as_posted() {
        let c = |login: &str, body: &str| serde_json::json!({"user": {"login": login}, "body": body, "created_at": "x"});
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
    use crate::exec::fake::FakeGh;
    use crate::testutil::{fixture, settings, without_receipts};

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    /// `main` never leaves a repository out on a failure a retry may cure (Carbon's #5): it
    /// is read again, then the whole text fails; only a repository with no `main` is left out.
    #[tokio::test]
    async fn main_is_whole_or_not_written() {
        let mut s = settings();
        s.repos = vec!["alpha".into(), "beta".into()];
        s.pins = vec![];
        let sha = |c: char| {
            format!(
                "{{\"object\":{{\"sha\":\"{}\"}}}}",
                c.to_string().repeat(40)
            )
        };
        // One 502, then an answer.
        let gh = FakeGh::default()
            .on("alpha/git/ref/heads/main", &sha('a'))
            .push_fail_once("beta/git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .on("beta/git/ref/heads/main", &sha('b'));
        let t = main_text(&gh, &s).await.unwrap();
        assert!(t.contains(&format!("alpha main {}", "a".repeat(40))), "{t}");
        assert!(t.contains(&format!("beta main {}", "b".repeat(40))), "{t}");
        // Failing every time: no text, not a text without beta.
        let gh = FakeGh::default()
            .on("alpha/git/ref/heads/main", &sha('a'))
            .fail("beta/git/ref/heads/main", "gh: Server Error (HTTP 502)");
        let e = main_text(&gh, &s).await.unwrap_err();
        assert!(e.to_string().contains("HTTP 502"), "{e}");
        assert_eq!(
            gh.calls().iter().filter(|c| c.contains("beta/")).count(),
            3,
            "tried three times"
        );
        // A repository with no main is left out.
        let gh = FakeGh::default()
            .on("alpha/git/ref/heads/main", &sha('a'))
            .fail("beta/git/ref/heads/main", "gh: Not Found (HTTP 404)");
        let t = main_text(&gh, &s).await.unwrap();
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
            "landed.log, main, the landed notes and the comment are"
        );
        let mut p = Progress::recorded(HEAD, Some("m"));
        p.mark(progress::LANDED_LOG);
        p.mark(progress::MAIN);
        assert_eq!(
            left_of(Some(&p), &o),
            "the landed notes and the comment are"
        );
        p.mark(progress::NOTES);
        assert_eq!(left_of(Some(&p), &o), "the comment is");
        p.mark(progress::COMMENT);
        assert_eq!(left_of(Some(&p), &o), "its record is");
        let quiet = LandOpts {
            notify: false,
            comment: false,
            ..LandOpts::default()
        };
        assert_eq!(left_of(None, &quiet), "landed.log and main are");
        // The gate's `PARTIAL` right after the merge names the same steps.
        let g = with_deadline(&s, "alpha", &quiet, Instant::now()).after;
        assert_eq!(
            gate::left_of(None, g, &s.wrapper),
            "landed.log and main are"
        );
        // A repository the wrapper's pins follow: `gh land` raises them too.
        assert_eq!(
            super::left_of(&s, "hgl-compiler", Some(&p), &o),
            "the hgl-project pins are"
        );
        assert_eq!(
            super::left_of(&s, "hgl-compiler", None, &quiet),
            "landed.log, main and the hgl-project pins are"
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
        let main = format!("{{\"object\":{{\"sha\":\"{}\"}}}}", "0a".repeat(20));
        let gh = crate::exec::ReadOnly(
            FakeGh::default()
                .on("pulls/7/files", &fixture("pr-files.json"))
                .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
                .on("pulls/7", &fixture("pr-open.json"))
                .on("issues/7/comments", &fixture("comments-clean.json"))
                .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
                .on("check-runs", "{\"check_runs\":[]}")
                .on("/status?per_page", "{\"statuses\":[]}")
                .on("git/ref/heads/main", &main)
                .on("graphql", "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"nodes\":[]}}}}}"),
        );
        // Without a hub, no receipt can be read: blocked, saying so.
        let l = plan(
            &gh,
            &settings(),
            None,
            "hgl_spec",
            7,
            HEAD,
            &LandOpts::default(),
        )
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
        let s = without_receipts(settings(), &["hgl_spec", "hgl-compiler"]);
        let l = plan(&gh, &s, None, "hgl_spec", 7, HEAD, &LandOpts::default())
            .await
            .unwrap();
        assert_eq!(l.outcome.kind(), Kind::WouldMerge, "{}", l.outcome.line);
        assert_eq!(l.after.len(), 3, "{:?}", l.after);
        assert!(
            l.after[1].contains("landed for hgl_spec-7"),
            "{:?}",
            l.after
        );
        let l = plan(
            &gh,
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
    }
}

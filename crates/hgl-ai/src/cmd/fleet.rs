//! `hgl-ai fleet capability`: the capability rows on the hub (hgl-ai#1069). One cell
//! per seat and role; an implementor or reviewer cell also names a complexity and a
//! risk, and a cell may add a model family as a further rule. The table is revisioned
//! (each cell keeps its KV revisions) and every change is recorded in `decisions.log`
//! with its reason. Only the controller's and the owner's (the console's) hub
//! credentials write; every role reads.
//!
//! Every decision record goes through a pending record in `HGL_CAPS` first — the
//! broker-authorised write that backs the `decisions.log` line — and a retry after a
//! lost append finishes the original pending line instead of re-applying its
//! mutation, so an intervening writer's newer change is never overwritten.

use anyhow::{Context as _, ensure};
use hgl_ai_bus::{Bus, BusError, Credential, read_credential};
use hgl_ai_owner as owner;
use hgl_ai_proto::{
    CAP_VERSION, Capability, Complexity, Family, Risk, Role, Seat, cap_key, check_reason,
    pending_key, utc_now_stamp,
};
use serde::Serialize;

use super::{Ctx, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Capability rows: which seat holds which role.
    Capability {
        #[command(subcommand)]
        cmd: CapCmd,
    },
}

#[derive(clap::Subcommand)]
enum CapCmd {
    /// Set one capability cell, recording the change with its reason.
    Set {
        seat: Seat,
        role: Role,
        /// The task complexity this seat can take (an implementor or reviewer cell).
        #[arg(long, value_name = "C")]
        complexity: Option<Complexity>,
        /// The task risk this seat can take (an implementor or reviewer cell).
        #[arg(long, value_name = "R")]
        risk: Option<Risk>,
        /// A further rule: the model family the capability binds.
        #[arg(long, value_name = "F")]
        family: Option<Family>,
        /// Why, one line: recorded in `decisions.log`.
        #[arg(long)]
        reason: String,
    },
    /// Remove one capability cell, recording the change with its reason.
    Unset {
        seat: Seat,
        role: Role,
        /// Why, one line: recorded in `decisions.log`.
        #[arg(long)]
        reason: String,
    },
    /// The whole table, one cell per line.
    List,
}

/// What a list row prints: the cell and its revision.
#[derive(Serialize)]
struct Row {
    #[serde(flatten)]
    cell: Capability,
    revision: u64,
}

async fn writer_bus(ctx: &Ctx) -> anyhow::Result<Bus> {
    let cfg = ctx.load_config()?;
    let cred = read_credential(&cfg.token_file()?)?;
    ensure!(
        matches!(&cred, Some(Credential::Nkey { role, .. }) if matches!(role.as_deref(), Some("controller" | "console"))),
        "fleet capability writes need the controller's or the owner's hub credential \
         (HGL_AI_HUB_CREDENTIAL): a hub user of role `controller` or `console`"
    );
    Ok(Bus::connect_with(&cfg.hub.url, cred).await?)
}

fn check_reason_arg(reason: &str) -> anyhow::Result<()> {
    check_reason(reason).map_err(|e| anyhow::anyhow!("{e}"))
}

/// A lost compare-and-set is a gate not satisfied (exit status 3).
fn conflict_is_not_ready(key: &str, e: BusError) -> anyhow::Error {
    match e {
        BusError::Conflict { .. } => NotReady(format!(
            "another writer changed {key}; read it and try again"
        ))
        .into(),
        other => other.into(),
    }
}

fn cell(
    seat: Seat,
    role: Role,
    complexity: Option<Complexity>,
    risk: Option<Risk>,
    family: Option<Family>,
) -> anyhow::Result<Capability> {
    let cell = Capability {
        v: CAP_VERSION,
        seat,
        role,
        complexity,
        risk,
        family,
    };
    cell.check().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(cell)
}

/// `[complexity; risk] family claude`, or nothing: the cell's extras.
fn describe(cell: &Capability) -> String {
    let mut parts = Vec::new();
    if let (Some(complexity), Some(risk)) = (cell.complexity, cell.risk) {
        parts.push(format!("[{complexity}; {risk}]"));
    }
    if let Some(family) = cell.family {
        parts.push(format!("family {family}"));
    }
    parts.join(" ")
}

/// The marker of one change in `decisions.log`: a recorded line is exactly
/// `<stamp> {marker}`. A set names the revision it produced; an unset names its
/// delete's revision when the cell ever existed. A later change of the same cell
/// is its own revision, so it still records its own decision.
fn marker(verb: &str, seat: &Seat, role: Role, revision: Option<u64>, reason: &str) -> String {
    match revision {
        Some(r) => format!("capability {verb} {seat} {role} (revision {r}): {reason}"),
        None => format!("capability {verb} {seat} {role}: {reason}"),
    }
}

/// `capability <verb> <seat> <role> [ (revision N) ]: <reason>` as its parts, the
/// revision dropped: one decision's markers match however the cell's revisions
/// moved between the attempts.
fn marker_parts(marker: &str) -> Option<(&str, &str, &str, &str)> {
    let body = marker.strip_prefix("capability ")?;
    let (verb, rest) = body.split_once(' ')?;
    if !matches!(verb, "set" | "unset") {
        return None;
    }
    let (seat, rest) = rest.split_once(' ')?;
    // The role runs to the next space or the colon: a marker without a revision
    // has none between the role and its reason.
    let end = rest.find([' ', ':'])?;
    let (role, rest) = rest.split_at(end);
    let rest = rest.strip_prefix(' ').or_else(|| rest.strip_prefix(": "))?;
    let reason = match rest.strip_prefix("(revision ") {
        Some(t) => t.split_once("): ")?.1,
        None => rest,
    };
    Some((verb, seat, role, reason))
}

/// Whether two decision markers name one decision, revisions aside.
fn same_decision(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (marker_parts(a), marker_parts(b)),
            (Some(x), Some(y)) if x == y
        )
}

/// The marker of a stamped decision line: everything after its stamp.
fn line_marker(line: &str) -> &str {
    line.split_once(' ').map_or(line, |(_, m)| m)
}

/// Append one decision line unless its marker is already recorded; the check runs
/// inside the log's compare-and-set loop, so concurrent writers of lines with
/// different stamps but one meaning converge on one record.
async fn record(bus: &Bus, line: &str) -> anyhow::Result<()> {
    let marker = line_marker(line);
    let matches = |stored: &str| {
        stored.split_once(' ').is_some_and(|(stamp, rest)| {
            hgl_ai_proto::parse_stamp(stamp).is_some() && rest == marker
        })
    };
    owner::decision_append_unless(bus, line, &matches).await?;
    Ok(())
}

/// One unique token for a pending-decision key: the time, the process and a
/// counter, hashed.
fn pending_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(t);
    h.write_u32(std::process::id());
    h.write_u64(n);
    format!("{:016x}", h.finish())
}

/// Persist one pending decision and return its key: the create is the
/// broker-authorised `HGL_CAPS` write that backs every `decisions.log` record.
async fn put_pending(bus: &Bus, seat: &Seat, role: Role, line: &str) -> anyhow::Result<String> {
    for _ in 0..8 {
        let key = pending_key(seat, role, &pending_token());
        match bus.caps_pending_put(&key, line).await {
            Ok(_) => return Ok(key),
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("the pending-decision key kept colliding")
}

/// Persist the pending decision, append it to `decisions.log` and clear the record.
async fn decide(bus: &Bus, seat: &Seat, role: Role, line: &str) -> anyhow::Result<()> {
    let key = put_pending(bus, seat, role, line).await?;
    record(bus, line)
        .await
        .context("recording the decision in decisions.log; retry this command")?;
    bus.caps_pending_del(&key)
        .await
        .context("clearing the decision record; retry this command")
}

/// Record every pending decision on this cell, removing the ones this command made
/// and leaving the others for their own retry. Returns whether one of this
/// command's pendings was recovered: the retry then finishes the original append
/// and never re-applies a mutation another writer superseded.
async fn recover(bus: &Bus, seat: &Seat, role: Role, match_marker: &str) -> anyhow::Result<bool> {
    let pendings = bus.caps_pendings(seat, role).await?;
    let mut recovered = false;
    for (key, line) in pendings {
        record(bus, &line)
            .await
            .context("recording the pending decision in decisions.log; retry this command")?;
        if same_decision(line_marker(&line), match_marker) {
            bus.caps_pending_del(&key)
                .await
                .context("clearing the pending decision; retry this command")?;
            recovered = true;
        }
    }
    Ok(recovered)
}

async fn set(bus: &Bus, want: &Capability, reason: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(&want.seat, want.role);
    let match_marker = marker("set", &want.seat, want.role, Some(0), reason);
    if recover(bus, &want.seat, want.role, &match_marker).await? {
        // The earlier attempt's decision is now recorded; never overwrite a change
        // another writer made since.
        let (current, _) = bus.caps_last(&key).await?;
        if let Some(entry) = &current
            && entry.cell == *want
        {
            println!("unchanged: revision {}", entry.revision);
            return Ok(());
        }
        return Err(NotReady(
            "an earlier attempt's decision was unfinished and is now recorded; \
             the cell changed since — read it and set again"
                .to_string(),
        )
        .into());
    }
    // `caps_last` keeps a purged cell's revision, so a cell re-set after an unset
    // replaces the purge marker instead of colliding with it.
    let (current, revision) = bus.caps_last(&key).await?;
    if let Some(entry) = &current
        && entry.cell == *want
    {
        // The cell already holds this: an unchanged set still records the decision
        // (once), and a retry after a lost decision write finishes it.
        let line = format!(
            "{} {}",
            utc_now_stamp(),
            marker("set", &want.seat, want.role, Some(entry.revision), reason)
        );
        decide(bus, &want.seat, want.role, &line).await?;
        println!("unchanged: revision {}", entry.revision);
        return Ok(());
    }
    let revision = bus
        .caps_update(want, revision)
        .await
        .map_err(|e| conflict_is_not_ready(&key, e))?;
    let line = format!(
        "{} {}",
        utc_now_stamp(),
        marker("set", &want.seat, want.role, Some(revision), reason)
    );
    decide(bus, &want.seat, want.role, &line).await?;
    println!("revision {revision}");
    Ok(())
}

async fn unset(bus: &Bus, seat: &Seat, role: Role, reason: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(seat, role);
    let match_marker = marker("unset", seat, role, Some(0), reason);
    if recover(bus, seat, role, &match_marker).await? {
        // The earlier attempt's decision is now recorded; never purge a cell another
        // writer set again since.
        let (current, _) = bus.caps_last(&key).await?;
        match current {
            None => {
                println!("unset");
                return Ok(());
            }
            Some(_) => {
                return Err(NotReady(
                    "an earlier attempt's decision was unfinished and is now recorded; \
                     the cell was set again since — read it and unset again"
                        .to_string(),
                )
                .into());
            }
        }
    }
    let (current, revision) = bus.caps_last(&key).await?;
    match current {
        None => {
            // The cell is gone: the change stands; a retry after a lost decision write
            // only finishes the record. The marker names the delete's revision when the
            // cell ever existed, so a later distinct unset of the same cell is its own
            // decision.
            let line = format!(
                "{} {}",
                utc_now_stamp(),
                marker(
                    "unset",
                    seat,
                    role,
                    (revision > 0).then_some(revision),
                    reason
                )
            );
            decide(bus, seat, role, &line).await?;
            println!("unset");
            Ok(())
        }
        Some(_) => {
            let revision = bus
                .caps_purge(&key, revision)
                .await
                .map_err(|e| conflict_is_not_ready(&key, e))?;
            let line = format!(
                "{} {}",
                utc_now_stamp(),
                marker("unset", seat, role, Some(revision), reason)
            );
            decide(bus, seat, role, &line).await?;
            println!("unset");
            Ok(())
        }
    }
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Capability { cmd: CapCmd::List } => {
            let bus = Bus::connect(&ctx.load_config()?).await?;
            let rows = bus.caps_list().await?;
            if ctx.json {
                let rows: Vec<Row> = rows
                    .into_iter()
                    .map(|e| Row {
                        cell: e.cell,
                        revision: e.revision,
                    })
                    .collect();
                println!("{}", serde_json::to_string(&rows)?);
            } else if rows.is_empty() {
                println!("no capability rows");
            } else {
                for e in rows {
                    let mut line = format!("{:<32} {:<12}", e.cell.seat, e.cell.role);
                    let d = describe(&e.cell);
                    if !d.is_empty() {
                        line.push_str(&format!(" {d}"));
                    }
                    line.push_str(&format!(" (revision {})", e.revision));
                    println!("{line}");
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Capability {
            cmd:
                CapCmd::Set {
                    seat,
                    role,
                    complexity,
                    risk,
                    family,
                    reason,
                },
        } => {
            check_reason_arg(&reason)?;
            let want = cell(seat, role, complexity, risk, family)?;
            let bus = writer_bus(ctx).await?;
            set(&bus, &want, &reason).await?;
            Ok(EXIT_OK)
        }
        Cmd::Capability {
            cmd: CapCmd::Unset { seat, role, reason },
        } => {
            check_reason_arg(&reason)?;
            let bus = writer_bus(ctx).await?;
            unset(&bus, &seat, role, &reason).await?;
            Ok(EXIT_OK)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_name_the_change_the_revision_and_the_reason() {
        let seat = Seat::new("w5").unwrap();
        assert_eq!(
            marker("set", &seat, Role::Implementor, Some(3), "scarcity"),
            "capability set w5 implementor (revision 3): scarcity"
        );
        assert_eq!(
            marker("unset", &seat, Role::Architect, Some(6), "pool change"),
            "capability unset w5 architect (revision 6): pool change"
        );
        // A cell that never existed has no revision to name.
        assert_eq!(
            marker("unset", &seat, Role::Architect, None, "pool change"),
            "capability unset w5 architect: pool change"
        );
    }

    #[test]
    fn one_decision_matches_however_its_revisions_moved() {
        let seat = Seat::new("w5").unwrap();
        let set5 = marker("set", &seat, Role::Implementor, Some(5), "scarcity");
        let set6 = marker("set", &seat, Role::Implementor, Some(6), "scarcity");
        assert_ne!(set5, set6);
        assert!(same_decision(&set5, &set6), "the retry matches its pending");
        assert!(!same_decision(&set5, &set6.replace("scarcity", "other")));
        assert!(!same_decision(
            &set5,
            &marker("unset", &seat, Role::Implementor, Some(5), "scarcity")
        ));
        assert!(!same_decision(
            &set5,
            &marker(
                "set",
                &Seat::new("r13").unwrap(),
                Role::Reviewer,
                Some(5),
                "scarcity"
            )
        ));
        // The marker without a revision matches the same decision with one.
        let bare = marker("unset", &seat, Role::Implementor, None, "scarcity");
        assert!(same_decision(
            &bare,
            &marker("unset", &seat, Role::Implementor, Some(6), "scarcity")
        ));
        assert_eq!(
            marker_parts(&set5),
            Some(("set", "w5", "implementor", "scarcity"))
        );
        assert_eq!(marker_parts("not a marker"), None);
    }

    #[test]
    fn line_markers_split_the_stamp_off() {
        let seat = Seat::new("w5").unwrap();
        let marker = marker("set", &seat, Role::Implementor, Some(5), "scarcity");
        assert_eq!(line_marker(&format!("20261206T041100Z {marker}")), marker);
    }

    #[test]
    fn describe_shows_grade_and_family_only_when_present() {
        let seat = Seat::new("w5").unwrap();
        assert_eq!(
            describe(&Capability {
                v: CAP_VERSION,
                seat: seat.clone(),
                role: Role::Implementor,
                complexity: Some(Complexity::Complex),
                risk: Some(Risk::Any),
                family: Some(Family::Claude),
            }),
            "[complex; any] family claude"
        );
        assert_eq!(
            describe(&Capability {
                v: CAP_VERSION,
                seat,
                role: Role::Architect,
                complexity: None,
                risk: None,
                family: None,
            }),
            ""
        );
    }

    #[test]
    fn reasons_are_one_bounded_line() {
        assert!(check_reason_arg("scarcity").is_ok());
        assert!(check_reason_arg("").is_err());
        assert!(check_reason_arg(&"a".repeat(hgl_ai_proto::CAP_REASON_MAX + 1)).is_err());
    }
}

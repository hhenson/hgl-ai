//! `hgl-ai fleet capability`: the capability rows on the hub (hgl-ai#1069). One cell
//! per seat and role; an implementor or reviewer cell also names a complexity and a
//! risk, and a cell may add a model family as a further rule. The table is revisioned
//! (each cell keeps its KV revisions) and every change is recorded in `decisions.log`
//! with its reason. Only the controller's and the owner's (the console's) hub
//! credentials write; every role reads.

use anyhow::{Context as _, ensure};
use hgl_ai_bus::{Bus, BusError, Credential, read_credential};
use hgl_ai_owner as owner;
use hgl_ai_proto::{
    CAP_VERSION, Capability, Complexity, Family, Risk, Role, Seat, cap_key, check_reason,
    utc_now_stamp,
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

/// Whether `decisions.log` already holds this change: a retried command converges on
/// one line per decision, even though each attempt stamps the line anew.
async fn decision_recorded(bus: &Bus, marker: &str) -> anyhow::Result<bool> {
    let lines = owner::decisions_tail(bus, owner::DECISIONS_KEEP)
        .await
        .context("reading decisions.log; retry this command")?;
    Ok(lines.iter().any(|l| {
        l.split_once(' ').is_some_and(|(stamp, rest)| {
            hgl_ai_proto::parse_stamp(stamp).is_some() && rest == marker
        })
    }))
}

/// Publish the change with its reason, once.
async fn record_decision(bus: &Bus, marker: &str) -> anyhow::Result<()> {
    if decision_recorded(bus, marker).await? {
        return Ok(());
    }
    let line = format!("{} {marker}", utc_now_stamp());
    owner::decision_once(bus, &line)
        .await
        .context("recording the decision in decisions.log; retry this command")
}

async fn set(bus: &Bus, want: &Capability, reason: &str) -> anyhow::Result<()> {
    let key = cap_key(&want.seat, want.role);
    // `caps_last` keeps a purged cell's revision, so a cell re-set after an unset
    // replaces the purge marker instead of colliding with it.
    let (current, revision) = bus.caps_last(&key).await?;
    if let Some(entry) = &current
        && entry.cell == *want
    {
        // The cell already holds this: an unchanged set still records the decision
        // (once), and a retry after a lost decision write finishes it.
        record_decision(
            bus,
            &marker("set", &want.seat, want.role, Some(entry.revision), reason),
        )
        .await?;
        println!("unchanged: revision {}", entry.revision);
        return Ok(());
    }
    let revision = bus
        .caps_update(want, revision)
        .await
        .map_err(|e| conflict_is_not_ready(&key, e))?;
    record_decision(
        bus,
        &marker("set", &want.seat, want.role, Some(revision), reason),
    )
    .await?;
    println!("revision {revision}");
    Ok(())
}

async fn unset(bus: &Bus, seat: &Seat, role: Role, reason: &str) -> anyhow::Result<()> {
    let key = cap_key(seat, role);
    let (current, revision) = bus.caps_last(&key).await?;
    match current {
        None => {
            // The cell is gone: the change stands; a retry after a lost decision write
            // only finishes the record. The marker names the delete's revision when the
            // cell ever existed, so a later distinct unset of the same cell is its own
            // decision, and the retry finds the same marker to converge on.
            let marker = marker(
                "unset",
                seat,
                role,
                (revision > 0).then_some(revision),
                reason,
            );
            record_decision(bus, &marker).await?;
            println!("unset");
            Ok(())
        }
        Some(_) => {
            let revision = bus
                .caps_purge(&key, revision)
                .await
                .map_err(|e| conflict_is_not_ready(&key, e))?;
            let marker = marker("unset", seat, role, Some(revision), reason);
            record_decision(bus, &marker).await?;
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

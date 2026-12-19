//! `hgl-ai fleet capability`: the capability rows on the hub (hgl-ai#1069). One cell
//! per seat and role; an implementor or reviewer cell also names a complexity and a
//! risk, and a cell may add a model family as a further rule. The table is revisioned
//! (each cell keeps its KV revisions) and every change is recorded in `decisions.log`
//! with its reason. Only the controller's and the owner's (the console's) hub
//! credentials write; every role reads.
//!
//! A change and its reason are one write, as screen rules do it: the message that
//! sets or removes a cell carries the decision's stamp and reason, marked until its
//! line is in `decisions.log`. `Bus::caps_set` and `Bus::caps_unset` hold the whole
//! step — finish any marked message on the cell, write with the mark, log, clear —
//! so a later writer (the console's) cannot skip a step. A request that changes
//! nothing writes nothing.
//!
//! A change may carry `--if-revision N` (hgl-ai#1191), as `state put` does: it is
//! written only when the cell's newest revision is N (0: never written). A stale
//! command whose wanted state already holds (a retry of one that succeeded) reports
//! `unchanged`; any other stale command changes nothing and exits 3 naming the
//! revision that holds the cell now.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context as _, ensure};
use hgl_ai_build::fleet_health::{self, Finding};
use hgl_ai_bus::{Bus, BusError, Credential, read_credential};
use hgl_ai_config::{Config, pool_migration::PoolMigration};
use hgl_ai_proto::{
    CAP_VERSION, CAPS_POOL_MIGRATION_KEY, Capability, Complexity, Family, Risk, Role, Seat,
    cap_key, check_reason,
};
use serde::Serialize;

use super::{Ctx, EXIT_FAIL, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Check bridge coverage, builder health and overdue builds.
    Health,
    /// List idle implementor seats against free repository slots; changes nothing.
    Idle,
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
        /// Write only if the cell's newest revision is N (0: never written);
        /// exit status 3 when another writer got there first.
        #[arg(long, value_name = "N")]
        if_revision: Option<u64>,
        /// Why, one line: recorded in `decisions.log`.
        #[arg(long)]
        reason: String,
    },
    /// Remove one capability cell, recording the change with its reason.
    Unset {
        seat: Seat,
        role: Role,
        /// Write only if the cell's newest revision is N (0: never written);
        /// exit status 3 when another writer got there first.
        #[arg(long, value_name = "N")]
        if_revision: Option<u64>,
        /// Why, one line: recorded in `decisions.log`.
        #[arg(long)]
        reason: String,
    },
    /// The whole table, one cell per line.
    List,
    /// Preview the controller and lander pool conversion as JSON.
    MigratePools {
        /// The lander's configuration. Global --config selects the controller's.
        #[arg(long)]
        lander_config: PathBuf,
        /// Stage the generated grid on the hub for inspection.
        #[arg(long, requires = "reason")]
        apply: bool,
        /// Revision read from staged-pools. Omit when publishing for the first time.
        #[arg(long, requires = "apply")]
        if_revision: Option<u64>,
        /// One-line reason recorded in decisions.log.
        #[arg(long, requires = "apply")]
        reason: Option<String>,
    },
    /// Read the staged pool conversion and its revision as JSON.
    StagedPools,
}

/// What a list row prints: the cell and its revision.
#[derive(Serialize)]
struct Row {
    #[serde(flatten)]
    cell: Capability,
    revision: u64,
}

async fn writer_bus(cfg: &Config) -> anyhow::Result<Bus> {
    let cred = read_credential(&cfg.token_file()?)?;
    ensure!(
        matches!(&cred, Some(Credential::Nkey { role, .. }) if matches!(role.as_deref(), Some("controller" | "console"))),
        "fleet capability writes need the controller's or the owner's hub credential \
         (HGL_AI_HUB_CREDENTIAL): a hub user of role `controller` or `console`"
    );
    Ok(Bus::connect_configured(cfg, cred).await?)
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

/// A stale `--if-revision` is the same gate (exit status 3), naming the revision
/// that holds the cell now (hgl-ai#1191).
fn stale_is_not_ready(key: &str, expected: u64, current: u64) -> anyhow::Error {
    NotReady(format!(
        "{key} is at revision {current}, not the {expected} read: another writer changed it; \
         read it and try again"
    ))
    .into()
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

/// One `set` on the hub, recorded with its reason (hgl-ai#1069): the bus function
/// finishes any marked message on the cell, writes the change with its mark, logs
/// the line and clears the mark. A lost compare-and-set or a stale `--if-revision`
/// is not ready (exit 3).
async fn set(
    bus: &Bus,
    want: &Capability,
    reason: &str,
    if_revision: Option<u64>,
) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(&want.seat, want.role);
    match bus
        .caps_set(want, reason, if_revision)
        .await
        .map_err(|e| conflict_is_not_ready(&key, e))?
    {
        hgl_ai_bus::CapsWrite::Changed(revision) => println!("revision {revision}"),
        hgl_ai_bus::CapsWrite::Unchanged(revision) => {
            println!("unchanged: revision {revision}")
        }
        hgl_ai_bus::CapsWrite::Stale { expected, current } => {
            return Err(stale_is_not_ready(&key, expected, current));
        }
    }
    Ok(())
}

/// One `unset` on the hub, recorded with its reason.
async fn unset(
    bus: &Bus,
    seat: &Seat,
    role: Role,
    reason: &str,
    if_revision: Option<u64>,
) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(seat, role);
    match bus
        .caps_unset(seat, role, reason, if_revision)
        .await
        .map_err(|e| conflict_is_not_ready(&key, e))?
    {
        hgl_ai_bus::CapsWrite::Changed(_) => println!("unset"),
        hgl_ai_bus::CapsWrite::Unchanged(revision) => {
            println!("unchanged: revision {revision}")
        }
        hgl_ai_bus::CapsWrite::Stale { expected, current } => {
            return Err(stale_is_not_ready(&key, expected, current));
        }
    }
    Ok(())
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Health => {
            let cfg = ctx.load_config()?;
            ensure!(
                !cfg.fleet.bridge_hosts.is_empty(),
                "fleet health needs the expected hosts and seats in [fleet.bridge_hosts]"
            );
            let bus = Bus::connect(&cfg).await?;
            let now = chrono::Utc::now();
            let mut snapshot = fleet_health::read(&bus, now).await?;
            // The owner-priority join reads Forge (hgl-ai#1467).
            match hgl_ai_gh::Settings::from_config(&cfg) {
                Ok(settings) => {
                    (snapshot.priority, snapshot.priority_gaps) = hgl_ai_gh::fleet_priority::read(
                        &bus,
                        &settings,
                        &snapshot.bridges,
                        now,
                        |task| super::sequence::port(&cfg, &settings, task).map(|p| p.forge),
                    )
                    .await;
                }
                Err(_) => snapshot.priority_gaps.push(fleet_health::EvidenceGap {
                    reference: "configuration".into(),
                    detail: "the forge settings could not be loaded".into(),
                }),
            }
            let findings = fleet_health::evaluate(&cfg.fleet, cfg.turn_timeout(), &snapshot, now);
            if !ctx.json {
                let depth = hgl_ai_build::request::queue_depth(&bus, &snapshot.builders).await?;
                if !depth.is_empty() {
                    println!("{}", super::build::queue_line(&depth));
                }
            }
            report_health(&findings, ctx.json, hgl_ai_output::stdout().lock())
        }
        Cmd::Idle => {
            let cfg = ctx.load_config()?;
            let settings = hgl_ai_gh::Settings::from_config(&cfg)?;
            ensure!(
                !settings.open_pr_caps.is_empty(),
                "fleet idle needs the repositories' caps in [fleet.open_prs]"
            );
            let bus = Bus::connect(&cfg).await?;
            let dispatch =
                hgl_ai_gh::cap::Dispatch::new(&settings, &bus, hgl_ai_gh::exec::GhLaunch::Operator);
            let report = hgl_ai_gh::coord::idle_report::read(
                &dispatch.adapters(),
                &bus,
                &settings,
                chrono::Utc::now(),
            )
            .await
            .map_err(super::gh::lift)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print!("{report}");
            }
            Ok(EXIT_OK)
        }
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
                CapCmd::MigratePools {
                    lander_config,
                    apply,
                    if_revision,
                    reason,
                },
        } => {
            let controller = ctx.load_config()?;
            let lander =
                Config::load(&lander_config).context("loading the lander configuration")?;
            let migration = PoolMigration::new(&controller, &lander);
            if apply {
                let reason = reason.as_deref().expect("required with --apply");
                check_reason_arg(reason.trim())?;
                let bus = writer_bus(&controller).await?;
                match bus
                    .caps_stage_pools(&migration, reason, if_revision.unwrap_or(0))
                    .await
                    .map_err(|err| conflict_is_not_ready(CAPS_POOL_MIGRATION_KEY, err))?
                {
                    hgl_ai_bus::CapsWrite::Changed(_) => println!("staged pool migration"),
                    hgl_ai_bus::CapsWrite::Unchanged(revision) => {
                        println!("unchanged: revision {revision}");
                    }
                    hgl_ai_bus::CapsWrite::Stale { expected, current } => {
                        return Err(stale_is_not_ready(
                            CAPS_POOL_MIGRATION_KEY,
                            expected,
                            current,
                        ));
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&migration)?);
            }
            Ok(EXIT_OK)
        }
        Cmd::Capability {
            cmd: CapCmd::StagedPools,
        } => {
            let bus = Bus::connect(&ctx.load_config()?).await?;
            if let Some((migration, revision)) = bus.caps_pool_migration().await? {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "revision": revision,
                        "migration": migration,
                    }))?
                );
            } else {
                println!("null");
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
                    if_revision,
                    reason,
                },
        } => {
            check_reason_arg(&reason)?;
            let want = cell(seat, role, complexity, risk, family)?;
            let bus = writer_bus(&ctx.load_config()?).await?;
            set(&bus, &want, &reason, if_revision).await?;
            Ok(EXIT_OK)
        }
        Cmd::Capability {
            cmd:
                CapCmd::Unset {
                    seat,
                    role,
                    if_revision,
                    reason,
                },
        } => {
            check_reason_arg(&reason)?;
            let bus = writer_bus(&ctx.load_config()?).await?;
            unset(&bus, &seat, role, &reason, if_revision).await?;
            Ok(EXIT_OK)
        }
    }
}

fn report_health(findings: &[Finding], json: bool, mut out: impl Write) -> anyhow::Result<i32> {
    if json {
        serde_json::to_writer(&mut out, findings)?;
        writeln!(out)?;
    } else if findings.is_empty() {
        writeln!(out, "fleet healthy")?;
    } else {
        for finding in findings {
            writeln!(out, "{finding}")?;
        }
    }
    Ok(if findings.is_empty() {
        EXIT_OK
    } else {
        EXIT_FAIL
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

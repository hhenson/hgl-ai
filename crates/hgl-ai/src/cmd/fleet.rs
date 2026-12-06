//! `hgl-ai fleet capability`: the capability rows on the hub (hgl-ai#1069). One cell
//! per seat and role; an implementor or reviewer cell also names a complexity and a
//! risk, and a cell may add a model family as a further rule. The table is revisioned
//! (each cell keeps its KV revisions) and every change is recorded in `decisions.log`
//! with its reason. Only the controller's and the owner's (the console's) hub
//! credentials write; every role reads.
//!
//! Every command first persists an intent record in `HGL_CAPS` — its exact
//! `decisions.log` line and the mutation's base revision, under a key hashed from
//! the operation (verb, seat, role, reason, wanted cell), stable across retries.
//! The intent write is the broker-authorised proof behind every audit line, made
//! before the mutation, so a crash at any point leaves the record a retry needs.
//! A retry finds its own intent and finishes it instead of re-applying the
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

/// The line one intent records: a mutation names the revision it changes at; an
/// unchanged decision names none, so a later mutation from the same revision
/// still records its own line.
fn intent_line(
    verb: &str,
    seat: &Seat,
    role: Role,
    reason: &str,
    unchanged: bool,
    base: u64,
) -> String {
    format!(
        "{} {}",
        utc_now_stamp(),
        marker(verb, seat, role, (!unchanged).then_some(base), reason)
    )
}

/// The intent record's key: `pending.<seat>.<role>.<identity>`, the identity stable
/// across retries of the same command, so a retry finds the record the earlier
/// attempt left, and another decision on the cell never collides with it.
fn intent_key(verb: &str, seat: &Seat, role: Role, reason: &str, want: &str) -> String {
    pending_key(
        seat,
        role,
        &hgl_ai_proto::pending_identity(verb, seat, role, reason, want),
    )
}

/// What [`intent_first`] found.
enum IntentOutcome {
    /// This command's intent now stands (or replaced a cleared one): proceed.
    Stored,
    /// The same operation's earlier intent still stands: finish that one.
    Earlier,
}

/// Persist this command's intent before anything else writes: the broker-authorised
/// `HGL_CAPS` proof behind every audit line — a denied caller stops here, having
/// published nothing. A live record of the same operation reports [`IntentOutcome::Earlier`].
async fn intent_first(
    bus: &Bus,
    key: &str,
    intent: &hgl_ai_proto::PendingIntent,
) -> anyhow::Result<IntentOutcome> {
    for _ in 0..8 {
        match bus.caps_pending_put(key, &intent.to_json()).await {
            Ok(_) => return Ok(IntentOutcome::Stored),
            Err(BusError::Conflict { .. }) => {
                if bus.caps_pending_get(key).await?.is_some() {
                    return Ok(IntentOutcome::Earlier);
                }
                // Cleared between the put and the read: try again afresh.
            }
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("the pending record {key} kept changing")
}

/// Record other writers' unfinished decisions on this cell (their reasons are never
/// lost) and leave their records for their own retry. Runs only after this
/// command's own broker-authorised write.
async fn record_foreign(bus: &Bus, seat: &Seat, role: Role, skip: &str) -> anyhow::Result<()> {
    for (key, value) in bus.caps_pendings(seat, role).await? {
        if key == skip {
            continue;
        }
        let intent = hgl_ai_proto::PendingIntent::parse(&value)
            .with_context(|| format!("the pending record {key} is malformed"))?;
        record(bus, &intent.line)
            .await
            .context("recording a pending decision in decisions.log; retry this command")?;
    }
    Ok(())
}

/// Finish this operation's earlier intent: rewrite the record (the broker-authorised
/// gate a recovery makes before it publishes anything), record its line and clear
/// it. Returns the recovered intent; `None` when the record was cleared meanwhile
/// (run the command afresh).
async fn finish_intent(
    bus: &Bus,
    seat: &Seat,
    role: Role,
    key: &str,
) -> anyhow::Result<Option<hgl_ai_proto::PendingIntent>> {
    for _ in 0..8 {
        let Some((value, revision)) = bus.caps_pending_get(key).await? else {
            return Ok(None);
        };
        let intent = hgl_ai_proto::PendingIntent::parse(&value)
            .with_context(|| format!("the pending record {key} is malformed"))?;
        match bus.caps_pending_update(key, &value, revision).await {
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        record_foreign(bus, seat, role, key).await?;
        record(bus, &intent.line)
            .await
            .context("recording the pending decision in decisions.log; retry this command")?;
        bus.caps_pending_del(key)
            .await
            .context("clearing the pending decision; retry this command")?;
        return Ok(Some(intent));
    }
    anyhow::bail!("the pending record {key} kept changing")
}

async fn set(bus: &Bus, want: &Capability, reason: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(&want.seat, want.role);
    let (current, base) = bus.caps_last(&key).await?;
    let unchanged = current.as_ref().is_some_and(|e| e.cell == *want);
    let intent = hgl_ai_proto::PendingIntent {
        v: hgl_ai_proto::PENDING_VERSION,
        line: intent_line("set", &want.seat, want.role, reason, unchanged, base),
        base,
    };
    let pkey = intent_key("set", &want.seat, want.role, reason, &want.to_json());
    for _ in 0..8 {
        match intent_first(bus, &pkey, &intent).await? {
            IntentOutcome::Stored => {
                record_foreign(bus, &want.seat, want.role, &pkey).await?;
                if let Some(entry) = &current
                    && entry.cell == *want
                {
                    record(bus, &intent.line)
                        .await
                        .context("recording the decision in decisions.log; retry this command")?;
                    bus.caps_pending_del(&pkey)
                        .await
                        .context("clearing the decision record; retry this command")?;
                    println!("unchanged: revision {}", entry.revision);
                    return Ok(());
                }
                // `caps_last` keeps a purged cell's revision, so a cell re-set after
                // an unset replaces the purge marker instead of colliding with it.
                let revision = bus
                    .caps_update(want, base)
                    .await
                    .map_err(|e| conflict_is_not_ready(&key, e))?;
                record(bus, &intent.line)
                    .await
                    .context("recording the decision in decisions.log; retry this command")?;
                bus.caps_pending_del(&pkey)
                    .await
                    .context("clearing the decision record; retry this command")?;
                println!("revision {revision}");
                return Ok(());
            }
            IntentOutcome::Earlier => {
                // This command's earlier intent stands: finish it and decide from the
                // cell, never re-applying the mutation over a newer change.
                let Some(prev) = finish_intent(bus, &want.seat, want.role, &pkey).await? else {
                    continue;
                };
                let (now, revision) = bus.caps_last(&key).await?;
                if let Some(entry) = &now
                    && entry.cell == *want
                {
                    println!("unchanged: revision {}", entry.revision);
                    return Ok(());
                }
                if revision == prev.base {
                    // The earlier attempt's mutation never happened (the crash was
                    // before it): make it now.
                    let revision = bus
                        .caps_update(want, revision)
                        .await
                        .map_err(|e| conflict_is_not_ready(&key, e))?;
                    println!("revision {revision}");
                    return Ok(());
                }
                return Err(NotReady(
                    "an earlier attempt's decision was unfinished and is now recorded; \
                     the cell changed since — read it and set again"
                        .to_string(),
                )
                .into());
            }
        }
    }
    anyhow::bail!("the pending record {pkey} kept changing")
}

async fn unset(bus: &Bus, seat: &Seat, role: Role, reason: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    let key = cap_key(seat, role);
    let (current, base) = bus.caps_last(&key).await?;
    let unchanged = current.is_none();
    let intent = hgl_ai_proto::PendingIntent {
        v: hgl_ai_proto::PENDING_VERSION,
        line: intent_line("unset", seat, role, reason, unchanged, base),
        base,
    };
    let pkey = intent_key("unset", seat, role, reason, "");
    for _ in 0..8 {
        match intent_first(bus, &pkey, &intent).await? {
            IntentOutcome::Stored => {
                record_foreign(bus, seat, role, &pkey).await?;
                match &current {
                    None => {
                        // The cell is gone: the change stands; a retry after a lost
                        // decision write only finishes the record.
                        record(bus, &intent.line).await.context(
                            "recording the decision in decisions.log; retry this command",
                        )?;
                        bus.caps_pending_del(&pkey)
                            .await
                            .context("clearing the decision record; retry this command")?;
                        println!("unset");
                        return Ok(());
                    }
                    Some(_) => {
                        bus.caps_purge(&key, base)
                            .await
                            .map_err(|e| conflict_is_not_ready(&key, e))?;
                        record(bus, &intent.line).await.context(
                            "recording the decision in decisions.log; retry this command",
                        )?;
                        bus.caps_pending_del(&pkey)
                            .await
                            .context("clearing the decision record; retry this command")?;
                        println!("unset");
                        return Ok(());
                    }
                }
            }
            IntentOutcome::Earlier => {
                // This command's earlier intent stands: finish it and decide from the
                // cell, never purging a cell another writer set again since.
                let Some(prev) = finish_intent(bus, seat, role, &pkey).await? else {
                    continue;
                };
                let (now, revision) = bus.caps_last(&key).await?;
                match now {
                    None => {
                        println!("unset");
                        return Ok(());
                    }
                    Some(_) if revision == prev.base => {
                        // The earlier attempt's purge never happened (the crash was
                        // before it): make it now.
                        bus.caps_purge(&key, revision)
                            .await
                            .map_err(|e| conflict_is_not_ready(&key, e))?;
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
        }
    }
    anyhow::bail!("the pending record {pkey} kept changing")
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
    fn intent_keys_are_stable_per_operation() {
        let seat = Seat::new("w5").unwrap();
        let want = r#"{"v":1}"#;
        let one = intent_key("set", &seat, Role::Implementor, "scarcity", want);
        // Every retry of the same command finds the same record.
        assert_eq!(
            one,
            intent_key("set", &seat, Role::Implementor, "scarcity", want)
        );
        // A different wanted cell or reason is a different operation.
        assert_ne!(
            one,
            intent_key("set", &seat, Role::Implementor, "scarcity", r#"{"v":2}"#)
        );
        assert_ne!(
            one,
            intent_key("set", &seat, Role::Implementor, "other", want)
        );
        assert_ne!(
            one,
            intent_key("unset", &seat, Role::Implementor, "scarcity", "")
        );
        assert!(hgl_ai_proto::pending_key_parts(&one).is_some());
    }

    #[test]
    fn intent_lines_keep_mutations_and_no_ops_apart() {
        let seat = Seat::new("w5").unwrap();
        // A mutation names the revision it changes at; the first is 0.
        assert_eq!(
            line_marker(&intent_line(
                "set",
                &seat,
                Role::Implementor,
                "scarcity",
                false,
                0
            )),
            marker("set", &seat, Role::Implementor, Some(0), "scarcity")
        );
        assert_eq!(
            line_marker(&intent_line(
                "set",
                &seat,
                Role::Implementor,
                "scarcity",
                false,
                10
            )),
            marker("set", &seat, Role::Implementor, Some(10), "scarcity")
        );
        // An unchanged decision names no revision, so it never collides with a
        // mutation from the same revision.
        assert_eq!(
            line_marker(&intent_line(
                "set",
                &seat,
                Role::Implementor,
                "scarcity",
                true,
                10
            )),
            marker("set", &seat, Role::Implementor, None, "scarcity")
        );
        assert_ne!(
            intent_line("set", &seat, Role::Implementor, "scarcity", false, 10),
            intent_line("set", &seat, Role::Implementor, "scarcity", true, 10)
        );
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

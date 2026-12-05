//! `hgl-ai hold set|clear|list`: the dispatch hold (hgl-ai#1154). A held seat's bridge
//! delivers no notes to it and starts no turns for it; its queued notes wait, unacked and
//! in order, until the hold clears. Recorded in `HGL_STATE/dispatch.hold`, written by
//! compare-and-set, so every bridge and the controller see the same holds.

use anyhow::{Context as _, bail};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::dispatch_hold::{self, Hold, Holds, KEY, check_host};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{HostRecord, Seat};

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Hold seats: their bridges deliver no notes and start no turns until the hold
    /// clears. A running turn may finish. Prints the hold's id.
    Set {
        /// Only seats served on this host; with no --seat, every seat there.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Hold this seat (repeatable). The controller is held only when named.
        #[arg(long = "seat", value_name = "SEAT")]
        seats: Vec<Seat>,
        /// Every seat of the fleet but the controller.
        #[arg(long, conflicts_with_all = ["host", "seats"])]
        all: bool,
        #[arg(long)]
        reason: String,
        /// Who sets it.
        #[arg(
            long,
            value_name = "NAME",
            env = "HGL_AI_SEAT",
            default_value = "operator"
        )]
        by: String,
    },
    /// Clear holds by id, by their exact --host and --seat scope, or all of them. The
    /// notes they kept are delivered.
    Clear {
        #[arg(value_name = "ID")]
        ids: Vec<u64>,
        #[arg(long, value_name = "HOST", conflicts_with = "ids")]
        host: Option<String>,
        #[arg(long = "seat", value_name = "SEAT", conflicts_with = "ids")]
        seats: Vec<Seat>,
        #[arg(long, conflicts_with_all = ["ids", "host", "seats"])]
        all: bool,
    },
    /// The holds, then each held seat its bridge advertises with its queued notes.
    List,
}

/// Compare-and-set attempts before giving up on a busy key.
const ATTEMPTS: usize = 8;

/// Which holds a clear removes.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    All,
    Ids(Vec<u64>),
    Scope(Option<String>, Vec<Seat>),
}

fn hold_of(
    host: Option<String>,
    seats: Vec<Seat>,
    all: bool,
    reason: &str,
    by: &str,
) -> anyhow::Result<Hold> {
    if !all && host.is_none() && seats.is_empty() {
        bail!("name the seats to hold: --host, --seat or --all");
    }
    if let Some(h) = &host {
        check_host(h).map_err(anyhow::Error::msg)?;
    }
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("--reason is empty");
    }
    let by = by.trim();
    if by.is_empty() {
        bail!("--by is empty");
    }
    let mut seats = seats;
    seats.sort();
    seats.dedup();
    Ok(Hold {
        id: 0,
        host,
        seats,
        reason: single_line(reason, dispatch_hold::MAX_REASON),
        by: single_line(by, dispatch_hold::MAX_BY),
        at: hgl_ai_proto::utc_now_stamp(),
    })
}

fn pick_of(
    ids: Vec<u64>,
    host: Option<String>,
    seats: Vec<Seat>,
    all: bool,
) -> anyhow::Result<Pick> {
    if all {
        return Ok(Pick::All);
    }
    if !ids.is_empty() {
        return Ok(Pick::Ids(ids));
    }
    if host.is_none() && seats.is_empty() {
        bail!("name the holds to clear: their ids, --host and --seat, or --all");
    }
    if let Some(h) = &host {
        check_host(h).map_err(anyhow::Error::msg)?;
    }
    Ok(Pick::Scope(host, seats))
}

/// Remove what `pick` names from `holds`; an id or scope that matches nothing is an error.
fn clear(holds: &mut Holds, pick: &Pick) -> anyhow::Result<Vec<Hold>> {
    let gone = match pick {
        Pick::All => holds.remove(|_| true),
        Pick::Ids(ids) => {
            if let Some(id) = ids
                .iter()
                .find(|id| !holds.holds.iter().any(|h| h.id == **id))
            {
                bail!("no hold #{id}");
            }
            holds.remove(|h| ids.contains(&h.id))
        }
        Pick::Scope(host, seats) => {
            let gone = holds.remove(|h| h.scoped(host.as_deref(), seats));
            if gone.is_empty() {
                bail!("no hold has exactly that --host and --seat scope; clear it by id");
            }
            gone
        }
    };
    Ok(gone)
}

/// Read, change and write the holds by compare-and-set, again on a lost race. A value
/// that does not parse is replaced only by a clear of all.
async fn update<T>(
    bus: &Bus,
    mut change: impl FnMut(&mut Holds) -> anyhow::Result<T>,
    replace_invalid: bool,
) -> anyhow::Result<T> {
    for _ in 0..ATTEMPTS {
        let (entry, revision) = bus.state_last(KEY).await?;
        let mut holds = match Holds::parse(entry.as_ref().map(|e| e.value.as_str())) {
            Ok(h) => h,
            Err(_) if replace_invalid => Holds::default(),
            Err(e) => bail!("{e}; `hgl-ai hold clear --all` replaces it"),
        };
        let out = change(&mut holds)?;
        let value = serde_json::to_string(&holds)?;
        match bus.state_replace(KEY, &value, revision).await {
            Ok(_) => return Ok(out),
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("{KEY} kept changing under other writers; run the command again")
}

/// `w1 on build-1: held #3, 2 queued: reason` for each held seat a bridge advertises.
fn held_lines(hosts: &[HostRecord]) -> Vec<String> {
    let mut out = Vec::new();
    for h in hosts {
        for s in &h.seats {
            if let Some(x) = &s.held {
                let id = x.id.map(|i| format!(" #{i}")).unwrap_or_default();
                let why = single_line(&x.reason, dispatch_hold::MAX_REASON);
                let host = single_line(&h.host, 64);
                out.push(format!(
                    "{} on {host}: held{id}, {} queued: {why}",
                    s.seat, x.queued
                ));
            }
        }
    }
    out
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let bus = Bus::connect(&ctx.load_config()?).await?;
    match args.cmd {
        Cmd::Set {
            host,
            seats,
            all,
            reason,
            by,
        } => {
            let hold = hold_of(host, seats, all, &reason, &by)?;
            let set = update(
                &bus,
                |hs| {
                    let id = hs.add(hold.clone()).map_err(anyhow::Error::msg)?;
                    Ok(hs
                        .holds
                        .iter()
                        .find(|h| h.id == id)
                        .cloned()
                        .expect("added"))
                },
                false,
            )
            .await
            .context("setting the dispatch hold")?;
            if ctx.json {
                println!("{}", serde_json::to_string(&set)?);
            } else {
                println!("held {}", set.describe());
            }
        }
        Cmd::Clear {
            ids,
            host,
            seats,
            all,
        } => {
            let pick = pick_of(ids, host, seats, all)?;
            let gone = update(&bus, |hs| clear(hs, &pick), pick == Pick::All)
                .await
                .context("clearing the dispatch hold")?;
            for h in &gone {
                if ctx.json {
                    println!("{}", serde_json::to_string(h)?);
                } else {
                    println!("cleared {}", h.describe());
                }
            }
        }
        Cmd::List => {
            let (entry, _) = bus.state_last(KEY).await?;
            let holds = Holds::parse(entry.as_ref().map(|e| e.value.as_str()));
            let hosts = bus.hosts().await?;
            if ctx.json {
                let seats: Vec<_> = hosts
                    .iter()
                    .flat_map(|h| {
                        h.seats.iter().filter_map(|s| {
                            s.held.as_ref().map(
                                |x| serde_json::json!({"host": h.host, "seat": s.seat, "held": x}),
                            )
                        })
                    })
                    .collect();
                let holds = match &holds {
                    Ok(h) => serde_json::to_value(&h.holds)?,
                    Err(e) => serde_json::json!({ "error": e }),
                };
                println!("{}", serde_json::json!({ "holds": holds, "seats": seats }));
            } else {
                match &holds {
                    Ok(h) if h.holds.is_empty() => println!("no dispatch hold"),
                    Ok(h) => h.holds.iter().for_each(|h| println!("{}", h.describe())),
                    Err(e) => {
                        println!("{e} (every seat but the controller is held until it is fixed)")
                    }
                }
                held_lines(&hosts).iter().for_each(|l| println!("{l}"));
            }
            if holds.is_err() {
                return Ok(EXIT_FAIL);
            }
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    #[test]
    fn a_hold_names_its_seats_and_bounds_its_text() {
        assert!(hold_of(None, vec![], false, "r", "op").is_err());
        assert!(hold_of(Some("Bad.Host".into()), vec![], false, "r", "op").is_err());
        assert!(hold_of(None, vec![seat("w1")], false, "  ", "op").is_err());
        let h = hold_of(
            Some("build-1".into()),
            vec![seat("w2"), seat("w1"), seat("w2")],
            false,
            &format!("cutover\n{}", "x".repeat(500)),
            "controller",
        )
        .unwrap();
        assert_eq!(h.seats, [seat("w1"), seat("w2")]);
        assert!(!h.reason.contains('\n'));
        assert!(
            h.reason.len() <= dispatch_hold::MAX_REASON,
            "{}",
            h.reason.len()
        );
        let all = hold_of(None, vec![], true, "fleet", "op").unwrap();
        assert!(all.host.is_none() && all.seats.is_empty());
    }

    #[test]
    fn clears_by_id_scope_or_all() {
        let mut hs = Holds::default();
        for (host, seats) in [(Some("h1"), vec![]), (None, vec![seat("w1"), seat("w2")])] {
            hs.add(hold_of(host.map(String::from), seats, false, "r", "op").unwrap())
                .unwrap();
        }
        hs.add(hold_of(None, vec![], true, "r", "op").unwrap())
            .unwrap();
        assert!(clear(&mut hs, &Pick::Ids(vec![9])).is_err());
        assert_eq!(hs.holds.len(), 3, "nothing removed on an unknown id");
        let scope = pick_of(vec![], None, vec![seat("w2"), seat("w1")], false).unwrap();
        assert_eq!(clear(&mut hs, &scope).unwrap()[0].id, 2);
        assert!(
            clear(&mut hs, &scope).is_err(),
            "nothing left in that scope"
        );
        assert_eq!(clear(&mut hs, &Pick::Ids(vec![1])).unwrap()[0].id, 1);
        assert_eq!(clear(&mut hs, &Pick::All).unwrap().len(), 1);
        assert!(hs.holds.is_empty());
        assert!(pick_of(vec![], None, vec![], false).is_err());
        assert_eq!(pick_of(vec![], None, vec![], true).unwrap(), Pick::All);
    }

    #[test]
    fn held_seats_from_the_heartbeats() {
        let rec: HostRecord = serde_json::from_value(serde_json::json!({
            "host": "build-1", "memcap_gb": 64, "work_root_free_gb": 1,
            "updated_at": "20261205T140200Z",
            "seats": [
                {"seat": "w1", "role": "implementor", "runtime": "codex", "family": "gpt",
                 "model": "m", "held": {"id": 3, "reason": "cutover", "queued": 2}},
                {"seat": "w2", "role": "implementor", "runtime": "codex", "family": "gpt",
                 "model": "m"}
            ]
        }))
        .unwrap();
        assert_eq!(
            held_lines(&[rec]),
            ["w1 on build-1: held #3, 2 queued: cutover"]
        );
    }
}

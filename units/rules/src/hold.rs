use crate::{
    Seat,
    dispatch_hold::{self, Hold, Holds, check_host},
    redact::single_line,
};
use anyhow::bail;
#[derive(clap::Subcommand)]
pub enum Cmd {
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
        #[arg(long)]
        until: Option<String>,
        /// A v3 scope object, e.g. '{"kind":"role","role":"impl"}'.
        #[arg(long, conflicts_with_all=["all","host","seats"])]
        covers: Option<String>,
    },
    /// Clear holds by id, by their exact --host and --seat scope, or all of them. The
    /// notes they kept are delivered.
    Clear {
        #[arg(long, default_value = "operator")]
        by: String,
        #[arg(long, default_value = "hold cleared")]
        reason: String,
        #[arg(value_name = "ID")]
        ids: Vec<u64>,
        #[arg(long, value_name = "HOST", conflicts_with = "ids")]
        host: Option<String>,
        #[arg(long = "seat", value_name = "SEAT", conflicts_with = "ids")]
        seats: Vec<Seat>,
        #[arg(long, conflicts_with_all = ["ids", "host", "seats"])]
        all: bool,
    },
    /// List the holds in force.
    List,
}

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
        at: String::new(),
        until: None,
        restart: None,
        covers: None,
        extra: Default::default(),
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

use crate::{ATTEMPTS, RULES, command::ask, edit};
use hgl_ai_kit::{Hub, clock::utc_stamp, command::Done};
use serde_json::json;

pub async fn run(h: &dyn Hub, cmd: Cmd) -> anyhow::Result<Done> {
    for _ in 0..ATTEMPTS {
        let doc = h
            .doc_get(RULES)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing rules"))?;
        let mut hs = edit::holds(&doc.value)?;
        let (mut body, out) = match &cmd {
            Cmd::Set {
                host,
                seats,
                all,
                by,
                reason,
                until,
                covers,
            } => {
                let mut hold = hold_of(
                    host.clone(),
                    seats.clone(),
                    *all || covers.is_some(),
                    reason,
                    by,
                )?;
                hold.covers = covers.as_deref().map(serde_json::from_str).transpose()?;
                hold.at = utc_stamp(h.clock().now());
                hold.until = until.clone();
                let id = hs.add(hold).map_err(anyhow::Error::msg)?;
                let set = hs.holds.last().unwrap();
                let body = json!({"key":format!("dispatch_hold.{id}"),"value":set,"by":set.by,"reason":set.reason});
                (
                    body,
                    Done::new(json!(set), format!("held {}", set.describe())),
                )
            }
            Cmd::Clear {
                ids,
                host,
                seats,
                all,
                by,
                reason,
            } => {
                let pick = pick_of(ids.clone(), host.clone(), seats.clone(), *all)?;
                let gone = clear(&mut hs, &pick)?;
                let body = json!({"key":"dispatch_hold","value":hs,"by":by,"reason":reason});
                let lines = gone
                    .iter()
                    .map(|x| format!("cleared {}", x.describe()))
                    .collect::<Vec<_>>()
                    .join("\n");
                (body, Done::new(json!(gone), lines))
            }
            Cmd::List => {
                let lines = if hs.holds.is_empty() {
                    "no dispatch hold".to_string()
                } else {
                    hs.holds
                        .iter()
                        .map(Hold::describe)
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                return Ok(Done::new(json!({"holds":hs.holds}), lines));
            }
        };
        body["if_revision"] = json!(doc.revision);
        if ask(h, body).await?.get("stale").is_none() {
            return Ok(out);
        }
    }
    bail!("rules kept changing, run the command again")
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
}

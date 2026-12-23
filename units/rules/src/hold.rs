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
        /// Who clears it.
        #[arg(
            long,
            value_name = "NAME",
            env = "HGL_AI_SEAT",
            default_value = "operator"
        )]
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

/// The reason and the actor of a change, each on one bounded line.
fn attribution(reason: &str, by: &str) -> anyhow::Result<(String, String)> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("--reason is empty");
    }
    let by = by.trim();
    if by.is_empty() {
        bail!("--by is empty");
    }
    Ok((
        single_line(reason, dispatch_hold::MAX_REASON),
        single_line(by, dispatch_hold::MAX_BY),
    ))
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
    let (reason, by) = attribution(reason, by)?;
    let mut seats = seats;
    seats.sort();
    seats.dedup();
    Ok(Hold {
        id: 0,
        host,
        seats,
        reason,
        by,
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

/// The holds that `pick` names; an id or scope that matches nothing is an error.
fn select(holds: &Holds, pick: &Pick) -> anyhow::Result<Vec<Hold>> {
    let of = |want: &dyn Fn(&Hold) -> bool| -> Vec<Hold> {
        holds.holds.iter().filter(|h| want(h)).cloned().collect()
    };
    Ok(match pick {
        Pick::All => holds.holds.clone(),
        Pick::Ids(ids) => {
            if let Some(id) = ids
                .iter()
                .find(|id| !holds.holds.iter().any(|h| h.id == **id))
            {
                bail!("no hold #{id}");
            }
            of(&|h| ids.contains(&h.id))
        }
        Pick::Scope(host, seats) => {
            let found = of(&|h| h.scoped(host.as_deref(), seats));
            if found.is_empty() {
                bail!("no hold has exactly that --host and --seat scope; clear it by id");
            }
            found
        }
    })
}

use crate::{ATTEMPTS, RULES, command::ask, edit};
use anyhow::Context;
use hgl_ai_kit::{Doc, Hub, clock::utc_stamp, command::Done, hub::Revision};
use serde_json::{Value, json};

const BUSY: &str = "rules kept changing, run the command again";

async fn rules(h: &dyn Hub) -> anyhow::Result<Doc> {
    h.doc_get(RULES).await?.context("missing rules")
}

/// The hold `id` as rules recorded it at `revision`: its author can differ from the
/// request's.
async fn stored(h: &dyn Hub, id: u64, revision: &Value) -> anyhow::Result<Hold> {
    let revision = Revision(revision.as_u64().context("missing revision")?);
    let doc = h.doc_get_at(RULES, revision).await?;
    let held = edit::holds(&doc.context("missing rules revision")?.value)?.holds;
    let hold = held.into_iter().find(|h| h.id == id);
    hold.with_context(|| format!("no hold #{id}"))
}

/// Unset `key`. The result names the revision after it, changed or not.
async fn unset(
    h: &dyn Hub,
    key: &str,
    revision: &Value,
    (reason, by): &(String, String),
) -> anyhow::Result<Value> {
    ask(
        h,
        json!({"key":key,"value":null,"if_revision":revision,"by":by,"reason":reason}),
    )
    .await
}

/// Unset one hold; false where another change had already removed it. An id is never
/// given to another hold, so a stale answer needs only its newer revision.
async fn clear_one(
    h: &dyn Hub,
    id: u64,
    revision: &mut Value,
    said: &(String, String),
) -> anyhow::Result<bool> {
    let key = format!("{}.{id}", dispatch_hold::KEY);
    for _ in 0..ATTEMPTS {
        let result = unset(h, &key, revision, said).await?;
        if let Some(stale) = result.get("stale") {
            *revision = stale["current"].clone();
            continue;
        }
        *revision = result["revision"].clone();
        return Ok(result["state"] == "changed");
    }
    bail!(BUSY)
}

/// Clear what `pick` names; returns the holds that this removed. Each named hold has its
/// own unset and so its own event. All of them are one unset of the section.
async fn clear(h: &dyn Hub, pick: &Pick, said: &(String, String)) -> anyhow::Result<Vec<Hold>> {
    if *pick == Pick::All {
        for _ in 0..ATTEMPTS {
            let doc = rules(h).await?;
            let held = select(&edit::holds(&doc.value)?, pick)?;
            let result = unset(h, dispatch_hold::KEY, &json!(doc.revision), said).await?;
            if result.get("stale").is_none() {
                let changed = result["state"] == "changed";
                return Ok(if changed { held } else { vec![] });
            }
        }
        bail!(BUSY)
    }
    let doc = rules(h).await?;
    let mut revision = json!(doc.revision);
    let mut gone: Vec<Hold> = Vec::new();
    for hold in select(&edit::holds(&doc.value)?, pick)? {
        let cleared = clear_one(h, hold.id, &mut revision, said)
            .await
            .with_context(|| {
                let done: Vec<_> = gone.iter().map(|h| format!("#{}", h.id)).collect();
                let done = if done.is_empty() {
                    "none".to_string()
                } else {
                    done.join(" ")
                };
                format!("clearing hold #{} (cleared before it: {done})", hold.id)
            })?;
        if cleared {
            gone.push(hold);
        }
    }
    Ok(gone)
}

fn lines(holds: &[Hold], say: impl Fn(&Hold) -> String, none: &str) -> String {
    if holds.is_empty() {
        return none.into();
    }
    holds.iter().map(say).collect::<Vec<_>>().join("\n")
}

pub async fn run(h: &dyn Hub, cmd: Cmd) -> anyhow::Result<Done> {
    match cmd {
        Cmd::Set {
            host,
            seats,
            all,
            by,
            reason,
            until,
            covers,
        } => {
            let mut hold = hold_of(host, seats, all || covers.is_some(), &reason, &by)?;
            hold.covers = covers.as_deref().map(serde_json::from_str).transpose()?;
            hold.until = until;
            for _ in 0..ATTEMPTS {
                let doc = rules(h).await?;
                let mut hs = edit::holds(&doc.value)?;
                hold.at = utc_stamp(h.clock().now());
                hold.id = hs.add(hold.clone()).map_err(anyhow::Error::msg)?;
                let body = json!({"key":format!("{}.{}", dispatch_hold::KEY, hold.id),"value":hold,
                    "if_revision":doc.revision,"by":hold.by,"reason":hold.reason});
                let result = ask(h, body).await?;
                if result.get("stale").is_none() {
                    let hold = stored(h, hold.id, &result["revision"])
                        .await
                        .with_context(|| format!("hold #{} is set, but not read back", hold.id))?;
                    return Ok(Done::new(json!(hold), format!("held {}", hold.describe())));
                }
            }
            bail!(BUSY)
        }
        Cmd::Clear {
            ids,
            host,
            seats,
            all,
            by,
            reason,
        } => {
            let pick = pick_of(ids, host, seats, all)?;
            let gone = clear(h, &pick, &attribution(&reason, &by)?).await?;
            let text = lines(
                &gone,
                |x| format!("cleared {}", x.describe()),
                "unchanged: no hold to clear",
            );
            Ok(Done::new(json!(gone), text))
        }
        Cmd::List => {
            let hs = edit::holds(&rules(h).await?.value)?;
            let text = lines(&hs.holds, Hold::describe, "no dispatch hold");
            Ok(Done::new(json!({"holds":hs.holds}), text))
        }
    }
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
    fn a_clear_has_the_actor_and_reason_of_a_set() {
        assert!(attribution(" ", "op").is_err());
        assert!(attribution("r", " ").is_err());
        let (reason, by) = attribution(" done\nnow ", &"y".repeat(99)).unwrap();
        assert!(!reason.contains('\n') && reason.starts_with("done"));
        assert!(by.len() <= dispatch_hold::MAX_BY);
        // The same default and variable. The test does not touch the process's own.
        use clap::Subcommand;
        let cli = Cmd::augment_subcommands(clap::Command::new("hold"));
        let by = |name: &str| {
            let cmd = cli.find_subcommand(name).unwrap();
            let arg = cmd.get_arguments().find(|a| a.get_id() == "by").unwrap();
            (
                arg.get_env().map(|s| s.to_owned()),
                arg.get_default_values().to_vec(),
            )
        };
        assert_eq!(by("set"), by("clear"));
        assert_eq!(by("clear").0, Some("HGL_AI_SEAT".into()));
    }

    #[test]
    fn selects_by_id_scope_or_all() {
        let mut hs = Holds::default();
        for (host, seats) in [(Some("h1"), vec![]), (None, vec![seat("w1"), seat("w2")])] {
            hs.add(hold_of(host.map(String::from), seats, false, "r", "op").unwrap())
                .unwrap();
        }
        hs.add(hold_of(None, vec![], true, "r", "op").unwrap())
            .unwrap();
        let ids =
            |pick: &Pick| -> Vec<u64> { select(&hs, pick).unwrap().iter().map(|h| h.id).collect() };
        assert!(select(&hs, &Pick::Ids(vec![1, 9])).is_err());
        let scope = pick_of(vec![], None, vec![seat("w2"), seat("w1")], false).unwrap();
        assert_eq!(ids(&scope), [2]);
        assert_eq!(ids(&Pick::Ids(vec![3, 1, 3])), [1, 3]);
        assert_eq!(ids(&Pick::All), [1, 2, 3]);
        assert!(select(&Holds::default(), &scope).is_err());
        assert!(select(&Holds::default(), &Pick::All).unwrap().is_empty());
        assert!(pick_of(vec![], None, vec![], false).is_err());
        assert_eq!(pick_of(vec![], None, vec![], true).unwrap(), Pick::All);
    }
}

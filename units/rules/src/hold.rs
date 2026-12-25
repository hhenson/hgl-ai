use crate::{
    Seat,
    dispatch_hold::{self, Hold, Holds, check_host},
    redact::{self, single_line},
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
    List {
        /// Only holds scoped to or covering this host.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Only holds naming this seat.
        #[arg(long, value_name = "SEAT")]
        seat: Option<Seat>,
        /// Only holds whose `covers` scope targets this role.
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Exclude holds whose `until` timestamp has passed.
        #[arg(long)]
        active: bool,
    },
}

const TABLE_MAX_SCOPE: usize = 64;
const TABLE_MAX_UNTIL: usize = 32;
const TABLE_MAX_BY: usize = dispatch_hold::MAX_BY;
const TABLE_MAX_REASON: usize = 80;

/// A role name as `doc.rules.v2` allows it in `covers.role`: `^[a-z][a-z0-9-]{0,31}$`.
fn check_role(r: &str) -> Result<(), String> {
    let mut chars = r.chars();
    let ok = !r.is_empty()
        && r.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(format!("role {r:?}: use [a-z][a-z0-9-], at most 32"))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListFilter {
    host: Option<String>,
    seat: Option<Seat>,
    role: Option<String>,
    active: bool,
}

impl ListFilter {
    fn new(
        host: Option<String>,
        seat: Option<Seat>,
        role: Option<String>,
        active: bool,
    ) -> anyhow::Result<Self> {
        if let Some(h) = &host {
            check_host(h).map_err(anyhow::Error::msg)?;
        }
        if let Some(r) = &role {
            check_role(r).map_err(anyhow::Error::msg)?;
        }
        Ok(Self {
            host,
            seat,
            role,
            active,
        })
    }

    fn is_filtered(&self) -> bool {
        self.host.is_some() || self.seat.is_some() || self.role.is_some() || self.active
    }

    fn matches(&self, hold: &Hold, now: Time) -> bool {
        self.host.as_deref().is_none_or(|h| matches_host(hold, h))
            && self.seat.as_ref().is_none_or(|s| matches_seat(hold, s))
            && self.role.as_deref().is_none_or(|r| matches_role(hold, r))
            && (!self.active || is_active(hold, now))
    }
}

fn matches_host(hold: &Hold, host: &str) -> bool {
    let restart = hold.restart == Some(true);
    if !restart && let Some(scope) = &hold.covers {
        return match scope["kind"].as_str() {
            Some("fleet") => true,
            Some("host") => scope["host"] == host,
            _ => false,
        };
    }
    match hold.host.as_deref() {
        Some(h) => h == host,
        None => hold.seats.is_empty(),
    }
}

fn matches_seat(hold: &Hold, seat: &Seat) -> bool {
    let restart = hold.restart == Some(true);
    if !restart && let Some(scope) = &hold.covers {
        return scope["kind"] == "seat"
            && serde_json::from_value::<hub::Seat>(scope["seat"].clone())
                .is_ok_and(|s| s.written() == seat.as_str());
    }
    hold.seats.contains(seat)
}

fn matches_role(hold: &Hold, role: &str) -> bool {
    hold.restart != Some(true)
        && hold
            .covers
            .as_ref()
            .is_some_and(|scope| scope["kind"] == "role" && scope["role"] == role)
}

fn is_active(hold: &Hold, now: Time) -> bool {
    match hold.until.as_deref() {
        None => true,
        Some(until) => match parse_stamp(until) {
            Some(t) => t > now,
            None => until > utc_stamp(now).as_str(),
        },
    }
}

fn filter_holds(holds: &[Hold], filter: &ListFilter, now: Time) -> Vec<Hold> {
    holds
        .iter()
        .filter(|h| filter.matches(h, now))
        .cloned()
        .collect()
}

fn bound_str(mut s: String, max_bytes: usize) -> String {
    if s.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str(suffix);
    }
    s
}

fn scope_cell(hold: &Hold) -> String {
    let restart = hold.restart == Some(true);
    if !restart && let Some(covers) = &hold.covers {
        let raw = match covers["kind"].as_str() {
            Some("fleet") => Some("fleet".to_owned()),
            Some("host") => covers["host"].as_str().map(|h| format!("host {h}")),
            Some("account") => covers["account"].as_str().map(|a| format!("account {a}")),
            Some("role") => covers["role"].as_str().map(|r| format!("role {r}")),
            Some("task") => covers["task"]["repo"]
                .as_str()
                .zip(covers["task"]["issue"].as_u64())
                .map(|(repo, issue)| format!("task {repo}#{issue}")),
            Some("seat") => serde_json::from_value::<hub::Seat>(covers["seat"].clone())
                .ok()
                .map(|s| format!("seat {}", s.written())),
            _ => None,
        };
        if let Some(text) = raw {
            return single_line(&text, TABLE_MAX_SCOPE);
        }
        let redacted = redact::value(covers);
        let raw = serde_json::to_string(&redacted).unwrap_or_default();
        return bound_str(redact::escape_unplain(&raw), TABLE_MAX_SCOPE);
    }
    let mut scope = match (&hold.host, hold.seats.is_empty()) {
        (None, true) => "every seat".to_owned(),
        (Some(h), true) => format!("every seat on {h}"),
        (h, false) => {
            let names: Vec<&str> = hold.seats.iter().map(Seat::as_str).collect();
            let mut s = format!("seats {}", names.join(" "));
            if let Some(h) = h {
                s.push_str(&format!(" on {h}"));
            }
            s
        }
    };
    if restart {
        scope.push_str(" (restart)");
    }
    single_line(&scope, TABLE_MAX_SCOPE)
}

fn format_row<S: AsRef<str>>(cells: &[S; 5], widths: &[usize; 4]) -> String {
    let [c0, c1, c2, c3, c4] = cells.each_ref().map(AsRef::as_ref);
    let [w0, w1, w2, w3] = *widths;
    format!("{c0:<w0$}  {c1:<w1$}  {c2:<w2$}  {c3:<w3$}  {c4}")
}

fn format_table(holds: &[Hold], filtered: bool) -> String {
    if holds.is_empty() {
        if filtered {
            return "no matching dispatch hold".into();
        }
        return "no dispatch hold".into();
    }
    let header = ["ID", "SCOPE", "UNTIL", "BY", "REASON"];
    let rows: Vec<[String; 5]> = holds
        .iter()
        .map(|h| {
            let until = match h.until.as_deref() {
                Some(u) => single_line(u, TABLE_MAX_UNTIL),
                None => "-".to_owned(),
            };
            [
                format!("#{}", h.id),
                scope_cell(h),
                until,
                single_line(&h.by, TABLE_MAX_BY),
                single_line(&h.reason, TABLE_MAX_REASON),
            ]
        })
        .collect();
    let mut widths = std::array::from_fn(|i| header[i].len());
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = Vec::with_capacity(rows.len() + 1);
    out.push(format_row(&header, &widths));
    for row in &rows {
        out.push(format_row(row, &widths));
    }
    out.join("\n")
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
use hgl_ai_kit::{
    Doc, Hub, Time,
    clock::{parse_stamp, utc_stamp},
    command::Done,
    hub::{self, Revision},
};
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
        Cmd::List {
            host,
            seat,
            role,
            active,
        } => {
            let filter = ListFilter::new(host, seat, role, active)?;
            let hs = edit::holds(&rules(h).await?.value)?;
            let holds = filter_holds(&hs.holds, &filter, h.clock().now());
            let text = format_table(&holds, filter.is_filtered());
            Ok(Done::new(json!({"holds": holds}), text))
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

    fn mk_hold(host: Option<&str>, seats: &[&str], reason: &str) -> Hold {
        Hold {
            id: 0,
            host: host.map(String::from),
            seats: seats.iter().map(|s| seat(s)).collect(),
            reason: reason.into(),
            by: "op".into(),
            at: "20261218T000000Z".into(),
            until: None,
            restart: None,
            covers: None,
            extra: Default::default(),
        }
    }

    fn covers_hold(covers: Value, reason: &str) -> Hold {
        let mut h = mk_hold(None, &[], reason);
        h.covers = Some(covers);
        h
    }

    fn until_hold(mut h: Hold, until: &str) -> Hold {
        h.until = Some(until.into());
        h
    }

    fn restart_hold(host: &str, reason: &str) -> Hold {
        let mut h = mk_hold(Some(host), &[], reason);
        h.restart = Some(true);
        h.by = "deploy".into();
        h
    }

    async fn list_cmd(h: &dyn Hub, args: &[&str]) -> anyhow::Result<Done> {
        let mut full = vec!["hold".to_owned(), "list".to_owned()];
        full.extend(args.iter().map(|a| (*a).to_owned()));
        crate::command::run(h, &full, None).await
    }

    fn hold_ids(done: &Done) -> Vec<u64> {
        done.value["holds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_u64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn hold_list_filters_by_host_seat_role_and_combinations() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        let host_scope = json!({"kind": "host", "host": "build-1"});
        let role_impl = json!({"kind": "role", "role": "impl"});
        let role_rev = json!({"kind": "role", "role": "review-final"});
        let worker_seat = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 7}
        });
        let control_seat = json!({"kind": "seat", "seat": {"kind": "control", "name": "w1"}});
        let task_scope = json!({"kind": "task", "task": {"repo": "hgl-ai", "issue": 7}});
        let acct_scope = json!({"kind": "account", "account": "claude-a"});
        let cases = [
            mk_hold(Some("build-1"), &[], "host 1"),
            mk_hold(Some("build-1"), &["w1"], "h1 w1"),
            mk_hold(None, &["w1", "w2"], "seats only"),
            mk_hold(None, &[], "legacy all"),
            restart_hold("build-2", "reboot"),
            covers_hold(json!({"kind": "fleet"}), "fleet"),
            covers_hold(host_scope, "typed host"),
            covers_hold(role_impl, "pause impl"),
            covers_hold(role_rev, "pause review"),
            covers_hold(control_seat, "typed seat"),
            covers_hold(worker_seat, "worker seat"),
            covers_hold(task_scope, "task hold"),
            covers_hold(acct_scope, "account hold"),
        ];
        let mut hs = Holds::default();
        for h in cases {
            hs.add(h).unwrap();
        }
        let doc = json!({"dispatch_hold": hs});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let all = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(all.value, json!({"holds": hs.holds}));
        assert_eq!(hold_ids(&all), (1..=13).collect::<Vec<_>>());

        let h1 = list_cmd(&op, &["--host", "build-1"]).await.unwrap();
        assert_eq!(hold_ids(&h1), [1, 2, 4, 6, 7]);

        let h2 = list_cmd(&op, &["--host", "build-2"]).await.unwrap();
        assert_eq!(hold_ids(&h2), [4, 5, 6]);

        let s1 = list_cmd(&op, &["--seat", "w1"]).await.unwrap();
        assert_eq!(hold_ids(&s1), [2, 3, 10]);

        let s2 = list_cmd(&op, &["--seat", "w2"]).await.unwrap();
        assert_eq!(hold_ids(&s2), [3]);

        let r_impl = list_cmd(&op, &["--role", "impl"]).await.unwrap();
        assert_eq!(hold_ids(&r_impl), [8]);

        let args = ["--role", "review-final"];
        let r_rev = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&r_rev), [9]);

        let args = ["--host", "build-1", "--seat", "w1"];
        let combo = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&combo), [2]);
        assert_eq!(combo.value, json!({"holds": [hs.holds[1]]}));

        for args in [
            ["--host", "build-2", "--seat", "w1"],
            ["--host", "build-1", "--role", "impl"],
            ["--seat", "w1", "--role", "impl"],
        ] {
            let empty = list_cmd(&op, &args).await.unwrap();
            assert_eq!(empty.value, json!({"holds": []}));
            assert_eq!(empty.text, "no matching dispatch hold");
        }
    }

    #[tokio::test]
    async fn hold_list_active_filter_uses_virtual_clock() {
        let (bus, clock) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        // Epoch is 2026-12-18T00:00:00Z.
        let h1 = mk_hold(Some("build-1"), &[], "past");
        let h2 = mk_hold(Some("build-1"), &[], "at now");
        let h3 = mk_hold(Some("build-1"), &[], "one sec left");
        let h4 = mk_hold(None, &[], "no expiry");
        let role_impl = json!({"kind": "role", "role": "impl"});
        let h5 = covers_hold(role_impl, "five min");
        let cases = [
            until_hold(h1, "20261217T235959Z"),
            until_hold(h2, "20261218T000000Z"),
            until_hold(h3, "20261218T000001Z"),
            h4,
            until_hold(h5, "20261218T000500Z"),
        ];
        let mut hs = Holds::default();
        for h in cases {
            hs.add(h).unwrap();
        }
        let doc = json!({"dispatch_hold": hs});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let all = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(hold_ids(&all), [1, 2, 3, 4, 5]);

        let active = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&active), [3, 4, 5]);

        let args = ["--host", "build-1", "--active"];
        let h1_active = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&h1_active), [3, 4]);

        clock.advance(chrono::Duration::seconds(1));
        let after_1s = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&after_1s), [4, 5]);

        let args = ["--role", "impl", "--active"];
        let role_active = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&role_active), [5]);

        clock.advance(chrono::Duration::minutes(5));
        let role_expired = list_cmd(&op, &args).await.unwrap();
        assert_eq!(role_expired.value, json!({"holds": []}));
        assert_eq!(role_expired.text, "no matching dispatch hold");

        let still_active = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&still_active), [4]);
    }

    #[tokio::test]
    async fn hold_list_empty_and_invalid_inputs() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        // Invalid inputs fail before reading doc.rules.rules.
        let long = "a".repeat(33);
        for bad in ["", "-a", "Bad.Host", long.as_str()] {
            let res = list_cmd(&op, &["--host", bad]).await;
            assert!(res.is_err(), "host {bad:?}");
        }
        for bad in ["", "-w1", "Bad.Seat", long.as_str()] {
            let err = list_cmd(&op, &["--seat", bad]).await.unwrap_err();
            assert!(err.is::<hgl_ai_kit::command::Usage>(), "{bad:?}");
        }
        for bad in ["", "-impl", "1impl", "Impl", "im_pl", long.as_str()] {
            let res = list_cmd(&op, &["--role", bad]).await;
            assert!(res.is_err(), "role {bad:?}");
        }

        rules_hub.doc_create(RULES, json!({})).await.unwrap();
        let empty = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(empty.value, json!({"holds": []}));
        assert_eq!(empty.text, "no dispatch hold");

        let filtered = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(filtered.value, json!({"holds": []}));
        assert_eq!(filtered.text, "no matching dispatch hold");
    }

    #[tokio::test]
    async fn hold_list_table_is_aligned_redacted_and_bounded() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        let mut h1 = mk_hold(Some("build-1"), &[], "maintenance");
        h1.by = "operator".into();
        let role_impl = json!({"kind": "role", "role": "impl"});
        let mut h2 = covers_hold(role_impl, "cutover");
        h2.by = "controller".into();
        h2.until = Some("20261218T170000Z".into());
        let mut exact = Holds::default();
        exact.add(h1).unwrap();
        exact.add(h2).unwrap();
        let doc = json!({"dispatch_hold": exact});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let done = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(
            done.text,
            concat!(
                "ID  SCOPE                  UNTIL             BY          REASON\n",
                "#1  every seat on build-1  -                 operator    maintenance\n",
                "#2  role impl              20261218T170000Z  controller  cutover"
            )
        );
        assert_eq!(done.value, json!({"holds": exact.holds}));

        let home = ["/", "home", "/alice/cred.pem"].concat();
        let pad = "x".repeat(200);
        let long_reason = format!("token=secret123 {home}\n\x1b[31m {pad}");
        let names: Vec<String> = (1..=9).map(|i| format!("seat-{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut messy = mk_hold(Some("build-1"), &refs, &long_reason);
        messy.by = format!("lead-{}", "b".repeat(90));
        let future = json!({
            "kind": "future",
            "api_key": "raw-secret",
            "note": "token=abc123\x1b[2J"
        });
        let worker = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 5449}
        });
        let task = json!({"kind": "task", "task": {"repo": "hgl-ai", "issue": 5449}});
        let acct = json!({"kind": "account", "account": "claude-a"});
        let cases = [
            messy,
            covers_hold(future, "unknown scope"),
            restart_hold("build-2", "kernel update"),
            covers_hold(task, "task pause"),
            covers_hold(acct, "account pause"),
            covers_hold(worker, "worker pause"),
        ];
        let mut rich = Holds::default();
        for h in cases {
            rich.add(h).unwrap();
        }

        let table = format_table(&rich.holds, false);
        let rows: Vec<&str> = table.lines().collect();
        assert_eq!(rows.len(), rich.holds.len() + 1, "{table}");
        for leak in ["secret123", "raw-secret", "abc123", "alice", "\x1b"] {
            assert!(!table.contains(leak), "leaked {leak:?}:\n{table}");
        }
        assert!(rows[1].contains("[redacted]"), "{}", rows[1]);
        assert!(rows[1].contains(r"\u{1b}[31m"), "{}", rows[1]);
        assert!(rows[1].ends_with('…'), "{}", rows[1]);
        assert!(rows[2].contains("[redacted]"), "{}", rows[2]);
        let r3 = rows[3];
        assert!(r3.contains("every seat on build-2 (restart)"));
        let r4 = rows[4];
        assert!(r4.contains("task hgl-ai#5449"), "{r4}");
        let r5 = rows[5];
        assert!(r5.contains("account claude-a"), "{r5}");
        let r6 = rows[6];
        assert!(r6.contains("seat impl-hgl-ai#5449"), "{r6}");
        for row in &rows {
            assert_eq!(*row, row.trim_end(), "trailing: {row:?}");
        }
        // Check column alignment in chars across every row.
        let header = rows[0];
        let cols = ["ID", "SCOPE", "UNTIL", "BY", "REASON"];
        let starts: Vec<usize> = cols.iter().map(|h| header.find(h).unwrap()).collect();
        for row in &rows[1..] {
            let chars: Vec<char> = row.chars().collect();
            for &start in &starts[1..] {
                assert_eq!(chars[start - 2], ' ', "col {start}");
                assert_eq!(chars[start - 1], ' ', "col {start}");
                assert_ne!(chars[start], ' ', "col {start}");
            }
        }
    }
}

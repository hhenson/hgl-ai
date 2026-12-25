//! `doc.coordinator.accounts`: for each account of the rules, whether it gets
//! work now, and if not why and until when (#3904). A watcher writes it beside
//! the decisions, never in the path of one. It looks when something changes
//! that a decision reads, and when time alone changes what one would say.
use crate::{Kept, Live, Pool, again, allowance, dispatch, redact};
use anyhow::{Error, Result, anyhow, bail};
use futures::{
    FutureExt, StreamExt,
    stream::{self, BoxStream, SelectAll},
};
use hgl_ai_kit::{
    Hub, HubError, Revisions, Time,
    clock::utc_stamp,
    command::{self, Done, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    io::Read,
    sync::Arc,
};

const DOC: &str = "doc.coordinator.accounts";
const SEATS: &str = "doc.bridge.seat.";

pub const USAGE: &str =
    "usage: hgl-ai coordinator accounts [--family FAMILY] [--available|--blocked] [--json]";

/// Filters for `hgl-ai coordinator accounts`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub family: Option<String>,
    pub availability: Option<Availability>,
}

/// Filter by whether an account currently gets work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Available,
    Blocked,
}

impl Asked {
    fn set_mode(&mut self, next: Availability) -> Result<(), &'static str> {
        use Availability::{Available, Blocked};
        match (self.availability, next) {
            (Some(Available), Available) => Err("--available is given twice"),
            (Some(Blocked), Blocked) => Err("--blocked is given twice"),
            (Some(_), _) => Err("--available and --blocked cannot be used together"),
            (None, _) => {
                self.availability = Some(next);
                Ok(())
            }
        }
    }
}

/// Validate raw `accounts` arguments before `command::parse` reads any file or
/// collapses repeated global flags (`--json`, `--host-file`, `--request`).
/// Returns `Ok(true)` for a valid `accounts` invocation, `Ok(false)` for any
/// other subcommand, and `Err(Usage)` for invalid `accounts` global flags.
pub fn check_raw(args: &[String]) -> Result<bool> {
    let mut words: Vec<&str> = Vec::new();
    let mut json_count = 0usize;
    let mut host_file_count = 0usize;
    let mut missing_host_file = false;
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--json" if inline.is_none() => json_count += 1,
            "--host-file" => {
                host_file_count += 1;
                if inline.is_none() && it.next().is_none() {
                    missing_host_file = true;
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    let _ = it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let is_accounts = matches!(
        words.as_slice(),
        ["accounts", ..] | ["coordinator", "accounts", ..]
    );
    if !is_accounts {
        return Ok(false);
    }
    let usage = |why: &str| Error::from(Usage(format!("{why}; {USAGE}")));
    if has_request {
        return Err(usage("no request file is taken"));
    }
    if json_count > 1 {
        return Err(usage("--json is given twice"));
    }
    if host_file_count > 1 {
        return Err(usage("--host-file is given twice"));
    }
    if missing_host_file {
        return Err(usage("--host-file needs a file"));
    }
    Ok(true)
}

/// Parse raw command arguments, validating `accounts` global flags before
/// [`command::parse`] reads any `--request` file or collapses duplicates.
pub fn parse_args(args: &[String], stdin: &mut dyn Read) -> Result<command::Ctx> {
    check_raw(args)?;
    command::parse(args, stdin)
}

/// The filter that the arguments ask for, or none where they ask something else.
/// Fails with [`Usage`] before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<Asked>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (["accounts", rest @ ..] | ["coordinator", "accounts", rest @ ..]) = args.as_slice() else {
        return Ok(None);
    };
    let usage = |why: &str| Error::from(Usage(format!("{why}; {USAGE}")));
    if ctx.request.is_some() {
        return Err(usage("no request file is taken"));
    }
    let mut filter = Asked::default();
    let mut left = rest;
    while let [arg, tail @ ..] = left {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (*arg, None),
        };
        match flag {
            "--available" if inline.is_none() => {
                filter.set_mode(Availability::Available).map_err(usage)?;
                left = tail;
            }
            "--blocked" if inline.is_none() => {
                filter.set_mode(Availability::Blocked).map_err(usage)?;
                left = tail;
            }
            "--family" => {
                if filter.family.is_some() {
                    return Err(usage("--family is given twice"));
                }
                let (value, next) = match inline {
                    Some(value) => (value, tail),
                    None => {
                        let [value, next @ ..] = tail else {
                            return Err(usage("--family needs a value"));
                        };
                        (*value, next)
                    }
                };
                let value = value.trim();
                if value.is_empty() || value.starts_with('-') {
                    return Err(usage("--family needs a family name"));
                }
                filter.family = Some(value.to_owned());
                left = next;
            }
            _ => return Err(usage(&format!("unexpected argument {arg:?}"))),
        }
    }
    Ok(Some(filter))
}

#[derive(Deserialize)]
struct AccountsDoc {
    at: String,
    accounts: BTreeMap<String, AccountEntry>,
}

#[derive(Deserialize)]
struct AccountEntry {
    host: String,
    runtime: String,
    #[serde(default)]
    usage: Option<String>,
    open: bool,
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    stop_at_pct: Option<f64>,
    workers: usize,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    models: BTreeMap<String, ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    open: bool,
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    workers: usize,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Serialize)]
struct SeatsView {
    used: usize,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct ModelRow {
    open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    workers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

#[derive(Serialize)]
struct AccountRow {
    account: String,
    host: String,
    runtime: String,
    family: Option<String>,
    families: Vec<String>,
    state: &'static str,
    gets_work: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_at_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    seats: SeatsView,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<String>,
    models: BTreeMap<String, ModelRow>,
}

struct Families {
    models: BTreeMap<String, String>,
    seats: BTreeMap<String, BTreeSet<String>>,
}

impl Families {
    fn from_rules(rules: Option<&Value>) -> Self {
        let mut models = BTreeMap::new();
        let mut seats: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let Some(rules) = rules else {
            return Self { models, seats };
        };
        if let Some(map) = rules.get("models").and_then(Value::as_object) {
            for (name, spec) in map {
                if let Some(family) = spec.get("family").and_then(Value::as_str)
                    && !family.is_empty()
                {
                    models.insert(name.clone(), family.to_owned());
                }
            }
        }
        if let Some(list) = rules.get("seat").and_then(Value::as_array) {
            for seat in list {
                let Some(account) = seat.get("account").and_then(Value::as_str) else {
                    continue;
                };
                let family = seat
                    .get("family")
                    .and_then(Value::as_str)
                    .filter(|f| !f.is_empty())
                    .or_else(|| {
                        seat.get("model")
                            .and_then(Value::as_str)
                            .and_then(|m| models.get(m).map(String::as_str))
                    });
                if let Some(family) = family {
                    seats
                        .entry(account.to_owned())
                        .or_default()
                        .insert(family.to_owned());
                }
            }
        }
        Self { models, seats }
    }

    fn of_model(&self, model: &str) -> Option<&str> {
        self.models.get(model).map(String::as_str)
    }

    fn of_account(&self, name: &str, models: &BTreeMap<String, ModelEntry>) -> BTreeSet<String> {
        let mut found: BTreeSet<String> = models
            .keys()
            .filter_map(|m| self.of_model(m).map(str::to_owned))
            .collect();
        if found.is_empty()
            && let Some(from_seats) = self.seats.get(name)
        {
            found.extend(from_seats.iter().cloned());
        }
        found
    }
}

fn blocked_reason(cause: Option<&str>, detail: Option<&str>, until: Option<&str>) -> String {
    let cause = cause.unwrap_or("blocked");
    let detail = detail.filter(|d| !d.is_empty() && *d != cause);
    let base = match detail {
        Some(detail) => format!("{cause}: {detail}"),
        None => cause.to_owned(),
    };
    match until.filter(|u| !u.is_empty()) {
        Some(until) => format!("{base} (until {until})"),
        None => base,
    }
}

fn partial_reason(models: &BTreeMap<String, ModelRow>) -> Option<String> {
    let closed: Vec<String> = models
        .iter()
        .filter(|(_, m)| !m.open)
        .map(|(name, m)| {
            let cause = m.cause.as_deref().unwrap_or("blocked");
            match m.until.as_deref().filter(|u| !u.is_empty()) {
                Some(until) => format!("{name}: {cause} (until {until})"),
                None => format!("{name}: {cause}"),
            }
        })
        .collect();
    (!closed.is_empty()).then(|| closed.join("; "))
}

fn render_table(rows: &[AccountRow]) -> String {
    let mut grid = vec![vec![
        "ACCOUNT".to_owned(),
        "FAMILY".to_owned(),
        "HOST".to_owned(),
        "STATE".to_owned(),
        "SEATS".to_owned(),
        "REASON".to_owned(),
    ]];
    for row in rows {
        let family = row.family.as_deref().unwrap_or("-");
        let seats = match row.seats.limit {
            Some(limit) => format!("{}/{limit}", row.seats.used),
            None => row.seats.used.to_string(),
        };
        let reason = row.reason.as_deref().unwrap_or("-");
        grid.push(vec![
            row.account.clone(),
            family.to_owned(),
            row.host.clone(),
            row.state.to_owned(),
            seats,
            reason.to_owned(),
        ]);
    }
    let cols = grid[0].len();
    let widths: Vec<usize> = (0..cols)
        .map(|i| grid.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in &grid {
        let cells: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn unique_key(used: &mut BTreeSet<String>, raw: &str) -> String {
    let base = redact::line(raw);
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}#{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// Read `doc.coordinator.accounts` (and `doc.rules.rules` for model families),
/// filter according to `filter`, and format both text and JSON output.
pub async fn show(hub: &dyn Hub, filter: &Asked) -> Result<Done> {
    let Some(doc) = hub.doc_get(DOC).await? else {
        let value = json!({ "at": null, "accounts": [] });
        let text = "no account state published yet (doc.coordinator.accounts is absent)\n";
        return Ok(Done::new(value, text));
    };
    let doc: AccountsDoc = serde_json::from_value(doc.value).map_err(|e| {
        let why = redact::line(&e.to_string());
        anyhow!("invalid document {DOC}: {why}")
    })?;
    let no_rules = |why: &str| -> Result<Option<Value>> {
        if filter.family.is_some() {
            let r = dispatch::RULES;
            bail!("--family filtering is unavailable: {r} {why}");
        }
        Ok(None)
    };
    let rules = match hub.doc_get(dispatch::RULES).await {
        Ok(Some(doc)) if doc.value.is_object() => Some(doc.value),
        Ok(Some(_)) => no_rules("is not readable")?,
        Ok(None) => no_rules("is not published")?,
        Err(HubError::Denied { .. }) => no_rules("cannot be read")?,
        Err(e) => return Err(e.into()),
    };
    let families = Families::from_rules(rules.as_ref());
    let mut rows = Vec::new();
    let mut account_keys = BTreeSet::new();
    for (name, entry) in doc.accounts {
        match filter.availability {
            Some(Availability::Available) if !entry.open => continue,
            Some(Availability::Blocked) if entry.open => continue,
            _ => {}
        }
        let raw_families = families.of_account(&name, &entry.models);
        if let Some(wanted) = &filter.family
            && !raw_families.contains(wanted)
        {
            continue;
        }
        let families_out: Vec<String> = raw_families.iter().map(|f| redact::line(f)).collect();
        let family = (!families_out.is_empty()).then(|| families_out.join(","));
        let cause = entry.cause.as_deref().map(redact::line);
        let until = entry.until.as_deref().map(redact::line);
        let detail = entry.detail.as_deref().map(redact::line);
        let mut model_keys = BTreeSet::new();
        let mut models = BTreeMap::new();
        for (model_name, model) in entry.models {
            let model_family = families.of_model(&model_name).map(redact::line);
            let row = ModelRow {
                open: model.open,
                family: model_family,
                cause: model.cause.as_deref().map(redact::line),
                until: model.until.as_deref().map(redact::line),
                detail: model.detail.as_deref().map(redact::line),
                workers: model.workers,
                limit: model.limit,
            };
            let key = unique_key(&mut model_keys, &model_name);
            models.insert(key, row);
        }
        let reason = if entry.open {
            partial_reason(&models)
        } else {
            let (c, d, u) = (cause.as_deref(), detail.as_deref(), until.as_deref());
            Some(blocked_reason(c, d, u))
        };
        let account = unique_key(&mut account_keys, &name);
        rows.push(AccountRow {
            account,
            host: redact::line(&entry.host),
            runtime: redact::line(&entry.runtime),
            family,
            families: families_out,
            state: if entry.open { "available" } else { "blocked" },
            gets_work: entry.open,
            cause,
            until,
            detail,
            scope: entry.scope.as_deref().map(redact::line),
            window: entry.window.as_deref().map(redact::line),
            stop_at_pct: entry.stop_at_pct,
            reason,
            seats: SeatsView {
                used: entry.workers,
                limit: entry.limit,
            },
            usage: entry.usage.as_deref().map(redact::line),
            models,
        });
    }
    let at = redact::line(&doc.at);
    let text = if rows.is_empty() {
        if filter.family.is_some() || filter.availability.is_some() {
            format!("no matching accounts (as of {at})\n")
        } else {
            format!("no accounts configured (as of {at})\n")
        }
    } else {
        render_table(&rows)
    };
    let value = json!({ "at": at, "accounts": rows });
    Ok(Done::new(value, text))
}

/// Keep the document true. No fault of the hub or of a record ends this: it is
/// logged, and tried again at the next look. `kept` is that of the dispatch, whose
/// documents a look takes too.
pub async fn watch_accounts(hub: Arc<dyn Hub>, tuning: Live, kept: Kept) -> Infallible {
    let mut log = Log::default();
    loop {
        let Err(e) = follow(hub.as_ref(), &tuning, &kept, &mut log).await;
        log.failed(&e, &tuning);
        let clock = hub.clock();
        clock.until(clock.now() + every(&tuning)).await;
    }
}

/// The last failure that was logged, so that one which stays is said once.
#[derive(Default)]
struct Log(Option<String>);

impl Log {
    fn failed(&mut self, e: &Error, tuning: &Live) {
        let why = redact::single_line(&format!("{e:#}"), tuning.get().escalation_bytes);
        if self.0.as_ref() != Some(&why) {
            eprintln!("coordinator: {DOC} is not up to date: {why}");
            self.0 = Some(why);
        }
    }
}

fn every(tuning: &Live) -> chrono::Duration {
    tuning.refresh();
    chrono::Duration::seconds(tuning.get().accounts_look_seconds as i64)
}

/// A watch that ends is an error, so that it is opened again.
fn changes(docs: Revisions) -> BoxStream<'static, Result<()>> {
    let docs = docs.map(|doc| doc.map(drop).map_err(Error::from));
    let end = stream::once(async { Err(anyhow!("a watch ended")) });
    docs.chain(end).boxed()
}

/// Look after each change, until a watch fails. The first look follows the
/// opened watches, so a restart finds what changed before it.
async fn follow(hub: &dyn Hub, tuning: &Live, kept: &Kept, log: &mut Log) -> Result<Infallible> {
    let clock = hub.clock();
    let mut changed = SelectAll::new();
    // The list of waits has the logins that are signed out, and the turns that
    // ran out (`ran_out`), which spend an account before a reading does,
    // and the list of open binds names the hosts that do not answer.
    let lists = [allowance::WAITS, again::BIND.doc];
    for name in [dispatch::RULES, dispatch::KEY].into_iter().chain(lists) {
        changed.push(changes(hub.doc_watch(name).await?));
    }
    for prefix in [allowance::ACCOUNTS, SEATS] {
        changed.push(changes(hub.doc_watch_all(prefix).await?));
    }
    loop {
        // One look serves every change that is here already.
        while let Some(Some(change)) = changed.next().now_or_never() {
            change?;
        }
        let ready = clock.now() + every(tuning);
        let next = match Box::pin(look(hub, dispatch::Reading::new(kept, tuning.get()))).await {
            Ok(next) => {
                log.0 = None;
                next
            }
            Err(e) => {
                log.failed(&e, tuning);
                Some(ready)
            }
        };
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            Some(change) = changed.next() => change?,
            () = due => (),
        }
        clock.until(ready).await;
    }
}

/// Write the document if it says something else now. Gives the time at which
/// it can change with no event.
async fn look(hub: &dyn Hub, reading: dispatch::Reading) -> Result<Option<Time>> {
    let rules = dispatch::rules(hub).await?;
    let mut snapshot = dispatch::places(hub, reading.clone()).await?;
    // For any task, so also the hosts that one of the listed tasks waits for.
    snapshot.silent = again::silent_hosts(hub, None).await?;
    let usage = reading.usage(hub).await?;
    let signed_out = allowance::signed_out(hub).await?;
    let pool = Pool {
        rules: &rules,
        snapshot: &snapshot,
        usage: &usage,
        signed_out: &signed_out,
        now: hub.clock().now(),
    };
    let accounts = serde_json::to_value(pool.accounts())?;
    let old = hub.doc_get(DOC).await?;
    if old.as_ref().is_none_or(|d| d.value["accounts"] != accounts) {
        let value = json!({"at": utc_stamp(pool.now), "accounts": accounts});
        match old {
            Some(old) => hub.doc_update(DOC, value, old.revision).await?,
            None => hub.doc_create(DOC, value).await?,
        };
    }
    Ok(pool.next_turn())
}

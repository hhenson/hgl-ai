//! Checks which a row's JSON shape alone cannot establish.
use crate::{
    Seat,
    edit::{self, line},
    fleet::{Fleet, MAX_ROWS, MAX_TEXT},
    parse_duration, ruling,
    runbook::{Runbook, revision_key},
    schedule::ScheduleDef,
    schema,
    screen::{ScreenMode, ScreenRule},
    standing, store, turn_programs,
    usage_dispatch::Policy,
    ways,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message, clock::parse_stamp, hub, key_token};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn login_key(host: &str, name: &str) -> String {
    format!(
        "doc.rules.login.{}.{}",
        key_token(host).unwrap(),
        key_token(name).unwrap()
    )
}

// A signed-out report can omit the host. The publishing bridge always names it.
// Ignore old redeliveries by stream position, never by the sender's clock.
pub async fn observe(h: &dyn Hub, host: &str, m: &Message) -> Result<()> {
    let b = &m.body;
    let key = login_key(host, b["login"].as_str().unwrap());
    let report = json!({"seq":m.place.seq,"signed_in":b["signed_in"],"user":b["user"],"runtime":b["runtime"],
        "separate":b["adaptor"]["runtime"]==b["runtime"] && b["adaptor"]["login_dir"]["available"]==true});
    for _ in 0..crate::operating::attempts(h).await? {
        let old = h.doc_get(&key).await?;
        if old
            .as_ref()
            .is_some_and(|d| d.value["seq"].as_u64() >= Some(m.place.seq))
        {
            return Ok(());
        }
        if store::cas(h, &key, report.clone(), old.as_ref())
            .await?
            .is_some()
        {
            return Ok(());
        }
    }
    anyhow::bail!("login report changed concurrently")
}

pub(crate) fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
pub(crate) fn map(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}
pub(crate) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

async fn accounts(h: &dyn Hub, doc: &Value, old: &Value, event: &Value) -> Result<()> {
    // Only a set names accounts to reassert. A revert's keys are what it changed,
    // so its unchanged groups need no live login.
    let key = if event.get("reverted_to").is_some() {
        ""
    } else {
        text(&event["keys"][0])
    };
    let all = key == "accounts";
    let target = key.strip_prefix("accounts.");
    let mut groups = BTreeMap::new();
    for (name, row) in map(&doc["accounts"]) {
        ensure!(hub::is_seat(name), "invalid account name");
        let host = text(&row["host"]);
        let group = (host, text(&row["user"]), text(&row["runtime"]));
        ensure!(!matches!(host, "all" | "screen"), "reserved host label");
        for (model, _) in map(&row["models"]) {
            ensure!(hub::is_model(model), "invalid model limit")
        }
        groups
            .entry(group)
            .or_insert_with(Vec::new)
            .push((name, row));
    }
    for ((host, _, _), members) in groups {
        if !all
            && members
                .iter()
                .all(|(n, v)| Some(n.as_str()) != target && old["accounts"][*n] == **v)
        {
            continue;
        }
        for (name, row) in &members {
            let report = h
                .doc_get(&login_key(host, name))
                .await?
                .context("login not reported")?
                .value;
            ensure!(
                report["signed_in"] == true
                    && report["user"] == row["user"]
                    && report["runtime"] == row["runtime"],
                "login missing, signed out or mismatched"
            );
            ensure!(
                members.len() == 1 || report["separate"] == true,
                "runtime needs separate users"
            );
        }
    }
    Ok(())
}

fn reserved(name: &Seat) -> bool {
    name.is_reserved()
        || ["builder-", "r-", "logs-"]
            .iter()
            .any(|p| name.as_str().starts_with(p))
}

/// What is wrong with the deputy's section (hgl-ai#3954), against the rows that it names.
/// Without it there is no deputy. No row states a model's runtime, and a family does not
/// tell it: so all accounts that the menu gives one model must be of one runtime.
fn deputy_faults(doc: &Value) -> Vec<String> {
    let mut faults = Vec::new();
    let Some(deputy) = doc.get("deputy") else {
        return faults;
    };
    let name = deputy["name"].as_str().unwrap_or("deputy");
    if Seat::new(name).is_ok_and(|seat| reserved(&seat)) {
        faults.push(format!("deputy.name is reserved: {name}"));
    }
    if rows(&doc["seat"]).any(|row| row["name"] == name) {
        faults.push(format!("deputy.name is the name of another seat: {name}"));
    }
    let default = text(&deputy["default"]);
    if deputy["models"].get(default).is_none() {
        faults.push(format!(
            "deputy.default is no row of deputy.models: {default}"
        ));
    }
    let mut runtimes = BTreeMap::new();
    for (row, offer) in map(&deputy["models"]) {
        if !ways::is_id(row) {
            faults.push(format!(
                "deputy.models has a row with an invalid name: `{row}`"
            ));
        }
        let at = format!("deputy.models.{row} names an");
        let model = text(&offer["model"]);
        if doc["models"].get(model).is_none() {
            faults.push(format!("{at} unknown model: {model}"));
        }
        for account in rows(&offer["accounts"]).map(text) {
            let Some(login) = doc["accounts"].get(account) else {
                faults.push(format!("{at} unknown account: {account}"));
                continue;
            };
            if login["host"] != deputy["host"] {
                faults.push(format!(
                    "{at} account that is not on the host of the deputy: {account}"
                ));
            }
            let runtime = &login["runtime"];
            if *runtimes.entry(model).or_insert(runtime) != runtime {
                faults.push(format!(
                    "{at} account of another runtime for {model}: {account}"
                ));
            }
        }
    }
    faults
}

/// Earlier versions stored the section unchecked. As with [`changed_rows`], the faults of a
/// stored one block no other change. Such a change may clear one, as where it adds a row
/// that the section names, and may add none. A change of the section must leave none.
pub(crate) fn no_new_fault(
    section: &str,
    faults: fn(&Value) -> Vec<String>,
    doc: &Value,
    old: &Value,
) -> Result<()> {
    let stored = if doc.get(section) == old.get(section) {
        faults(old)
    } else {
        vec![]
    };
    if let Some(fault) = faults(doc).into_iter().find(|f| !stored.contains(f)) {
        anyhow::bail!(fault);
    }
    Ok(())
}

/// Whether an account of `runtime` takes `effort`. Only kimi's efforts are known here.
pub(crate) fn takes_effort(runtime: &Value, effort: Option<&Value>) -> bool {
    runtime != "kimi"
        || effort.is_none_or(|e| matches!(text(e), "low" | "medium" | "high" | "xhigh" | "max"))
}

fn bindings(doc: &Value) -> Result<()> {
    for (name, _) in map(&doc["models"]) {
        ensure!(hub::is_model(name), "invalid model name")
    }
    let mut names = BTreeSet::new();
    for row in rows(&doc["seat"]) {
        let name = Seat::new(text(&row["name"])).map_err(anyhow::Error::msg)?;
        ensure!(!reserved(&name), "reserved seat");
        ensure!(names.insert(name), "duplicate seat");
        ensure!(
            row["headless"] != true || row["role"] == "controller",
            "only a controller can be headless"
        );
        ensure!(
            rows(&row["qualities"]).count() <= MAX_ROWS
                && rows(&row["qualities"]).all(|v| line(text(v), MAX_TEXT)),
            "invalid seat qualities"
        );
        let account = &doc["accounts"][text(&row["account"])];
        ensure!(
            account.is_object(),
            "control seat needs a configured account"
        );
        let model = &doc["models"][text(&row["model"])];
        ensure!(
            model.is_object() && row.get("family").is_none_or(|f| *f == model["family"]),
            "missing model or mismatched family"
        );
        ensure!(
            takes_effort(&account["runtime"], row.get("effort")),
            "invalid kimi effort"
        );
    }
    for row in rows(&doc["mix"]) {
        for offer in rows(&row["models"]) {
            ensure!(
                doc["models"][text(&offer["model"])].is_object(),
                "unknown mix model"
            );
            for name in rows(&offer["accounts"]) {
                ensure!(
                    doc["accounts"][text(name)].is_object(),
                    "unknown mix account"
                );
            }
        }
    }
    Ok(())
}

/// The accounts and models that the mix offers and no usage guard covers, of the accounts
/// that `asked` takes.
fn unguarded(doc: &Value, asked: impl Fn(&str) -> bool) -> BTreeSet<(&str, &str)> {
    let policy: Option<Policy> = doc
        .get("usage_dispatch")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let mut found = BTreeSet::new();
    for offer in rows(&doc["mix"]).flat_map(|row| rows(&row["models"])) {
        let model = text(&offer["model"]);
        for account in rows(&offer["accounts"]).map(text).filter(|a| asked(a)) {
            let runtime = text(&doc["accounts"][account]["runtime"]);
            let covers = |p: &Policy| p.covers(account, runtime, model);
            if !policy.as_ref().is_some_and(covers) {
                found.insert((account, model));
            }
        }
    }
    found
}

/// The most offers that one answer names.
const MAX_WARNINGS: usize = 20;

/// What the asker of a valid edit is told, by the keys that it names (hgl-ai#6627). An
/// edit of the mix or of the usage policy is told of every offer without a guard, one of
/// an account of that account's. No other key can take a guard from an offer.
pub fn warnings(doc: &Value, keys: &Value) -> Vec<String> {
    let keys: Vec<_> = rows(keys).map(text).collect();
    let whole = keys.iter().any(|key| {
        *key == "accounts" || matches!(key.split('.').next(), Some("mix" | "usage_dispatch"))
    });
    let accounts: BTreeSet<_> = keys
        .iter()
        .filter_map(|key| key.strip_prefix("accounts."))
        .collect();
    let flow_warnings = crate::flow::warnings(&doc["flow"]);
    if !whole && accounts.is_empty() {
        return flow_warnings;
    }
    let max_warnings = crate::operating::count(doc, "max_warnings", MAX_WARNINGS);
    let found = unguarded(doc, |account| whole || accounts.contains(account));
    let mut lines: Vec<_> = found
        .iter()
        .take(max_warnings)
        .map(|(account, model)| {
            format!("the mix offers account {account} with model {model}: no usage guard")
        })
        .collect();
    if found.len() > max_warnings {
        let more = found.len() - max_warnings;
        lines.push(format!("{more} more offers of the mix have no usage guard"));
    }
    lines.extend(flow_warnings);
    lines
}

/// What the keys below the host are in a figure that the schema has as a map of maps. The
/// contracts' schemas have no word for the keys of a map, so the description says it.
#[derive(Debug, PartialEq)]
pub(crate) enum Below {
    Repository,
    Step,
    Peer,
}

/// `None` is a figure without such a map, or one whose description does not say. A test
/// refuses the second.
pub(crate) fn below_host(shape: &Value) -> Option<Below> {
    shape["additionalProperties"].get("additionalProperties")?;
    let says = text(&shape["description"]).to_ascii_lowercase();
    [
        ("by host then repository", Below::Repository),
        ("by host, then step name", Below::Step),
        ("by host then configured peer", Below::Peer),
    ]
    .into_iter()
    .find_map(|(words, below)| says.contains(words).then_some(below))
}

/// Per-host figures are read by host name, and those by host and repository by both. A
/// stored invalid key can be left in place or removed. Figures this version does not know
/// are left alone.
fn figure_hosts(section: &str, doc: &Value, old: &Value) -> Result<()> {
    for (figure, shape) in map(&schema::sections()[section]["properties"]) {
        let by_repo = below_host(shape) == Some(Below::Repository);
        for (host, v) in map(&doc[section][figure]) {
            let stored = &old[section][figure][host];
            ensure!(
                hub::is_host(host) || old[section][figure].get(host) == Some(v),
                "{section}.{figure} needs a host name: 1 to 32 of a-z, 0-9 and -, not - first"
            );
            if by_repo {
                for (repo, v) in map(v) {
                    ensure!(
                        hub::is_repo(repo) || stored.get(repo) == Some(v),
                        "invalid repository name in {section}.{figure}"
                    );
                }
            }
        }
    }
    Ok(())
}

/// A unit's name, as `file.unit.v1` has it: `^[a-z][a-z0-9-]{0,31}$`.
fn is_unit(s: &str) -> bool {
    hub::is_host(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

/// The role of the turns of a worker with the role `s`, where `s` is a worker's role in
/// `seat-parts.v1`. Each review stage has the reviewer's.
fn turn_role(s: &str) -> Option<&'static str> {
    let worker = hub::Seat::Worker {
        role: s.into(),
        repo: "any".into(),
        issue: 1,
    };
    worker.check().ok()?;
    match s {
        "impl" => Some("implementor"),
        "debug" => Some("debugger"),
        "test" => Some("test-writer"),
        "pin" => Some("pin-updater"),
        _ => s.starts_with("review").then_some("reviewer"),
    }
}

/// A layer goes by the role of a turn, the one name that its reader looks up: a role of a
/// `seat` row, or the deputy.
fn layer_role(role: &str) -> Result<()> {
    let seat = &schema::sections()["seat"]["items"]["properties"]["role"]["enum"];
    if role == "deputy" || rows(seat).any(|r| r == role) {
        return Ok(());
    }
    if let Some(turn) = turn_role(role) {
        anyhow::bail!("context.layers.{role} is a worker's role: use context.layers.{turn}");
    }
    anyhow::bail!("undefined role: context.layers.{role}")
}

/// Whether every field of `v` is one that its reader kept, at every depth.
fn known(v: &Value, kept: &Value) -> bool {
    match (v, kept) {
        (Value::Object(v), Value::Object(kept)) => v
            .iter()
            .all(|(k, v)| kept.get(k).is_some_and(|kept| known(v, kept))),
        (Value::Array(v), Value::Array(kept)) => v.iter().zip(kept).all(|(v, kept)| known(v, kept)),
        _ => true,
    }
}

/// The checks that earlier versions did not make (hgl-ai#2911). As with
/// [`figure_hosts`], a stored row that breaks one stays until it is corrected or
/// removed and blocks no other change.
fn changed_rows(doc: &Value, old: &Value) -> Result<()> {
    fn changed<'a>(
        new: &'a Value,
        old: &'a Value,
    ) -> impl Iterator<Item = (&'a String, &'a Value)> {
        map(new).filter(move |(name, row)| old.get(name.as_str()) != Some(*row))
    }
    for (role, _) in changed(&doc["context"]["layers"], &old["context"]["layers"]) {
        layer_role(role)?;
    }
    for (name, _) in changed(&doc["pins"], &old["pins"]) {
        ensure!(is_unit(name), "a pin needs a unit name: pins.{name}");
    }
    for section in ["pins", "freezes"] {
        for (name, row) in changed(&doc[section], &old[section]) {
            for (field, max) in [("reason", 200), ("by", 64)] {
                ensure!(
                    line(text(&row[field]), max),
                    "{field} must be one line of 1 to {max} bytes: {section}.{name}"
                );
            }
        }
    }
    for (name, row) in changed(&doc["schedules"], &old["schedules"]) {
        ensure!(
            line(text(&row["by"]), 64),
            "by must be one line of 1 to 64 bytes: schedules.{name}"
        );
        let entry: ScheduleDef = serde_json::from_value(row.clone())?;
        ensure!(
            known(row, &serde_json::to_value(entry)?),
            "unknown field: schedules.{name}"
        );
    }
    Ok(())
}

/// A list that changed names nothing twice, which the schema cannot hold. A stored repeat
/// blocks no other change.
fn no_repeat(list: &str, names: &Value, old: &Value) -> Result<()> {
    if names == old {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    for name in rows(names).map(text) {
        ensure!(seen.insert(name), "{list} names {name} twice");
    }
    Ok(())
}

/// The words on `repos` and `triage.repos` that the schema cannot hold (hgl-ai#4579). As
/// with [`changed_rows`], a stored document that breaks one blocks no other change: a
/// list is checked when it changes, and a pair when either of its lists does.
fn repositories(doc: &Value, old: &Value) -> Result<()> {
    let repos = &doc["repos"];
    let moved = *repos != old["repos"];
    let triage = &doc["triage"]["repos"];
    let triage_moved = *triage != old["triage"]["repos"];
    no_repeat("repos", repos, &old["repos"])?;
    no_repeat("triage.repos", triage, &old["triage"]["repos"])?;
    let queue = &doc["queue_priority"];
    // Without `repos` no order is configured, and any name may have priority.
    let queue_checked = repos.is_array() && (moved || *queue != old["queue_priority"]);
    for (list, names, checked) in [
        ("queue_priority", queue, queue_checked),
        ("triage.repos", triage, moved || triage_moved),
    ] {
        for name in rows(names).filter(|_| checked) {
            ensure!(
                rows(repos).any(|repo| repo == name),
                "{list} names {}, which is not in repos",
                text(name)
            );
        }
    }
    Ok(())
}

/// The order of the hub store's two shares, which the schema cannot hold (hgl-ai#8418). A
/// row that is absent has the watcher's default. As with [`changed_rows`], a stored pair in
/// another order blocks no other change: the pair is checked when either row changes.
fn hub_store_shares(doc: &Value, old: &Value) -> Result<()> {
    const FIRST: &str = "hub_store_percent";
    const CRITICAL: &str = "hub_store_critical_percent";
    let (limits, stored) = (&doc["stall_limits"], &old["stall_limits"]);
    if limits[FIRST] == stored[FIRST] && limits[CRITICAL] == stored[CRITICAL] {
        return Ok(());
    }
    let share = |row: &str, default: u64| match limits[row].as_u64() {
        Some(set) => (set, ""),
        None => (default, ", the default"),
    };
    let (first, first_is) = share(FIRST, 70);
    let (critical, critical_is) = share(CRITICAL, 90);
    ensure!(
        critical > first,
        "stall_limits.{CRITICAL} ({critical}{critical_is}) must be above \
         stall_limits.{FIRST} ({first}{first_is})"
    );
    Ok(())
}

/// What every document must hold, a stored or restored one too.
pub fn typed(doc: &Value) -> Result<()> {
    crate::flow::check(doc)?;
    ensure!(
        schema::accepts("doc.rules.v2", doc),
        "invalid doc.rules.v2 value"
    );
    if let Some(v) = doc.get("fleet") {
        let fleet: Fleet = serde_json::from_value(v.clone()).context("invalid fleet")?;
        fleet.validate().map_err(anyhow::Error::msg)?;
        for repo in fleet.open_prs.keys() {
            ensure!(hub::is_repo(repo), "invalid repository")
        }
    }
    if let Some(v) = doc.get("runbook") {
        Runbook::parse(&v.to_string()).map_err(anyhow::Error::msg)?;
    }
    if let Some(v) = doc.get("review") {
        let policy: crate::review_policy::Policy =
            serde_json::from_value(v.clone()).context("invalid review policy")?;
        policy.validate().map_err(anyhow::Error::msg)?;
    }
    if let Some(v) = doc.get("usage_dispatch") {
        let policy: Policy = serde_json::from_value(v.clone()).context("invalid usage policy")?;
        policy.validate().map_err(anyhow::Error::msg)?;
    }
    for (id, v) in map(&doc["screen_rules"]) {
        let rule: ScreenRule = serde_json::from_value(v.clone()).context("invalid screen rule")?;
        ensure!(id == &rule.id, "screen rule id mismatch");
        rule.validate().map_err(anyhow::Error::msg)?;
    }
    for (name, v) in map(&doc["schedules"]) {
        let entry: ScheduleDef = serde_json::from_value(v.clone())
            .with_context(|| format!("invalid schedule: schedules.{name}"))?;
        ensure!(
            name == &entry.name,
            "schedule name mismatch: schedules.{name}"
        );
        entry
            .check_with_min_period(crate::schedule::MIN_PERIOD)
            .map_err(|e| anyhow::anyhow!("{e}: schedules.{name}"))?;
    }
    let mut seen = BTreeSet::new();
    for repo in rows(&doc["queue_priority"]).map(text) {
        ensure!(
            repo == repo.to_ascii_lowercase() && seen.insert(repo),
            "invalid queue priority"
        );
    }
    for section in ["pins", "freezes"] {
        for (name, row) in map(&doc[section]) {
            ensure!(
                hub::is_repo(name)
                    && line(text(&row["reason"]), usize::MAX)
                    && line(text(&row["by"]), usize::MAX),
                "invalid name, reason or author: {section}.{name}"
            );
            for stamp in ["at", "until"] {
                ensure!(
                    row.get(stamp)
                        .is_none_or(|s| parse_stamp(text(s)).is_some()),
                    "invalid {stamp}: {section}.{name}"
                );
            }
        }
    }
    for (name, v) in map(&doc["stall_limits"]) {
        ensure!(
            schema::sections()["stall_limits"]["properties"]
                .get(name)
                .is_some(),
            "unknown stall limit"
        );
        if let Some(s) = v.as_str() {
            let d = parse_duration(s).context("invalid duration")?;
            ensure!(
                name != "controller_inbox_overdue" || !d.is_zero(),
                "expected a positive duration"
            );
        }
    }
    if let Some(v) = doc.get("timeline_kept") {
        parse_duration(text(v)).context("invalid retention")?;
    }
    let hs = edit::holds(doc)?;
    ensure!(
        hs.holds.len() <= crate::dispatch_hold::MAX_HOLDS,
        "too many holds"
    );
    let mut ids = BTreeSet::new();
    for h in hs.holds {
        ensure!(ids.insert(h.id) && h.id < hs.next, "invalid hold id");
        ensure!(
            line(&h.reason, 200) && line(&h.by, 64),
            "invalid hold reason or author"
        );
        ensure!(
            parse_stamp(&h.at).is_some()
                && h.until.as_deref().is_none_or(|s| parse_stamp(s).is_some()),
            "invalid hold stamp"
        );
        ensure!(
            h.covers.is_none() || h.host.is_none() && h.seats.is_empty() && h.restart != Some(true),
            "ambiguous hold scope"
        );
    }
    bindings(doc)
}

/// How long a rule has its definition before it may act: v2's `SHADOW_DAYS`.
const SHADOW_DAYS: i64 = 7;

// When the live rule got the definition it has now, by the archive. A journal entry is
// finished before the next change is checked, so the newest archive is the current rule.
async fn defined_at(h: &dyn Hub, rule: &ScreenRule) -> Result<String> {
    let mut since = None;
    for n in store::revisions(h).await?.into_iter().rev() {
        let kept = h
            .doc_get(&revision_key(n))
            .await?
            .context("missing archive")?
            .value;
        let row = kept["document"]["screen_rules"][&rule.id].clone();
        if !serde_json::from_value::<ScreenRule>(row)
            .is_ok_and(|r| r.retired_at.is_none() && r.definition() == rule.definition())
        {
            break;
        }
        since = Some(text(&kept["event"]["stamp"]).to_owned());
    }
    since.context("screen rule has no shadow history")
}

// A rule acts only out of its own live shadow row, on an owner's answer about that
// definition. While it acts it can only be retired, moved to shadow or removed.
async fn acting(
    h: &dyn Hub,
    rule: &ScreenRule,
    before: Option<&ScreenRule>,
    event: &Value,
    shadow_days: i64,
) -> Result<()> {
    // A revert may bring back a row that was retired: it cannot act.
    if rule.retired_at.is_some() && event.get("reverted_to").is_some() {
        return Ok(());
    }
    let before = before.context("a screen rule must start in shadow")?;
    ensure!(before.retired_at.is_none(), "screen rule is retired");
    ensure!(
        before.definition() == rule.definition(),
        "change the definition in shadow first"
    );
    if before.mode == ScreenMode::Act {
        ensure!(before.act_thread == rule.act_thread, "move to shadow first");
        return Ok(());
    }
    ensure!(
        rule.retired_at.is_none(),
        "a rule in shadow is retired in shadow"
    );
    ensure!(rule.is_active(h.clock().now()), "screen rule has expired");
    let id = rule.act_thread.as_deref().unwrap_or_default();
    ensure!(event["thread"] == id, "activation needs its owner thread");
    let since = defined_at(h, rule).await?;
    let start = parse_stamp(&since).context("invalid archive stamp")?;
    ensure!(
        h.clock().now() - start >= chrono::Duration::days(shadow_days),
        "a screen rule needs {shadow_days} days with its definition before it acts"
    );
    let thread = h.doc_get(&format!("{}{id}", ruling::THREAD)).await?;
    ruling::check(rule, id, thread.as_ref().map(|d| &d.value), &since)
}

pub async fn document(h: &dyn Hub, doc: &Value, old: &Value, event: &Value) -> Result<()> {
    ways::check(doc, old)?;
    typed(doc)?;
    crate::operating::check(doc, old)?;
    figure_hosts("builder", doc, old)?;
    figure_hosts("roles", doc, old)?;
    changed_rows(doc, old)?;
    repositories(doc, old)?;
    no_repeat(
        "hosts.order",
        &doc["hosts"]["order"],
        &old["hosts"]["order"],
    )?;
    hub_store_shares(doc, old)?;
    no_new_fault("deputy", deputy_faults, doc, old)?;
    standing::check(doc, old)?;
    turn_programs::check(doc, old)?;
    for (id, v) in map(&doc["screen_rules"]) {
        let rule: ScreenRule = serde_json::from_value(v.clone())?;
        let before: Option<ScreenRule> =
            serde_json::from_value(old["screen_rules"][id].clone()).ok();
        if rule.mode == ScreenMode::Act && before.as_ref() != Some(&rule) {
            let shadow_days = crate::operating::count(doc, "shadow_days", SHADOW_DAYS as usize);
            acting(h, &rule, before.as_ref(), event, shadow_days as i64).await?;
        }
    }
    accounts(h, doc, old, event).await
}

//! Checks which a row's JSON shape alone cannot establish.
use crate::{
    Seat,
    edit::{self, line},
    fleet::{Fleet, MAX_ROWS, MAX_TEXT},
    parse_duration,
    runbook::Runbook,
    schedule::ScheduleDef,
    schema,
    screen::ScreenRule,
    store,
    usage_dispatch::Policy,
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
    for _ in 0..crate::ATTEMPTS {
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

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn map(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}
fn text(v: &Value) -> &str {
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

fn bindings(doc: &Value) -> Result<()> {
    for (name, _) in map(&doc["models"]) {
        ensure!(hub::is_model(name), "invalid model name")
    }
    let mut names = BTreeSet::new();
    for row in rows(&doc["seat"]) {
        let name = Seat::new(text(&row["name"])).map_err(anyhow::Error::msg)?;
        ensure!(
            !name.is_reserved()
                && !["builder-", "r-", "logs-"]
                    .iter()
                    .any(|p| name.as_str().starts_with(p)),
            "reserved seat"
        );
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
        if account["runtime"] == "kimi"
            && let Some(e) = row.get("effort")
        {
            ensure!(
                matches!(text(e), "low" | "medium" | "high" | "xhigh" | "max"),
                "invalid kimi effort"
            );
        }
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

/// A builder reads its figures by its host's name, so no builder uses another key.
/// A stored one stays until its removal and never blocks another edit. A figure that
/// this version does not know is left alone.
fn builder_hosts(doc: &Value, old: &Value) -> Result<()> {
    for (figure, _) in map(&schema::sections()["builder"]["properties"]) {
        for (host, v) in map(&doc["builder"][figure]) {
            ensure!(
                hub::is_host(host) || old["builder"][figure].get(host) == Some(v),
                "builder.{figure} needs a host name: 1 to 32 of a-z, 0-9 and -, not - first"
            );
        }
    }
    Ok(())
}

pub fn typed(doc: &Value) -> Result<()> {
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
        let entry: ScheduleDef = serde_json::from_value(v.clone()).context("invalid schedule")?;
        ensure!(name == &entry.name, "schedule name mismatch");
        entry.check().map_err(anyhow::Error::msg)?;
    }
    let mut seen = BTreeSet::new();
    for repo in rows(&doc["queue_priority"]).map(text) {
        ensure!(
            repo == repo.to_ascii_lowercase() && seen.insert(repo),
            "invalid queue priority"
        );
    }
    for (name, row) in map(&doc["pins"]).chain(map(&doc["freezes"])) {
        ensure!(
            hub::is_repo(name)
                && line(text(&row["reason"]), usize::MAX)
                && line(text(&row["by"]), usize::MAX),
            "invalid pin or freeze"
        );
        for stamp in ["at", "until"] {
            ensure!(
                row.get(stamp)
                    .is_none_or(|s| parse_stamp(text(s)).is_some()),
                "invalid pin or freeze stamp"
            );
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
pub async fn document(h: &dyn Hub, doc: &Value, old: &Value, event: &Value) -> Result<()> {
    typed(doc)?;
    builder_hosts(doc, old)?;
    for (id, v) in map(&doc["screen_rules"]) {
        let before = &old["screen_rules"][id];
        if v["mode"] == "act" && before != v && v.get("retired_at").is_none() {
            let rule: ScreenRule = serde_json::from_value(v.clone())?;
            ensure!(rule.is_active(h.clock().now()), "screen rule has expired");
            if event.get("reverted_to").is_none() {
                ensure!(before.get("retired_at").is_none(), "screen rule is retired");
                ensure!(
                    event["thread"] == v["act_thread"],
                    "activation needs its owner thread"
                );
                ensure!(
                    before["mode"] != "act" || before["act_thread"] == v["act_thread"],
                    "move to shadow first"
                );
            }
        }
    }
    accounts(h, doc, old, event).await
}

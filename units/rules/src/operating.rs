//! Live operating figures and checks that only need the rules document.
use crate::{
    ATTEMPTS, RULES, schedule::MIN_PERIOD, schema, validate::map, view::MAX_PREVIEW_BYTES,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, hub, settings::parse_duration};
use serde_json::Value;
use std::time::Duration;

pub const SECTIONS: &[&str] = &[
    "kit",
    "cap",
    "coordinator",
    "console",
    "owner",
    "notifier",
    "bridge",
    "deploy",
    "install",
    "forge",
    "release",
    "rules",
    "scheduler",
    "slack",
    "state",
    "tree",
    "usage",
    "watcher",
    "seat_agy",
    "seat_claude",
    "seat_codex",
];

pub async fn live(h: &dyn Hub) -> Result<Value> {
    Ok(h.doc_get(RULES).await?.map_or(Value::Null, |doc| doc.value))
}

pub fn count(doc: &Value, key: &str, default: usize) -> usize {
    doc["rules"][key]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .map_or(default, |n| n as usize)
}

pub async fn attempts(h: &dyn Hub) -> Result<usize> {
    Ok(count(&live(h).await?, "attempts", ATTEMPTS))
}

pub fn min_period(doc: &Value) -> i64 {
    doc["scheduler"]["min_period"]
        .as_i64()
        .unwrap_or(MIN_PERIOD)
}

fn fits(row: &Value, low: &str, high: &str, strict: bool, section: &str) -> Result<()> {
    if let (Some(a), Some(b)) = (row[low].as_u64(), row[high].as_u64()) {
        ensure!(
            a < b || !strict && a == b,
            "{section}.{low} must {} {section}.{high}",
            if strict { "be less than" } else { "fit within" }
        );
    }
    Ok(())
}

pub fn check(doc: &Value) -> Result<()> {
    for section in [
        "kit",
        "cap",
        "bridge",
        "tree",
        "seat_agy",
        "seat_claude",
        "seat_codex",
    ] {
        for (field, _) in map(&schema::sections()[section]["properties"]) {
            check_keys(&doc[section][field], hub::is_host, section, field, "host")?;
        }
    }
    for (section, field) in [
        ("deploy", "windows"),
        ("install", "client"),
        ("watcher", "placements"),
    ] {
        check_keys(&doc[section][field], hub::is_host, section, field, "host")?;
    }
    for (field, shape) in map(&schema::sections()["lander"]["properties"]) {
        if shape.get("additionalProperties").is_some() {
            check_keys(
                &doc["lander"][field],
                hub::is_repo,
                "lander",
                field,
                "repository",
            )?;
        }
    }
    check_keys(
        &doc["coordinator"]["follow"],
        hub::is_repo,
        "coordinator",
        "follow",
        "repository",
    )?;

    ensure!(
        count(doc, "max_preview_bytes", MAX_PREVIEW_BYTES) <= MAX_PREVIEW_BYTES,
        "rules.max_preview_bytes must be at most {MAX_PREVIEW_BYTES}"
    );
    let lander = &doc["lander"];
    for (_, row) in map(&lander["wide"]) {
        if let Some((start, end)) = row["hours"]
            .as_str()
            .and_then(|hours| hours.split_once('-'))
        {
            ensure!(
                start != end,
                "lander.wide.hours needs distinct start and end times"
            );
        }
    }
    for (repo, labels) in map(&lander["hold_labels"]) {
        ensure!(
            !labels.as_array().is_some_and(Vec::is_empty)
                || lander["write_version_five"][repo] != false,
            "empty lander.hold_labels requires write_version_five for {repo}"
        );
    }
    for (repo, train) in map(&lander["train_repositories"]) {
        ensure!(
            train != false
                || !lander["compile_ahead"][repo].is_object()
                    && lander["group_proof"][repo] != "compile",
            "lander compile modes require train membership for {repo}"
        );
    }
    let scheduler = &doc["scheduler"];
    fits(
        scheduler,
        "lease_refresh_every",
        "lease_ttl",
        true,
        "scheduler",
    )?;
    if let (Some(every), Some(stale)) = (
        scheduler["hb_every"].as_u64(),
        doc["stall_limits"]["scheduler_stale"].as_str(),
    ) {
        ensure!(
            Duration::from_secs(every)
                < parse_duration(stale).context("invalid scheduler_stale duration")?,
            "scheduler.hb_every must be less than stall_limits.scheduler_stale"
        );
    }
    let deploy = &doc["deploy"]["limits"];
    let mut previous = 0.0;
    for key in ["rest", "retire", "warn", "pressure"] {
        if let Some(share) = deploy[key].as_f64() {
            ensure!(
                share > previous,
                "deploy limits require 0 < rest < retire < warn < pressure"
            );
            previous = share;
        }
    }
    for (host, renew) in map(&doc["seat_claude"]["renew_before"]) {
        if let (Some(renew), Some(every), Some(timeout)) = (
            renew.as_u64(),
            doc["bridge"]["usage_every_s"][host].as_u64(),
            doc["seat_claude"]["usage_timeout"][host].as_u64(),
        ) {
            ensure!(
                renew >= every + timeout + 300,
                "seat_claude.renew_before must cover usage cadence, timeout and 300s for {host}"
            );
        }
    }
    let notifier = &doc["notifier"];
    fits(
        notifier,
        "retry_min_seconds",
        "retry_max_seconds",
        false,
        "notifier",
    )?;
    fits(
        notifier,
        "stall_repeat_min_seconds",
        "stall_repeat_max_seconds",
        false,
        "notifier",
    )?;
    for (_, client) in map(&doc["install"]["client"]) {
        fits(
            client,
            "store_warn_percent",
            "store_fail_percent",
            true,
            "install.client",
        )?;
    }
    let bridge = &doc["bridge"];
    for (host, cadence) in map(&bridge["load_history_every_s"]) {
        let history = cadence.as_u64().unwrap();
        if let Some(sample) = bridge["load_every_s"][host].as_u64() {
            ensure!(
                sample <= history,
                "bridge.load_every_s must fit load_history_every_s for {host}"
            );
        }
        if let (Some(rows), Some(span)) = (
            bridge["load_history_rows"][host].as_u64(),
            bridge["load_history_s"][host].as_u64(),
        ) {
            ensure!(
                span.div_ceil(history) <= rows,
                "bridge load_history_s must fit its rows for {host}"
            );
        }
    }
    for (host, row) in map(&doc["builder"]["waits"]) {
        if let (Some(every), Some(hold)) = (row["alive_every"].as_u64(), row["alive_for"].as_u64())
        {
            ensure!(
                every.saturating_mul(2) <= hold,
                "builder.waits.alive_for must cover two alive_every periods for {host}"
            );
        }
    }
    for (host, least) in map(&doc["roles"]["bundle_least"]) {
        if let (Some(least), Some(most)) =
            (least.as_u64(), doc["roles"]["bundle_most"][host].as_u64())
        {
            ensure!(
                least <= most,
                "roles.bundle_least must fit bundle_most for {host}"
            );
        }
    }
    if let Some(zone) = doc["slack"]["timezone"].as_str() {
        ensure!(
            zone.parse::<chrono_tz::Tz>().is_ok(),
            "invalid slack.timezone"
        );
    }
    for (_, row) in map(&doc["release"]["intake"]) {
        if let Some(from) = row["from"].as_str() {
            ensure!(
                chrono::DateTime::parse_from_rfc3339(from).is_ok(),
                "invalid release.intake.from"
            );
        }
    }
    Ok(())
}

fn check_keys(
    value: &Value,
    valid: fn(&str) -> bool,
    section: &str,
    field: &str,
    kind: &str,
) -> Result<()> {
    ensure!(
        map(value).all(|(key, _)| valid(key)),
        "invalid {kind} key in {section}.{field}"
    );
    Ok(())
}

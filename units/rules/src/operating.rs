//! Live operating figures and checks that only need the rules document.
use crate::{
    ATTEMPTS, RULES, schedule::MIN_PERIOD, schema, validate::map, view::MAX_PREVIEW_BYTES,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Hub,
    hub::{self, nats::MAX_DOC_BYTES},
    settings::parse_duration,
};
use serde_json::Value;
use std::{collections::BTreeSet, time::Duration};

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

pub fn check_fields(shape: &Value, value: &Value, path: &str) -> Result<()> {
    if let Some(alternatives) = shape["oneOf"].as_array()
        && alternatives.iter().any(|alternative| {
            (alternative.get("properties").is_some()
                || alternative.get("additionalProperties").is_some())
                && check_fields(alternative, value, path).is_ok()
        })
    {
        return Ok(());
    }
    for (key, child) in map(value) {
        let field = shape["properties"]
            .get(key)
            .or_else(|| shape.get("additionalProperties"));
        let field = field.with_context(|| format!("unknown field in {path}: {key}"))?;
        check_fields(field, child, &format!("{path}.{key}"))?;
    }
    if let (Some(item), Some(values)) = (shape.get("items"), value.as_array()) {
        for child in values {
            check_fields(item, child, path)?;
        }
    }
    Ok(())
}

fn changed(row: &Value, old: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|&key| row.get(key) != old.get(key))
}

fn fits(
    row: &Value,
    old: &Value,
    low: &str,
    high: &str,
    strict: bool,
    section: &str,
) -> Result<()> {
    if changed(row, old, &[low, high])
        && let (Some(a), Some(b)) = (row[low].as_u64(), row[high].as_u64())
    {
        ensure!(
            a < b || !strict && a == b,
            "{section}.{low} must {} {section}.{high}",
            if strict { "be less than" } else { "fit within" }
        );
    }
    Ok(())
}

pub fn check(doc: &Value, old: &Value) -> Result<()> {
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
            check_keys(
                &doc[section][field],
                &old[section][field],
                hub::is_host,
                section,
                field,
                "host",
            )?;
        }
    }
    for (section, field) in [
        ("deploy", "windows"),
        ("install", "client"),
        ("watcher", "placements"),
    ] {
        check_keys(
            &doc[section][field],
            &old[section][field],
            hub::is_host,
            section,
            field,
            "host",
        )?;
    }
    for (field, shape) in map(&schema::sections()["lander"]["properties"]) {
        if shape.get("additionalProperties").is_some() {
            check_keys(
                &doc["lander"][field],
                &old["lander"][field],
                hub::is_repo,
                "lander",
                field,
                "repository",
            )?;
        }
    }
    check_keys(
        &doc["coordinator"]["follow"],
        &old["coordinator"]["follow"],
        hub::is_repo,
        "coordinator",
        "follow",
        "repository",
    )?;

    ensure!(
        doc["rules"]["max_preview_bytes"] == old["rules"]["max_preview_bytes"]
            || count(doc, "max_preview_bytes", MAX_PREVIEW_BYTES) <= MAX_PREVIEW_BYTES,
        "rules.max_preview_bytes must be at most {MAX_PREVIEW_BYTES}"
    );
    let lander = &doc["lander"];
    for (repo, row) in map(&lander["wide"]) {
        if let Some((start, end)) = row["hours"]
            .as_str()
            .and_then(|hours| hours.split_once('-'))
        {
            ensure!(
                row["hours"] == old["lander"]["wide"][repo]["hours"] || start != end,
                "lander.wide.hours needs distinct start and end times"
            );
        }
    }
    for (repo, labels) in map(&lander["hold_labels"]) {
        ensure!(
            (!changed(
                &lander["hold_labels"],
                &old["lander"]["hold_labels"],
                &[repo]
            ) && !changed(
                &lander["write_version_five"],
                &old["lander"]["write_version_five"],
                &[repo]
            )) || !labels.as_array().is_some_and(Vec::is_empty)
                || lander["write_version_five"][repo] != false,
            "empty lander.hold_labels requires write_version_five for {repo}"
        );
    }
    for (repo, train) in map(&lander["train_repositories"]) {
        let train_changed = changed(
            &lander["train_repositories"],
            &old["lander"]["train_repositories"],
            &[repo],
        );
        let ahead_bad = lander["compile_ahead"][repo].is_object()
            && (train_changed
                || changed(
                    &lander["compile_ahead"],
                    &old["lander"]["compile_ahead"],
                    &[repo],
                ));
        let proof_bad = lander["group_proof"][repo] == "compile"
            && (train_changed
                || changed(
                    &lander["group_proof"],
                    &old["lander"]["group_proof"],
                    &[repo],
                ));
        ensure!(
            train != false || !ahead_bad && !proof_bad,
            "lander compile modes require train membership for {repo}"
        );
    }
    let scheduler = &doc["scheduler"];
    fits(
        scheduler,
        &old["scheduler"],
        "lease_refresh_every",
        "lease_ttl",
        true,
        "scheduler",
    )?;
    if (scheduler["hb_every"] != old["scheduler"]["hb_every"]
        || doc["stall_limits"]["scheduler_stale"] != old["stall_limits"]["scheduler_stale"])
        && let (Some(every), Some(stale)) = (
            scheduler["hb_every"].as_u64(),
            doc["stall_limits"]["scheduler_stale"].as_str(),
        )
    {
        ensure!(
            Duration::from_secs(every)
                < parse_duration(stale).context("invalid scheduler_stale duration")?,
            "scheduler.hb_every must be less than stall_limits.scheduler_stale"
        );
    }
    deploy_limits(&doc["deploy"]["limits"], &old["deploy"]["limits"])?;
    let claude_hosts: BTreeSet<_> = ["renew_before", "usage_timeout"]
        .into_iter()
        .flat_map(|field| map(&doc["seat_claude"][field]).map(|(host, _)| host))
        .collect();
    for host in claude_hosts {
        // Not `bridge.usage_every_s`: the bridge keeps a `claude` login within its host
        // file's interval, whatever the live one is.
        let figures = |doc: &Value| {
            (
                doc["seat_claude"]["renew_before"][host].as_u64(),
                doc["seat_claude"]["usage_timeout"][host].as_u64(),
            )
        };
        let current = figures(doc);
        if current != figures(old) {
            let (renew, timeout) = current;
            // An inherited renewal can be no larger than four hours.
            let renew = renew.unwrap_or(4 * 60 * 60);
            // The least interval is one second.
            ensure!(
                renew > timeout.unwrap_or(1) + 300,
                "seat_claude.renew_before must be more than usage_timeout and 300s together for {host}"
            );
        }
    }
    for (name, row) in map(&doc["schedules"]) {
        let period = &row["spec"]["schedule"]["every"]["period"];
        if let Some(period_value) = period.as_i64()
            && (min_period(doc) != min_period(old)
                || period != &old["schedules"][name]["spec"]["schedule"]["every"]["period"])
        {
            let minimum = min_period(doc);
            ensure!(
                period_value >= minimum,
                "period must be at least {minimum}s: schedules.{name}"
            );
        }
    }
    let notifier = &doc["notifier"];
    fits(
        notifier,
        &old["notifier"],
        "retry_min_seconds",
        "retry_max_seconds",
        false,
        "notifier",
    )?;
    fits(
        notifier,
        &old["notifier"],
        "stall_repeat_min_seconds",
        "stall_repeat_max_seconds",
        false,
        "notifier",
    )?;
    for (host, client) in map(&doc["install"]["client"]) {
        fits(
            client,
            &old["install"]["client"][host],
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
                (cadence == &old["bridge"]["load_history_every_s"][host]
                    && bridge["load_every_s"][host] == old["bridge"]["load_every_s"][host])
                    || sample <= history,
                "bridge.load_every_s must fit load_history_every_s for {host}"
            );
        }
        if let (Some(rows), Some(span)) = (
            bridge["load_history_rows"][host].as_u64(),
            bridge["load_history_s"][host].as_u64(),
        ) {
            ensure!(
                [
                    "load_history_every_s",
                    "load_history_s",
                    "load_history_rows"
                ]
                .iter()
                .all(|&key| !changed(&bridge[key], &old["bridge"][key], &[host]))
                    || span.div_ceil(history) <= rows,
                "bridge load_history_s must fit its rows for {host}"
            );
        }
    }
    for (host, row) in map(&doc["builder"]["waits"]) {
        if let (Some(every), Some(hold)) = (row["alive_every"].as_u64(), row["alive_for"].as_u64())
        {
            ensure!(
                !changed(
                    row,
                    &old["builder"]["waits"][host],
                    &["alive_every", "alive_for"]
                ) || every.saturating_mul(2) <= hold,
                "builder.waits.alive_for must cover two alive_every periods for {host}"
            );
        }
    }
    for (host, least) in map(&doc["roles"]["bundle_least"]) {
        if let (Some(least), Some(most)) =
            (least.as_u64(), doc["roles"]["bundle_most"][host].as_u64())
        {
            ensure!(
                ["bundle_least", "bundle_most"].iter().all(|&key| !changed(
                    &doc["roles"][key],
                    &old["roles"][key],
                    &[host]
                )) || least <= most,
                "roles.bundle_least must fit bundle_most for {host}"
            );
        }
    }
    if let Some(zone) = doc["slack"]["timezone"].as_str() {
        ensure!(
            doc["slack"]["timezone"] == old["slack"]["timezone"]
                || zone.parse::<chrono_tz::Tz>().is_ok(),
            "invalid slack.timezone"
        );
    }
    for (repo, row) in map(&doc["release"]["intake"]) {
        if let Some(from) = row["from"].as_str() {
            ensure!(
                row["from"] == old["release"]["intake"][repo]["from"]
                    || chrono::DateTime::parse_from_rfc3339(from).is_ok(),
                "invalid release.intake.from"
            );
        }
    }
    Ok(())
}

fn check_keys(
    value: &Value,
    old: &Value,
    valid: fn(&str) -> bool,
    section: &str,
    field: &str,
    kind: &str,
) -> Result<()> {
    ensure!(
        map(value).all(|(key, row)| valid(key) || old.get(key) == Some(row)),
        "invalid {kind} key in {section}.{field}"
    );
    Ok(())
}

fn deploy_limits(row: &Value, old: &Value) -> Result<()> {
    // Same admission reserve and round recovery margin as deploy's Limits::check.
    const ADMIT_LIMIT: usize = 1024 * 1024 - 16384;
    const MISSING_MARGIN_SECONDS: u64 = 120;
    const MISSING_ROUND_MAX_SECONDS: u64 = 86_400;

    let shares = ["rest", "retire", "warn", "pressure"];
    if changed(row, old, &shares) {
        let mut previous = 0.0;
        for share in shares.iter().filter_map(|&key| row[key].as_f64()) {
            ensure!(
                share > previous,
                "deploy limits require 0 < rest < retire < warn < pressure"
            );
            previous = share;
        }
        ensure!(
            previous <= ADMIT_LIMIT as f64 / MAX_DOC_BYTES as f64,
            "deploy limits exceed the round admission ceiling"
        );
    }
    if changed(
        row,
        old,
        &[
            "helper_seconds",
            "health_seconds",
            "fetch_save_seconds",
            "missing_round_seconds",
        ],
    ) {
        let missing = row["missing_round_seconds"]
            .as_u64()
            .unwrap_or(MISSING_ROUND_MAX_SECONDS);
        let minimum = |key: &str| row[key].as_u64().unwrap_or(1);
        let recovery = minimum("helper_seconds").max(minimum("health_seconds"))
            + minimum("fetch_save_seconds")
            + MISSING_MARGIN_SECONDS;
        ensure!(
            missing >= recovery,
            "deploy.limits.missing_round_seconds must allow at least {recovery}s for recovery"
        );
    }
    Ok(())
}

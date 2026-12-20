//! v2 Check, Level, line and any_fail moved to the kit. Unit-specific
//! checks come from health.v1, never from another unit's private state.
use crate::{
    client::{Host, Policy, Settings, digest},
    hub, plan, requests,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Answer, Check, Draft, Hub, UtcClock, hub::nats::NatsHub, testing::schema::Schemas,
};
use serde_json::Value;
use std::{fs, os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};

pub fn landing(p: &Policy, home: &Path) -> Result<()> {
    ensure!(
        p.path.is_absolute() && !p.path.starts_with(home) && p.path.canonicalize()? == p.path,
        "unsafe landing path"
    );
    for path in p.path.ancestors() {
        let m = path.symlink_metadata()?;
        ensure!(
            m.uid() == 0
                && m.mode() & 0o022 == 0
                && if path == p.path {
                    m.is_file() && m.nlink() == 1 && m.len() <= 1 << 20
                } else {
                    m.is_dir()
                },
            "unprotected landing policy"
        );
    }
    let text = fs::read_to_string(&p.path)?;
    ensure!(
        digest(text.as_bytes()) == p.sha256,
        "unreviewed landing policy"
    );
    let table: toml::Table =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid policy"))?;
    let root = if cfg!(target_os = "macos") {
        home.to_owned()
    } else {
        home.join(".local/share/hgl-v3")
    }
    .join("contracts");
    let file = root.join("lander/file.lander.landing.v1.schema.json");
    ensure!(
        fs::read(&file)?
            == include_bytes!("../../../contracts/lander/file.lander.landing.v1.schema.json"),
        "wrong policy schema"
    );
    let mut schemas = Schemas::new(&[root]);
    ensure!(
        schemas
            .validate(&file, &serde_json::to_value(table)?)
            .is_empty(),
        "invalid landing policy"
    );
    Ok(())
}

fn summary(unit: &str, value: &Value) -> Result<Vec<Check>> {
    let version = value["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("version")?;
    ensure!(
        value.get("unit").is_none_or(|u| u == unit),
        "foreign health"
    );
    let mut checks = vec![Check::ok(unit, format!("version {version}"))];
    for row in value["checks"].as_array().context("checks")? {
        let mut row = row.clone();
        if row.get("detail").is_none() {
            row.as_object_mut()
                .context("invalid check")?
                .insert("detail".into(), "".into());
        }
        let mut check: Check = serde_json::from_value(row)?;
        ensure!(!check.name.is_empty(), "unnamed check");
        check.name = format!("{unit} {}", check.name);
        checks.push(check);
    }
    Ok(checks)
}

pub(crate) async fn service(hub: &dyn Hub, unit: &str, host: Option<&str>) -> Result<Vec<Check>> {
    let mut draft = Draft::new(format!("req.{unit}.health"), serde_json::json!({}));
    if let Some(h) = host {
        draft = draft.host(h);
    }
    let Answer::Reply(m) = hub
        .request(draft, hub.clock().now() + Duration::from_secs(20))
        .await?
    else {
        anyhow::bail!("missing health")
    };
    ensure!(m.body["state"] == "done" && m.env.v == 1, "health refused");
    summary(unit, &m.body["value"])
}

async fn hub_checks(host: &Host, s: &Settings) -> Result<Vec<Check>> {
    let layout = hub::contracts()?;
    let (keys, hosts, expected) = host.audit(s)?;
    let (name, js) = keys.admin(&s.endpoint).await?;
    ensure!(name == expected, "hub generation drift");
    let operator = keys
        .users
        .iter()
        .find(|k| k.identity == layout.operator)
        .context("missing operator")?;
    let client = NatsHub::connect_with(&s.endpoint, operator, Arc::new(UtcClock)).await?;
    let req = js.get_stream("REQ").await?;
    let mut checks = requests::diagnose(&req, &hosts, plan::per_host_workers(&layout))
        .await
        .unwrap_or_else(|_| {
            vec![Check::fail(
                "REQ",
                "unexpected readers",
                "inspect consumer ownership and filters",
            )]
        });
    checks.push(Check::warn(
        "hub reads",
        "shared reads remain broad (#2479)",
        "keep service credentials private",
    ));
    for u in layout
        .units
        .iter()
        .filter(|u| u.identity.is_some() && s.program.contains_key(&u.unit))
    {
        for target in hosts.iter().take(if u.per_host { hosts.len() } else { 1 }) {
            let mut result = service(&client, &u.unit, u.per_host.then_some(target.as_str()))
                .await
                .unwrap_or_else(|_| vec![unavailable(&u.unit)]);
            if u.per_host {
                for check in &mut result {
                    check.name = format!("{target} {}", check.name);
                }
            }
            checks.append(&mut result);
        }
    }
    Ok(checks)
}

fn unavailable(unit: &str) -> Check {
    Check::fail(
        unit,
        "health unavailable or invalid",
        "verify the installed unit and its grants",
    )
}

pub async fn run(host: &Host) -> Result<Vec<Check>> {
    let s = host.settings()?;
    let mut checks = vec![];
    let disk = RealSystem.run(
        &Cmd::new("df")
            .args(["-Pk", &host.home.display().to_string()])
            .bounded_output(8192),
    )?;
    checks.push(match parse_df(&disk.stdout) {
        Some(n) if disk.ok() && n > 0 => Check::ok("disk", format!("{n} GB available")),
        _ => Check::fail("disk", "missing or exhausted", "check free space"),
    });
    if let Ok(limits) = fs::read_to_string("/proc/self/limits")
        && let Some((soft, hard)) = parse_nofile_limits(&limits)
        && soft < hard
    {
        checks.push(Check::warn(
            "file descriptors",
            format!("soft {soft}, hard {hard}"),
            "check service limits",
        ));
    }
    if !cfg!(target_os = "macos") {
        match hub_checks(host, &s).await {
            Ok(mut c) => checks.append(&mut c),
            Err(_) => checks.push(unavailable("hub")),
        }
    } else {
        checks.push(Check::warn(
            "services",
            "operator key stays on the hub",
            "run service health there",
        ));
    }
    if s.program.contains_key("lander") || s.program.contains_key("coordinator") {
        checks.push(
            if s.landing
                .as_ref()
                .is_some_and(|p| landing(p, &host.home).is_ok())
            {
                Check::ok("landing", "protected policy matches reviewed digest")
            } else {
                Check::fail(
                    "landing",
                    "missing or unsafe policy",
                    "owner installs a fresh protected v3 policy",
                )
            },
        );
    }
    checks.extend(crate::isolation::worker_checks(host, &s));
    if s.program.contains_key("bridge") {
        checks.extend(crate::isolation::checks(host, &s));
    }
    for unit in s.program.keys() {
        let Ok(cmd) = host.command(&s, unit) else {
            checks.push(Check::fail(
                unit,
                "missing or unsafe program",
                "verify staging",
            ));
            continue;
        };
        if unit.contains('.')
            || matches!(unit.as_str(), "cap" | "cli" | "hgl-ai" | "install")
            || hub::APPLICATIONS.contains(&unit.as_str())
        {
            continue;
        }
        let result = RealSystem
            .run(&cmd.args(["health", "--json"]))
            .ok()
            .filter(|o| matches!(o.code, Some(0 | 1)) && !o.stdout_invalid)
            .and_then(|o| serde_json::from_str::<Value>(&o.stdout).ok())
            .and_then(|v| summary(unit, &v).ok());
        checks.extend(result.unwrap_or_else(|| vec![unavailable(unit)]));
    }
    Ok(checks)
}
pub(super) fn parse_df(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let f: Vec<&str> = line.split_whitespace().collect();
    let cap = f.iter().position(|w| w.ends_with('%'))?;
    let kb: u64 = f.get(cap.checked_sub(1)?)?.parse().ok()?;
    Some(kb.saturating_mul(1024) / 1_000_000_000)
}

/// The soft and hard `RLIMIT_NOFILE` in `/proc/<pid>/limits`; `unlimited` is forever.
pub(super) fn parse_nofile_limits(text: &str) -> Option<(u64, u64)> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("Max open files"))?;
    let mut fields = line.split_whitespace();
    let value = |f: Option<&str>| match f? {
        "unlimited" => Some(u64::MAX),
        v => v.parse().ok(),
    };
    // "Max open files <soft> <hard> files".
    let _ = (fields.next(), fields.next(), fields.next());
    Some((value(fields.next())?, value(fields.next())?))
}
#[cfg(test)]
mod tests {
    use super::*;
    const DF: &str = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 976762584 100 524288000 47% /home\n";

    #[test]
    fn df_parsing() {
        // 524288000 KiB is 536.9 GB: the bridge's unit, so the two agree at the threshold.
        assert_eq!(parse_df(DF), Some(536));
        assert_eq!(
            parse_df("Filesystem\nmy disk 10 1 2097152 1% /a b\n"),
            Some(2)
        );
        // 200.0 to 214.7 GB free: both say at least 200 (Carbon's finding 18).
        assert_eq!(
            parse_df("Filesystem\n/dev/x 1 1 195312500 1% /w\n"),
            Some(200)
        );
        assert_eq!(parse_df("garbage"), None);
    }

    #[test]
    fn parses_proc_nofile_limits() {
        let text = "\
Limit                     Soft Limit           Hard Limit           Units
Max open files            1024                 524288               files
Max locked memory         8388608              8388608              bytes
";
        assert_eq!(parse_nofile_limits(text), Some((1024, 524288)));
        assert_eq!(
            parse_nofile_limits("Max open files unlimited unlimited files"),
            Some((u64::MAX, u64::MAX))
        );
        assert_eq!(parse_nofile_limits("nothing to see"), None);
    }
    #[test]
    fn lines() {
        assert_eq!(
            Check::ok("git", "/usr/bin/git").line(),
            "ok   git: /usr/bin/git"
        );
        assert_eq!(
            Check::fail("gh", "not on PATH", "install gh").line(),
            "FAIL gh: not on PATH; fix: install gh"
        );
    }
}

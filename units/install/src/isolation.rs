//! v2 doctor/macos role_check and separation checks. Probe the configured
//! cap and adaptor under the service login. Never fall back to plain usage.
use crate::{
    client::{Host, Settings},
    files,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Check, Clock, UtcClock, clock::parse_stamp, hub::new_id};
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const PROBE: &str = r#"#!/bin/sh
set -eu
umask 077
# --cwd checkout binding sibling service profile
cat "$2/read" >/dev/null
cat "$HGL_AI_HOST_FILE" >/dev/null
if cat "$4" >/dev/null 2>&1 || cat "$5" >/dev/null 2>&1; then exit 1; fi
echo binding > "$3/ok"
echo scratch > "${TMPDIR:?}/ok"
if (echo task > "$2/write") 2>/dev/null; then
    [ "$6" = implementor ]
else
    [ "$6" = reviewer ]
fi
if ( : < "$8" ) 2>/dev/null; then exit 1; fi
"$7/bin/hgl-ai" --json help > "$3/groups"
cat "$7/units/cap/unit.toml" >/dev/null
shift 8
for skill do cat "$skill" >/dev/null; done
echo confined
"#;

fn capped(cap: &Cmd, profile: &str, tree: &Path, binding: &Path) -> Cmd {
    let mut cmd = cap
        .clone()
        .args(["cap", "2G", "--time", "45s", "--profile", profile]);
    if profile == "implementor" {
        cmd = cmd.arg("--writable").arg(tree.display().to_string());
    }
    cmd.arg("--writable")
        .arg(binding.display().to_string())
        .arg("--")
}

fn allowance(v: &Value, host: &str, account: &str, runtime: &str, now: hgl_ai_kit::Time) -> bool {
    let recent = |stamp: &Value| {
        stamp
            .as_str()
            .and_then(parse_stamp)
            .is_some_and(|t| (0..=300).contains(&(now - t).num_seconds()))
    };
    v["host"] == host
        && v["runtime"] == runtime
        && v["login"] == account
        && v["account"]
            .as_str()
            .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        && recent(&v["observed_at"])
        && recent(&v["collected_at"])
        && v["source_age_s"].as_u64().is_some_and(|age| age <= 300)
        && v.get("limit_reached").is_none()
        && v.get("exhaustion")
            .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty))
        && v["buckets"].as_array().is_some_and(|b| {
            !b.is_empty()
                && b.iter().all(|b| {
                    b["used_pct"]
                        .as_f64()
                        .is_some_and(|p| (0.0..100.0).contains(&p))
                })
        })
}

fn role_check(host: &Host, s: &Settings, profile: &str, account: Option<&str>) -> Result<()> {
    let cap = host.command(s, "cap")?;
    let work = if cfg!(target_os = "macos") {
        host.home.join("work")
    } else {
        host.home.join("work/hgl-v3")
    };
    host.managed.dir(&work)?;
    files::directory(&work, false)?;
    let root = work.join(format!(".check-{}", new_id()));
    host.managed.mkdir(&root)?;
    let result = (|| -> Result<()> {
        let tree = root.join("task");
        let binding = root.join("binding");
        let sibling = root.join("other-session");
        let service = root.join("service");
        let program = root.join("seat-check");
        host.managed.mkdir(&tree)?;
        host.managed.mkdir(&binding)?;
        for file in [&sibling, &service, &tree.join("read")] {
            host.managed.write(file, "fixture", None)?;
        }
        host.managed.write(&program, PROBE, None)?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let cmd = capped(&cap, profile, &tree, &binding);
        let commands = host.commands();
        let credential = host.credentials().join(format!("bridge.{}.cred", s.host));
        host.credential(&format!("bridge.{}", s.host), &format!("bridge.{}", s.host))?;
        let out = RealSystem.run(
            &cmd.clone()
                .args([
                    program.to_str().context("program")?,
                    "--cwd",
                    tree.to_str().unwrap(),
                    binding.to_str().unwrap(),
                    sibling.to_str().unwrap(),
                    service.to_str().unwrap(),
                    profile,
                    commands.to_str().context("command path")?,
                    credential.to_str().context("credential path")?,
                ])
                .args(s.skill_paths(&host.home)),
        )?;
        ensure!(
            out.ok()
                && out.stdout == "confined\n"
                && binding.join("ok").is_file()
                && tree.join("write").exists() == (profile == "implementor"),
            "profile failed"
        );
        let groups: Value = serde_json::from_slice(&files::read_at(
            &files::directory(&binding, false)?,
            "groups",
            1 << 20,
        )?)?;
        ensure!(
            groups["groups"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|r| r["group"] == "cap" && r["unit"] == "cap")),
            "missing confined command group"
        );
        if let Some(account) = account {
            let login = &s.logins[account];
            ensure!(
                login.user == s.user,
                "further user needs confined role evidence"
            );
            let seat = host.command(s, &format!("seat-{}", login.runtime))?;
            let usage = RealSystem.run(&cmd.args([
                seat.program.as_str(),
                "usage",
                "--account",
                account,
                "--json",
            ]))?;
            ensure!(
                usage.ok()
                    && !usage.stdout_invalid
                    && allowance(
                        &serde_json::from_str(&usage.stdout)?,
                        &s.host,
                        account,
                        &login.runtime,
                        UtcClock.now()
                    ),
                "allowance unavailable"
            );
        }
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

// Exercise the executable as a child of the step shell. Granting checks
// directly as cap's command would hide a missing command-tree grant.
fn worker_check(host: &Host, s: &Settings, unit: &str) -> Result<()> {
    let profile = if unit == "builder" { "build" } else { "test" };
    let work = host.base.join(profile);
    let dir = work.join(format!(".check-{}", new_id()));
    host.managed.mkdir(&dir)?;
    let result = (|| -> Result<()> {
        let config = host.base.join(format!("services/{unit}.toml"));
        host.managed.read(&config)?.context("worker file")?;
        host.credential(unit, unit)?;
        let credential = host.credentials().join(format!("{unit}.cred"));
        let cmd = host.command(s, "cap")?;
        let output = RealSystem.run(&cmd.args([
            "cap",
            "2G",
            "--time",
            "45s",
            "--profile",
            profile,
            "--writable",
            dir.to_str().context("work path")?,
            "--",
            "/bin/sh",
            "-ceu",
            r#"if ( : < "$1" ) 2>/dev/null || ( : < "$2" ) 2>/dev/null; then exit 1; fi
            if [ "$3" = build ]; then "$4/bin/checks" health --json >/dev/null; fi
            cat "$4/units/tree/unit.toml" >/dev/null
            echo confined"#,
            "check",
            config.to_str().context("worker file")?,
            credential.to_str().context("credential path")?,
            profile,
            host.commands().to_str().context("commands")?,
        ]))?;
        ensure!(
            output.ok() && output.stdout == "confined\n",
            "worker profile failed"
        );
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}

pub fn worker_checks(host: &Host, s: &Settings) -> Vec<Check> {
    crate::requests::WORKERS
        .into_iter()
        .filter(|unit| s.program.contains_key(*unit))
        .map(|unit| {
            let name = format!("{unit} confinement");
            if worker_check(host, s, unit).is_ok() {
                Check::ok(name, "step can use commands but cannot open service files")
            } else {
                Check::fail(
                    name,
                    "step confinement unverified",
                    "check cap, command tree and private service paths",
                )
            }
        })
        .collect()
}

pub fn checks(host: &Host, s: &Settings) -> Vec<Check> {
    let mut out = vec![];
    for profile in ["implementor", "reviewer"] {
        if role_check(host, s, profile, None).is_err() {
            out.push(Check::fail(
                profile,
                "confinement unverified",
                "check cap, host file, scratch, binding and checkout grants",
            ));
            continue;
        }
        out.push(Check::ok(
            profile,
            "confinement verified on disposable files",
        ));
        for account in s.logins.keys() {
            let name = format!("{profile} {account}");
            out.push(if role_check(host, s, profile, Some(account)).is_ok() {
                Check::ok(name, "confined login and allowance")
            } else {
                Check::fail(
                    name,
                    "no verified confined allowance",
                    "verify the selected login and cap grants before admission",
                )
            });
        }
    }
    if s.logins.is_empty() {
        out.push(Check::fail(
            "login",
            "no installed login",
            "run install login",
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_allowance_without_a_current_matching_login() {
        let v: Value = serde_json::from_str(include_str!(
            "../../../contracts/seat/cmd.seat.usage.v1.examples/ok/codex.json"
        ))
        .unwrap();
        let mut usage = v["result"].clone();
        let now = parse_stamp("20261218T160005Z").unwrap();
        let ok = |u: &Value| allowance(u, "host-a", "codex-a", "codex", now);
        assert!(ok(&usage));
        for (key, bad) in [
            ("login", "other"),
            ("account", ""),
            ("host", "other"),
            ("observed_at", "20261217T160005Z"),
        ] {
            let mut u = usage.clone();
            u[key] = bad.into();
            assert!(!ok(&u));
        }
        usage["buckets"][0]["used_pct"] = 100.into();
        assert!(!ok(&usage));
    }
}

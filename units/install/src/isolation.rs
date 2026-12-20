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
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};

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
if [ "$9" = selected ]; then
    [ -L "$3/.credentials.json" ]
    : < "$3/.credentials.json"
fi
[ "$(command -v hgl-ai)" = "$7/bin/hgl-ai" ]
hgl-ai --json help > "$3/groups"
cat "$7/units/cap/unit.toml" >/dev/null
shift 9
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
    crate::reader::success("cmd.seat.usage.v1", v)
        && v.get("replaced_by").is_none()
        && v["host"] == host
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

// Only remove the directories this invocation actually created.
#[derive(Default)]
struct Scratch(Vec<PathBuf>);
impl Scratch {
    fn create(&mut self, host: &Host, path: PathBuf) -> Result<PathBuf> {
        host.managed.mkdir(&path)?;
        self.0.push(path.clone());
        Ok(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        for dir in self.0.iter().rev() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn bindings(
    host: &Host,
    root: &Path,
    account: Option<&str>,
    scratch: &mut Scratch,
) -> Result<(PathBuf, PathBuf)> {
    let sessions = if let Some(name) = account {
        let login = host.base.join("logins").join(name);
        host.managed.dir(&login)?;
        let dir = files::directory(&login, false)?;
        let key = login.join(".credentials.json");
        let m = key.symlink_metadata()?;
        ensure!(
            m.is_file()
                && m.nlink() == 1
                && m.uid() == dir.metadata()?.uid()
                && m.mode() & 0o777 == 0o600,
            "unsafe login credential"
        );
        files::child_dir(&dir, "sessions", true)?;
        login.join("sessions")
    } else {
        root.to_owned()
    };
    let binding = scratch.create(host, sessions.join(format!(".check-{}", new_id())))?;
    let sibling = scratch.create(host, sessions.join(format!(".other-{}", new_id())))?;
    if account.is_some() {
        symlink(
            sessions.parent().unwrap().join(".credentials.json"),
            binding.join(".credentials.json"),
        )?;
    }
    Ok((binding, sibling.join("read")))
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
    let mut scratch = Scratch::default();
    let root = scratch.create(host, work.join(format!(".check-{}", new_id())))?;
    let tree = root.join("task");
    let (binding, sibling) = bindings(host, &root, account, &mut scratch)?;
    let service = root.join("service");
    let program = root.join("seat-check");
    host.managed.mkdir(&tree)?;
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
                if account.is_some() {
                    "selected"
                } else {
                    "scratch"
                },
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
        let seat = format!("seat-{}", login.runtime);
        host.command(s, &seat)?;
        let usage =
            RealSystem.run(&cmd.args([seat.as_str(), "usage", "--account", account, "--json"]))?;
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
        let layout = crate::hub::contracts()?;
        let worker = layout
            .units
            .iter()
            .find(|u| u.unit == unit)
            .context("worker")?;
        let role = if worker.per_host {
            format!("{unit}.{}", s.host)
        } else {
            unit.to_owned()
        };
        host.credential(&role, &role)?;
        let credential = host.credentials().join(format!("{role}.cred"));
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
        } else {
            out.push(Check::ok(
                profile,
                "confinement verified on disposable files",
            ));
        }
        for (account, login) in &s.logins {
            let name = format!("{profile} {account}");
            out.push(
                if login.user != s.user || login.runtime != "claude" || !login.login_dir {
                    Check::fail(
                        name,
                        "unsupported confined login profile",
                        "verify binding and allowance through bridge before admission (#2684)",
                    )
                } else if role_check(host, s, profile, Some(account)).is_ok() {
                    Check::ok(name, "confined login and allowance")
                } else {
                    Check::fail(
                        name,
                        "no verified confined allowance",
                        "verify the selected login and cap grants before admission",
                    )
                },
            );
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
        for (key, bad) in [("account", "7A3c9e1b2d44"), ("replaced_by", "7a3c9e1b2d44")] {
            let mut u = usage.clone();
            u[key] = bad.into();
            assert!(!ok(&u));
        }
        let mut u = usage.clone();
        u["buckets"][0] = serde_json::json!({"used_pct":1});
        assert!(!ok(&u));
        usage["buckets"][0]["used_pct"] = 100.into();
        assert!(!ok(&usage));
    }
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    #[test]
    fn selected_binding_matches_cap_grant_and_cleans_up_both_sessions() -> Result<()> {
        let tmp = OwnedDir::new("binding")?;
        let home = tmp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for name in ["bin", "queue-bridge", "logins", "logins/selected"] {
            files::directory(&home.join(name), true)?;
        }
        let host = Host::open_at(home.clone(), true)?;
        let login = home.join("logins/selected");
        let credential = login.join(".credentials.json");
        host.managed.write(&credential, "fixture", None)?;
        let sessions = login.join("sessions");
        for profile in ["implementor", "reviewer"] {
            let mut scratch = Scratch::default();
            let (binding, sibling) = bindings(&host, &home, Some("selected"), &mut scratch)?;
            assert_eq!(binding.parent(), Some(sessions.as_path()));
            assert_eq!(sibling.parent().unwrap().parent(), Some(sessions.as_path()));
            assert!(!sibling.starts_with(&binding));
            assert_eq!(binding.join(".credentials.json").read_link()?, credential);
            let cmd = capped(&Cmd::new("cap"), profile, &home, &binding);
            let grants = cmd
                .args
                .windows(2)
                .filter(|a| a[0] == "--writable")
                .map(|a| Path::new(&a[1]))
                .collect::<Vec<_>>();
            assert_eq!(
                grants,
                if profile == "implementor" {
                    vec![home.as_path(), binding.as_path()]
                } else {
                    vec![binding.as_path()]
                }
            );
            host.managed.write(&sibling, "other", None)?;
            drop(scratch);
            assert_eq!(fs::read_dir(&sessions)?.count(), 0);
            assert_eq!(fs::read_to_string(&credential)?, "fixture");
        }
        fs::set_permissions(&credential, fs::Permissions::from_mode(0o644))?;
        assert!(bindings(&host, &home, Some("selected"), &mut Scratch::default()).is_err());
        Ok(())
    }
}

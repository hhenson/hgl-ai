//! v2 doctor/macos role_check and separation checks. Probe the configured
//! cap separately from bridge-side allowance probes under the login user.
use crate::{
    client::{Host, Limits, Settings},
    files,
    refusal::{Found, look},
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

fn capped(cap: &Cmd, limits: &Limits, profile: &str, tree: &Path, binding: &Path) -> Cmd {
    let time = limits.cap_time();
    let mut cmd = cap
        .clone()
        .args(["cap", "2G", "--time", &time, "--profile", profile]);
    if profile == "implementor" {
        cmd = cmd.arg("--writable").arg(tree.display().to_string());
    }
    cmd.arg("--writable")
        .arg(binding.display().to_string())
        .arg("--")
}

/// Whether the login has room now. A reading older than `age` seconds does not say so.
fn allowance(
    v: &Value,
    host: &str,
    account: &str,
    runtime: &str,
    now: hgl_ai_kit::Time,
    age: u32,
) -> bool {
    let recent = |stamp: &Value| {
        stamp
            .as_str()
            .and_then(parse_stamp)
            .is_some_and(|t| (0..=age.into()).contains(&(now - t).num_seconds()))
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
        && v["source_age_s"]
            .as_u64()
            .is_some_and(|old| old <= age.into())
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
        let m = look(&key)?;
        let found = Found::new(&m).file().owner(dir.metadata()?.uid());
        let found = found.mode(0o600).one_link();
        found.accept("unsafe login credential", &key)?;
        files::child_dir(&dir, &login.join("sessions"), true)?;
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
    let work = if host.home == host.base {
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
    let cmd = capped(&cap, &s.limits, profile, &tree, &binding);
    let commands = host.commands();
    let credential = host.credentials().join(format!("bridge.{}.cred", s.host));
    host.credential(&format!("bridge.{}", s.host), &format!("bridge.{}", s.host))?;
    let out = host.system_with(s.limits).run(
        &cmd.args([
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
        &binding.join("groups"),
        1 << 20,
    )?)?;
    ensure!(
        groups["groups"].as_array().is_some_and(|rows| rows
            .iter()
            .any(|r| r["group"] == "cap" && r["unit"] == "cap")),
        "missing confined command group"
    );
    Ok(())
}

// Usage is a bridge operation and needs the vendor's login directory.
// Running it in a role would require broadening the session grant.
fn usage_check(host: &Host, s: &Settings, account: &str) -> Result<()> {
    let login = &s.logins[account];
    let cmd = crate::login::adaptor(host, s, &login.user, &login.runtime)?;
    let usage = crate::login::ask(
        &RealSystem,
        &cmd,
        s.limits,
        &["usage", "--account", account, "--json"],
    )?;
    let read: Value = serde_json::from_str(&usage.stdout).unwrap_or_default();
    let now = UtcClock.now();
    let allows = |age| allowance(&read, &s.host, account, &login.runtime, now, age);
    ensure!(
        usage.ok() && !usage.stdout_invalid && allows(u32::MAX),
        "allowance unavailable"
    );
    let age = s.limits.usage_age_seconds;
    ensure!(
        allows(age),
        "the usage reading is older than {age} s (limits.usage_age_seconds)"
    );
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
        let role = if worker.per_host || host.role.builds() {
            format!("{unit}.{}", s.host)
        } else {
            unit.to_owned()
        };
        host.credential(&role, &role)?;
        let credential = host.credentials().join(format!("{role}.cred"));
        let cmd = host.command(s, "cap")?;
        let time = s.limits.cap_time();
        let output = host.system_with(s.limits).run(&cmd.args([
            "cap",
            "2G",
            "--time",
            &time,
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
            match worker_check(host, s, unit) {
                Ok(()) => Check::ok(name, "step can use commands but cannot open service files"),
                Err(e) => Check::fail(
                    name,
                    format!("step confinement unverified: {e:#}"),
                    "check cap, command tree and private service paths",
                ),
            }
        })
        .collect()
}

fn places_row(account: &str, probe: Result<()>) -> Check {
    let name = format!("{account} shared places");
    match probe {
        Ok(()) => Check::ok(name, "shared task write verified"),
        Err(e) => Check::fail(
            name,
            format!("task places unavailable: {e:#}"),
            "check the further-user setup",
        ),
    }
}

/// What a role can reach, with the login of `account` if one is given.
fn role_row(host: &Host, s: &Settings, profile: &str, account: Option<&str>) -> Check {
    let found = role_check(host, s, profile, account);
    match (account, found) {
        (None, Ok(())) => Check::ok(profile, "confinement verified on disposable files"),
        (None, Err(e)) => Check::fail(
            profile,
            format!("confinement unverified: {e:#}"),
            "check cap, host file, scratch, binding and checkout grants",
        ),
        (Some(account), Ok(())) => Check::ok(
            format!("{profile} {account}"),
            "selected credential grant and session isolation",
        ),
        (Some(account), Err(e)) => Check::fail(
            format!("{profile} {account}"),
            format!("session isolation unverified: {e:#}"),
            "verify the selected login and cap grants before admission",
        ),
    }
}

/// `s` has the logins of the host file. Those with a file of their own count too.
pub fn checks(host: &Host, s: &Settings) -> Vec<Check> {
    let mut out = vec![];
    let mut s = s.clone();
    match crate::logins::read(host, &s.logins) {
        Ok(found) => {
            s.logins = found.logins;
            out.extend(found.faults.into_iter().map(|(name, why)| {
                Check::fail(
                    name,
                    why,
                    "mend the file, or run install login ACCOUNT --remove and sign in again",
                )
            }));
            out.extend(found.loose.into_iter().map(|(name, why)| {
                Check::warn(
                    name,
                    format!("in use, but {why}"),
                    "let the service login alone own it: a file 0600, the directory 0700",
                )
            }));
        }
        Err(e) => {
            // The bridge starts with none then.
            s.logins.clear();
            out.push(Check::fail(
                "bridge/logins",
                format!("{e:#}"),
                "make it a directory of the service login that no other can write",
            ));
        }
    }
    let s = &s;
    for (account, login) in &s.logins {
        let name = format!("{account} usage");
        out.push(match usage_check(host, s, account) {
            Ok(()) => Check::ok(name, "current login allowance"),
            Err(e) => Check::fail(
                name,
                format!("{e:#}"),
                "check the login and adaptor as its user",
            ),
        });
        if login.user != s.user {
            let probe = crate::login::adaptor(host, s, &login.user, &login.runtime)
                .and_then(|cmd| crate::places::check(host, &cmd));
            out.push(places_row(account, probe));
        }
    }
    for profile in ["implementor", "reviewer"] {
        out.push(role_row(host, s, profile, None));
        for (account, login) in &s.logins {
            out.push(
                if login.user != s.user || login.runtime != "claude" || !login.login_dir {
                    Check::fail(
                        format!("{profile} {account}"),
                        "unsupported confined login profile",
                        "verify binding and allowance through bridge before admission (#2684)",
                    )
                } else {
                    role_row(host, s, profile, Some(account))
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
    use hgl_ai_kit::Level;

    #[test]
    fn a_refused_login_is_named_with_what_is_wrong() {
        use crate::client::mac::home::{Home, SEAT_DIRS, put};
        let home = Home::new(&format!("{SEAT_DIRS} logins/one")).unwrap();
        let key = home.path.join("logins/one/.credentials.json");
        put(&key, "s3cret", 0o644).unwrap();
        let host = home.open().unwrap();
        let found = bindings(&host, &home.path, Some("one"), &mut Scratch::default());
        assert_eq!(
            crate::refusal::tests::why(found),
            format!(
                "unsafe login credential {}: its mode is 0644, not 0600",
                key.display()
            )
        );
    }

    /// Each is refused before a program starts.
    #[test]
    fn the_row_of_doctor_says_which_file_is_refused() {
        use crate::{
            client::{
                digest,
                mac::home::{BUILD_DIRS, Home, SEAT_DIRS, put},
            },
            refusal::tests::why,
        };
        let cap = |home: &Home| {
            put(&home.path.join("bin/cap"), "cap", 0o700).unwrap();
            let mut s = Settings::default();
            s.host = "one".into();
            s.program.insert("cap".into(), digest(b"cap"));
            s
        };
        let home = Home::new(&format!("{SEAT_DIRS} logins/one")).unwrap();
        let key = home.path.join("logins/one/.credentials.json");
        put(&key, "s3cret", 0o644).unwrap();
        let s = cap(&home);
        let host = home.open().unwrap();
        let row = role_row(&host, &s, "reviewer", Some("one"));
        assert_eq!(
            (row.level, &*row.detail),
            (
                Level::Fail,
                &*format!(
                    "session isolation unverified: unsafe login credential {}: its mode is 0644, \
                     not 0600",
                    key.display()
                )
            )
        );
        let key = host.credentials().join("bridge.one.cred");
        put(&key, "s3cret", 0o640).unwrap();
        let row = role_row(&host, &s, "reviewer", None);
        assert_eq!(
            row.detail,
            format!(
                "confinement unverified: unsafe private file {}: its mode is 0640, not 0600",
                key.display()
            )
        );

        let home = Home::new(BUILD_DIRS).unwrap();
        let mut s = cap(&home);
        s.program.insert("builder".into(), String::new());
        let host = home.open().unwrap();
        let row = || {
            let rows = worker_checks(&host, &s);
            assert!(rows.len() == 1 && rows[0].level == Level::Fail);
            rows[0].detail.clone()
        };
        files::directory(&home.path.join("services"), true).unwrap();
        files::directory(&home.path.join("build"), true).unwrap();
        let config = home.path.join("services/builder.toml");
        put(&config, "", 0o644).unwrap();
        assert_eq!(
            row(),
            format!(
                "step confinement unverified: unsafe managed file {}: its mode is 0644, not 0600",
                config.display()
            )
        );
        put(&config, "", 0o600).unwrap();
        let key = host.credentials().join("builder.one.cred");
        put(&key, "s3cret\n", 0o600).unwrap();
        let said = row();
        let at = format!(
            "step confinement unverified: invalid credential {}: ",
            key.display()
        );
        assert!(said.starts_with(&at) && !said.contains("s3cret"), "{said}");

        let refused = crate::refusal::look(&home.path.join("none")).map(drop);
        let cause = why(crate::refusal::look(&home.path.join("none")));
        let row = places_row("one", refused);
        assert_eq!(row.detail, format!("task places unavailable: {cause}"));
        assert!(cause.contains("os error 2"));
    }

    #[test]
    fn no_allowance_without_a_current_matching_login() {
        let v: Value = serde_json::from_str(include_str!(
            "../../../contracts/seat/cmd.seat.usage.v1.examples/ok/codex.json"
        ))
        .unwrap();
        let mut usage = v["result"].clone();
        let now = parse_stamp("20261218T160005Z").unwrap();
        let within = |u: &Value, age| allowance(u, "host-a", "codex-a", "codex", now, age);
        let ok = |u: &Value| within(u, 300);
        assert!(ok(&usage));
        // The age in force decides, not five minutes.
        let mut old = usage.clone();
        old["observed_at"] = "20261218T155000Z".into();
        assert!(!ok(&old) && within(&old, 605) && !within(&old, 604));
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

crate::integration_items!("src_isolation.rs");

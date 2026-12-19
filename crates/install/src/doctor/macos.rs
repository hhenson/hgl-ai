//! Verify the identity launchd actually started, including leftover login jobs.

use super::*;
use crate::client::macos::{OWNER_KEY, account_name};
use crate::service::{Slot, daemon_pair};
use hgl_ai_config::SeatConfig;
use hgl_ai_seatbelt::probe::{FAILED, FETCH_DEADLINE, NodeCanary, PROBE_SETUP, SKIPPED};
use serde::Deserialize;
use std::collections::BTreeMap;

fn query(sys: &dyn System, cmd: Cmd) -> Option<String> {
    sys.query(&cmd.timeout(PROBE))
        .ok()
        .filter(|o| o.ok())
        .map(|o| o.stdout.trim().to_owned())
}

fn uid(sys: &dyn System, name: &str) -> Option<u32> {
    if !account_name(name) {
        return None;
    }
    query(sys, Cmd::new("id").args(["-u", name]))?.parse().ok()
}

fn identity(
    sys: &dyn System,
    s: Service,
    job: &str,
    expected: Option<&str>,
    owner_uid: u32,
    console_uid: Option<u32>,
) -> Result<(String, u32), &'static str> {
    let (user, home) = service::system_account(sys, s).ok_or("missing daemon UserName")?;
    let actual = uid(sys, &user).ok_or("unknown daemon UID")?;
    if expected.is_some_and(|name| name != user) {
        return Err("unexpected daemon UserName");
    }
    let console_uid = console_uid.ok_or("cannot verify the console login UID")?;
    if actual == 0 || actual == owner_uid || actual == console_uid {
        return Err("daemon runs as root or the owner");
    }
    for server in [
        Service::Hub,
        Service::Coord,
        Service::Console,
        Service::Slack,
    ] {
        match service::daemon_property(sys, server, "UserName") {
            Some(name) => {
                let server_uid = uid(sys, &name).ok_or("cannot verify server service UID")?;
                if actual == server_uid {
                    return Err("daemon shares a UID with a server service");
                }
            }
            None if sys.exists(&service::system_unit_path(sys, server)) => {
                return Err("cannot verify server service UserName");
            }
            None => {}
        }
    }
    let groups =
        query(sys, Cmd::new("id").args(["-Gn", &user])).ok_or("cannot check admin membership")?;
    if groups.is_empty() || groups.split_whitespace().any(|g| g == "admin") {
        return Err("admin or unknown group membership");
    }
    let pid = job
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("pid = ")
                .and_then(|v| v.parse::<u32>().ok())
        })
        .ok_or("no running daemon PID")?;
    let live: Option<u32> = query(
        sys,
        Cmd::new("ps").args(["-o", "uid=", "-p", &pid.to_string()]),
    )
    .and_then(|v| v.parse().ok());
    if live != Some(actual) {
        return Err("running process UID differs from the daemon UserName");
    }
    if home.is_some() && crate::system::home_of(sys, &user) != home {
        return Err("registered home differs from the daemon HOME");
    }
    Ok((user, pid))
}

/// The serving step mode while profiles keep step trees apart.
const VERIFIED: &str = "distinct step trees verified";
const SIGN_IN_REPORT: &str = "bridge-sign-in.json";

#[derive(Deserialize, Serialize)]
struct BridgeSignIn {
    pid: u32,
    runtimes: BTreeMap<Runtime, Option<bool>>,
}

fn default_login_by_runtime<'a>(
    seats: impl IntoIterator<Item = &'a SeatConfig>,
) -> BTreeMap<Runtime, bool> {
    let mut required = BTreeMap::new();
    for binding in seats
        .into_iter()
        .flat_map(|seat| std::iter::once(&seat.binding).chain(&seat.fallback))
    {
        *required.entry(binding.runtime).or_insert(false) |= binding.profile.is_none();
    }
    required
}

fn required_logins(seats: &[SeatConfig]) -> impl Iterator<Item = Runtime> {
    default_login_by_runtime(seats)
        .into_iter()
        .filter_map(|(rt, required)| required.then_some(rt))
}

// Both slots can be running during a handover. Each writes its own observation.
fn sign_in_report_path(sys: &dyn System, slot: Option<Slot>) -> PathBuf {
    let file = match slot {
        None => SIGN_IN_REPORT.to_owned(),
        Some(slot) => format!("bridge-sign-in-{}.json", slot.letter()),
    };
    sys.env().config_dir().join(file)
}

/// Sample default CLI logins used by the LaunchDaemon's seats before serving turns.
pub fn record_bridge_sign_in(
    sys: &dyn System,
    seats: &[SeatConfig],
    cfg: &Config,
    slot: Option<Slot>,
) -> crate::Result<()> {
    let path = sign_in_report_path(sys, slot);
    write_sign_in(sys, cfg, &path, required_logins(seats))
}

/// Refresh the observation when a seat reload changes the default logins in use.
pub fn refresh_bridge_sign_in(
    sys: &dyn System,
    seats: &[SeatConfig],
    cfg: &Config,
    slot: Option<Slot>,
) -> crate::Result<()> {
    let path = sign_in_report_path(sys, slot);
    let required: Vec<_> = required_logins(seats).collect();
    let pid = std::process::id();
    if read_sign_in(sys, &path, pid)
        .is_some_and(|report| report.runtimes.into_keys().eq(required.iter().copied()))
    {
        return Ok(());
    }
    write_sign_in(sys, cfg, &path, required)
}

fn write_sign_in(
    sys: &dyn System,
    cfg: &Config,
    path: &Path,
    required: impl IntoIterator<Item = Runtime>,
) -> crate::Result<()> {
    let mut report = BridgeSignIn {
        pid: std::process::id(),
        runtimes: BTreeMap::new(),
    };
    // Match the bridge's sources: the Kimi sign-in state depends on the
    // `[usage.kimi]` managed profile, not the CLI alone (hgl-ai#942).
    let creds = sys
        .env()
        .probe_credentials
        .clone()
        .with_kimi_managed(cfg.usage.kimi.as_ref().map(|k| k.managed.clone()));
    for rt in required {
        let state = crate::skill::runtime_bin(sys, None, rt)
            .and_then(|bin| signed_in(sys, &creds, rt, &bin));
        report.runtimes.insert(rt, state);
    }
    sys.write(
        path,
        &serde_json::to_vec(&report).expect("serializable sign-in states"),
        0o600,
    )
    .map_err(|_| crate::other("cannot write the bridge sign-in observation"))
}

fn read_sign_in(sys: &dyn System, path: &Path, pid: u32) -> Option<BridgeSignIn> {
    sys.read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<BridgeSignIn>(&data).ok())
        .filter(|report| report.pid == pid)
}

fn daemon_sign_in(sys: &dyn System, pid: u32, cfg: &Config, slot: Slot) -> Vec<Check> {
    let report = read_sign_in(sys, &sign_in_report_path(sys, Some(slot)), pid)
        .or_else(|| read_sign_in(sys, &sign_in_report_path(sys, None), pid));
    default_login_by_runtime(cfg.default_bridge_seats())
        .into_iter()
        .map(|(rt, needs_default_login)| {
            let name = format!("cli {rt} daemon sign-in");
            if !needs_default_login {
                return Check::ok(name, "default login unused (all bindings use profiles)");
            }
            match report
                .as_ref()
                .and_then(|r| r.runtimes.get(&rt))
                .copied()
                .flatten()
            {
                Some(true) => Check::ok(name, "signed in when checked by the bridge"),
                Some(false) => Check::fail(
                    name,
                    "not signed in when checked by the bridge",
                    format!(
                        "{} as the client user, then restart the bridge",
                        sign_in_fix(sys.env().os, rt)
                    ),
                ),
                None => Check::fail(
                    name,
                    "cannot verify sign-in for the running bridge",
                    "restart the bridge and check its log",
                ),
            }
        })
        .collect()
}

fn profile_check(
    sys: &dyn System,
    service: Service,
    job: &str,
    me: Option<&str>,
    user: &str,
    console: u32,
) -> Check {
    let role = if service == Service::Bridge {
        "seat"
    } else {
        "builder-step"
    };
    role_check(sys, role, job, me, user, console)
}

/// The builder daemon's dependency-fetch profile (hgl-ai#555), probed as its account.
fn fetch_check(sys: &dyn System, job: &str, me: Option<&str>, user: &str, console: u32) -> Check {
    role_check(sys, "fetch", job, me, user, console)
}

fn role_check(
    sys: &dyn System,
    role: &str,
    job: &str,
    me: Option<&str>,
    user: &str,
    console: u32,
) -> Check {
    let name = format!("Seatbelt {role}");
    let fix =
        "reinstall the macOS client daemons and rerun doctor with access to both role accounts";
    // launchctl print describes the loaded job. A newly written plist alone says
    // nothing about the executable already serving work.
    let args = job
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "arguments = {")
        .skip(1)
        .take_while(|l| *l != "}");
    if !args.into_iter().any(|l| l == "--require-seatbelt") {
        return Check::fail(
            name,
            if role == "builder-step" {
                "serial steps, running daemon lacks the required Seatbelt startup check"
            } else {
                "running daemon lacks the required Seatbelt startup check"
            },
            fix,
        );
    }
    let Some(exe) = job
        .lines()
        .find_map(|l| l.trim().strip_prefix("program = "))
        .filter(|p| Path::new(p).is_absolute())
    else {
        return Check::fail(name, "cannot identify the loaded daemon executable", fix);
    };
    let mut cmd = if me == Some(user) {
        Cmd::new(exe)
    } else {
        Cmd::new("sudo").args(["-n", "-H", "-u", user, "--", exe])
    };
    if let Some(path) = job_environment(job, "environment = {", "HGL_AI_CONFIG") {
        cmd = cmd.args(["--config", &path]);
    }
    cmd = cmd.args(["seatbelt-probe", role, &console.to_string()]);
    let mut legacy = None;
    if role == "builder-step"
        && let Some(pid) = job
            .lines()
            .find_map(|l| l.trim().strip_prefix("pid = ")?.parse::<u32>().ok())
    {
        legacy = Some(cmd.clone());
        cmd = cmd.args(["--builder-pid", &pid.to_string()]);
    }
    // Steps get the running job's effective PATH, which only `launchctl print` of the
    // loaded job shows: its `environment`, else launchd's `default environment`. Not
    // the plist on disk, which may differ, nor sudo's or doctor's own PATH. Filter
    // empty values only after choosing the fallback: an explicitly empty job PATH
    // overrides launchd's default and stays unverifiable, never Ok (hgl-ai#589).
    // The fetch's tool canaries (hgl-ai#611) find their tools on the same PATH.
    let step_path = (role != "seat")
        .then(|| {
            job_environment(job, "environment = {", "PATH")
                .or_else(|| job_environment(job, "default environment = {", "PATH"))
                .filter(|v| !v.is_empty())
        })
        .flatten();
    // Never doctor's or sudo's own PATH: without the job's, an empty one, and the
    // tools the job finds are unverifiable (hgl-ai#617).
    if role != "seat" {
        cmd = cmd.args(["--step-path", step_path.as_deref().unwrap_or("")]);
    }
    // The fetch probe has its own end-to-end deadline, its 60 s registry checks
    // within it (hgl-ai#617).
    let limit = if role == "fetch" {
        FETCH_DEADLINE + PROBE_SETUP
    } else {
        PROBE
    };
    let expected = format!("Seatbelt {role} verified");
    let mut result = sys.query(&cmd.timeout(limit));
    // During an upgrade launchd may still name an older executable.
    // Only retry an argument rejection, never a failed confinement canary.
    let mut old_binary = false;
    if let Some(old) = legacy
        && let Ok(output) = &result
        && output.code == Some(2)
        && output
            .stderr
            .contains("unexpected argument '--builder-pid'")
    {
        old_binary = true;
        result = sys.query(
            &old.args(["--step-path", step_path.as_deref().unwrap_or("")])
                .timeout(limit),
        );
    }
    let (out, failed) = match result {
        Ok(o) if o.ok() => (o.stdout, None),
        Ok(o) => (String::new(), failed_canary(&o.stderr)),
        Err(_) => (String::new(), None),
    };
    let mut lines: Vec<_> = out.lines().map(str::trim).collect();
    // A serial mode carries its reason, and a verified one any census aborts (hgl-ai#2364).
    let trees = match (role, lines.last().copied()) {
        ("builder-step", Some(mode))
            if mode == "serving step mode unavailable"
                || mode.starts_with(VERIFIED)
                || mode.starts_with("serial steps (") =>
        {
            lines.pop()
        }
        _ => None,
    };
    let node = |c: NodeCanary| c.line();
    let mut check = match (role, lines.as_slice()) {
        ("seat", [v]) if *v == expected => Check::ok(name, expected),
        ("fetch", [v]) if *v == expected && step_path.is_some() => Check::ok(name, expected),
        // An empty PATH finds no tool: none of the job's was checked.
        ("fetch", [v, skipped @ ..])
            if *v == expected
                && step_path.is_none()
                && !skipped.is_empty()
                && skipped.iter().all(|l| l.starts_with(SKIPPED)) =>
        {
            Check::warn(
                name,
                format!("{expected}; tool canaries unverifiable: the loaded job shows no PATH"),
                "restart the builder daemon, then rerun doctor",
            )
        }
        ("fetch", [v, skipped @ ..])
            if *v == expected
                && step_path.is_some()
                && skipped.iter().all(|l| l.starts_with(SKIPPED)) =>
        {
            Check::warn(
                name,
                format!("{expected}; {}", skipped.join("; ")),
                "install the tool on the builder daemon's PATH if a recipe needs it",
            )
        }
        ("builder-step", [v, n])
            if *v == expected && step_path.is_none() && *n == node(NodeCanary::NotFound) =>
        {
            Check::warn(
                name,
                format!("{expected}; node canary unverifiable: the loaded job shows no PATH"),
                "restart the builder daemon, then rerun doctor",
            )
        }
        ("builder-step", [v, n])
            if *v == expected && step_path.is_some() && *n == node(NodeCanary::Passed) =>
        {
            Check::ok(name, format!("{expected}; {n}"))
        }
        ("builder-step", [v, n]) if *v == expected && *n == node(NodeCanary::NotFound) => {
            Check::warn(
                name,
                format!("{expected}; {n}"),
                "install node on the builder daemon's PATH if a recipe needs it",
            )
        }
        _ => match failed {
            Some(canary) => Check::fail(name, format!("probe check {canary}"), fix),
            None => Check::fail(
                name,
                "could not verify all confinement probes as the daemon user",
                fix,
            ),
        },
    };
    let trees = if old_binary {
        Some("serving step mode unavailable")
    } else {
        trees
    };
    if let Some(detail) = trees {
        check.detail.push_str(&format!("; {detail}"));
        if !detail.starts_with(VERIFIED) && check.level == Level::Ok {
            check.level = Level::Warn;
            check.fix = Some(if detail == "serving step mode unavailable" {
                "verify the loaded builder version and restart it after the upgrade".into()
            } else {
                "check builder.step_memory_gib and the builder account's process visibility".into()
            });
        }
    }
    check
}

/// The canary a failed probe names on stderr (`... Seatbelt probe failed: NAME`, then
/// ` timed out` where it did): "NAME failed" or "NAME timed out". The name is a short
/// run of lowercase letters, digits, dashes and underscores; nothing else of stderr is repeated.
fn failed_canary(stderr: &str) -> Option<String> {
    let rest = stderr
        .lines()
        .find_map(|l| l.split_once(FAILED).map(|(_, r)| r.trim_start()))?;
    let end = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() || name.len() > 32 {
        return None;
    }
    let how = if rest[end..].starts_with(" timed out") {
        "timed out"
    } else {
        "failed"
    };
    Some(format!("{name} {how}"))
}

/// `KEY => value` in one block (`environment = {`) of `launchctl print`.
fn job_environment(job: &str, block: &str, key: &str) -> Option<String> {
    job.lines()
        .map(str::trim)
        .skip_while(|l| *l != block)
        .skip(1)
        .take_while(|l| *l != "}")
        .find_map(|l| {
            let rest = l.strip_prefix(key)?.trim_start();
            rest.strip_prefix("=> ")
                .or_else(|| (rest == "=>").then_some(""))
        })
        .map(str::to_owned)
}

pub(super) fn installing_owner(sys: &dyn System, s: Service) -> Option<String> {
    service::daemon_property(sys, s, &format!("EnvironmentVariables.{OWNER_KEY}"))
        .filter(|u| account_name(u))
}

const HOME_FIX: &str =
    r#"as the owner, run `chmod 700 "$HOME"` and check any ACLs granting access"#;

/// A forge credential a Seatbelt seat cannot read (hgl-ai#2471). The seat profile
/// (`role-seat.sb`) lets a seat read its task, its caches and its hub configuration; no
/// other file. A configured forge token file elsewhere is no mistake: a seat holds none,
/// and `hgl-ai build gate` in a seat asks the coordinator, which reads the forge. This
/// says so, once for each such file, so a gate that works for the controller and not for a
/// seat is not a puzzle. It reads the paths, not the sandbox's answer.
fn seat_forge_credentials(cfg: &Config) -> Vec<Check> {
    let hub_dir = cfg
        .token_file()
        .ok()
        .and_then(|t| t.parent().map(Path::to_path_buf));
    let github = &cfg.github;
    let files = github
        .profile_tokens
        .iter()
        .map(|(id, file)| (format!("profile {id}"), file))
        .chain(
            github
                .token_file
                .iter()
                .map(|f| ("github token".to_owned(), f)),
        )
        .chain(
            github
                .merge_token_file
                .iter()
                .map(|f| ("merge token".to_owned(), f)),
        );
    seat_unreadable(files, hub_dir.as_deref())
}

fn seat_unreadable<'a>(
    files: impl IntoIterator<Item = (String, &'a String)>,
    hub_dir: Option<&Path>,
) -> Vec<Check> {
    files
        .into_iter()
        .filter_map(|(what, file)| {
            let path = hgl_ai_config::expand(file).ok()?;
            if hub_dir.is_some_and(|dir| path.starts_with(dir)) {
                return None;
            }
            Some(Check::warn(
                format!("seat forge credential ({what})"),
                "configured, and outside what a Seatbelt seat can read: a seat's \
                 `build gate` asks the coordinator instead",
                "none for a seat; `hgl-ai gh coord run` answers its gate asks where the \
                 credential is readable",
            ))
        })
        .collect()
}

pub(super) fn checks(sys: &dyn System, cfg: Option<&Config>, me: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();
    let mut gui_users = std::collections::BTreeSet::new();
    gui_users.extend(me.and_then(|u| uid(sys, u)));
    gui_users.extend(cfg.and_then(|c| uid(sys, c.builder.user.as_deref()?)));
    let console_uid = query(sys, Cmd::new("stat").args(["-f", "%u", "/dev/console"]))
        .and_then(|v| v.parse::<u32>().ok());
    let console = console_uid
        .filter(|id| *id != 0)
        .and_then(|id| query(sys, Cmd::new("id").args(["-un", &id.to_string()])))
        .filter(|name| account_name(name));
    gui_users.extend(console_uid);
    let mut roles = Vec::new();
    let mut protected_homes = std::collections::BTreeSet::new();
    let fix = "run macOS client install as the owner with --print-root-steps";
    for s in [Service::Bridge, Service::Builder] {
        // The selected daemon for this client role.
        let label = service::daemon_label(sys, s);
        let plist = service::daemon_plist(sys, s);
        let owner = installing_owner(sys, s).and_then(|name| uid(sys, &name).map(|id| (name, id)));
        gui_users.extend(owner.as_ref().map(|(_, id)| *id));
        let job = query(
            sys,
            Cmd::new("launchctl").args(["print", &format!("system/{label}")]),
        );
        if job.is_some()
            || sys.exists(&plist)
            || service::daemon_property(sys, s, "UserName").is_some()
        {
            // Hand-installed or stopped jobs may have no installer marker.
            // Still check the console login's home without assuming it installed the job.
            protected_homes.extend(
                owner
                    .as_ref()
                    .filter(|(_, id)| *id != 0)
                    .map(|(name, _)| name)
                    .or(console.as_ref())
                    .cloned(),
            );
        }
        let Some(job) = job else {
            if sys.exists(&plist) {
                out.push(Check::fail(
                    format!("{} account", s.short()),
                    "daemon plist installed but job is unloaded",
                    fix,
                ));
            }
            continue;
        };
        let name = format!("{} account", s.short());
        let Some((owner, owner_uid)) = owner else {
            out.push(Check::fail(
                name,
                "cannot identify the installing owner",
                fix,
            ));
            continue;
        };
        let expected = cfg.and_then(|c| match s {
            Service::Bridge => c.server_user.as_ref()?.client_user.as_deref(),
            Service::Builder => c.builder.user.as_deref(),
            _ => None,
        });
        match identity(sys, s, &job, expected, owner_uid, console_uid) {
            Err(reason) => out.push(Check::fail(name, reason, fix)),
            Ok((user, pid)) => {
                let console = console_uid.expect("identity verified console UID");
                out.push(profile_check(sys, s, &job, me, &user, console));
                if s == Service::Builder {
                    out.push(fetch_check(sys, &job, me, &user, console));
                }
                if s == Service::Bridge
                    && me == Some(user.as_str())
                    && let Some(cfg) = cfg
                {
                    let slot = daemon_pair::selected(sys, s);
                    out.extend(daemon_sign_in(sys, pid, cfg, slot));
                }
                let role_uid = uid(sys, &user);
                gui_users.extend(role_uid);
                roles.push(role_uid);
                out.push(Check::ok(name, format!("running as {user}")));
                let name = format!("{} access to owner home", s.short());
                let Some(home) = crate::system::home_of(sys, &owner) else {
                    out.push(Check::fail(name, "cannot resolve owner home", fix));
                    continue;
                };
                let cmd = if Some(user.as_str()) == me {
                    Cmd::new("/bin/sh")
                } else {
                    Cmd::new("sudo").args(["-n", "-u", &user, "/bin/sh"])
                }
                .args([
                    "-c",
                    "if [ -r \"$1\" ] || [ -x \"$1\" ]; then exit 42; fi",
                    "sh",
                ])
                .arg(home.display().to_string());
                out.push(
                    match sys.query(&cmd.timeout(PROBE)).ok().and_then(|o| o.code) {
                        Some(0) => Check::ok(name, "cannot read or traverse the owner's home"),
                        Some(42) => {
                            Check::fail(name, "can read or traverse the owner's home", HOME_FIX)
                        }
                        _ if me == Some(owner.as_str()) || me == Some(user.as_str()) => {
                            Check::fail(
                                name,
                                "could not verify access as the service user",
                                "run sudo -v as the owner, then rerun doctor",
                            )
                        }
                        _ => Check::warn(
                            name,
                            "could not probe as the service user",
                            "run doctor as that account or run sudo -v as the installing owner",
                        ),
                    },
                );
            }
        }
    }
    for user in protected_homes {
        if let Some(home) = crate::system::home_of(sys, &user)
            && let Some(mode) = query(
                sys,
                Cmd::new("stat")
                    .args(["-f", "%Lp"])
                    .arg(home.display().to_string()),
            )
            .and_then(|m| u32::from_str_radix(&m, 8).ok())
            && mode & 0o077 != 0
        {
            out.push(Check::warn(
                "home permissions",
                format!("{user}'s home has mode {mode:o}; other users may reach .aws or .cargo"),
                HOME_FIX,
            ));
        }
    }
    if roles.len() == 2 && roles[0] == roles[1] {
        out.push(Check::fail(
            "client accounts",
            "bridge and builder share a UID",
            fix,
        ));
    }
    if let Some(cfg) = cfg
        && !cfg.seats.is_empty()
    {
        out.extend(seat_forge_credentials(cfg));
    }
    for id in gui_users {
        for s in [Service::Bridge, Service::Builder] {
            if sys.env().install.namespaces().any(|ns| {
                query(
                    sys,
                    Cmd::new("launchctl").args(["print", &format!("gui/{id}/{}", s.label_in(ns))]),
                )
                .is_some()
            }) {
                out.push(Check::fail(
                    format!("{} login agent", s.short()),
                    format!("loaded in GUI domain {id}"),
                    fix,
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fake::{Fake, dscl_user};
    use crate::{Os, Output};

    /// hgl-ai#2471: a configured forge token file outside the seat's hub configuration is
    /// reported, once for each file; one inside it is not.
    #[test]
    fn a_forge_credential_outside_the_seats_reach_is_reported() {
        let outside = "/Users/agents/.config/hgl-forge/token".to_owned();
        let inside = "/Users/agents/.config/hgl-ai/forge-token".to_owned();
        let hub = Path::new("/Users/agents/.config/hgl-ai");
        let found = seat_unreadable(
            [
                ("profile forge".to_owned(), &outside),
                ("github token".to_owned(), &inside),
            ],
            Some(hub),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "seat forge credential (profile forge)");
        assert_eq!(found[0].level, Level::Warn);
        assert!(
            !found[0].detail.contains(".config"),
            "no path in the report"
        );
        assert!(seat_unreadable([("profile x".to_owned(), &inside)], Some(hub)).is_empty());
    }

    /// hgl-ai#611: the fetch's tool canaries run on the loaded job's PATH; a skipped tool
    /// is a warning naming it, anything else after the verdict a failure.
    #[test]
    fn the_fetch_probe_uses_the_job_path_and_reports_skipped_tools() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let job = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\n\
                   environment = {\nPATH => /opt/homebrew/bin:/usr/bin\nHGL_AI_CONFIG => /role/net.toml\n}";
        let verified = "Seatbelt fetch verified";
        for (out, level) in [
            (verified.to_owned(), Level::Ok),
            (
                format!("{verified}\n{SKIPPED} npm not on PATH"),
                Level::Warn,
            ),
            (
                format!("{verified}\nSeatbelt probe failed: npm"),
                Level::Fail,
            ),
            (format!("{SKIPPED} npm not on PATH"), Level::Fail),
        ] {
            f.on(move |c| {
                let a: Vec<_> = c.args.iter().map(String::as_str).collect();
                match a.as_slice() {
                    [
                        "-n",
                        "-H",
                        "-u",
                        "agents",
                        "--",
                        "/bin/hgl-ai",
                        "--config",
                        "/role/net.toml",
                        "seatbelt-probe",
                        "fetch",
                        "501",
                        "--step-path",
                        "/opt/homebrew/bin:/usr/bin",
                    ] => Output::success(out.clone()),
                    _ => Output::failure(1, "unexpected"),
                }
            });
            let c = fetch_check(&f, job, Some("owner"), "agents", 501);
            assert_eq!(c.level, level, "{c:?}");
        }
    }

    /// hgl-ai#617: a loaded job with no PATH gets an explicit empty one, never doctor's
    /// or sudo's; its tools are unverifiable, and a probe claiming them is not Ok.
    #[test]
    fn the_fetch_probe_without_a_job_path_is_unverifiable() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let bare = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}";
        let verified = "Seatbelt fetch verified";
        let skipped = format!("{verified}\n{SKIPPED} cargo not on PATH\n{SKIPPED} npm not on PATH");
        for (out, level) in [(skipped, Level::Warn), (verified.to_owned(), Level::Fail)] {
            f.on(move |c| match c.args.as_slice() {
                [.., role, _, flag, path]
                    if role == "fetch" && flag == "--step-path" && path.is_empty() =>
                {
                    Output::success(out.clone())
                }
                _ => Output::success("Seatbelt fetch verified"),
            });
            let c = fetch_check(&f, bare, Some("owner"), "agents", 501);
            assert_eq!(c.level, level, "{c:?}");
            if level == Level::Warn {
                assert!(c.line().contains("unverifiable"), "{c:?}");
            }
        }
    }

    /// hgl-ai#617: doctor waits for the fetch probe's whole deadline, which holds its
    /// 60 s registry checks, and names the canary that failed or timed out.
    #[test]
    fn the_fetch_probe_gets_its_deadline_and_names_a_failed_canary() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let job = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\n\
                   environment = {\nPATH => /usr/bin\n}";
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let s = seen.clone();
        f.on(move |c| {
            s.set(c.timeout);
            Output::success("Seatbelt fetch verified")
        });
        assert_eq!(
            fetch_check(&f, job, Some("agents"), "agents", 501).level,
            Level::Ok
        );
        let limit = seen.get().unwrap();
        assert!(
            limit > FETCH_DEADLINE && limit > Duration::from_secs(2 * 60),
            "{limit:?}"
        );
        // The other roles keep the short limit.
        profile_check(&f, Service::Builder, job, Some("agents"), "agents", 501);
        assert_eq!(seen.get(), Some(PROBE));
        for (stderr, want) in [
            (
                "hgl-ai: Seatbelt probe failed: cargo-registry timed out",
                Some("probe check cargo-registry timed out"),
            ),
            (
                "hgl-ai: Seatbelt probe failed: node-ca-bundle",
                Some("probe check node-ca-bundle failed"),
            ),
            (
                "hgl-ai: Seatbelt probe failed: cargo: no default toolchain (RUSTUP_HOME /Users/x)",
                Some("probe check cargo failed"),
            ),
            ("hgl-ai: Seatbelt probe failed: \u{1b}[31mX", None),
            ("hgl-ai: something else", None),
        ] {
            f.on(move |_| Output::failure(1, stderr));
            let c = fetch_check(&f, job, Some("agents"), "agents", 501);
            assert_eq!(c.level, Level::Fail, "{c:?}");
            match want {
                Some(w) => assert!(c.line().contains(w), "{c:?}"),
                None => assert!(c.line().contains("could not verify"), "{c:?}"),
            }
            assert!(!c.line().contains("/Users/x"), "{c:?}");
        }
        assert!(failed_canary(&format!("{FAILED} {}", "a".repeat(33))).is_none());
    }

    #[test]
    fn doctor_requires_the_loaded_profile_and_positive_probe_output() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let job = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}";
        for text in [
            "",
            "canary failed",
            "Seatbelt builder-step verified",
            "Seatbelt seat verified",
        ] {
            f.on(move |_| Output::success(text));
            assert_eq!(
                profile_check(&f, Service::Bridge, job, Some("agents"), "agents", 501).level
                    == Level::Ok,
                text == "Seatbelt seat verified"
            );
            assert_eq!(
                fetch_check(&f, job, Some("agents"), "agents", 501).level == Level::Ok,
                text == "Seatbelt fetch verified"
            );
        }
        f.on(|_| Output::success("Seatbelt fetch verified"));
        assert_eq!(
            fetch_check(&f, job, Some("agents"), "agents", 501).level,
            Level::Fail,
            "tools found on no PATH"
        );
        let probed: Vec<_> = f.queries();
        assert!(
            probed
                .last()
                .unwrap()
                .ends_with("seatbelt-probe fetch 501 --step-path "),
            "{probed:?}"
        );
        assert_eq!(
            profile_check(
                &f,
                Service::Bridge,
                "program = /bin/hgl-ai",
                Some("agents"),
                "agents",
                501
            )
            .level,
            Level::Fail
        );
    }

    #[test]
    fn legacy_builder_keeps_the_seatbelt_canary_and_has_no_serving_mode() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let job = "pid = 42\nprogram = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\nenvironment = {\nPATH => /usr/bin\n}";
        for (error, level) in [
            (
                "error: unexpected argument '--builder-pid' found",
                Level::Warn,
            ),
            ("Seatbelt probe failed: isolation", Level::Fail),
        ] {
            f.on(move |c| {
                let args = c.args.iter().map(String::as_str).collect::<Vec<_>>();
                match args.as_slice() {
                    [
                        ..,
                        "builder-step",
                        "501",
                        "--builder-pid",
                        "42",
                        "--step-path",
                        "/usr/bin",
                    ] => Output::failure(2, error),
                    [.., "builder-step", "501", "--step-path", "/usr/bin"] => {
                        Output::success("Seatbelt builder-step verified\nnode canary passed")
                    }
                    _ => Output::failure(1, "unexpected"),
                }
            });
            let check = profile_check(&f, Service::Builder, job, Some("owner"), "agents", 501);
            assert_eq!(check.level, level, "{check:?}");
            if level == Level::Warn {
                assert!(check.detail.contains("node canary passed"));
                assert!(check.detail.contains("serving step mode unavailable"));
            }
        }
    }

    #[test]
    fn builder_probe_uses_the_loaded_job_path_and_reports_missing_node() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let job = "pid = 42\nprogram = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\n\
                   default environment = {\nPATH => /usr/bin:/bin\n}\n\
                   environment = {\nPATHEXT => x\nPATH => /opt/homebrew/bin:/usr/bin\n}";
        let verified = "Seatbelt builder-step verified";
        for (out, level) in [
            (format!("{verified}\nnode canary passed"), Level::Ok),
            (
                format!("{verified}\nnode canary passed\ndistinct step trees verified"),
                Level::Ok,
            ),
            (
                format!(
                    "{verified}\nnode canary passed\nserial steps (cannot distinguish process trees)"
                ),
                Level::Warn,
            ),
            (
                format!(
                    "{verified}\nnode canary passed\ndistinct step trees verified; \
                     1 census abort since start"
                ),
                Level::Ok,
            ),
            (
                format!(
                    "{verified}\nnode canary passed\nserial steps (cannot distinguish process \
                     trees: census abort: incomplete step process or RSS census ([NewProcess]); \
                     probing again; 1 census abort since start)"
                ),
                Level::Warn,
            ),
            (
                format!("{verified}\nnode canary passed\nserving step mode unavailable"),
                Level::Warn,
            ),
            (
                format!("{verified}\nnode canary passed\nunknown"),
                Level::Fail,
            ),
            (
                format!("{verified}\nnode not found on the builder step PATH"),
                Level::Warn,
            ),
            (verified.to_owned(), Level::Fail),
            (format!("{verified}\nnode canary failed"), Level::Fail),
        ] {
            f.on(move |c| {
                let a: Vec<_> = c.args.iter().map(String::as_str).collect();
                match a.as_slice() {
                    [
                        "-n",
                        "-H",
                        "-u",
                        "agents",
                        "--",
                        "/bin/hgl-ai",
                        "seatbelt-probe",
                        "builder-step",
                        "501",
                        "--builder-pid",
                        "42",
                        "--step-path",
                        "/opt/homebrew/bin:/usr/bin",
                    ] => Output::success(out.clone()),
                    _ => Output::failure(1, "unexpected"),
                }
            });
            let c = profile_check(&f, Service::Builder, job, Some("owner"), "agents", 501);
            assert_eq!(c.level, level, "{c:?}");
        }
        // r5: the plist on disk says node is on /usr/local/bin, the loaded job has no
        // `environment` PATH. The plist is never read: launchd's default PATH is used.
        let defaults = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\n\
                        default environment = {\nPATH => /usr/bin:/bin\n}";
        let plist_path_said_passed = |c: &crate::Cmd| {
            let a: Vec<_> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                ("plutil", ["-extract", "EnvironmentVariables.PATH", ..]) => {
                    Output::success("/usr/local/bin")
                }
                ("sudo", [.., "--step-path", "/usr/local/bin"]) => {
                    Output::success("Seatbelt builder-step verified\nnode canary passed")
                }
                ("sudo", [.., "--step-path", "/usr/bin:/bin"]) => Output::success(
                    "Seatbelt builder-step verified\nnode not found on the builder step PATH",
                ),
                ("sudo", [.., "--step-path", ""]) => Output::success(
                    "Seatbelt builder-step verified\nnode not found on the builder step PATH",
                ),
                _ => Output::failure(1, "unexpected"),
            }
        };
        f.on(plist_path_said_passed);
        let c = profile_check(&f, Service::Builder, defaults, Some("owner"), "agents", 501);
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.line().contains("node not found"), "{c:?}");
        // No PATH in the loaded job at all: an empty step PATH, node unverifiable.
        let bare = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}";
        f.on(plist_path_said_passed);
        let c = profile_check(&f, Service::Builder, bare, Some("owner"), "agents", 501);
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.line().contains("unverifiable"), "{c:?}");
        // Even a probe claiming a pass is not Ok without the loaded job's PATH.
        f.on(|_| Output::success("Seatbelt builder-step verified\nnode canary passed"));
        let c = profile_check(&f, Service::Builder, bare, Some("owner"), "agents", 501);
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(
            !f.queries()
                .iter()
                .any(|q| q.contains("EnvironmentVariables.PATH")),
            "the plist is never read"
        );
    }

    /// hgl-ai#589: an explicitly empty PATH in the loaded job's `environment` must
    /// never fall back to launchd's `default environment`, while omitting PATH preserves
    /// that fallback.
    #[test]
    fn empty_job_path_does_not_fall_back_to_default_environment() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let probe = |c: &crate::Cmd| {
            let a: Vec<_> = c.args.iter().map(String::as_str).collect();
            match a.as_slice() {
                [.., "builder-step", "501", "--step-path", "/usr/bin:/bin"] => {
                    Output::success("Seatbelt builder-step verified\nnode canary passed")
                }
                [.., "fetch", "501", "--step-path", "/usr/bin:/bin"] => {
                    Output::success("Seatbelt fetch verified")
                }
                [.., "builder-step", "501", "--step-path", ""] => Output::success(
                    "Seatbelt builder-step verified\nnode not found on the builder step PATH",
                ),
                [.., "fetch", "501", "--step-path", ""] => Output::success(format!(
                    "Seatbelt fetch verified\n{SKIPPED} npm not on PATH"
                )),
                _ => Output::failure(1, "unexpected"),
            }
        };

        // Omitting PATH in `environment` preserves the `default environment` fallback.
        let omitted = "program = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\n\
                       default environment = {\nPATH => /usr/bin:/bin\n}\n\
                       environment = {\nPATHEXT => x\n}";
        f.on(probe);
        assert_eq!(
            profile_check(&f, Service::Builder, omitted, Some("owner"), "agents", 501).level,
            Level::Ok
        );
        assert_eq!(
            fetch_check(&f, omitted, Some("owner"), "agents", 501).level,
            Level::Ok
        );

        // An explicitly empty PATH in `environment` overrides the default and stays
        // unverifiable, never falling back to `/usr/bin:/bin`.
        for line in ["PATH => ", "PATH =>"] {
            let empty = format!(
                "program = /bin/hgl-ai\narguments = {{\n--require-seatbelt\n}}\n\
                 default environment = {{\nPATH => /usr/bin:/bin\n}}\n\
                 environment = {{\n{line}\n}}"
            );
            f.on(probe);
            let step = profile_check(&f, Service::Builder, &empty, Some("owner"), "agents", 501);
            assert_eq!(step.level, Level::Warn, "{step:?}");
            assert!(step.line().contains("unverifiable"), "{step:?}");
            let fetch = fetch_check(&f, &empty, Some("owner"), "agents", 501);
            assert_eq!(fetch.level, Level::Warn, "{fetch:?}");
            assert!(fetch.line().contains("unverifiable"), "{fetch:?}");
            assert!(
                f.queries()
                    .iter()
                    .rev()
                    .take(2)
                    .all(|q| q.ends_with("--step-path ")),
                "{:?}",
                f.queries()
            );

            // A probe claiming a pass is still rejected when the job's PATH is empty.
            f.on(|_| Output::success("Seatbelt builder-step verified\nnode canary passed"));
            assert_eq!(
                profile_check(&f, Service::Builder, &empty, Some("owner"), "agents", 501).level,
                Level::Fail
            );
            f.on(|_| Output::success("Seatbelt fetch verified"));
            assert_eq!(
                fetch_check(&f, &empty, Some("owner"), "agents", 501).level,
                Level::Fail
            );
        }
    }

    #[test]
    fn daemon_sign_in_is_required_only_for_native_claude_bindings() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        f.tool("claude");
        let mut cfg: Config = toml::from_str(
            r#"
host = "test"
[profile.primary]
runtime = "claude"
oauth_token_file = "primary.token"
[profile.backup]
runtime = "claude"
oauth_token_file = "backup.token"
[[seat]]
name = "controller"
role = "controller"
runtime = "claude"
tier = "fast"
[[seat]]
name = "w1"
role = "implementor"
runtime = "claude"
profile = "primary"
model = "claude-primary"
fallback = [{ runtime = "claude", profile = "backup", model = "claude-backup" }]
"#,
        )
        .unwrap();
        let pid = std::process::id();
        let status = |cfg: &Config| {
            let seats: Vec<_> = cfg.default_bridge_seats().cloned().collect();
            record_bridge_sign_in(&f, &seats, cfg, None).unwrap();
            let mut checks = daemon_sign_in(&f, pid, cfg, Slot::A);
            assert_eq!(checks.len(), 1);
            let check = checks.pop().unwrap();
            assert_eq!(check.name, "cli claude daemon sign-in");
            check
        };

        let check = status(&cfg);
        assert_eq!(check.level, Level::Ok);
        assert_eq!(
            check.detail,
            "default login unused (all bindings use profiles)"
        );
        let report: BridgeSignIn =
            serde_json::from_slice(&f.read(&f.env.config_dir().join(SIGN_IN_REPORT)).unwrap())
                .unwrap();
        assert!(!report.runtimes.contains_key(&Runtime::Claude));

        let native = cfg.seats[0].binding.clone();
        cfg.seats[1].fallback.push(native);
        let check = status(&cfg);
        assert_eq!(check.level, Level::Fail);
        assert_eq!(check.detail, "not signed in when checked by the bridge");
    }

    #[test]
    fn doctor_accepts_sign_in_only_from_the_running_bridge_pid() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[[seat]]
name = "controller"
role = "controller"
runtime = "claude"
tier = "fast"
[[seat]]
name = "w1"
role = "implementor"
runtime = "agy"
tier = "frontier"
fallback = [{ runtime = "codex", tier = "fast" }]
"#,
        )
        .unwrap();
        let seats: Vec<_> = cfg.default_bridge_seats().cloned().collect();
        for rt in Runtime::ALL {
            f.tool(rt.as_str());
        }
        let pid = std::process::id();
        let slot = Slot::B;
        let status = |pid| daemon_sign_in(&f, pid, &cfg, slot);
        assert!(any_fail(&status(pid)));
        let report = sign_in_report_path(&f, Some(slot));
        let token = f
            .env
            .home
            .join(".gemini/antigravity-cli/antigravity-oauth-token");
        f.write(&token, b"private fixture", 0o600).unwrap();
        for (output, expected) in [
            (
                Output::success("Fetching models...\nmodel-1"),
                "signed in when checked by the bridge",
            ),
            (
                Output::failure(1, "private fixture"),
                "not signed in when checked by the bridge",
            ),
            (
                Output {
                    timed_out: true,
                    ..Output::default()
                },
                "cannot verify sign-in for the running bridge",
            ),
        ] {
            f.on(move |cmd| {
                assert_eq!(cmd.program, "/usr/bin/agy");
                assert_eq!(cmd.args, ["models"]);
                assert_eq!(cmd.input, crate::sys::Input::Secret(Vec::new()));
                assert!(
                    cmd.env
                        .iter()
                        .any(|(k, v)| k == "AGY_CLI_FORCE_FILE_TOKEN_STORAGE" && v == "1"),
                    "{:?}",
                    cmd.env
                );
                output.clone()
            });
            record_bridge_sign_in(&f, &seats, &cfg, Some(slot)).unwrap();
            let checks = status(pid);
            assert_eq!(checks.len(), 2);
            assert!(
                daemon_sign_in(&f, pid, &cfg, Slot::A)
                    .iter()
                    .all(|c| c.level == Level::Fail && c.detail.contains("cannot verify"))
            );
            assert!(
                checks
                    .iter()
                    .any(|c| c.name == "cli agy daemon sign-in" && c.detail == expected)
            );
            assert!(checks.iter().any(|c| c.name == "cli codex daemon sign-in"
                && c.detail == "not signed in when checked by the bridge"));
            assert!(
                !f.read_to_string(&report)
                    .unwrap()
                    .contains("private fixture")
            );
            assert_eq!(f.mode(&report).unwrap(), 0o600);
            assert!(
                status(pid + 1)
                    .iter()
                    .all(|c| c.level == Level::Fail && c.detail.contains("cannot verify"))
            );
        }
        f.remove_file(&token).unwrap();
        f.on(|_| panic!("missing credentials must skip the CLI"));
        record_bridge_sign_in(&f, &seats, &cfg, Some(slot)).unwrap();
        let missing = status(pid);
        assert!(
            missing
                .iter()
                .all(|c| c.detail == "not signed in when checked by the bridge")
        );
        let agy_missing = missing
            .iter()
            .find(|c| c.name == "cli agy daemon sign-in")
            .unwrap();
        assert!(
            agy_missing
                .fix
                .as_deref()
                .unwrap()
                .contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy"),
            "{agy_missing:?}"
        );
    }

    #[test]
    fn rejects_uid_shared_with_each_installed_server_job() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        for server in [
            Service::Hub,
            Service::Coord,
            Service::Console,
            Service::Slack,
        ] {
            for client in [Service::Bridge, Service::Builder] {
                f.on(move |cmd| {
                    let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
                    match (cmd.program.as_str(), args.as_slice()) {
                        ("plutil", ["-extract", "UserName", .., p])
                            if p.ends_with(&format!("{}.plist", server.label())) =>
                        {
                            Output::success("server.role")
                        }
                        ("plutil", ["-extract", "UserName", .., p])
                            if p.ends_with(&format!("{}.plist", client.label())) =>
                        {
                            Output::success("agents")
                        }
                        ("id", ["-u", "server.role" | "agents"]) => Output::success("520"),
                        ("id", ["-Gn", "agents"]) => Output::success("staff"),
                        ("ps", ["-o", "uid=", "-p", "41"]) => Output::success("520"),
                        _ => Output::failure(1, ""),
                    }
                });
                assert_eq!(
                    identity(&f, client, "pid = 41", None, 501, Some(502)),
                    Err("daemon shares a UID with a server service"),
                    "{server:?} / {client:?}"
                );
            }
        }
    }

    #[test]
    fn configured_role_home_must_match_the_account_database() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Fake::new(d.path(), Os::MacOs);
        f.env.install.service_namespace = "org.fixture.services".into();
        f.env.install.macos_bridge.user = "_fixture_seat".into();
        f.env.install.macos_bridge.home = "/Library/fixture-seat-home".into();
        let account = f.env.install.macos_bridge.clone();
        let label = Service::Bridge.label_in(&f.env.install.service_namespace);
        f.present.borrow_mut().insert(service::daemon_path(&label));
        for registered in [true, false] {
            let home = account.home.display().to_string();
            f.on(move |cmd| {
                let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
                match (cmd.program.as_str(), args.as_slice()) {
                    ("plutil", ["-extract", "UserName", .., p])
                        if p.ends_with("org.fixture.services.bridge.plist") =>
                    {
                        Output::success("_fixture_seat")
                    }
                    ("plutil", ["-extract", "EnvironmentVariables.HOME", .., p])
                        if p.ends_with("org.fixture.services.bridge.plist") =>
                    {
                        Output::success(&home)
                    }
                    ("id", ["-u", "_fixture_seat"]) => Output::success("520"),
                    ("id", ["-Gn", "_fixture_seat"]) => Output::success("staff"),
                    ("ps", ["-o", "uid=", "-p", "41"]) => Output::success("520"),
                    ("dscl", [".", "-read", "/Users/_fixture_seat", "NFSHomeDirectory"]) => {
                        let actual = if registered { &home } else { "/var/empty" };
                        Output::success(format!("NFSHomeDirectory: {actual}"))
                    }
                    _ => Output::failure(1, ""),
                }
            });
            let found = identity(
                &f,
                Service::Bridge,
                "pid = 41",
                Some(&account.user),
                501,
                Some(502),
            );
            if registered {
                assert_eq!(found, Ok((account.user.clone(), 41)));
            } else {
                assert_eq!(found, Err("registered home differs from the daemon HOME"));
            }
        }
    }

    #[test]
    fn dotted_console_login_protects_uid_gui_jobs_and_home() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        for marked in [true, false] {
            let home = d.path().join("first.last");
            f.on(move |cmd| {
                let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
                match (cmd.program.as_str(), args.as_slice()) {
                    ("stat", ["-f", "%u", "/dev/console"]) => Output::success("520"),
                    ("id", ["-un", "520"]) => Output::success("first.last"),
                    ("id", ["-u", "installer"]) => Output::success("501"),
                    ("id", ["-u", "agents"]) => Output::success("520"),
                    ("id", ["-Gn", "agents"]) => Output::success("staff"),
                    ("plutil", ["-extract", key, .., p]) if p.ends_with("hgl-ai.bridge.plist") => {
                        match *key {
                            "EnvironmentVariables.HGL_AI_CLIENT_OWNER" if marked => {
                                Output::success("installer")
                            }
                            "UserName" => Output::success("agents"),
                            _ => Output::failure(1, ""),
                        }
                    }
                    ("launchctl", ["print", "system/io.github.hhenson.hgl-ai.bridge"]) => {
                        Output::success("pid = 41")
                    }
                    ("ps", ["-o", "uid=", "-p", "41"]) => Output::success("520"),
                    ("launchctl", ["print", "gui/520/io.github.hhenson.hgl-ai.bridge"]) => {
                        Output::success("state = running")
                    }
                    ("dscl", [".", "-read", record, "NFSHomeDirectory"])
                        if *record == dscl_user("first.last") =>
                    {
                        Output::success(format!("NFSHomeDirectory: {}", home.display()))
                    }
                    ("stat", ["-f", "%Lp", path]) if Path::new(path) == home => {
                        Output::success("755")
                    }
                    _ => Output::failure(1, ""),
                }
            });
            let out = checks(&f, None, None);
            if marked {
                assert!(
                    out.iter().any(|c| c.name == "bridge account"
                        && c.level == Level::Fail
                        && c.detail == "daemon runs as root or the owner"),
                    "{out:?}"
                );
            } else {
                assert!(
                    out.iter()
                        .any(|c| c.name == "home permissions" && c.detail.contains("first.last")),
                    "{out:?}"
                );
            }
            assert!(
                out.iter().any(|c| c.name == "bridge login agent"
                    && c.level == Level::Fail
                    && c.detail.contains("520")),
                "{out:?}"
            );
        }
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn checks_running_uids_admin_owner_home_and_leftover_agents() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        for service in [Service::Bridge, Service::Builder] {
            for (user, live, groups, readable, login, unsafe_account) in [
                ("agents", "520", "staff", false, false, false),
                ("agents", "520", "admin staff", false, false, true),
                ("owner", "501", "staff", false, false, true),
                ("console", "510", "staff", false, false, true),
                ("agents", "501", "staff", false, false, true),
                ("agents", "520", "staff", true, false, false),
                ("agents", "520", "staff", false, true, false),
            ] {
                let label = service.label();
                let home = d.path().join("private");
                std::fs::create_dir_all(&home).unwrap();
                for dir in [".aws", ".cargo"] {
                    std::fs::create_dir_all(home.join(dir)).unwrap();
                }
                // The test process stands in for the service user. Exercise the
                // same permission predicate against an accessible/restricted home.
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(
                    &home,
                    std::fs::Permissions::from_mode(if readable { 0o700 } else { 0o000 }),
                )
                .unwrap();
                let clean = home.clone();
                f.on(move |c| {
                    let a: Vec<_> = c.args.iter().map(String::as_str).collect();
                    match (c.program.as_str(), a.as_slice()) {
                        ("launchctl", ["print", target])
                            if *target == format!("system/{label}") =>
                        {
                            Output::success(
                                "state = running\npid = 41\nprogram = /bin/hgl-ai\narguments = {\n--require-seatbelt\n}\nenvironment = {\nPATH => /usr/bin\n}",
                            )
                        }
                        ("launchctl", ["print", target])
                            if login && *target == format!("gui/501/{label}") =>
                        {
                            Output::success("state = running")
                        }
                        ("plutil", ["-extract", "UserName", .., p])
                            if p.ends_with("console.plist") =>
                        {
                            Output::success("console")
                        }
                        ("plutil", ["-extract", "UserName", .., p])
                            if p.ends_with(&format!("{label}.plist")) =>
                        {
                            Output::success(user)
                        }
                        (
                            "plutil",
                            ["-extract", "EnvironmentVariables.HGL_AI_CLIENT_OWNER", ..],
                        ) => Output::success("owner"),
                        ("stat", ["-f", "%u", "/dev/console"]) => Output::success("501"),
                        ("id", ["-u", "owner"]) => Output::success("501"),
                        ("id", ["-u", "console"]) => Output::success("510"),
                        ("id", ["-u", "agents"]) => Output::success("520"),
                        ("id", ["-Gn", _]) => Output::success(groups),
                        (
                            "sudo",
                            [
                                "-n",
                                "-H",
                                "-u",
                                "agents",
                                "--",
                                _,
                                "seatbelt-probe",
                                role,
                                "501",
                                rest @ ..,
                            ],
                        ) => Output::success(match (*role, rest) {
                            ("seat", []) | ("fetch", ["--step-path", "/usr/bin"]) => {
                                format!("Seatbelt {role} verified")
                            }
                            ("builder-step", ["--builder-pid", "41", "--step-path", "/usr/bin"]) => {
                                format!("Seatbelt {role} verified\nnode canary passed")
                            }
                            _ => String::new(),
                        }),
                        ("ps", ["-o", "uid=", "-p", "41"]) => Output::success(live),
                        ("dscl", [".", "-read", record, "NFSHomeDirectory"])
                            if *record == dscl_user("owner") =>
                        {
                            Output::success(format!("NFSHomeDirectory: {}", home.display()))
                        }
                        ("sudo", ["-n", "-u", "agents", "/bin/sh", "-c", probe, "sh", path])
                            if *path == home.to_str().unwrap() =>
                        {
                            // Root can traverse mode 000; use the scripted denied result for root CI.
                            if !readable && std::fs::metadata(&home).unwrap().uid() == 0 {
                                return Output::success("");
                            }
                            let status = std::process::Command::new("/bin/sh")
                                .args(["-c", probe, "sh", path])
                                .status()
                                .unwrap();
                            if status.success() {
                                Output::success("")
                            } else {
                                Output::failure(status.code().unwrap(), "")
                            }
                        }
                        _ => Output::failure(1, "not found"),
                    }
                });
                let checks = checks(&f, None, Some("owner"));
                std::fs::set_permissions(clean, std::fs::Permissions::from_mode(0o700)).unwrap();
                if readable {
                    let home_check = checks
                        .iter()
                        .find(|c| c.name.ends_with("access to owner home"))
                        .unwrap();
                    assert_eq!(home_check.level, Level::Fail);
                    assert!(
                        home_check
                            .fix
                            .as_deref()
                            .unwrap()
                            .contains(r#"chmod 700 "$HOME""#)
                    );
                }
                assert_eq!(
                    any_fail(&checks),
                    unsafe_account || readable || login,
                    "{checks:?}"
                );
                assert!(
                    checks
                        .iter()
                        .any(|c| c.name == format!("{} account", service.short())
                            && (c.level == Level::Fail) == unsafe_account),
                    "{checks:?}"
                );
            }
        }
    }
}

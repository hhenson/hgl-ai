//! Verify the identity launchd actually started, including leftover login jobs.

use super::*;
use crate::client::macos::{OWNER_KEY, account_name};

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
) -> Result<String, &'static str> {
    let (user, _) = service::system_account(sys, s).ok_or("missing daemon UserName")?;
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
            None if sys.exists(&service::system_unit_path(crate::Os::MacOs, server)) => {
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
    let pid = job_pid(job).ok_or("no running daemon PID")?;
    let live: Option<u32> = query(
        sys,
        Cmd::new("ps").args(["-o", "uid=", "-p", &pid.to_string()]),
    )
    .and_then(|v| v.parse().ok());
    if live != Some(actual) {
        return Err("running process UID differs from the daemon UserName");
    }
    Ok(user)
}

fn job_pid(job: &str) -> Option<u32> {
    job.lines()
        .find_map(|l| l.trim().strip_prefix("pid = ")?.parse().ok())
}

fn keychain_checks(sys: &dyn System, job: &str, cfg: Option<&Config>) -> Vec<Check> {
    use crate::client::keychain::REPORT;
    let mut used = Runtime::ALL
        .iter()
        .copied()
        .filter(|rt| seat_uses(cfg, *rt))
        .peekable();
    if used.peek().is_none() {
        return Vec::new();
    }
    let reinstall = "rerun macOS client install as the owner and restart the bridge";
    if service::daemon_property(sys, Service::Bridge, "SessionCreate").as_deref() != Some("true") {
        return vec![Check::fail(
            "bridge keychain",
            "bridge plist does not create a user security session",
            reinstall,
        )];
    }
    // Ignore observations from an earlier bridge process.
    let report = sys
        .read_to_string(&sys.env().home.join(REPORT))
        .unwrap_or_default();
    let mut lines = report.lines();
    let current = lines
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|id| Some(id) == job_pid(job));
    used.map(|rt| {
        let name = format!("cli {rt} daemon keychain");
        let state = lines.clone().filter_map(|s| s.split_once(' ')).find(|(r, _)| *r == rt.as_str());
        match state.filter(|_| current).map(|(_, state)| state) {
            Some("signed-in") => Check::ok(name, "signed in at bridge startup"),
            Some("hidden") => Check::fail(name, "not signed in and the daemon could not see its user's login keychain", reinstall),
            Some("signed-out") => Check::fail(name, "not signed in within the daemon session", "sign in as the client user, enable keychain unlock if needed and restart the bridge"),
            _ => Check::fail(name, "cannot verify sign-in in this bridge process", reinstall),
        }
    }).collect()
}

pub(super) fn installing_owner(sys: &dyn System, s: Service) -> Option<String> {
    service::daemon_property(sys, s, &format!("EnvironmentVariables.{OWNER_KEY}"))
        .filter(|u| account_name(u))
}

const HOME_FIX: &str =
    r#"as the owner, run `chmod 700 "$HOME"` and check any ACLs granting access"#;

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
        let label = s.label();
        let plist = service::system_unit_path(crate::Os::MacOs, s);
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
            Ok(user) => {
                if s == Service::Bridge && me == Some(user.as_str()) {
                    out.extend(keychain_checks(sys, &job, cfg));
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
    for id in gui_users {
        for s in [Service::Bridge, Service::Builder] {
            if query(
                sys,
                Cmd::new("launchctl").args(["print", &format!("gui/{id}/{}", s.label())]),
            )
            .is_some()
            {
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
    use crate::{Os, Output, sys::fake::Fake};

    #[test]
    fn doctor_uses_the_running_daemons_keychain_observation() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        f.tool("agy");
        let cfg: Config = toml::from_str(
            r#"host = "test"
[[seat]]
name = "w1"
role = "implementor"
runtime = "agy"
tier = "frontier"
"#,
        )
        .unwrap();
        let job = format!("pid = {}", std::process::id());
        for (visible, signed_in, expected) in [
            (false, false, "could not see"),
            (true, false, "not signed in within"),
            (true, true, "signed in at bridge startup"),
        ] {
            let login = f.env.home.join("Library/Keychains/login.keychain-db");
            f.on(
                move |cmd| match (cmd.program.as_str(), cmd.args[0].as_str()) {
                    ("/usr/bin/security", "list-keychains") if visible => {
                        Output::success(format!("  \"{}\"", login.display()))
                    }
                    ("/usr/bin/security", "list-keychains") => {
                        Output::success("  \"/Library/Keychains/System.keychain\"")
                    }
                    ("/usr/bin/agy", "models") if signed_in => Output::success("model"),
                    ("/usr/bin/agy", "models") => Output::failure(1, "private diagnostic"),
                    ("plutil", "-extract") => Output::success("true"),
                    _ => panic!("unexpected probe: {cmd}"),
                },
            );
            crate::client::keychain::prepare(&f, &cfg).unwrap();
            let result = keychain_checks(&f, &job, Some(&cfg));
            assert_eq!(result.len(), 1);
            assert!(result[0].detail.contains(expected), "{result:?}");
            assert_eq!(any_fail(&result), !signed_in);
            assert!(any_fail(&keychain_checks(&f, "pid = 0", Some(&cfg))));
            assert!(
                !f.read_to_string(&f.env.home.join(crate::client::keychain::REPORT))
                    .unwrap()
                    .contains("private diagnostic")
            );
        }
        f.on(|_| Output::failure(1, "property missing"));
        assert!(
            keychain_checks(&f, &job, Some(&cfg))[0]
                .detail
                .contains("security session")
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
    fn dotted_console_login_protects_uid_gui_jobs_and_home() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        for marked in [true, false] {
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
                    ("dscl", [".", "-read", "/Users/first.last", "NFSHomeDirectory"]) => {
                        Output::success("NFSHomeDirectory: /Users/first.last")
                    }
                    ("stat", ["-f", "%Lp", "/Users/first.last"]) => Output::success("755"),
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
                            Output::success("state = running\npid = 41")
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
                        ("ps", ["-o", "uid=", "-p", "41"]) => Output::success(live),
                        ("dscl", [".", "-read", "/Users/owner", "NFSHomeDirectory"]) => {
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

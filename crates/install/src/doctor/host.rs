use super::*;

/// Available space at `p` in decimal GB (10^9 bytes, the unit of `min_free_gb` and of the
/// bridge's own check), from `df -Pk`.
pub fn free_gb(sys: &dyn System, p: &Path) -> Option<u64> {
    let o = sys
        .query(&Cmd::new("df").args(["-Pk"]).arg(p.display().to_string()))
        .ok()?;
    if !o.ok() {
        return None;
    }
    parse_df(&o.stdout)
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

/// A running bridge or builder whose soft `RLIMIT_NOFILE` is below its hard limit: its
/// steps inherit the soft limit, and parallel steps exhaust it (hgl-ai#1157, #1146).
/// Linux only: neither launchd nor `ps` reports another process's limits, and the
/// daemons raise their own limit at startup.
pub(super) fn nofile_check(sys: &dyn System, s: Service, pid: u32) -> Option<Check> {
    if sys.env().os != crate::Os::Linux {
        return None;
    }
    let path = PathBuf::from(format!("/proc/{pid}/limits"));
    let (soft, hard) = parse_nofile_limits(&sys.read_to_string(&path).ok()?)?;
    let name = format!("{} file descriptors", s.short());
    Some(if soft < hard {
        Check::warn(
            name,
            format!(
                "soft {soft}, hard {hard}; a step inherits the soft limit and parallel steps can \
                 exhaust it"
            ),
            format!(
                "restart the {} service: this version raises its soft limit to the hard limit at \
                 startup",
                s.short()
            ),
        )
    } else {
        Check::ok(name, format!("soft {soft}, hard {hard}"))
    })
}

/// Where this user's agent CLIs are: the caller's `PATH`, then the one the bridge's unit
/// records (what turns run with), then `~/.local/bin`. A plain `sudo -u NAME` resets
/// `PATH`, so the caller's alone can miss them.
pub(super) fn client_path(sys: &dyn System) -> String {
    let env = sys.env();
    let mut dirs: Vec<String> = Vec::new();
    let local = env.home.join(".local/bin").display().to_string();
    let recorded = service::recorded_path(sys, Service::Bridge).unwrap_or_default();
    for d in [env.path_var.as_str(), recorded.as_str(), local.as_str()]
        .iter()
        .flat_map(|p| p.split(':'))
    {
        if !d.is_empty() && !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_string());
        }
    }
    dirs.join(":")
}

/// What the installed bridge service itself sees (hgl-ai#713): the CLIs of `used` on the
/// `PATH` its unit records (the caller's own `PATH` does not count), and on Linux, the
/// same drop-in environment on both A/B units, so a handover keeps it.
pub(super) fn bridge_service_checks(sys: &dyn System, used: &[Runtime]) -> Vec<Check> {
    let mut out = Vec::new();
    if sys.env().os == crate::Os::Linux
        && let Some([(a, ea), (b, eb)]) = service::slot_environments(sys, Service::Bridge)
    {
        let keys: std::collections::BTreeSet<&String> = ea.keys().chain(eb.keys()).collect();
        let differ: Vec<&str> = keys
            .into_iter()
            .filter(|k| ea.get(*k) != eb.get(*k))
            .map(String::as_str)
            .collect();
        out.push(if differ.is_empty() {
            Check::ok("bridge slots", format!("{a} and {b} drop-ins agree"))
        } else {
            Check::warn(
                "bridge slots",
                format!(
                    "the drop-ins of {a} and {b} set {} differently; a handover changes them",
                    differ.join(", ")
                ),
                "make both units' drop-in directories hold the same operator drop-ins (all \
                 but 90-hgl-ai-retirement.conf); `hgl-ai client install` carries the running \
                 unit's to the incoming one",
            )
        });
    }
    let Some(path) = service::recorded_path(sys, Service::Bridge) else {
        return out;
    };
    if used.is_empty() {
        return out;
    }
    // A turn's runtime is looked up there, with Cargo's `bin` added by the bridge.
    let path = format!("{path}:{}", sys.env().home.join(".cargo/bin").display());
    let missing: Vec<&str> = used
        .iter()
        .filter(|&&rt| crate::skill::runtime_bin(sys, Some(&path), rt).is_none())
        .map(|rt| rt.as_str())
        .collect();
    out.push(if missing.is_empty() {
        Check::ok(
            "bridge PATH",
            "every seat runtime is on the bridge service's PATH",
        )
    } else {
        Check::warn(
            "bridge PATH",
            format!(
                "not on the bridge service's PATH: {}; their turns cannot start and drop notes",
                missing.join(", ")
            ),
            "add their directories to the bridge unit's PATH (a drop-in, or rerun `hgl-ai \
             client install` from a shell that finds them), then restart the bridge",
        )
    });
    out
}

/// This OS user's name, from `id -un`.
pub(crate) fn user_name(sys: &dyn System) -> Option<String> {
    sys.query(&Cmd::new("id").arg("-un"))
        .ok()
        .filter(|o| o.ok())
        .map(|o| o.stdout.trim().to_string())
        .filter(|n| !n.is_empty())
}

/// The server user of a hub host whose server side runs as its own OS user. The
/// installer's configuration records it (`[server_user]`); the client user's, from
/// `client install`, does not, so there it is the user the installed hub unit runs as,
/// with the `HOME` the unit gives it (`--server-home`, which need not be its account's).
pub(super) fn server_user(sys: &dyn System, c: &Config, me: Option<&str>) -> Option<ServerUser> {
    let mut user = if let Some(user) = &c.server_user {
        user.clone()
    } else {
        if c.server.is_some() {
            return None;
        }
        let (name, home) =
            service::system_account(sys, Service::Hub).filter(|(n, _)| Some(n.as_str()) != me)?;
        let home = home.or_else(|| crate::system::home_of(sys, &name))?;
        ServerUser {
            name,
            home: home.display().to_string(),
            console_url: None,
            slack: false,
            client_user: None,
        }
    };
    user.slack = crate::system::slack_enabled(sys, &user);
    Some(user)
}

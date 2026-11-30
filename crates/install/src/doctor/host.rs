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

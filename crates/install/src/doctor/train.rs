//! `doctor`: the landing train's user timers (hgl-ai#594).

use super::*;
use crate::train::{self, service_unit, timer};

const INSTALL: &str = "`hgl-ai client train install` (docs/install-profiles.md)";

pub(super) async fn train_checks(sys: &dyn System, hub: &impl Hub, cfg: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    if sys.env().os != crate::Os::Linux {
        return out;
    }
    let (timed, coordinated) = train::timer_repos(cfg);
    if !train::installed(sys) {
        // Only the account that delegates landings is expected to run them.
        if cfg.github.landing_via_sudo && !timed.is_empty() {
            out.push(Check::warn(
                "train timer",
                "not installed: landing waits for an operator",
                INSTALL,
            ));
        }
        return out;
    }
    if timed.is_empty() && coordinated.is_empty() {
        out.push(Check::warn(
            "train timer",
            "installed, but no repository has a train",
            "`hgl-ai client train uninstall`",
        ));
        return out;
    }
    for repo in &timed {
        out.push(timer_check(sys, repo));
        out.push(last_run(sys, repo));
        // Seen only while the other runner holds the lock.
        if let Ok(Some(holder)) = hub.train_holder(cfg, repo).await
            && let Some(host) = other_runner(&holder, &cfg.host)
        {
            out.push(Check::warn(
                format!("train runner {repo}"),
                format!("host {host} is running this train too"),
                "keep one runner per repository: `hgl-ai client train uninstall` on one host",
            ));
        }
    }
    for repo in &coordinated {
        if state(sys, "is-active", &timer(repo)) == "active" {
            out.push(Check::warn(
                format!("train runner {repo}"),
                "two runners: this timer and the coordinator (coordinator_lands)",
                INSTALL,
            ));
        }
    }
    // The train's writes are GitHub's only where GitHub serves a timed repository; a
    // forge-served one needs no `gh` and no GitHub identity (hgl-ai#1738).
    if timed.iter().any(|repo| github_serves(cfg, repo).is_some()) {
        out.push(identity(sys, cfg));
    }
    out
}

/// The host of a lock holder (`<host> pid <n> (train) ...`) that is a train pass elsewhere.
fn other_runner(holder: &str, host: &str) -> Option<String> {
    let mut words = holder.split(' ');
    let other = words.next()?;
    if other == host || words.nth(2) != Some("(train)") {
        return None;
    }
    // The record is another client's text.
    Some(
        other
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
            .take(64)
            .collect(),
    )
}

/// The first word `systemctl --user <verb> <unit>` prints.
fn state(sys: &dyn System, verb: &str, unit: &str) -> String {
    sys.query(&service::user_systemctl(sys, &[verb, unit]).timeout(PROBE))
        .ok()
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default()
}

fn timer_check(sys: &dyn System, repo: &str) -> Check {
    let name = format!("train timer {repo}");
    let unit = timer(repo);
    if state(sys, "is-active", &unit) != "active" {
        Check::fail(name, format!("{unit} is not active"), INSTALL)
    } else if state(sys, "is-enabled", &unit) != "enabled" {
        Check::warn(
            name,
            format!("{unit} is active but not enabled: it stops at reboot"),
            INSTALL,
        )
    } else {
        Check::ok(name, format!("{unit} active"))
    }
}

fn last_run(sys: &dyn System, repo: &str) -> Check {
    let name = format!("train last run {repo}");
    let unit = service_unit(repo);
    let logs = format!("`journalctl --user -u {unit}`");
    let cmd = service::user_systemctl(
        sys,
        &[
            "show",
            "-p",
            "ActiveState,Result,ExecMainStatus,ExecMainStartTimestampMonotonic",
            &unit,
        ],
    )
    .timeout(PROBE);
    let Some(o) = sys.query(&cmd).ok().filter(|o| o.ok()) else {
        return Check::warn(name, "cannot read the unit's state", logs);
    };
    let get = |key: &str| {
        o.stdout
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .trim()
    };
    if get("ActiveState") == "activating" {
        return Check::ok(name, "running now");
    }
    if matches!(get("ExecMainStartTimestampMonotonic"), "" | "0") {
        return Check::new(name, Level::Warn, "has not run yet", Some(logs));
    }
    let status = get("ExecMainStatus").parse::<i32>().ok();
    let result: String = get("Result")
        .chars()
        .filter(|c| c.is_ascii_lowercase() || *c == '-')
        .take(32)
        .collect();
    let exit = status.map_or_else(|| "unknown".into(), |s| s.to_string());
    match (result.as_str(), status) {
        ("success", Some(0)) => Check::ok(name, "exit 0"),
        ("success", Some(3)) => Check::ok(name, "exit 3: waiting or deferred"),
        ("success", Some(1)) => {
            Check::warn(name, "exit 1: a car is blocked, or the step failed", logs)
        }
        _ => Check::fail(name, format!("failed: {result}, exit {exit}"), logs),
    }
}

/// Whether the unit text loads `file`, as written here or by hand (`%h`, a leading `-`).
fn loads(unit: &str, home: &Path, file: &Path) -> bool {
    let home = home.display().to_string();
    unit.lines()
        .filter_map(|l| l.trim().strip_prefix("EnvironmentFile="))
        .map(|v| {
            v.strip_prefix('-')
                .unwrap_or(v)
                .replace("%h", &home)
                .replace("%%", "%")
        })
        .any(|v| Path::new(&v) == file)
}

/// The train's GitHub writes must be the fleet bot's, never the owner's: the owner
/// approves, and the last pusher cannot.
fn identity(sys: &dyn System, cfg: &Config) -> Check {
    const NAME: &str = "train identity";
    let id = match train::identity(sys, cfg) {
        Ok(id) => id,
        Err(e) => return Check::fail(NAME, e.to_string(), INSTALL),
    };
    if let Some(file) = &id.env_file {
        let unit = sys
            .env()
            .xdg_config_home()
            .join("systemd/user")
            .join(train::SERVICE_TEMPLATE);
        if !sys
            .read_to_string(&unit)
            .is_ok_and(|text| loads(&text, &sys.env().home, file))
        {
            return Check::fail(
                NAME,
                format!("the train unit does not load {}", train::ENV_FILE),
                INSTALL,
            );
        }
    }
    let Some(gh) = sys.which("gh") else {
        return Check::fail(NAME, "gh is not on PATH", "install gh");
    };
    let name = match train::login(sys, &gh, &id.token) {
        Ok(name) => name,
        Err(e) => return Check::fail(NAME, e.to_string(), "renew the bot token"),
    };
    let authors = &cfg.github.note_authors;
    if name.eq_ignore_ascii_case(&cfg.github.owner) {
        Check::fail(
            NAME,
            format!("signs in as {name}, the repository owner"),
            "give the train the fleet bot's token",
        )
    } else if !authors.is_empty() && !authors.iter().any(|a| a.eq_ignore_ascii_case(&name)) {
        Check::warn(
            NAME,
            format!("signs in as {name}, not in [github] note_authors"),
            "check that this is the fleet bot",
        )
    } else {
        Check::ok(NAME, format!("GitHub writes as {name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use crate::hub::fake::FakeHub;
    use crate::sys::fake::Fake;

    fn cfg() -> Config {
        let mut cfg = Config::new("hub");
        cfg.github.owner = "someowner".into();
        cfg.github.repos = vec!["alpha".into()];
        cfg.github.landing_via_sudo = true;
        cfg.github.gate.entry("alpha".into()).or_default().train = true;
        cfg
    }

    /// An installed env-file train: `gh` signed in as `login`, the last run `show`.
    fn host(root: &Path, login: &'static str, active: &'static str, show: &'static str) -> Fake {
        let f = Fake::new(root, crate::Os::Linux);
        f.tool("gh");
        let env_file = train::env_file(&f);
        f.write(&env_file, b"GH_TOKEN=bot_token_example\n", 0o600)
            .unwrap();
        let unit = train::render_service(
            Path::new("/x/hgl-ai"),
            "/usr/bin",
            &f.env.config_path,
            Some(&env_file),
        )
        .unwrap();
        let dir = f.env.xdg_config_home().join("systemd/user");
        f.write(&dir.join(train::SERVICE_TEMPLATE), unit.as_bytes(), 0o644)
            .unwrap();
        f.on(move |c| {
            let has = |a: &str| c.args.iter().any(|x| x == a);
            match c.program.as_str() {
                "/usr/bin/gh" => Output::success(format!("{login}\n")),
                _ if has("is-active") => Output::success(format!("{active}\n")),
                _ if has("is-enabled") => Output::success("enabled\n"),
                _ if has("show") => Output::success(show),
                _ => Output::success(""),
            }
        });
        f
    }

    async fn lines(f: &Fake, hub: &FakeHub, cfg: &Config) -> Vec<String> {
        train_checks(f, hub, cfg)
            .await
            .iter()
            .map(Check::line)
            .collect()
    }

    const OK_RUN: &str = "ActiveState=inactive\nResult=success\nExecMainStatus=3\nExecMainStartTimestampMonotonic=9\n";

    #[tokio::test]
    async fn a_healthy_train() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), "fleet-bot", "active", OK_RUN);
        assert_eq!(
            lines(&f, &FakeHub::up(), &cfg()).await,
            [
                "ok   train timer alpha: hgl-ai-train@alpha.timer active",
                "ok   train last run alpha: exit 3: waiting or deferred",
                "ok   train identity: GitHub writes as fleet-bot",
            ]
        );
    }

    #[tokio::test]
    async fn a_stopped_timer_failed_run_and_the_owners_login() {
        let d = tempfile::tempdir().unwrap();
        let f = host(
            d.path(),
            "someowner",
            "inactive",
            "ActiveState=failed\nResult=exit-code\nExecMainStatus=10\nExecMainStartTimestampMonotonic=9\n",
        );
        let cs = train_checks(&f, &FakeHub::up(), &cfg()).await;
        assert!(cs.iter().all(|c| c.level == Level::Fail), "{cs:?}");
        assert_eq!(cs[1].detail, "failed: exit-code, exit 10");
        assert!(cs[2].detail.contains("repository owner"), "{cs:?}");
    }

    /// hgl-ai#1738: a train on a repository the forge serves writes through the forge, so
    /// the doctor asks for no `gh` and no GitHub identity; a GitHub-served one still does.
    #[tokio::test]
    async fn a_forge_served_train_needs_no_github_identity() {
        use hgl_ai_config::{Forge, ForgeProfile, ForgeProvider};
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), "fleet-bot", "active", OK_RUN);
        f.tools.borrow_mut().remove("gh");
        let mut cfg = cfg();
        // A `[forge]` fleet names no legacy GitHub owner.
        cfg.github.owner = hgl_ai_config::default_legacy_owner();
        cfg.github.legacy_presence = Default::default();
        let profile = |provider| ForgeProfile {
            provider,
            owner: "o".into(),
            web_base: "https://forge.test".into(),
            api_base: "https://forge.test/api/v1".into(),
            clone_url: "https://forge.test/{owner}/{repo}.git".into(),
        };
        cfg.forge = Some(Forge {
            default_profile: Some("forge".into()),
            profiles: std::collections::BTreeMap::from([(
                "forge".into(),
                profile(ForgeProvider::Forgejo),
            )]),
            ..Default::default()
        });
        let out = lines(&f, &FakeHub::up(), &cfg).await;
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out.iter().all(|l| !l.contains("identity")), "{out:?}");
        // The same repository on GitHub is asked, and `gh` missing fails it.
        cfg.forge = None;
        let out = lines(&f, &FakeHub::up(), &cfg).await;
        assert!(
            out.iter().any(|l| l.starts_with("FAIL train identity")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn a_second_runner_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), "fleet-bot", "active", OK_RUN);
        let hub = FakeHub {
            train_holder: Some("other\u{1b}[31m pid 7 (train) id z".into()),
            ..FakeHub::up()
        };
        let out = lines(&f, &hub, &cfg()).await.join("\n");
        assert!(
            out.contains("warn train runner alpha: host other31m is running this train too"),
            "{out}"
        );
        // This host's own pass, and a landing that is not a train pass.
        for holder in [
            "hub pid 7 (train) id z",
            "other pid 7 (train land alpha#3) id z",
        ] {
            let hub = FakeHub {
                train_holder: Some(holder.into()),
                ..FakeHub::up()
            };
            let out = lines(&f, &hub, &cfg()).await.join("\n");
            assert!(!out.contains("train runner"), "{holder}: {out}");
        }
        let mut both = cfg();
        both.github.gate.get_mut("alpha").unwrap().coordinator_lands = true;
        let out = lines(&f, &FakeHub::up(), &both).await.join("\n");
        assert!(out.contains("two runners"), "{out}");
    }

    #[test]
    fn a_hand_made_unit_loads_the_env_file() {
        let home = Path::new("/fixture/u");
        let file = Path::new("/fixture/u/.config/hgl-ai/train-gh.env");
        assert!(loads(
            "[Service]\nEnvironmentFile=%h/.config/hgl-ai/train-gh.env\n",
            home,
            file
        ));
        assert!(!loads(
            "[Service]\nEnvironmentFile=%h/other.env\n",
            home,
            file
        ));
        assert!(!loads("[Service]\nType=oneshot\n", home, file));
    }

    #[tokio::test]
    async fn a_missing_timer_is_reported_to_the_landing_account_only() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), crate::Os::Linux);
        let out = lines(&f, &FakeHub::up(), &cfg()).await;
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("waits for an operator"), "{out:?}");
        let mut other = cfg();
        other.github.landing_via_sudo = false;
        assert!(lines(&f, &FakeHub::up(), &other).await.is_empty());
    }
}

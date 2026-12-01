//! The landing train's user timer (docs/install-profiles.md, Landing train timer): a
//! `hgl-ai-train@<repo>.timer` for each repository with a train, so landing runs without an
//! operator. The train's own GitHub writes are made as the fleet bot, never the owner,
//! who approves and so cannot also be the last pusher (hgl-ai#594).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_config::Config;

use crate::env::Os;
use crate::service::{self, linger, linger_line, systemd_env, systemd_word, user_systemctl};
use crate::sys::{Cmd, System};
use crate::{Result, done, io_at, load_config, other, run_ok, token};

pub const SERVICE_TEMPLATE: &str = "hgl-ai-train@.service";
pub const TIMER_TEMPLATE: &str = "hgl-ai-train@.timer";
/// `GH_TOKEN=<bot token>`, mode 0600, beside `config.toml`.
pub const ENV_FILE: &str = "train-gh.env";
const LOCK: &str = "hgl-ai-train.install.lock";
const PROBE: Duration = Duration::from_secs(20);

/// Without `[github] token_file`, `GH_TOKEN` signs `gh` in; these make the train's Git
/// pushes use it too, instead of whatever credential helper the account has.
const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_CONFIG_COUNT", "2"),
    ("GIT_CONFIG_KEY_0", "credential.helper"),
    ("GIT_CONFIG_VALUE_0", ""),
    ("GIT_CONFIG_KEY_1", "credential.helper"),
    ("GIT_CONFIG_VALUE_1", "!gh auth git-credential"),
];

#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// A file holding the fleet bot's token, mode 0600: written into [`ENV_FILE`].
    pub token_file: Option<String>,
    /// Run `loginctl enable-linger`.
    pub linger: bool,
}

pub fn timer(repo: &str) -> String {
    format!("hgl-ai-train@{repo}.timer")
}

pub fn service_unit(repo: &str) -> String {
    format!("hgl-ai-train@{repo}.service")
}

fn unit_dir(sys: &dyn System) -> PathBuf {
    sys.env().xdg_config_home.join("systemd/user")
}

pub fn env_file(sys: &dyn System) -> PathBuf {
    sys.env().config_dir().join(ENV_FILE)
}

/// Whether either template is on disk, including a hand-made one.
pub fn installed(sys: &dyn System) -> bool {
    sys.env().os == Os::Linux
        && [SERVICE_TEMPLATE, TIMER_TEMPLATE]
            .iter()
            .any(|name| sys.exists(&unit_dir(sys).join(name)))
}

/// The service template. `env_file`: where `GH_TOKEN` comes from; `None` when the
/// configuration's `[github] token_file` gives the train its identity.
///
/// `TimeoutStartSec` is above the delegated landing helper's 18-minute ceiling and its
/// cleanup: a user manager cannot signal the lander's processes.
pub fn render_service(
    exe: &Path,
    path_var: &str,
    config: &Path,
    env_file: Option<&Path>,
) -> Result<String> {
    let exe = exe.display().to_string();
    let config = config.display().to_string();
    let env_file = env_file.map(|p| p.display().to_string());
    // A line break would add directives to the unit.
    if [
        Some(exe.as_str()),
        Some(path_var),
        Some(config.as_str()),
        env_file.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|s| s.chars().any(char::is_control))
    {
        return Err(other("a path for the train unit has a control character"));
    }
    let mut s = String::from(
        "# Written by hgl-ai; reinstalling rewrites it. Change it with `systemctl --user edit`.\n\
         [Unit]\n\
         Description=hgl-ai landing train: advance %i one step\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n",
    );
    s.push_str(&systemd_env("PATH", path_var));
    s.push_str(&systemd_env("HGL_AI_CONFIG", &config));
    if let Some(file) = env_file {
        // No leading `-`: a missing file fails the run, never falls back to another sign-in.
        s.push_str(&format!("EnvironmentFile={}\n", file.replace('%', "%%")));
        for (k, v) in GIT_ENV {
            s.push_str(&systemd_env(k, v));
        }
    }
    s.push_str(&format!(
        "ExecStart={} gh train %i\n\
         TimeoutStartSec=25min\n\
         Nice=5\n\
         # `gh train` exits 1 for a blocked car and 3 while waiting: normal train states.\n\
         SuccessExitStatus=1 3\n",
        systemd_word(&exe)
    ));
    Ok(s)
}

pub fn render_timer() -> String {
    "# Written by hgl-ai; reinstalling rewrites it. Change it with `systemctl --user edit`.\n\
     [Unit]\n\
     Description=hgl-ai landing train for %i, every 3 minutes\n\
     \n\
     [Timer]\n\
     OnBootSec=2min\n\
     OnUnitInactiveSec=3min\n\
     AccuracySec=15s\n\
     \n\
     [Install]\n\
     WantedBy=timers.target\n"
        .into()
}

/// GitHub tokens are ASCII words: anything else could add lines to the env file.
fn valid_token(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 512
        && t.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
}

/// A private file's text. Errors name the file, never its contents.
fn read_private(sys: &dyn System, path: &Path) -> Result<String> {
    let mode = sys.mode(path).map_err(io_at(path))?;
    if !token::mode_ok(mode) {
        return Err(other(format!(
            "{} has mode {mode:o}; a token needs 0600",
            path.display()
        )));
    }
    sys.read_to_string(path).map_err(io_at(path))
}

fn token_in(sys: &dyn System, path: &Path) -> Result<String> {
    let text = read_private(sys, path)?;
    let t = text.trim();
    if valid_token(t) {
        Ok(t.to_string())
    } else {
        Err(other(format!("{} does not hold one token", path.display())))
    }
}

/// `GH_TOKEN` of an env file, as systemd reads it: the last assignment, quotes removed.
fn env_token(sys: &dyn System, path: &Path) -> Result<String> {
    let text = read_private(sys, path)?;
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("GH_TOKEN="))
        .next_back()
        .map(|v| {
            ['"', '\'']
                .iter()
                .find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q))
                .unwrap_or(v)
        })
        .filter(|v| valid_token(v))
        .map(String::from)
        .ok_or_else(|| {
            other(format!(
                "{} needs one `GH_TOKEN=<token>` line",
                path.display()
            ))
        })
}

/// Where the train's GitHub token comes from, and the token.
pub(crate) struct Identity {
    pub token: String,
    /// `Some`: the env file the unit loads. `None`: `[github] token_file`, which every
    /// `gh` call of `hgl-ai` uses over the environment.
    pub env_file: Option<PathBuf>,
}

/// The identity a train run on this account would use, as installed.
pub(crate) fn identity(sys: &dyn System, cfg: &Config) -> Result<Identity> {
    if let Some(file) = &cfg.github.token_file {
        return Ok(Identity {
            token: token_in(sys, &sys.env().expand(file))?,
            env_file: None,
        });
    }
    let path = env_file(sys);
    if !sys.exists(&path) {
        return Err(other(
            "no bot token for the train: pass --token-file FILE (mode 0600) or set [github] token_file",
        ));
    }
    Ok(Identity {
        token: env_token(sys, &path)?,
        env_file: Some(path),
    })
}

/// The identity an install with `o` gives the train.
fn chosen(sys: &dyn System, cfg: &Config, o: &Opts) -> Result<Identity> {
    let Some(given) = &o.token_file else {
        return identity(sys, cfg);
    };
    let given = sys.env().expand(given);
    if let Some(configured) = &cfg.github.token_file {
        if sys.env().expand(configured) != given {
            return Err(other(
                "[github] token_file already gives the train its GitHub identity and wins over --token-file: change it there",
            ));
        }
        return identity(sys, cfg);
    }
    Ok(Identity {
        token: token_in(sys, &given)?,
        env_file: Some(env_file(sys)),
    })
}

/// The GitHub login `token` signs in as. `gh`'s output and errors are not repeated.
pub(crate) fn login(sys: &dyn System, gh: &Path, token: &str) -> Result<String> {
    let cmd = Cmd::unattended(gh.display().to_string())
        .args(["api", "--hostname", "github.com", "user", "--jq", ".login"])
        .env("GH_TOKEN", token)
        .env("GH_DEBUG", "")
        .env("GH_PROMPT_DISABLED", "1")
        .timeout(PROBE);
    let fail =
        || other("could not read the train token's GitHub login; check the token and the network");
    let out = sys.query(&cmd).map_err(|_| fail())?;
    let name = out.stdout.trim();
    let valid = out.ok()
        && !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_[]".contains(&c));
    if valid { Ok(name.into()) } else { Err(fail()) }
}

/// The repositories this account's timers run: those with a train, but for the ones the
/// coordinator advances itself (one runner per repository).
pub(crate) fn timer_repos(cfg: &Config) -> (Vec<String>, Vec<String>) {
    cfg.train_repos()
        .into_iter()
        .map(String::from)
        .partition(|repo| {
            !cfg.github
                .gate
                .get(repo)
                .is_some_and(|g| g.coordinator_lands)
        })
}

/// Repositories that have a timer instance now, loaded or enabled.
fn instances(sys: &dyn System) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    // The loaded ones must be listable; some systemd versions exit 1 from
    // `list-unit-files` when nothing matches.
    for (list, required) in [
        (&["list-units", "--all"][..], true),
        (&["list-unit-files"][..], false),
    ] {
        let mut args = list.to_vec();
        args.extend([
            "--plain",
            "--no-legend",
            "--no-pager",
            "hgl-ai-train@*.timer",
        ]);
        let listed = sys.query(&user_systemctl(sys, &args).timeout(PROBE));
        let o = match listed {
            Ok(o) if o.ok() || !required => o,
            _ if !required => continue,
            _ => {
                return Err(other(
                    "could not list the train timers (`systemctl --user`)",
                ));
            }
        };
        out.extend(o.stdout.lines().filter_map(|l| {
            let repo = l
                .split_whitespace()
                .next()?
                .strip_prefix("hgl-ai-train@")?
                .strip_suffix(".timer")?;
            hgl_ai_proto::build::check_repo(repo).ok()?;
            Some(repo.to_string())
        }));
    }
    Ok(out)
}

fn linux(sys: &dyn System) -> Result<()> {
    if sys.env().os == Os::Linux {
        Ok(())
    } else {
        Err(other("the landing train timer needs systemd (Linux)"))
    }
}

fn lock(sys: &dyn System) -> Result<Option<service::BridgeInstallGuard>> {
    if sys.dry_run() {
        return Ok(None);
    }
    let dir = unit_dir(sys);
    sys.mkdir(&dir).map_err(io_at(&dir))?;
    service::lock_file(&dir.join(LOCK)).map(Some)
}

/// Write the units and enable one timer for each repository with a train. Every step may
/// be repeated: an install stopped part way is finished by running it again.
pub fn install(sys: &dyn System, o: &Opts) -> Result<()> {
    linux(sys)?;
    let env = sys.env();
    let cfg =
        load_config(sys, env)?.ok_or_else(|| other("no configuration: `client install` first"))?;
    let (repos, coordinated) = timer_repos(&cfg);
    if repos.is_empty() && coordinated.is_empty() {
        return Err(other(
            "no repository has a train: set [github.gate.<repo>] train = true",
        ));
    }
    for repo in &repos {
        hgl_ai_proto::build::check_repo(repo).map_err(|_| other("invalid repository name"))?;
    }
    let tool = |name: &str| {
        sys.which(name)
            .ok_or_else(|| other(format!("`{name}` is not on PATH; the train needs it")))
    };
    let gh = tool("gh")?;
    tool("git")?;

    // One install at a time, from reading the identity to enabling the timers.
    let _lock = lock(sys)?;
    let id = chosen(sys, &cfg, o)?;
    let name = login(sys, &gh, &id.token)?;
    if name.eq_ignore_ascii_case(&cfg.github.owner) {
        return Err(other(
            "the train's token signs in as the repository owner: use the fleet bot's token, or the owner cannot approve what the train pushes",
        ));
    }
    sys.say(&format!("train: GitHub writes as {name}"));
    if !cfg.github.note_authors.is_empty()
        && !cfg
            .github
            .note_authors
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&name))
    {
        sys.say(&format!(
            "warning: {name} is not in [github] note_authors; check that it is the fleet bot"
        ));
    }
    if !cfg.github.landing_via_sudo && cfg.github.merge_token_file.is_none() {
        sys.say(
            "warning: neither [github] landing_via_sudo nor merge_token_file is set; see docs/install-profiles.md, Auto-land",
        );
    }

    let exe = env.service_exe(sys);
    let mut path_var = env.service_path(&exe);
    if let Some(dir) = gh.parent().map(|d| d.display().to_string())
        && !path_var.split(':').any(|p| p == dir)
    {
        path_var = format!("{dir}:{path_var}");
    }
    let service_text = render_service(&exe, &path_var, &env.config_path, id.env_file.as_deref())?;

    // The env file first: the unit that names it must not run without it.
    if o.token_file.is_some()
        && let Some(file) = &id.env_file
    {
        sys.write(
            file,
            format!("GH_TOKEN={}\n", id.token).as_bytes(),
            token::MODE,
        )
        .map_err(io_at(file))?;
        done(
            sys,
            &format!("train: wrote {} (mode 600)", env.contract(file)),
        );
    }
    for (file, text) in [
        (SERVICE_TEMPLATE, service_text),
        (TIMER_TEMPLATE, render_timer()),
    ] {
        let path = unit_dir(sys).join(file);
        sys.write(&path, text.as_bytes(), 0o644)
            .map_err(io_at(&path))?;
    }
    run_ok(sys, &user_systemctl(sys, &["daemon-reload"]))?;
    // A timer left for a repository this account no longer runs.
    for repo in instances(sys)? {
        if !repos.contains(&repo) {
            run_ok(
                sys,
                &user_systemctl(sys, &["disable", "--now", &timer(&repo)]),
            )?;
            done(sys, &format!("train: disabled {}", timer(&repo)));
        }
    }
    for repo in &coordinated {
        sys.say(&format!(
            "train: no timer for {repo}: its coordinator_lands makes the coordinator the runner"
        ));
    }
    for repo in &repos {
        let unit = timer(repo);
        run_ok(sys, &user_systemctl(sys, &["enable", &unit]))?;
        run_ok(sys, &user_systemctl(sys, &["restart", &unit]))?;
        done(sys, &format!("train: {unit} enabled"));
    }
    if let Some(line) = linger_line(linger(sys, o.linger)?) {
        sys.say(&line);
    }
    Ok(())
}

/// Disable every timer and remove the templates. `purge` also removes the env file.
pub fn uninstall(sys: &dyn System, purge: bool) -> Result<()> {
    linux(sys)?;
    let _lock = lock(sys)?;
    if installed(sys) {
        for repo in instances(sys)? {
            run_ok(
                sys,
                &user_systemctl(sys, &["disable", "--now", &timer(&repo)]),
            )?;
        }
        for file in [TIMER_TEMPLATE, SERVICE_TEMPLATE] {
            let path = unit_dir(sys).join(file);
            sys.remove_file(&path).map_err(io_at(&path))?;
        }
        run_ok(sys, &user_systemctl(sys, &["daemon-reload"]))?;
        done(sys, "train: timers removed");
    }
    let file = env_file(sys);
    if purge {
        sys.remove_file(&file).map_err(io_at(&file))?;
    } else if sys.exists(&file) {
        sys.say(&format!(
            "kept {} (--purge removes it)",
            sys.env().contract(&file)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

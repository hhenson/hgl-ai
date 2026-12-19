//! The server side as its own OS user (docs/install.md): the hub, coordinator and console
//! run as a dedicated user from system units or
//! launch daemons, with their configuration, credentials and data in that user's home;
//! the client side (bridge, agent CLIs) stays the owner's.
//!
//! Every step that needs root is shown first and runs through `sudo` only when the
//! person at the terminal confirms it, or is printed for them to run
//! (`--print-root-steps`); nothing runs as root silently.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hgl_ai_config::slack::{APP_TOKEN_FILE, BOT_TOKEN_FILE};

use crate::env::Os;
use crate::service::{self, Service, Spec};
use crate::sys::{Cmd, System, shell_quote};
use crate::{Result, io_at, load_config, other, save_config};

pub(crate) const LANDER_UNIT: &str = "hgl-ai-lander.service";
pub(crate) const LANDER_CONFIG: &str = "/etc/hgl-ai/landing.toml";

fn lander_unit_path() -> String {
    format!("/etc/systemd/system/{LANDER_UNIT}")
}

// The account or landing configuration may already have been removed.
// Teardown follows the installed unit, independently of startup opt-in.
fn lander_installed(sys: &dyn System) -> bool {
    sys.env().os == Os::Linux && sys.exists(Path::new(&lander_unit_path()))
}

/// The lander's system unit for the install profile's `lander_user`: what a system
/// install writes, and what the one-session hub bootstrap installs
/// (`server install --print-lander-unit`, packaging/hub-deploy/bootstrap.sh).
pub fn lander_unit(user: &str) -> String {
    format!(
        "[Unit]\n\
         Description=hgl-ai Land ask service\n\
         After=network-online.target hgl-ai-hub.service\n\
         ConditionPathExists={LANDER_CONFIG}\n\n\
         [Service]\n\
         User={user}\n\
         UMask=0077\n\
         Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
         UnsetEnvironment=HGL_AI_HUB_CREDENTIAL\n\
         ExecStartPre=/usr/local/bin/hgl-ai --config {LANDER_CONFIG} doctor --landing preflight\n\
         ExecStart=/usr/local/bin/hgl-ai --config {LANDER_CONFIG} land serve\n\
         Restart=on-failure\n\
         RestartSec=10\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

// Separate from specs(): the hub account must neither read landing.toml nor
// start the lander on install. Like the helper, use [hub] token_file there.
fn install_lander(root: &mut Root<'_>) -> Result<()> {
    let user = &root.sys.env().install.lander_user;
    if root.sys.env().os != Os::Linux || user.is_empty() {
        return Ok(());
    }
    let unit = lander_unit(user);
    // The root step checks for the restricted config at application time.
    // Link a complete file without replacing even a concurrently added unit.
    let publish = r#"test -f "$1" || exit 0
if test -e "$2" || test -L "$2"; then exit 0; fi
t=$(mktemp "$2.XXXXXX")
trap 'rm -f "$t"' EXIT
printf '%s' "$3" > "$t"
chmod 0644 "$t"
ln -T "$t" "$2""#;
    root.step(
        "install the disabled lander only with landing.toml, keeping any existing unit",
        Cmd::new("sh").args([
            "-ec",
            publish,
            "sh",
            LANDER_CONFIG,
            &lander_unit_path(),
            &unit,
        ]),
    )
}

#[derive(Debug, Clone)]
pub struct SystemOpts {
    pub user: String,
    pub home: PathBuf,
    /// Print the root steps as a script and run none.
    pub print_only: bool,
    /// Host label of the hub host (its client and admin users are named after it).
    pub host: String,
    /// Arguments for the server user's `server install` (listen, port, console, ...).
    pub inner_args: Vec<String>,
    pub listen: String,
    pub port: u16,
    pub coord: bool,
    /// Install the console service: only when the server side has `[console]`.
    pub console: bool,
    /// Install the opt-in Slack Q&A system service.
    pub slack: bool,
    /// `--console-url`, recorded so a later reinstall keeps the console.
    pub console_url: Option<String>,
    pub console_listen: Option<String>,
    pub websocket_path: Option<String>,
    pub websocket_port: Option<u16>,
    /// The OS user this host's client runs as, when not the installer: the client
    /// credential goes to it, never to the installer.
    pub client_user: Option<String>,
    /// Keep the existing GitHub and Slack tokens without asking for them.
    pub keep_token: bool,
    pub wait: Duration,
}

/// Public fields returned by the server-account install step. Its configuration
/// can differ from the client-side record on a reinstall.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct InstalledNetwork {
    pub listen: String,
    pub port: u16,
    pub console_url: Option<String>,
}

/// What an earlier system install left in this client's configuration: a reinstall
/// that omits `--host`, `--listen`, `--port` or `--console-url` keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Previous {
    pub host: Option<String>,
    pub listen: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub home: Option<String>,
    pub console_url: Option<String>,
    pub slack: bool,
    pub client_user: Option<String>,
}

/// Socket probed on a system hub host, with the same address syntax as its NATS client.
pub fn hub_endpoint(hub: &hgl_ai_config::Hub) -> Option<(String, u16)> {
    let addr = hub.url.parse::<async_nats::ServerAddr>().ok()?;
    Some((addr.host().trim_matches(['[', ']']).to_owned(), addr.port()))
}

pub fn previous(sys: &dyn System) -> Previous {
    let installed = || {
        service::system_account(sys, Service::Hub)
            .map(|(user, home)| Previous {
                user: Some(user),
                home: home.map(|p| p.display().to_string()),
                ..Previous::default()
            })
            .unwrap_or_default()
    };
    let Ok(Some(cfg)) = load_config(sys, sys.env()) else {
        return installed();
    };
    let Some(su) = cfg.server_user else {
        return installed();
    };
    let addr = hub_endpoint(&cfg.hub);
    let slack = slack_enabled(sys, &su);
    Previous {
        host: Some(cfg.host),
        listen: addr.as_ref().map(|(h, _)| h.clone()),
        port: addr.map(|(_, p)| p),
        user: Some(su.name),
        home: Some(su.home),
        console_url: su.console_url,
        slack,
        client_user: su.client_user,
    }
}

/// Older client configs do not record Slack, so check the installed service too.
pub(crate) fn slack_enabled(sys: &dyn System, user: &hgl_ai_config::ServerUser) -> bool {
    user.slack
        || service::system_account(sys, Service::Slack).is_some_and(|(name, _)| name == user.name)
}

/// Where the server user keeps things, by its home.
pub struct Layout {
    pub home: PathBuf,
    paths: hgl_ai_config::AccountPaths,
}

impl Layout {
    pub fn new(sys: &dyn System, home: PathBuf) -> Self {
        Self {
            paths: sys.env().install.target_paths.for_home(&home),
            home,
        }
    }
    pub fn config_dir(&self) -> PathBuf {
        self.paths.config_dir(&self.home)
    }
    pub fn config(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }
    pub fn creds(&self) -> PathBuf {
        self.config_dir().join("hub-users")
    }
    pub fn console_cred(&self) -> PathBuf {
        self.creds().join("console.cred")
    }
    pub fn client_cred(&self) -> PathBuf {
        self.config_dir().join("hub.token")
    }
    pub fn github_token(&self) -> PathBuf {
        self.config_dir().join("github.token")
    }
}

/// How root steps run.
struct Root<'a> {
    sys: &'a dyn System,
    print_only: bool,
    script: Vec<String>,
}

impl Root<'_> {
    /// Show `cmd`, then run it with `sudo` once confirmed (or only print it). The line
    /// is quoted for a POSIX shell: the script runs as it reads.
    fn step(&mut self, why: &str, cmd: Cmd) -> Result<()> {
        self.attempt(why, cmd)?.map(drop)
    }

    /// Stop a saved teardown script on failure, just as an interactive
    /// failure stops the caller before the next unit or a purge.
    fn teardown_step(&mut self, why: &str, cmd: Cmd) -> Result<()> {
        if self.print_only {
            self.script.push(format!("# {why}\nsudo {cmd} || exit 1"));
            Ok(())
        } else {
            self.step(why, cmd)
        }
    }

    /// [`Self::step`] for a caller that goes on after a failed command: that failure
    /// is the inner result; the outer error is a step not confirmed.
    fn attempt(&mut self, why: &str, cmd: Cmd) -> Result<Result<crate::Output>> {
        let line = format!("sudo {cmd}");
        if self.print_only {
            self.script.push(format!("# {why}\n{line}"));
            return Ok(Ok(crate::Output::success("")));
        }
        self.sys.say(&format!("root step: {why}\n  {line}"));
        if !self.sys.confirm("Run it?") {
            return Err(other(format!(
                "stopped before `{line}`; nothing after it ran (`--print-root-steps` lists every step)"
            )));
        }
        // On the terminal: sudo may ask for a password (hgl-ai#90).
        let sudo = Cmd::new("sudo")
            .arg(cmd.program.clone())
            .args(cmd.args.iter().cloned())
            .terminal();
        Ok(crate::run_ok(self.sys, &sudo))
    }

    /// Show `from | to`, then run that pipeline with `sh` once confirmed (or only print
    /// it). For a secret that one user reads and another writes: neither end is root,
    /// and it passes between them, never through this process.
    fn pipe(&mut self, why: &str, from: Cmd, to: Cmd) -> Result<()> {
        let line = format!("{from} | {to}");
        if self.print_only {
            self.script.push(format!("# {why}\n{line}"));
            return Ok(());
        }
        self.sys.say(&format!("sudo step: {why}\n  {line}"));
        if !self.sys.confirm("Run it?") {
            return Err(other(format!(
                "stopped before `{line}`; nothing after it ran (`--print-root-steps` lists every step)"
            )));
        }
        crate::run_ok(self.sys, &Cmd::new("sh").args(["-c", &line]).terminal()).map(drop)
    }

    /// Show `sudo to`, then once confirmed ask for a secret here, on this process's
    /// terminal without echo, and run `sudo to` with it on its standard input; an empty
    /// answer keeps the old one and runs nothing. Printed, the script's own shell reads
    /// it ([`SECRET_PROMPT`]) and pipes it. Nothing under `sudo` reads the terminal:
    /// under sudo's own pseudo-terminal it never sees the keys (hgl-ai#90).
    fn secret(&mut self, why: &str, prompt: &str, to: Cmd, keep_if: Option<Cmd>) -> Result<()> {
        let line = format!("sudo {to}");
        if let Some(check) = &keep_if {
            if self.print_only {
                self.script.push(format!("if ! sudo {check}; then"));
            } else if self
                .sys
                .query(
                    &Cmd::new("sudo")
                        .arg("-n")
                        .arg(&check.program)
                        .args(check.args.iter()),
                )
                .is_ok_and(|out| out.ok())
            {
                self.note(&format!("{why}: kept (--keep-token)"));
                return Ok(());
            }
        }
        if self.print_only {
            self.script.push(format!(
                "# {why}; Enter keeps the current one\n{}\n[ -z \"$t\" ] || printf '%s\\n' \"$t\" | {line}",
                SECRET_PROMPT.replace("PROMPT", &shell_quote(prompt))
            ));
            if keep_if.is_some() {
                self.script.push("fi".into());
            }
            return Ok(());
        }
        self.sys.say(&format!(
            "sudo step: {why}\n  {line}  (the answer on its input)"
        ));
        if !self.sys.confirm("Run it?") {
            return Err(other(format!(
                "stopped before `{line}`; nothing after it ran (`--print-root-steps` lists every step)"
            )));
        }
        let answer = self
            .sys
            .read_secret(prompt)
            .map_err(|e| other(format!("reading the answer from the terminal: {e}")))?
            .ok_or_else(|| {
                other("no terminal to read the token on (use a terminal to enter missing tokens or `--keep-token` to keep existing ones)")
            })?;
        let answer = answer.trim();
        if answer.is_empty() {
            self.sys.say("kept the current one");
            return Ok(());
        }
        let sudo = Cmd::new("sudo")
            .arg(to.program.clone())
            .args(to.args.iter().cloned())
            .secret(format!("{answer}\n"));
        crate::run_ok(self.sys, &sudo).map(drop)
    }

    /// Say `text`; printed, a comment, every line of it (the script runs as it reads).
    fn note(&mut self, text: &str) {
        if self.print_only {
            let lines: Vec<String> = text.lines().map(|l| format!("# {l}")).collect();
            self.script.push(lines.join("\n"));
        } else {
            self.sys.say(text);
        }
    }
}

/// `PATH` for the server user: the install-time `PATH` without the owner's home, which
/// the server user cannot enter.
fn server_path(sys: &dyn System) -> String {
    let env = sys.env();
    env.path_var
        .split(':')
        .filter(|p| !p.is_empty() && !Path::new(p).starts_with(&env.home))
        .collect::<Vec<_>>()
        .join(":")
}

/// The program the server user runs: this binary where it can reach it.
fn server_exe(sys: &dyn System) -> (PathBuf, bool) {
    let env = sys.env();
    let exe = env.service_exe(sys);
    if exe.starts_with(&env.home) {
        (PathBuf::from("/usr/local/bin/hgl-ai"), true)
    } else {
        (exe, false)
    }
}

/// `nats-server` for the hub unit: on the server user's `PATH`, else the pinned release
/// the server user's step downloads into its data directory. Chosen here only: the
/// server user's step is told it (`--nats-server`).
fn system_nats(sys: &dyn System) -> Option<PathBuf> {
    sys.which_on(&server_path(sys), "nats-server")
        .filter(|p| !p.starts_with(&sys.env().home))
}

/// The client user's home, from the account database.
fn account(sys: &dyn System, name: &str) -> Result<PathBuf> {
    home_of(sys, name)
        .ok_or_else(|| other(format!("--client-user {name}: no such user (or no home)")))
}

/// A user's home, from the account database (`getent`, `dscl`).
pub(crate) fn home_of(sys: &dyn System, name: &str) -> Option<PathBuf> {
    let out = |c: Cmd| {
        sys.query(&c)
            .ok()
            .filter(|o| o.ok())
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    match sys.env().os {
        Os::Linux => out(Cmd::new("getent").args(["passwd", name]))
            .and_then(|l| l.split(':').nth(5).map(str::to_string)),
        Os::MacOs => out(Cmd::new("dscl").args([
            ".",
            "-read",
            &format!("/Users/{name}"),
            "NFSHomeDirectory",
        ]))
        .and_then(|l| {
            l.strip_prefix("NFSHomeDirectory:")
                .map(|h| h.trim().to_string())
        }),
    }
    .filter(|h| h.starts_with('/'))
    .map(PathBuf::from)
}

/// A `sh -c` program, run as the credential's owner: its directory (`$1`; new
/// directories 0700) and `hub.token` in it, mode 0600, from stdin through a temporary
/// file. Run as that user, a symlink in its home reaches only what it may already
/// write; an empty read keeps the old file.
const CRED_WRITER: &str = "umask 077; d=$1; mkdir -p \"$d\" && chmod 700 \"$d\" || exit 1; \
     t=$(mktemp \"$d/.hub.token.XXXXXX\") || exit 1; \
     if cat >\"$t\" && [ -s \"$t\" ]; then mv -f \"$t\" \"$d/hub.token\"; \
     else rm -f \"$t\"; exit 1; fi";

/// A `sh -c` program, run as the server user: its file `$1`, mode 0600, from stdin
/// through a temporary file beside it; an empty read keeps the old file.
const SECRET_WRITER: &str = "umask 077; f=$1; t=$(mktemp \"$f.XXXXXX\") || exit 1; \
     if cat >\"$t\" && [ -s \"$t\" ]; then mv -f \"$t\" \"$f\"; \
     else rm -f \"$t\"; exit 1; fi";

/// The printed script's prompt, `PROMPT` replaced by its quoted text: the script's own
/// shell, at the owner's terminal, reads the answer into `$t` without echo. Echo comes
/// back on however the read ends. EOF and signals stop the script. Only show the
/// prompt once echo is off.
const SECRET_PROMPT: &str = "t=$(trap 'stty echo </dev/tty 2>/dev/null' EXIT; \
     trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP; \
     stty -echo </dev/tty || exit 1; printf '%s' PROMPT >/dev/tty || exit 1; \
     IFS= read -r t </dev/tty || exit 1; \
     stty echo </dev/tty; echo >/dev/tty; printf '%s' \"$t\") || exit";

/// The coordinator's token prompt.
const TOKEN_PROMPT: &str = "GitHub token for the coordinator (Enter keeps the current one): ";

/// The token the coordinator reads GitHub with.
const TOKEN_SCOPE: &str = "a fine-grained, read-only token (Metadata, Contents, Issues, \
     Pull requests, Checks, Actions, Commit statuses: read) for the repositories";

fn sudo_as(
    user: &str,
    layout: &Layout,
    path: &str,
    exe: &Path,
    extra_env: &[(&str, String)],
) -> Cmd {
    let mut c = Cmd::new("-u")
        .arg(user.to_string())
        .args(["env", "-i"])
        .arg(format!("HOME={}", layout.home.display()))
        .arg(format!("PATH={path}"))
        .arg(format!("HGL_AI_CONFIG={}", layout.config().display()));
    for (key, value) in layout.paths.overrides() {
        c = c.arg(format!("{key}={}", value.display()));
    }
    for (k, v) in extra_env {
        c = c.arg(format!("{k}={v}"));
    }
    c.arg(exe.display().to_string())
}

/// The services' specs as the server user runs them.
fn specs(sys: &dyn System, o: &SystemOpts, console: bool) -> Vec<Spec> {
    let layout = Layout::new(sys, o.home.clone());
    let (exe, _) = server_exe(sys);
    let path = server_path(sys);
    let os = sys.env().os;
    let mut hub_args = vec!["server".into(), "run".into()];
    if let Some(nats) = system_nats(sys) {
        hub_args.extend(["--nats-server".into(), nats.display().to_string()]);
    }
    let mut out = vec![
        Spec {
            service: Service::Hub,
            program: exe.clone(),
            args: hub_args,
            env: vec![(
                "HGL_AI_CONFIG".into(),
                layout.config().display().to_string(),
            )],
            log: service::system_log_path(os, Service::Hub),
        }
        .with_credential(Some(&layout.creds().join(format!("{}-admin.cred", o.host)))),
    ];
    let host = &o.host;
    let svc = |s: Service, args: &[&str], cred: PathBuf| Spec {
        service: s,
        program: exe.clone(),
        args: args.iter().map(|a| a.to_string()).collect(),
        env: vec![
            ("PATH".into(), path.clone()),
            (
                "HGL_AI_CONFIG".into(),
                layout.config().display().to_string(),
            ),
            (
                hgl_ai_config::CREDENTIAL_ENV.into(),
                cred.display().to_string(),
            ),
        ],
        log: service::system_log_path(os, s),
    };
    out.push(svc(
        Service::Scheduler,
        &["scheduler", "run"],
        layout
            .creds()
            .join(format!("{}.cred", crate::server::SCHEDULER_USER)),
    ));
    if o.coord {
        out.push(svc(
            Service::Coord,
            &["gh", "coord", "run"],
            layout.creds().join(format!("{host}-coord.cred")),
        ));
    }
    if console {
        out.push(svc(
            Service::Console,
            &["console", "run"],
            layout.console_cred(),
        ));
    }
    if o.slack {
        out.push(svc(
            Service::Slack,
            &["slack", "run"],
            layout
                .creds()
                .join(format!("{}.cred", crate::server::SLACK_USER)),
        ));
    }
    for spec in &mut out {
        spec.env.extend(
            layout
                .paths
                .overrides()
                .map(|(key, path)| (key.into(), path.display().to_string())),
        );
    }
    out
}

/// How long the printed steps wait for the restarted hub before provisioning.
const PRINTED_HUB_WAIT_SECS: u64 = 60;

/// The printed step that waits for the hub: `server` is the binary as the server user, so
/// the wait dials what `init` dials, also where a reinstall kept another endpoint than the
/// caller's record. Bounded, and it stops the script when the hub never answers
/// (hgl-ai#1507).
pub fn hub_wait_step(server: Cmd) -> String {
    let wait = server.args(["server", "wait", "--timeout"]);
    let wait = wait.arg(PRINTED_HUB_WAIT_SECS.to_string());
    format!("sudo {wait} || exit 1")
}

/// Whether `host:port` answers within `wait`, one deadline over name resolution, every
/// connection attempt and the pauses between them.
pub async fn hub_answers(host: &str, port: u16, wait: Duration) -> bool {
    answers_within(
        wait,
        || async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) },
        |addr| async move { tokio::net::TcpStream::connect(addr).await.map(drop) },
    )
    .await
}

async fn answers_within<R, C>(
    wait: Duration,
    resolve: impl Fn() -> R,
    connect: impl Fn(SocketAddr) -> C,
) -> bool
where
    R: Future<Output = std::io::Result<Vec<SocketAddr>>>,
    C: Future<Output = std::io::Result<()>>,
{
    let attempts = async {
        loop {
            for addr in resolve().await.unwrap_or_default() {
                // One silent address must not use up the others' time.
                let attempt = tokio::time::timeout(Duration::from_secs(1), connect(addr));
                if matches!(attempt.await, Ok(Ok(()))) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::time::timeout(wait, attempts).await.is_ok()
}

fn wait_port(sys: &dyn System, host: &str, port: u16, wait: Duration) -> bool {
    let start = Instant::now();
    loop {
        if sys.port_open(host, port) {
            return true;
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn macos_server_account(root: &mut Root<'_>, user: &str, home: &str, exists: bool) -> Result<()> {
    let adopt = exists
        && service::system_account(root.sys, Service::Hub)
            .is_some_and(|(name, path)| name == user && path.as_deref() == Some(Path::new(home)));
    let script = concat!(
        "set -eu\nPATH=/usr/bin:/bin:/usr/sbin:/sbin\n",
        "fail() { echo \"hgl-ai: $*\" >&2; exit 1; }\n",
        include_str!("macos-account.sh"),
        r#"
user=$1 home=$2 allow_adoption=$3
check_home_parent "$home"
if id -u "$user" >/dev/null 2>&1; then
    uid=$(id -u "$user")
    [ "$uid" != 0 ] || fail "server account has UID 0"
    groups=$(id -Gn "$user")
    case " $groups " in *" admin "*) fail "$user is an admin";; esac
    registered=$(dscl . -read "/Users/$user" NFSHomeDirectory)
    if [ "$registered" != "NFSHomeDirectory: $home" ]; then
        [ "$allow_adoption" = yes ] && [ "$registered" = "NFSHomeDirectory: /var/empty" ] ||
            fail "registered server home differs from $home"
        dscl . -create "/Users/$user" NFSHomeDirectory "$home"
    fi
else
    [ ! -e "$home" ] && [ ! -L "$home" ] || fail "home already exists for new account"
    users=$(dscl . -list /Users UniqueID)
    uid=$(free_role_uid "$users") || fail "no free UID in 450-499 for role account $user"
    sysadminctl -addUser "$user" -roleAccount -UID "$uid" -home "$home" -shell /usr/bin/false
    [ "$(id -u "$user")" = "$uid" ] || fail "could not create $user"
    dscl . -create "/Users/$user" NFSHomeDirectory "$home"
    dscl . -create "/Users/$user" IsHidden 1
fi
[ "$(dscl . -read "/Users/$user" NFSHomeDirectory)" = "NFSHomeDirectory: $home" ] ||
    fail "could not register home for $user"
if [ -e "$home" ] || [ -L "$home" ]; then
    [ -d "$home" ] && [ ! -L "$home" ] && [ "$(stat -f %u "$home")" = "$uid" ] ||
        fail "unexpected home owner or type for $user"
fi
"#
    );
    root.step(
        &format!("verify or create the server account {user} and register its home"),
        Cmd::new("/bin/sh").args([
            "-c",
            script,
            "sh",
            user,
            home,
            if adopt { "yes" } else { "no" },
        ]),
    )
}

/// Install the server side as `o.user`. Returns the script when printing only.
pub fn install(sys: &dyn System, o: &SystemOpts) -> Result<Option<String>> {
    if o.slack && !o.console {
        return Err(other("--slack requires the owner console"));
    }
    let env = sys.env();
    let os = env.os;
    let layout = Layout::new(sys, o.home.clone());
    let user = o.user.as_str();
    if !hgl_ai_config::install::account_name(user)
        || user == "root"
        || !hgl_ai_config::install::account_home(&layout.home)
    {
        return Err(other(
            "use a dedicated server account and an absolute server home",
        ));
    }
    let _lock = if os == Os::MacOs && !o.print_only {
        Some(
            sys.macos_client_install_lock()
                .map_err(|e| other(format!("cannot lock macOS service installation: {e}")))?,
        )
    } else {
        None
    };
    let labels = if os == Os::MacOs {
        [
            Service::Hub,
            Service::Coord,
            Service::Console,
            Service::Slack,
            Service::Scheduler,
        ]
        .into_iter()
        .map(|s| Ok((s, service::checked_launchd_label(sys, s, true)?)))
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?
    } else {
        Default::default()
    };
    let owner = sys
        .query(&Cmd::new("id").arg("-un"))
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    if owner.is_empty() {
        return Err(other("`id -un` failed"));
    }
    if owner == user {
        return Err(other(format!(
            "run this as yourself, not as {user}: the client side stays yours"
        )));
    }
    let client_user = o.client_user.as_deref().filter(|c| *c != owner);
    if client_user == Some(user) {
        return Err(other(format!(
            "--client-user {user} is the server user: the client side runs as another user"
        )));
    }
    let client = client_user
        .map(|c| account(sys, c).map(|h| (c, h)))
        .transpose()?;
    let mut root = Root {
        sys,
        print_only: o.print_only,
        script: Vec::new(),
    };
    let exists = sys
        .query(&Cmd::new("id").args(["-u", user]))
        .is_ok_and(|r| r.ok());
    let home = layout.home.display().to_string();
    if os == Os::MacOs {
        macos_server_account(&mut root, user, &home, exists)?;
    } else if !exists {
        let cmd = Cmd::new("useradd").args([
            "--system",
            "--user-group",
            "--home-dir",
            &home,
            "--shell",
            "/usr/sbin/nologin",
            user,
        ]);
        root.step(&format!("create the server user {user}"), cmd)?;
    }
    let owner_of = match os {
        Os::Linux => format!("{user}:{user}"),
        Os::MacOs => user.to_string(),
    };
    root.step(
        &format!("its home {home}, mode 0700"),
        Cmd::new("install").args(["-d", "-o", user, "-m", "0700", &home]),
    )?;
    if os == Os::Linux {
        root.step(
            "its group owns its home",
            Cmd::new("chown").args([&owner_of, &home]),
        )?;
    }
    let (exe, copy) = server_exe(sys);
    if copy {
        let mine = env.service_exe(sys).display().to_string();
        root.step(
            "hgl-ai where the server user can run it (yours is under your home)",
            Cmd::new("install").args(["-m", "0755", &mine, &exe.display().to_string()]),
        )?;
    }
    let path = server_path(sys);
    let token_file = layout.github_token().display().to_string();
    let mut inner = sudo_as(user, &layout, &path, &exe, &[]).args([
        "server",
        "install",
        "--same-user",
        "--no-services",
        "--no-brew",
        "--units",
        "system",
        "--github-token-file",
        &token_file,
    ]);
    if let Some(nats) = system_nats(sys) {
        inner = inner.arg("--nats-server").arg(nats.display().to_string());
    }
    inner = inner.args(["--host", &o.host]);
    inner = inner.args(o.inner_args.iter().cloned());
    if !o.print_only {
        inner = inner.arg("--report-network");
    }
    if let Some(listen) = &o.console_listen {
        inner = inner.args(["--console-listen", listen]);
    }
    if let Some(route) = &o.websocket_path {
        inner = inner.args(["--websocket-path", route]);
    }
    if let Some(port) = o.websocket_port {
        inner = inner.arg("--websocket-port").arg(port.to_string());
    }
    // This install's handoff id: user changes wait from the server step until this
    // install's own last step, `server user apply --handoff`, ends it (hgl-ai#1624).
    let handoff = crate::token::generate()?[..16].to_string();
    inner = inner.args(["--handoff", &handoff]);
    // `sudo -u USER env ... hgl-ai server install ...`: written as `sudo` + those words.
    let why = format!("the server side's configuration, credentials and nats.conf, as {user}");
    let installed = if o.print_only {
        // A refused or failed server step stops the script before any unit is published.
        root.script.push(format!("# {why}\nsudo {inner} || exit 1"));
        crate::Output::success("")
    } else {
        root.attempt(&why, inner)??
    };
    if o.print_only && o.console {
        // A reinstall can have private settings only the server account can read.
        if !exists && let Some(url) = &o.console_url {
            let mut console = hgl_ai_config::Console {
                url: url.clone(),
                ..Default::default()
            };
            if let Some(listen) = &o.console_listen {
                console.listen.clone_from(listen);
            }
            if let Some(path) = &o.websocket_path {
                console.websocket_path.clone_from(path);
            }
            console.validate().map_err(other)?;
            root.note(&crate::server::proxy_steps(
                &console,
                o.websocket_port
                    .unwrap_or(hgl_ai_config::network::DEFAULTS.server.websocket_port),
            )?);
        } else {
            root.note("The server-account step above prints the proxy commands from its effective console configuration.");
        }
    }
    let network = if o.print_only {
        InstalledNetwork {
            listen: o.listen.clone(),
            port: o.port,
            console_url: o.console_url.clone().filter(|_| o.console),
        }
    } else {
        // The child emits its public network record last, after ordinary install messages.
        let output = installed.stdout.trim_end();
        let (messages, record) = output.rsplit_once('\n').unwrap_or(("", output));
        let network: InstalledNetwork = serde_json::from_str(record)
            .map_err(|_| other("server install did not report its resolved network settings"))?;
        if !messages.is_empty() {
            sys.say(messages);
        }
        network
    };
    let hub_url = crate::server::local_url(&network.listen, network.port);

    // Units: staged under the owner's data directory, installed by root.
    let owner_cfg = load_config(sys, env)?;
    let stage = owner_cfg
        .as_ref()
        .map_or_else(
            || env.account_paths.data_dir(&env.home),
            |cfg| env.expand(&cfg.paths.data_dir),
        )
        .join("system-units");
    let unit_group = match os {
        Os::Linux => user.to_string(),
        Os::MacOs => "staff".into(),
    };
    if os == Os::MacOs {
        // launchd opens the logs as root: in a directory only root writes (hgl-ai#63).
        root.step(
            &format!("the services' logs, {}, root's", service::DAEMON_LOG_DIR),
            Cmd::new("install").args([
                "-d",
                "-o",
                "root",
                "-g",
                "wheel",
                "-m",
                "0755",
                service::DAEMON_LOG_DIR,
            ]),
        )?;
    }
    let mut names = Vec::new();
    for spec in specs(sys, o, network.console_url.is_some()) {
        let (text, name) = match os {
            Os::Linux => (
                service::render_systemd_system(&spec, user, &unit_group, &layout.home),
                spec.service.unit(),
            ),
            Os::MacOs => {
                let label = &labels[&spec.service];
                (
                    service::render_launchd_daemon_as(&spec, label, user, &layout.home),
                    format!("{label}.plist"),
                )
            }
        };
        let staged = stage.join(&name);
        sys.write(&staged, text.as_bytes(), 0o644)
            .map_err(io_at(&staged))?;
        let dest = match os {
            Os::Linux => service::system_unit_path(sys, spec.service),
            Os::MacOs => service::daemon_path(&labels[&spec.service]),
        };
        // The staging directory may be shared. Root publishes the rendered bytes,
        // including when a printed script runs later, without reopening the staged file.
        let publish = r#"t=$(mktemp "$1.XXXXXX")
trap 'rm -f "$t"' EXIT
printf '%s' "$2" > "$t"
chmod 0644 "$t"
mv -f "$t" "$1""#;
        root.step(
            &format!("the {} service", spec.service.short()),
            Cmd::new("sh").args(["-ec", publish, "sh", &dest.display().to_string(), &text]),
        )?;
        names.push(spec.service);
    }
    install_lander(&mut root)?;
    let start = |root: &mut Root, s: Service| -> Result<()> {
        match os {
            Os::Linux => {
                root.step(
                    &format!("enable and start {}", s.unit()),
                    Cmd::new("systemctl").args(["enable", &s.unit()]),
                )?;
                root.step(
                    &format!("start {}", s.unit()),
                    Cmd::new("systemctl").args(["restart", &s.unit()]),
                )
            }
            Os::MacOs => {
                let label = &labels[&s];
                let plist = service::daemon_path(label);
                let target = format!("system/{label}");
                if o.print_only {
                    // The saved plan may be reapplied after the service is loaded.
                    root.script.push(format!(
                        "if loaded {target}; then sudo launchctl bootout {target}; fi"
                    ));
                } else if matches!(
                    service::system_state(sys, s),
                    service::State::Running | service::State::Stopped
                ) {
                    root.step(
                        &format!("unload {label} to load its new plist"),
                        Cmd::new("launchctl").args(["bootout", &target]),
                    )?;
                }
                root.step(
                    &format!("load {label}"),
                    Cmd::new("launchctl").args([
                        "bootstrap",
                        "system",
                        &plist.display().to_string(),
                    ]),
                )?;
                root.step(
                    &format!("start {label}"),
                    Cmd::new("launchctl").args(["kickstart", "-k", &target]),
                )
            }
        }
    };
    if os == Os::Linux {
        root.step(
            "systemd rereads its units",
            Cmd::new("systemctl").arg("daemon-reload"),
        )?;
    }
    start(&mut root, Service::Hub)?;
    let host = crate::server::connect_host(&network.listen);
    if o.print_only {
        root.note("wait until the hub answers at the server side's configured address");
        let server = sudo_as(user, &layout, &path, &exe, &[]);
        root.script.push(hub_wait_step(server));
    } else if !wait_port(sys, &host, network.port, o.wait) {
        return Err(other(format!(
            "the hub did not answer on {host}:{} within {} s; see {}",
            network.port,
            o.wait.as_secs(),
            service::system_log_hint(os, Service::Hub)
        )));
    }
    let admin = layout.creds().join(format!("{}-admin.cred", o.host));
    let init = sudo_as(
        user,
        &layout,
        &path,
        &exe,
        &[(hgl_ai_config::CREDENTIAL_ENV, admin.display().to_string())],
    )
    .arg("init");
    let why = format!("provision the streams and buckets as {user}'s admin hub user");
    if o.print_only {
        // A failed provisioning stops the script before the handoff ends.
        root.script.push(format!("# {why}\nsudo {init} || exit 1"));
    } else {
        root.step(
            &why,
            Cmd::new(init.program.clone()).args(init.args.iter().cloned()),
        )?;
    }
    // The server step left the registry marked `installing`, so user changes have waited
    // since it ended: under the lock, the hub confirms serving the registry, pending
    // removals finish, and the mark goes (hgl-ai#1624).
    let apply = sudo_as(user, &layout, &path, &exe, &[]).args([
        "server",
        "user",
        "apply",
        "--handoff",
        &handoff,
    ]);
    let why = format!("the hub serves the hub-user registry, under its lock, as {user}");
    if o.print_only {
        // As the wait above: the script stops here, before the other services, when the
        // lock times out or the hub does not take the file.
        root.script.push(format!("# {why}\nsudo {apply} || exit 1"));
    } else {
        root.step(
            &why,
            Cmd::new(apply.program.clone()).args(apply.args.iter().cloned()),
        )?;
    }
    if o.coord && o.keep_token {
        root.note("the coordinator's GitHub token: kept (--keep-token)");
    } else if o.coord {
        root.secret(
            &format!(
                "the coordinator's GitHub token, {TOKEN_SCOPE}: read without echo, \
                 written as {user} (mode 0600)"
            ),
            TOKEN_PROMPT,
            Cmd::new("-u").args([
                user,
                "sh",
                "-c",
                SECRET_WRITER,
                "sh",
                &layout.github_token().display().to_string(),
            ]),
            None,
        )?;
    }
    if o.slack {
        let dir = layout.config();
        let dir = dir.parent().expect("server configuration directory");
        for (kind, file) in [("bot", BOT_TOKEN_FILE), ("app-level", APP_TOKEN_FILE)] {
            let file = dir.join(file).display().to_string();
            root.secret(
                &format!("the Slack {kind} token, written as {user} (mode 0600)"),
                &format!("Slack {kind} token (Enter keeps the current one): "),
                Cmd::new("-u").args([user, "sh", "-c", SECRET_WRITER, "sh", &file]),
                o.keep_token
                    .then(|| Cmd::new("-u").args([user, "test", "-f", &file])),
            )?;
        }
    }
    for s in names.iter().copied().filter(|s| *s != Service::Hub) {
        start(&mut root, s)?;
    }
    // This host's seat credential goes to the user its client runs as: the installer,
    // or `--client-user`. The server user reads it and that user writes it: root never
    // reads a file the server user controls, nor writes where another user can plant a
    // symlink.
    let reader = sudo_as(user, &layout, &path, Path::new("sh"), &[]).args([
        "-ec",
        r#"p=$("$1" config path client-token); exec cat -- "$p""#,
        "sh",
        &exe.display().to_string(),
    ]);
    let read = Cmd::new("sudo").arg(reader.program).args(reader.args);
    let writer =
        |dir: &Path| Cmd::new("sh").args(["-c", CRED_WRITER, "sh", &dir.display().to_string()]);
    let owner_token = owner_cfg.as_ref().map_or_else(
        || env.client_token_path(),
        |cfg| env.expand(&cfg.hub.token_file),
    );
    let (to, shown) = match &client {
        Some((name, home)) => {
            let target = Layout::new(sys, home.clone());
            let w = writer(&target.config_dir());
            root.pipe(
                &format!("this host's client credential, for {name}: read as {user}, written as {name} (mode 0600)"),
                read,
                Cmd::new("sudo").args(["-u", name]).arg(w.program).args(w.args),
            )?;
            (
                name.to_string(),
                shell_quote(&target.client_cred().display().to_string()),
            )
        }
        None => {
            let write = if owner_token == env.client_token_path() {
                writer(&env.config_dir())
            } else {
                // A configured parent can hold unrelated files. Keep its permissions.
                let save = format!(r#"umask 077; mkdir -p "$(dirname "$1")"; {SECRET_WRITER}"#);
                Cmd::new("sh").args(["-ec", &save, "sh", &owner_token.display().to_string()])
            };
            root.pipe(
                &format!("this host's client credential, for you: read as {user}, written by you (mode 0600)"),
                read,
                write,
            )?;
            let token = env.contract(&owner_token);
            let shown = match token.strip_prefix("~/") {
                Some(relative) => format!("~/{}", shell_quote(relative)),
                None => shell_quote(&token),
            };
            (owner.clone(), shown)
        }
    };
    let mut next = format!(
        "hgl-ai client install --hub {} --token-file {} --host {}",
        shell_quote(&hub_url),
        shown,
        o.host
    );
    let who = if os == Os::MacOs {
        // The owner manages the system jobs. With --client-user the role
        // already has its private hub.token and opens it in its own step.
        let token = client.as_ref().map_or_else(
            || owner_token.clone(),
            |(_, h)| Layout::new(sys, h.clone()).client_cred(),
        );
        let mut cmd = Cmd::new("hgl-ai")
            .args(["client", "install", "--hub"])
            .arg(&hub_url)
            .arg("--token-file")
            .arg(token.display().to_string())
            .args(["--host", &o.host, "--no-builder", "--print-root-steps"]);
        if let Some((name, _)) = &client {
            cmd = cmd.args(["--client-user", name]);
        }
        next = cmd.to_string();
        "as yourself".to_string()
    } else if let Some((_, home)) = &client {
        let paths = env.install.target_paths.for_home(home);
        let vars = paths
            .overrides()
            .map(|(key, path)| format!("{key}={}", shell_quote(&path.display().to_string())))
            .collect::<Vec<_>>();
        if !vars.is_empty() {
            next = format!("{} {next}", vars.join(" "));
        }
        format!("as {to}")
    } else {
        "as yourself".to_string()
    };
    if o.print_only {
        root.note(&format!("next, {who}: {next}"));
        let steps = root.script.join("\n");
        if os == Os::MacOs {
            // This binary: the shared copy may not exist before these steps make it.
            let lock = crate::client::macos::locked(&env.service_exe(sys).display().to_string());
            let launchd = include_str!("macos-launchd.sh");
            let mut check = String::new();
            for (service, label) in labels {
                crate::client::macos::verify_namespace(&mut check, sys, service, &label);
            }
            return Ok(Some(format!(
                "#!/bin/sh\n{lock}\nPATH=/usr/bin:/bin:/usr/sbin:/sbin\nexport PATH\nfail() {{ echo \"hgl-ai: $*\" >&2; exit 1; }}\n{launchd}\n{check}{steps}\nHGL_CLIENT_INSTALL"
            )));
        }
        return Ok(Some(steps));
    }
    // The client's configuration names the server user, for `server status` and `doctor`.
    let mut cfg = owner_cfg.unwrap_or_else(|| env.new_config(o.host.clone()));
    cfg.server_user = Some(hgl_ai_config::ServerUser {
        name: user.to_string(),
        home: home.clone(),
        console_url: network.console_url,
        slack: o.slack,
        client_user: client_user.map(str::to_string),
    });
    cfg.hub.url = hub_url;
    save_config(sys, env, &cfg)?;
    sys.say("");
    sys.say(&format!("Next, on this host, {who}:"));
    sys.say(&format!("  {next}"));
    Ok(None)
}

/// What to do about a unit from before hgl-ai#63, whose log root opens in the server
/// user's home (docs/install.md, Upgrading).
pub const LOG_UPGRADE: &str = "rerun `hgl-ai server install`: its root steps reinstall the units";

/// The server side's services, read without privilege; `true` when all run and the
/// port answers.
pub fn status(
    sys: &dyn System,
    su: &hgl_ai_config::ServerUser,
    listen_port: Option<(String, u16)>,
) -> bool {
    let mut up = true;
    for s in [
        Service::Hub,
        Service::Scheduler,
        Service::Coord,
        Service::Console,
        Service::Slack,
    ] {
        let st = service::system_state(sys, s);
        let text = match st {
            service::State::Running => "running",
            service::State::Stopped => "stopped",
            service::State::Unloaded => "installed, not loaded",
            service::State::NotInstalled => "not installed",
        };
        up &= st == service::State::Running
            || (s != Service::Hub && st == service::State::NotInstalled);
        if st == service::State::NotInstalled {
            sys.say(&format!("{} (system, as {}): {text}", s.short(), su.name));
        } else {
            sys.say(&format!(
                "{} (system, as {}): {text}; logs: {}",
                s.short(),
                su.name,
                service::system_log_hint(sys.env().os, s)
            ));
        }
        if let Some(why) = service::system_log_unsafe(sys, s) {
            sys.say(&format!(
                "  {why}: root opens this log in the server user's home (hgl-ai#63); {LOG_UPGRADE}"
            ));
        }
    }
    if let Some((host, port)) = listen_port {
        let open = sys.port_open(&host, port);
        sys.say(&format!(
            "port {host}:{port}: {}",
            if open { "answering" } else { "not answering" }
        ));
        up &= open;
    }
    up
}

/// Start or stop (`verb`) the server side's services: root steps, each confirmed.
/// On macOS `stop` unloads each daemon, so `start` loads an installed one first.
pub fn control(sys: &dyn System, verb: &str, print_only: bool) -> Result<Option<String>> {
    let mut root = Root {
        sys,
        print_only,
        script: Vec::new(),
    };
    let mut svcs = vec![
        Service::Hub,
        Service::Scheduler,
        Service::Coord,
        Service::Console,
        Service::Slack,
    ];
    if verb == "stop" {
        if lander_installed(sys) {
            root.teardown_step(
                "stop the lander before the hub",
                Cmd::new("systemctl").args(["stop", LANDER_UNIT]),
            )?;
        }
        svcs.reverse();
    }
    for s in svcs {
        if sys.env().os == Os::MacOs {
            service::checked_launchd_label(sys, s, true)?;
        }
        let state = service::system_state(sys, s);
        if state == service::State::NotInstalled
            || (state == service::State::Unloaded && verb == "stop")
        {
            continue;
        }
        let cmd = match sys.env().os {
            Os::Linux => Cmd::new("systemctl").args([verb, &s.unit()]),
            Os::MacOs if verb == "stop" => Cmd::new("launchctl").args([
                "bootout",
                &format!("system/{}", service::daemon_label(sys, s)),
            ]),
            Os::MacOs => {
                if state == service::State::Unloaded {
                    let plist = service::system_unit_path(sys, s);
                    root.step(
                        &format!("load {}", s.short()),
                        Cmd::new("launchctl").args([
                            "bootstrap",
                            "system",
                            &plist.display().to_string(),
                        ]),
                    )?;
                }
                Cmd::new("launchctl").args([
                    "kickstart",
                    &format!("system/{}", service::daemon_label(sys, s)),
                ])
            }
        };
        root.step(&format!("{verb} {}", s.short()), cmd)?;
    }
    Ok(print_only.then(|| root.script.join("\n")))
}

/// Whether launchd has the daemon's job.
fn daemon_loaded(sys: &dyn System, s: Service) -> bool {
    matches!(
        service::system_state(sys, s),
        service::State::Running | service::State::Stopped
    )
}

/// How often, and how far apart, a booted out job is looked for until launchd has
/// released it (as `client/macos-install.sh` waits).
const RELEASE_LOOKS: u32 = 50;
const RELEASE_PAUSE: Duration = Duration::from_millis(100);

fn remove_systemd_unit(root: &mut Root<'_>, unit: &str, path: &str) -> Result<()> {
    root.teardown_step(
        &format!("stop {unit}"),
        Cmd::new("systemctl").args(["disable", "--now", unit]),
    )?;
    root.teardown_step(&format!("remove {path}"), Cmd::new("rm").args(["-f", path]))
}

/// Remove the server side's services; with `purge`, its user and home too. On macOS
/// only a loaded daemon is booted out, and every installed plist is removed even if
/// that fails; a daemon loaded after that is an error, and nothing is purged.
pub fn uninstall(
    sys: &dyn System,
    su: &hgl_ai_config::ServerUser,
    purge: bool,
    print_only: bool,
) -> Result<Option<String>> {
    let os = sys.env().os;
    let mut root = Root {
        sys,
        print_only,
        script: Vec::new(),
    };
    let services = [
        Service::Slack,
        Service::Console,
        Service::Coord,
        Service::Scheduler,
        Service::Hub,
    ];
    let mut failed = Vec::new();
    if lander_installed(sys) {
        remove_systemd_unit(&mut root, LANDER_UNIT, &lander_unit_path())?;
    }
    for s in services {
        if os == Os::MacOs {
            service::checked_launchd_label(sys, s, true)?;
        }
        let path = service::system_unit_path(sys, s).display().to_string();
        match os {
            Os::Linux => {
                if s == Service::Slack && !sys.exists(Path::new(&path)) {
                    continue;
                }
                remove_systemd_unit(&mut root, &s.unit(), &path)?;
            }
            Os::MacOs => {
                let state = service::system_state(sys, s);
                if state == service::State::NotInstalled {
                    continue;
                }
                // `bootout` fails for a job launchd has not loaded.
                let bootout = (state != service::State::Unloaded)
                    .then(|| {
                        root.attempt(
                            &format!("stop {}", service::daemon_label(sys, s)),
                            Cmd::new("launchctl").args([
                                "bootout",
                                &format!("system/{}", service::daemon_label(sys, s)),
                            ]),
                        )
                    })
                    .transpose()?;
                // `bootout` can return before launchd releases the job.
                if !print_only && matches!(bootout, Some(Ok(_))) {
                    for _ in 0..RELEASE_LOOKS {
                        if !daemon_loaded(sys, s) {
                            break;
                        }
                        sys.sleep(RELEASE_PAUSE);
                    }
                }
                root.step(
                    &format!("remove {path}"),
                    Cmd::new("rm").args(["-f", &path]),
                )?;
                if let Some(Err(e)) = bootout {
                    failed.push((s, e));
                }
            }
        }
    }
    // Ask about every daemon once the plists are gone and before anything is purged:
    // another process can load one again, even one this run booted out. A failed
    // `bootout` of a job gone by now is no failure.
    if os == Os::MacOs && !print_only {
        let still: Vec<String> = services
            .into_iter()
            .filter(|s| daemon_loaded(sys, *s))
            .map(|s| match failed.iter().find(|(f, _)| *f == s) {
                Some((_, e)) => format!("{}: {e}", service::daemon_label(sys, s)),
                None => format!("{}: loaded", service::daemon_label(sys, s)),
            })
            .collect();
        if !still.is_empty() {
            return Err(other(format!(
                "still loaded after the plists were removed (nothing purged; run `hgl-ai server uninstall` again):\n  {}",
                still.join("\n  ")
            )));
        }
    }
    if os == Os::Linux {
        root.step(
            "systemd rereads its units",
            Cmd::new("systemctl").arg("daemon-reload"),
        )?;
    }
    if purge {
        root.step(
            &format!("remove {} and its JetStream store", su.home),
            Cmd::new("rm").args(["-rf", &su.home]),
        )?;
        let cmd = match os {
            Os::Linux => Cmd::new("userdel").arg(su.name.clone()),
            Os::MacOs => Cmd::new("sysadminctl").args(["-deleteUser", &su.name]),
        };
        root.step(&format!("remove the user {}", su.name), cmd)?;
    } else {
        root.note(&format!(
            "kept {} (--purge removes it and the user)",
            su.home
        ));
    }
    Ok(print_only.then(|| root.script.join("\n")))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::rc::Rc;

    use super::*;
    use crate::Output;
    use crate::sys::fake::Fake;

    mod lander;

    fn fake(d: &Path, os: Os, user_exists: bool) -> Fake {
        let f = Fake::new(d, os);
        f.tool("nats-server");
        f.on(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                ("sudo", args) if args.contains(&"--report-network") => Output::success(
                    "proxy instructions from the server account\n{\"listen\":\"192.0.2.11\",\"port\":5129,\"console_url\":\"https://console.example.com:9443\"}\n"
                ),
                ("id", ["-un"]) => Output::success("owner\n"),
                ("id", ["-gn"]) => Output::success("owner\n"),
                ("id", ["-gn", "agents"]) => Output::success("agents\n"),
                ("getent", ["passwd", "agents"]) => {
                    Output::success("agents:x:1001:1001::/home/agents:/bin/bash\n")
                }
                ("dscl", [".", "-read", "/Users/agents", "NFSHomeDirectory"]) => {
                    Output::success("NFSHomeDirectory: /Users/agents\n")
                }
                ("getent", _) | ("dscl", _) => Output::failure(2, ""),
                ("id", ["-u", _]) if user_exists => Output::success("990\n"),
                ("id", ["-u", _]) => Output::failure(1, "no such user"),
                _ => Output::success(""),
            }
        });
        // Enter at the token prompt: keep the current one.
        f.secrets.borrow_mut().push_back(String::new());
        f
    }

    #[test]
    fn lander_unit_is_conditional_separate_and_never_started_by_install() {
        let d = tempfile::tempdir().unwrap();
        let mut f = fake(d.path(), Os::Linux, true);
        f.env.install.lander_user = "fixture-landing".into();
        let script = install(&f, &opts(true)).unwrap().unwrap();
        for expected in [
            "test -f \"$1\" || exit 0",
            "test -e \"$2\" || test -L \"$2\"",
            "ln -T \"$t\" \"$2\"",
            "/etc/systemd/system/hgl-ai-lander.service",
            "User=fixture-landing\nUMask=0077",
            "UnsetEnvironment=HGL_AI_HUB_CREDENTIAL",
            "ExecStartPre=/usr/local/bin/hgl-ai --config /etc/hgl-ai/landing.toml doctor --landing preflight",
            "ExecStart=/usr/local/bin/hgl-ai --config /etc/hgl-ai/landing.toml land serve\nRestart=on-failure",
        ] {
            assert!(script.contains(expected), "{expected}");
        }
        assert!(
            !script
                .lines()
                .any(|l| l.contains("systemctl") && l.contains(LANDER_UNIT))
        );
        let mac = fake(d.path(), Os::MacOs, true);
        assert!(
            !install(&mac, &opts(true))
                .unwrap()
                .unwrap()
                .contains(LANDER_UNIT)
        );
    }

    fn opts(print: bool) -> SystemOpts {
        SystemOpts {
            user: "hgl-ai".into(),
            home: PathBuf::from("/var/lib/hgl-ai"),
            print_only: print,
            host: "hub".into(),
            inner_args: vec!["--listen".into(), "192.0.2.10".into()],
            listen: "192.0.2.10".into(),
            port: 4222,
            coord: true,
            console: true,
            slack: false,
            console_url: Some("https://console.example.com:9443".into()),
            console_listen: Some("[::1]:9100".into()),
            websocket_path: Some("/telemetry/view".into()),
            websocket_port: Some(5130),
            client_user: None,
            keep_token: false,
            wait: Duration::ZERO,
        }
    }

    #[test]
    fn installer_stages_units_with_the_target_accounts_xdg_roots() {
        let d = tempfile::tempdir().unwrap();
        let mut f = fake(d.path(), Os::Linux, false);
        let installer_data = f.env.home.join("installer-data");
        f.env.account_paths = hgl_ai_config::AccountPaths::capture(|k| {
            (k == "XDG_DATA_HOME").then(|| installer_data.clone().into_os_string())
        });
        f.env.install.target_paths.config_home = Some("role-settings".into());
        f.env.install.target_paths.data_home = Some("role-data".into());
        let mut o = opts(true);
        o.home = "/fixture/service".into();
        o.client_user = Some("agents".into());
        let script = install(&f, &o).unwrap().unwrap();
        assert!(script.contains("/fixture/service/role-settings/hgl-ai/github.token"));
        assert!(script.contains("/home/agents/role-settings/hgl-ai"));
        let units = installer_data.join("hgl-ai/system-units");
        let coord = std::fs::read_to_string(units.join(Service::Coord.unit())).unwrap();
        for value in [
            "HGL_AI_CONFIG=/fixture/service/role-settings/hgl-ai/config.toml",
            "HGL_AI_HUB_CREDENTIAL=/fixture/service/role-settings/hgl-ai/hub-users/hub-coord.cred",
            "XDG_DATA_HOME=/fixture/service/role-data",
        ] {
            assert!(coord.contains(value), "{coord}");
        }
        assert!(!coord.contains(installer_data.to_str().unwrap()));

        let mut owner_cfg = f.env.new_config("installer");
        owner_cfg.hub.token_file = "~/private keys/seat.cred".into();
        save_config(&f, &f.env, &owner_cfg).unwrap();
        o.client_user = None;
        let script = install(&f, &o).unwrap().unwrap();
        assert!(
            script.contains(&shell_quote(
                &f.env
                    .expand(&owner_cfg.hub.token_file)
                    .display()
                    .to_string()
            ))
        );
        assert!(script.contains("--token-file ~/'private keys/seat.cred'"));
    }

    #[test]
    fn slack_root_steps_install_the_service_and_prompt_for_private_tokens() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(true);
        o.slack = true;
        o.keep_token = true;
        let script = install(&f, &o).unwrap().unwrap();
        assert!(f.runs().is_empty());
        let start = script
            .find("systemctl restart hgl-ai-slack.service")
            .unwrap();
        for want in [BOT_TOKEN_FILE, APP_TOKEN_FILE, "stty -echo", "umask 077"] {
            assert!(script.find(want).unwrap() < start, "{want}");
        }
        assert_eq!(script.matches("if ! sudo -u hgl-ai test -f ").count(), 2);
        let dir = f.env.home.join(".local/share/hgl-ai/system-units");
        let unit = std::fs::read_to_string(dir.join("hgl-ai-slack.service")).unwrap();
        assert!(unit.contains("User=hgl-ai\n"));
        assert!(unit.contains("hub-users/slack.cred"));
        assert!(unit.contains("ExecStart=/usr/local/bin/hgl-ai slack run"));
        assert!(!unit.contains(BOT_TOKEN_FILE) && !unit.contains(APP_TOKEN_FILE));
    }

    #[test]
    fn root_steps_are_printed_not_run() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, false);
        let script = install(&f, &opts(true)).unwrap().unwrap();
        assert!(f.runs().is_empty(), "nothing ran: {:?}", f.runs());
        for want in [
            "sudo useradd --system --user-group --home-dir /var/lib/hgl-ai --shell /usr/sbin/nologin hgl-ai",
            "sudo install -d -o hgl-ai -m 0700 /var/lib/hgl-ai",
            "sudo install -m 0755 ", // hgl-ai, out of the owner's home
            "sudo -u hgl-ai env -i HOME=/var/lib/hgl-ai",
            "server install --same-user --no-services --no-brew --units system --github-token-file /var/lib/hgl-ai/.config/hgl-ai/github.token --nats-server /usr/bin/nats-server --host hub --listen 192.0.2.10",
            "chmod 0644",
            "/etc/systemd/system/hgl-ai-hub.service",
            "sudo systemctl daemon-reload",
            "sudo systemctl restart hgl-ai-hub.service",
            "--console-listen '[::1]:9100' --websocket-path /telemetry/view --websocket-port 5130",
            "#   tailscale serve --bg --https=9443 'http://[::1]:9100'",
            "#   tailscale serve --bg --https=9443 --set-path /telemetry/view http://127.0.0.1:5130",
            "# wait until the hub answers at the server side's configured address\nsudo -u hgl-ai env -i HOME=/var/lib/hgl-ai",
            "/usr/local/bin/hgl-ai server wait --timeout 60 || exit 1\n# provision",
            " init || exit 1\n# the hub serves the hub-user registry",
            " server user apply --handoff ",
            "HGL_AI_HUB_CREDENTIAL=/var/lib/hgl-ai/.config/hgl-ai/hub-users/hub-admin.cred",
            " init",
            "sudo systemctl restart hgl-ai-console.service",
            "config path client-token",
            "sudo -u hgl-ai sh -c ",
            "# next, as yourself: hgl-ai client install --hub nats://192.0.2.10:4222 --token-file ~/.config/hgl-ai/hub.token --host hub",
        ] {
            assert!(script.contains(want), "missing {want:?} in\n{script}");
        }
        assert!(
            script
                .lines()
                .filter(|l| l.contains("tailscale"))
                .all(|l| l.starts_with('#')),
            "{script}"
        );
        // The units run as the server user, with its home.
        let unit = std::fs::read_to_string(
            f.env
                .home
                .join(".local/share/hgl-ai/system-units/hgl-ai-console.service"),
        )
        .unwrap();
        for want in [
            "User=hgl-ai\n",
            "Group=hgl-ai\n",
            "Environment=\"HOME=/var/lib/hgl-ai\"",
            "Environment=\"HGL_AI_HUB_CREDENTIAL=/var/lib/hgl-ai/.config/hgl-ai/hub-users/console.cred\"",
            "WantedBy=multi-user.target",
            "ExecStart=/usr/local/bin/hgl-ai console run",
        ] {
            assert!(unit.contains(want), "missing {want:?} in\n{unit}");
        }
        let hub = std::fs::read_to_string(
            f.env
                .home
                .join(".local/share/hgl-ai/system-units/hgl-ai-hub.service"),
        )
        .unwrap();
        assert!(
            hub.contains("server run --nats-server /usr/bin/nats-server")
                && !hub.contains("--nats-conf"),
            "{hub}"
        );
        assert!(
            hub.contains("Environment=\"HGL_AI_HUB_CREDENTIAL=/var/lib/hgl-ai/.config/hgl-ai/hub-users/hub-admin.cred\""),
            "{hub}"
        );
        // The journal, not a file root opens in the server user's home (hgl-ai#63).
        for u in [&unit, &hub] {
            assert!(u.contains("StandardOutput=journal\n"), "{u}");
            assert!(!u.contains("append:"), "{u}");
        }
        assert!(
            !script.contains("Logs"),
            "no log directory on Linux: {script}"
        );
    }

    /// A reinstall can keep an endpoint only the server account reads, so the printed
    /// wait names none and reads that account's configuration (hgl-ai#1507).
    #[test]
    fn the_printed_wait_reads_the_server_accounts_endpoint() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let wait = |listen: &str, port| {
            let mut o = opts(true);
            o.listen = listen.into();
            o.port = port;
            let script = install(&f, &o).unwrap().unwrap();
            let line = script.lines().find(|l| l.contains(" server wait "));
            line.unwrap().to_string()
        };
        let line = wait("192.0.2.10", 4222);
        assert_eq!(line, wait("::1", 5129));
        assert!(
            line.contains("HGL_AI_CONFIG=/var/lib/hgl-ai/.config/hgl-ai/config.toml"),
            "{line}"
        );
    }

    fn addrs() -> std::io::Result<Vec<SocketAddr>> {
        Ok(vec![
            "192.0.2.1:1".parse().unwrap(),
            "192.0.2.2:1".parse().unwrap(),
        ])
    }

    #[tokio::test(start_paused = true)]
    async fn the_hub_wait_deadline_covers_resolution_and_every_attempt() {
        let wait = Duration::from_millis(1500);
        let silent = |_| std::future::pending::<std::io::Result<()>>();
        for resolves in [false, true] {
            let began = tokio::time::Instant::now();
            let resolve = || async move {
                if !resolves {
                    std::future::pending::<()>().await;
                }
                addrs()
            };
            assert!(!answers_within(wait, resolve, silent).await);
            assert_eq!(began.elapsed(), wait);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_hub_wait_reaches_an_address_after_a_silent_one() {
        let connect = |addr: SocketAddr| async move {
            if addr.ip().to_string() == "192.0.2.1" {
                std::future::pending::<()>().await;
            }
            Ok(())
        };
        let resolve = || async { addrs() };
        assert!(answers_within(Duration::from_secs(5), resolve, connect).await);
    }

    /// `server status` names where the logs are, and a unit from before hgl-ai#63.
    #[test]
    fn status_names_the_logs() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        f.on(|c| {
            if c.args.iter().any(|a| a.starts_with("StandardOutput")) {
                Output::success("StandardOutput=append\nStandardError=append\n")
            } else {
                Output::success("LoadState=loaded\nActiveState=active\n")
            }
        });
        let su = hgl_ai_config::ServerUser {
            name: "hgl-ai".into(),
            home: "/var/lib/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        };
        assert!(status(&f, &su, None));
        let out = f.output();
        assert!(
            out.contains(
                "hub (system, as hgl-ai): running; logs: `journalctl -u hgl-ai-hub.service`"
            ),
            "{out}"
        );
        assert!(
            out.contains("  StandardOutput=append: root opens this log in the server user's home (hgl-ai#63); rerun `hgl-ai server install`"),
            "{out}"
        );
    }

    #[test]
    fn each_root_step_is_confirmed() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        f.confirms.set(false);
        let e = install(&f, &opts(false)).unwrap_err().to_string();
        assert!(
            e.contains("stopped before `sudo install -d -o hgl-ai"),
            "{e}"
        );
        assert!(f.runs().is_empty(), "a declined step runs nothing");
        assert!(
            f.output()
                .contains("root step: its home /var/lib/hgl-ai, mode 0700")
        );

        let f = fake(d.path(), Os::Linux, true);
        *f.secrets.borrow_mut() = ["ghp_secret".to_string()].into();
        install(&f, &opts(false)).unwrap();
        let runs = f.runs();
        assert!(
            runs.iter().all(|r| r.starts_with("sudo ")
                || r.starts_with("sh -c sudo -u hgl-ai env -i ")
                    && r.contains("config path client-token")),
            "{runs:?}"
        );
        // Each reads the terminal, for sudo's password; only the token step reads the
        // token, which no command line and no output shows (hgl-ai#90).
        let token = format!(
            "sudo -u hgl-ai sh -c {SECRET_WRITER} sh /var/lib/hgl-ai/.config/hgl-ai/github.token"
        );
        for (_, c) in f.cmds.borrow().iter().filter(|(run, _)| *run) {
            let want = if c.line() == token {
                crate::sys::Input::Secret(b"ghp_secret\n".to_vec())
            } else {
                crate::sys::Input::Terminal
            };
            assert_eq!(c.input, want, "{}", c.line());
            assert!(!format!("{c} {c:?}").contains("ghp_secret"), "{c:?}");
        }
        assert!(!f.output().contains("ghp_secret"), "{}", f.output());
        assert!(
            !runs.iter().any(|r| r.contains("useradd")),
            "the user exists"
        );
        let asks = f.output().matches("ask: Run it?").count();
        assert_eq!(asks, runs.len(), "one confirmation per root step");
        let cfg = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(cfg.server_user.unwrap().name, "hgl-ai");
        assert!(
            runs.contains(&token),
            "the token step runs as the server user: {runs:?}"
        );
        assert!(f.output().contains("Next, on this host, as yourself:"));
    }

    /// hgl-ai#1624: the server user's registry step after the hub starts must pass;
    /// a lock that stays held or a hub that does not take the file stops the install
    /// before provisioning and the other services.
    #[test]
    fn a_failed_registry_apply_stops_before_provisioning() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let base = f.respond.replace(Box::new(|_| Output::success("")));
        f.on(move |c| {
            if c.program == "sudo" && c.args.windows(3).any(|w| w == ["server", "user", "apply"]) {
                Output::failure(1, "another hub-user change still holds hub-users.lock")
            } else {
                base(c)
            }
        });
        *f.secrets.borrow_mut() = ["ghp_secret".to_string()].into();
        assert!(install(&f, &opts(false)).is_err());
        let runs = f.runs();
        let apply = runs
            .iter()
            .position(|r| r.contains(" server user apply"))
            .expect("the registry step ran");
        // The install's own handoff id, from its server step to its last step.
        let id = |r: &str| r.split_once("--handoff ").map(|(_, t)| t[..16].to_string());
        let child = runs
            .iter()
            .find(|r| r.contains(" server install "))
            .and_then(|r| id(r))
            .expect("the server step carries a handoff id");
        assert_eq!(id(&runs[apply]), Some(child));
        assert!(
            runs[..apply]
                .iter()
                .any(|r| r == "sudo systemctl restart hgl-ai-hub.service"),
            "after the hub starts: {runs:?}"
        );
        assert_eq!(apply, runs.len() - 1, "nothing after it ran: {runs:?}");
    }

    /// hgl-ai#1624, round 4: a failed provisioning stops the install before its last
    /// step, so the handoff mark stays and user changes keep waiting; the printed script
    /// stops there too.
    #[test]
    fn a_failed_init_never_ends_the_handoff() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let base = f.respond.replace(Box::new(|_| Output::success("")));
        f.on(move |c| {
            if c.program == "sudo" && c.args.last().is_some_and(|a| a == "init") {
                Output::failure(1, "provisioning the hub")
            } else {
                base(c)
            }
        });
        *f.secrets.borrow_mut() = ["ghp_secret".to_string()].into();
        assert!(install(&f, &opts(false)).is_err());
        let runs = f.runs();
        assert!(
            runs.last().is_some_and(|r| r.ends_with(" init")),
            "{runs:?}"
        );
        assert!(
            !runs.iter().any(|r| r.contains(" server user apply")),
            "{runs:?}"
        );

        let script = install(&fake(d.path(), Os::Linux, false), &opts(true))
            .unwrap()
            .unwrap();
        let init = script.find(" init || exit 1\n").expect("guarded init");
        let apply = script.find(" server user apply --handoff ").unwrap();
        assert!(init < apply, "{script}");
        // Round 5: a refused server step (an active handoff) stops the script before any
        // unit is published, so it neither restarts the hub nor runs its own apply.
        let step = script.find(" server install --same-user").unwrap();
        let end = step + script[step..].find('\n').unwrap();
        assert!(script[step..end].ends_with(" || exit 1"), "{script}");
        let unit = script
            .find("/etc/systemd/system/hgl-ai-hub.service")
            .unwrap();
        assert!(end < unit, "{script}");
    }

    #[test]
    fn no_console_service_without_a_console() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(true);
        o.console = false;
        o.console_url = None;
        let script = install(&f, &o).unwrap().unwrap();
        assert!(!script.contains("hgl-ai-console.service"), "{script}");
        assert!(!script.contains("tailscale"), "{script}");
    }

    #[test]
    fn a_reinstall_keeps_the_address_and_the_console() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        assert_eq!(previous(&f), Previous::default());
        *f.only_hosts.borrow_mut() = Some(vec!["192.0.2.11".into()]);
        install(&f, &opts(false)).unwrap();
        let p = previous(&f);
        assert_eq!(p.listen.as_deref(), Some("192.0.2.11"));
        assert_eq!(p.port, Some(5129));
        assert!(
            f.output()
                .contains("proxy instructions from the server account")
        );
        assert!(f.output().contains("--hub nats://192.0.2.11:5129"));
        assert_eq!(p.host.as_deref(), Some("hub"));
        assert_eq!(
            p.console_url.as_deref(),
            Some("https://console.example.com:9443")
        );
        assert_eq!(p.user.as_deref(), Some("hgl-ai"));
    }

    #[test]
    fn a_reinstall_keeps_slack_and_skips_existing_slack_tokens() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(false);
        o.slack = true;
        o.keep_token = true;
        install(&f, &o).unwrap();
        assert!(previous(&f).slack);
        assert!(f.output().contains("Slack bot token"));
        assert!(f.output().contains("Slack app-level token"));
        assert_eq!(f.output().matches("kept (--keep-token)").count(), 3);
        assert_eq!(f.secrets.borrow().len(), 1, "no secret prompt ran");
    }

    /// `script` with the terminal replaced by files under `d`, `answer` its input, and
    /// `stty` by nothing: a test never reads the real terminal.
    #[cfg(feature = "integration-tests")]
    fn off_tty(d: &Path, script: &str, answer: &str) -> String {
        let (tin, tout) = (d.join("tty.in"), d.join("tty.out"));
        std::fs::write(&tin, answer).unwrap();
        let q = |p: &Path| shell_quote(&p.display().to_string());
        format!(
            "stty() {{ :; }}\n{}",
            script
                .replace("</dev/tty", &format!("<{}", q(&tin)))
                .replace(">/dev/tty", &format!(">{}", q(&tout)))
        )
    }

    /// Run `script` in `sh` with `sudo` replaced by a function that records its words,
    /// one step per paragraph: what root would run, as the shell parses it. Enter at
    /// every prompt.
    #[cfg(feature = "integration-tests")]
    fn sudo_words(d: &Path, script: &str) -> Vec<Vec<String>> {
        sudo_words_answering(d, script, "\n")
    }

    /// [`sudo_words`], `answer` typed at the prompts.
    #[cfg(feature = "integration-tests")]
    fn sudo_words_answering(d: &Path, script: &str, answer: &str) -> Vec<Vec<String>> {
        let script = &off_tty(d, script, answer);
        let rec = d.join("sudo.words");
        let _ = std::fs::remove_dir_all(&rec);
        std::fs::create_dir(&rec).unwrap();
        // The two ends of a pipeline can record simultaneously.
        let prog = format!(
            "sudo() {{ f=$(mktemp {r}/step.XXXXXX); printf '%s\\n' \"$@\" >\"$f\"; }}\n{script}\n",
            r = shell_quote(&rec.display().to_string()),
        );
        let parse = std::process::Command::new("sh")
            .args(["-n", "-c", script])
            .output()
            .unwrap();
        assert!(
            parse.status.success(),
            "{}",
            String::from_utf8_lossy(&parse.stderr)
        );
        // Its status is not checked: a step outside `sudo` (writing your credential
        // from what the recorder did not print) may fail here.
        std::process::Command::new("sh")
            .arg("-c")
            .arg(&prog)
            // A decoy home: a `~` left in the script would expand to it.
            .env("HOME", d.join("caller"))
            .output()
            .unwrap();
        std::fs::read_dir(&rec)
            .unwrap()
            .map(|entry| {
                std::fs::read_to_string(entry.unwrap().path())
                    .unwrap()
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    /// The agents run as their own OS user: the client credential goes to it, the
    /// script quotes every path, and nothing is handed to the installer.
    #[test]
    #[cfg(feature = "integration-tests")]
    fn a_separate_client_user() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, false);
        let mut o = opts(true);
        o.client_user = Some("agents".into());
        o.home = PathBuf::from("/srv/hgl ai");
        let script = install(&f, &o).unwrap().unwrap();
        assert!(f.runs().is_empty(), "{:?}", f.runs());
        let steps = sudo_words(d.path(), &script);
        let has = |want: &[&str]| steps.iter().any(|s| s == want);
        // The server user reads the credential; the client user writes it.
        assert!(
            steps.iter().any(
                |s| s.starts_with(&["-u".into(), "hgl-ai".into(), "env".into()])
                    && s.iter().any(|s| s.contains("config path client-token"))
            ),
            "{steps:#?}"
        );
        assert!(
            has(&[
                "-u",
                "agents",
                "sh",
                "-c",
                CRED_WRITER,
                "sh",
                "/home/agents/.config/hgl-ai",
            ]),
            "{steps:#?}"
        );
        // Root never names the client's home: only the client user writes there.
        for s in &steps {
            if s.iter().any(|w| w.contains("/home/agents")) {
                assert_eq!(s[..2], ["-u", "agents"], "{s:?}");
            }
        }
        assert!(
            !script.contains("sudo install -m 0600"),
            "root copies no credential: {script}"
        );
        // Nothing for the installer: no step makes them an owner or writes into their
        // home (their home is only read: the staged units, their hgl-ai).
        for s in &steps {
            assert!(!s.iter().any(|w| w == "owner"), "{s:?}");
            let dest = Path::new(s.last().unwrap());
            assert!(!dest.starts_with(&f.env.home), "{s:?}");
        }
        // The server user's step: absolute token path under its home, one word each.
        let inner = steps
            .iter()
            .find(|s| s.contains(&"--no-services".to_string()))
            .expect("the server user's step");
        assert!(inner.contains(&"HOME=/srv/hgl ai".to_string()), "{inner:?}");
        let at = inner
            .iter()
            .position(|w| w == "--github-token-file")
            .unwrap();
        assert_eq!(inner[at + 1], "/srv/hgl ai/.config/hgl-ai/github.token");
        assert!(
            !steps.iter().flatten().any(|w| w.starts_with('~')
                || w.contains(&d.path().join("caller").display().to_string())),
            "no `~` reaches the shell"
        );
        assert!(
            script.contains("# next, as agents: hgl-ai client install"),
            "{script}"
        );

        // Run, it records the client user; a reinstall without the flag keeps it.
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(false);
        o.client_user = Some("agents".into());
        install(&f, &o).unwrap();
        let runs = f.runs();
        assert!(
            runs.iter()
                .any(|r| r.starts_with("sh -c sudo -u hgl-ai env -i ")
                    && r.contains("config path client-token")
                    && r.contains(" | sudo -u agents sh -c ")),
            "{runs:?}"
        );
        assert!(
            !f.env.home.join(".config/hgl-ai/hub.token").exists(),
            "the installer gets no credential"
        );
        assert!(f.output().contains("Next, on this host, as agents:"));
        assert_eq!(previous(&f).client_user.as_deref(), Some("agents"));
    }

    #[cfg(feature = "integration-tests")]
    fn uid() -> String {
        let o = std::process::Command::new("id").arg("-u").output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The client user plants symlinks in its home before a reinstall. Run the script
    /// with `sudo -u` as this (unprivileged) user: the credential's two ends run, every
    /// other step is only recorded. Nothing outside the client's home changes.
    #[test]
    #[cfg(feature = "integration-tests")]
    fn a_planted_symlink_reaches_nothing() {
        if uid() == "0" {
            eprintln!("skipped: needs an unprivileged user");
            return;
        }
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let d = tempfile::tempdir().unwrap();
        let srv = d.path().join("srv");
        let cred = srv.join(".config/hgl-ai/hub.token");
        std::fs::create_dir_all(cred.parent().unwrap()).unwrap();
        std::fs::write(&cred, "seat-credential\n").unwrap();
        let run = |client: &Path| {
            let f = Fake::new(d.path(), Os::Linux);
            f.tool("nats-server");
            let c = client.display().to_string();
            f.on(move |cmd| {
                let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
                match (cmd.program.as_str(), a.as_slice()) {
                    ("id", ["-un"]) => Output::success("owner\n"),
                    ("id", ["-u", _]) => Output::success("990\n"),
                    ("getent", ["passwd", "agents"]) => {
                        Output::success(format!("agents:x:1001:1001::{c}:/bin/sh\n"))
                    }
                    _ => Output::success(""),
                }
            });
            let mut o = opts(true);
            o.client_user = Some("agents".into());
            o.home = srv.clone();
            let script = install(&f, &o).unwrap().unwrap();
            let script = off_tty(d.path(), &script, "\n");
            let shim = format!(
                "sudo() {{ if [ \"$1\" = -u ]; then u=$2; shift 2; \
                 case \"$u:$1\":\"$*\" in hgl-ai:env:*client-token*) cat {seat}; return;; agents:sh:*) \"$@\"; return;; esac; fi; }}\n{script}\n",
                seat = shell_quote(&cred.display().to_string())
            );
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&shim)
                .env("HOME", d.path().join("caller"))
                .output()
                .unwrap()
        };
        let outside = d.path().join("outside");
        let keep = outside.join("keep");
        let fresh = || {
            let _ = std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(&keep, "outside\n").unwrap();
        };
        let untouched = || {
            assert_eq!(std::fs::read_to_string(&keep).unwrap(), "outside\n");
            let names: Vec<_> = std::fs::read_dir(&outside)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, ["keep"], "nothing new outside");
        };

        // `.config` points at a directory the client user may not write.
        fresh();
        let home = d.path().join("a");
        std::fs::create_dir_all(&home).unwrap();
        symlink(&outside, home.join(".config")).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        run(&home);
        untouched();
        assert_eq!(
            std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // `hub.token` points at a file outside: it is replaced, not followed.
        fresh();
        let home = d.path().join("b");
        let dir = home.join(".config/hgl-ai");
        std::fs::create_dir_all(&dir).unwrap();
        symlink(&keep, dir.join("hub.token")).unwrap();
        run(&home);
        untouched();
        let tok = dir.join("hub.token");
        assert!(!std::fs::symlink_metadata(&tok).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&tok).unwrap(), "seat-credential\n");
        assert_eq!(crate::sys::file_mode(&tok).unwrap(), 0o600);

        // A new home: its directories 0700, the credential 0600.
        let home = d.path().join("c");
        std::fs::create_dir_all(&home).unwrap();
        run(&home);
        let tok = home.join(".config/hgl-ai/hub.token");
        assert_eq!(std::fs::read_to_string(&tok).unwrap(), "seat-credential\n");
        assert_eq!(crate::sys::file_mode(&tok).unwrap(), 0o600);
        for p in [home.join(".config"), home.join(".config/hgl-ai")] {
            assert_eq!(crate::sys::file_mode(&p).unwrap(), 0o700, "{}", p.display());
        }
        // An empty read (the server user could not read it) keeps the old one.
        std::fs::remove_file(&cred).unwrap();
        run(&home);
        assert_eq!(std::fs::read_to_string(&tok).unwrap(), "seat-credential\n");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_client_user_is_checked() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(true);
        o.client_user = Some("nobody-here".into());
        let e = install(&f, &o).unwrap_err().to_string();
        assert!(e.contains("--client-user nobody-here: no such user"), "{e}");
        o.client_user = Some("hgl-ai".into());
        let e = install(&f, &o).unwrap_err().to_string();
        assert!(e.contains("is the server user"), "{e}");
        // The installer named as the client user: the plain install.
        o.client_user = Some("owner".into());
        let script = install(&f, &o).unwrap().unwrap();
        assert!(script.contains("config path client-token"));
    }

    /// One `nats-server`, chosen once: the unit and the server user's step agree.
    #[test]
    fn nats_server_is_chosen_once() {
        let d = tempfile::tempdir().unwrap();
        let hub_unit = |f: &Fake| {
            std::fs::read_to_string(
                f.env
                    .home
                    .join(".local/share/hgl-ai/system-units/hgl-ai-hub.service"),
            )
            .unwrap()
        };
        // Installed system-wide: both use it.
        let f = fake(d.path(), Os::Linux, true);
        f.tool_at("nats-server", Path::new("/usr/local/bin"));
        let script = install(&f, &opts(true)).unwrap().unwrap();
        assert!(
            script.contains("--nats-server /usr/local/bin/nats-server "),
            "{script}"
        );
        assert!(hub_unit(&f).contains("server run --nats-server /usr/local/bin/nats-server"));
        // Only under the installer's home, which the server user cannot reach: the
        // pinned release in its data directory, for both.
        let mut f = fake(d.path(), Os::Linux, true);
        let mine = f.env.home.join(".local/bin");
        f.env.path_var = format!("{}:/usr/local/bin:/usr/bin", mine.display());
        f.tool_at("nats-server", &mine);
        let script = install(&f, &opts(true)).unwrap().unwrap();
        assert!(!script.contains("--nats-server"), "{script}");
        assert!(hub_unit(&f).contains("server run\n"));
    }

    /// The coordinator's token: asked here without echo, piped to the server user, who
    /// writes it 0600. Nothing under `sudo` reads the terminal (hgl-ai#90).
    #[test]
    fn the_token_step() {
        let d = tempfile::tempdir().unwrap();
        let token = "sudo -u hgl-ai sh -c umask 077; f=$1;";
        let ran = |f: &Fake| {
            f.runs()
                .into_iter()
                .filter(|r| r.starts_with(token))
                .count()
        };
        // An answer goes on the writer's input, never on a command line.
        let f = fake(d.path(), Os::Linux, true);
        *f.secrets.borrow_mut() = ["  ghp_secret \n".to_string()].into();
        install(&f, &opts(false)).unwrap();
        assert_eq!(ran(&f), 1, "{:?}", f.runs());
        let out = f.output();
        assert!(out.contains(&format!("secret: {TOKEN_PROMPT}")), "{out}");
        assert!(out.contains("Actions, Commit statuses: read"), "{out}");
        let runs = f.runs();
        let at = |p: &str| runs.iter().position(|r| r.starts_with(p)).unwrap();
        assert!(at(token) < at("sudo systemctl restart hgl-ai-coord.service"));
        // Enter keeps the current one: nothing runs for it.
        let f = fake(d.path(), Os::Linux, true);
        install(&f, &opts(false)).unwrap();
        assert_eq!(ran(&f), 0, "{:?}", f.runs());
        assert!(
            f.output().contains("kept the current one"),
            "{}",
            f.output()
        );
        assert!(
            f.runs()
                .contains(&"sudo systemctl restart hgl-ai-coord.service".to_string()),
            "the steps after it run"
        );
        // `--keep-token`: not even asked.
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(false);
        o.keep_token = true;
        install(&f, &o).unwrap();
        assert_eq!(ran(&f), 0);
        let out = f.output();
        assert!(!out.contains("secret:"), "{out}");
        assert!(out.contains("token: kept (--keep-token)"), "{out}");
        // No terminal to ask on: stopped, naming the way round.
        let f = fake(d.path(), Os::Linux, true);
        f.secrets.borrow_mut().clear();
        let e = install(&f, &opts(false)).unwrap_err().to_string();
        assert!(e.contains("--keep-token"), "{e}");
        assert!(
            !f.runs()
                .contains(&"sudo systemctl restart hgl-ai-coord.service".to_string()),
            "{:?}",
            f.runs()
        );
        // No coordinator, no token step.
        let f = fake(d.path(), Os::Linux, true);
        let mut o = opts(false);
        o.coord = false;
        install(&f, &o).unwrap();
        assert!(!f.output().contains("secret:"), "{}", f.output());
    }

    /// Printed, the script's own shell reads the token at the terminal and pipes it to
    /// the server user's writer; Enter keeps the file.
    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_printed_token_step() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux, true);
        let script = install(&f, &opts(true)).unwrap().unwrap();
        let writer = [
            "-u",
            "hgl-ai",
            "sh",
            "-c",
            SECRET_WRITER,
            "sh",
            "/var/lib/hgl-ai/.config/hgl-ai/github.token",
        ];
        let steps = sudo_words_answering(d.path(), &script, "ghp_secret\n");
        assert!(steps.iter().any(|s| s == &writer), "{steps:#?}");
        assert!(
            !steps.iter().flatten().any(|w| w.contains("ghp_secret")),
            "the token is on no command line"
        );
        assert!(
            !steps.iter().flatten().any(|w| w.contains("/dev/tty")),
            "nothing under sudo reads the terminal: {steps:#?}"
        );
        let steps = sudo_words(d.path(), &script);
        assert!(!steps.iter().any(|s| s == &writer), "Enter: no writer");
        let i = |needle: &str| script.find(needle).unwrap();
        assert!(i("github.token\n") < i("restart hgl-ai-coord.service"));
        assert!(script.contains("Actions, Commit statuses: read"));
        assert!(script.contains("Enter keeps the current one"));
        let mut o = opts(true);
        o.keep_token = true;
        let script = install(&f, &o).unwrap().unwrap();
        assert!(!script.contains("github.token\n"), "{script}");
        assert!(script.contains("# the coordinator's GitHub token: kept (--keep-token)"));

        // The prompt and writer themselves, the writer run as this user.
        let srv = d.path().join("srv");
        let file = srv.join(".config/hgl-ai/github.token");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut o = opts(true);
        o.home = srv.clone();
        let script = install(&f, &o).unwrap().unwrap();
        let run = |answer: &str| {
            let shim = format!(
                "sudo() {{ if [ \"$3\" = sh ]; then shift 2; \"$@\"; fi; }}\n{}\n",
                off_tty(d.path(), &script, answer)
            );
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&shim)
                .env("HOME", d.path().join("caller"))
                .output()
                .unwrap()
        };
        run("ghp_secret\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ghp_secret\n");
        assert_eq!(crate::sys::file_mode(&file).unwrap(), 0o600);
        run("\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ghp_secret\n");
        let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["github.token"], "no temporary left");
    }

    /// The server user's writer: from its input through a temporary file, 0600; an
    /// empty input fails and keeps the file.
    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_secret_writer() {
        use std::io::Write as _;
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("github.token");
        let write = |input: &[u8]| {
            let mut c = std::process::Command::new("sh")
                .args(["-c", SECRET_WRITER, "sh", &file.display().to_string()])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(input).unwrap();
            c.wait().unwrap().success()
        };
        assert!(write(b"one\n"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");
        assert_eq!(crate::sys::file_mode(&file).unwrap(), 0o600);
        assert!(!write(b""));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_printed_prompt_signal_test_handles_inherited_ignored_hup() {
        use std::os::unix::process::CommandExt as _;

        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "system::tests::the_printed_prompt_restores_echo_on_a_signal",
        ]);
        // SAFETY: signal is async-signal-safe and only affects the child.
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "child test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[cfg(feature = "integration-tests")]
    mod prompt;

    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_printed_prompt_restores_echo_on_a_signal() {
        for (name, signal) in [
            ("SIGINT", libc::SIGINT),
            ("SIGTERM", libc::SIGTERM),
            ("SIGHUP", libc::SIGHUP),
        ] {
            prompt::check(
                name,
                |_, group| {
                    // SAFETY: only the foreground group of our private terminal.
                    assert_eq!(unsafe { libc::kill(-group, signal) }, 0);
                },
                false,
            );
        }
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_printed_prompt_stops_on_eof() {
        use std::io::Write as _;
        prompt::check("EOF", |tty, _| tty.write_all(b"\x04").unwrap(), false);
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn the_printed_prompt_keeps_the_current_secret_on_enter() {
        use std::io::Write as _;
        prompt::check("Enter", |tty, _| tty.write_all(b"\n").unwrap(), true);
    }

    /// The system domain of a scripted `launchctl`, answering as the real one does:
    /// 113 for a job it has not loaded, 3 for a `bootout` of one, 5 for a second
    /// `bootstrap` (hgl-ai#450).
    #[derive(Default)]
    struct Launchd {
        loaded: BTreeSet<String>,
        /// The next command of this verb fails.
        fail: Option<&'static str>,
        /// Another process unloads the job just before the next `bootout`.
        gone: bool,
        /// The next `bootout` returns before the job is released: it takes this many
        /// more `print`s.
        linger: Option<u32>,
        releasing: Option<(String, u32)>,
        /// Another process loads the job just before the next `bootstrap`.
        race: bool,
    }

    const HUB: &str = "io.github.hhenson.hgl-ai.hub";
    const COORD: &str = "io.github.hhenson.hgl-ai.coord";
    const CONSOLE: &str = "io.github.hhenson.hgl-ai.console";

    /// A host with the hub, coordinator and console plists installed and loaded, and no
    /// Slack daemon.
    fn launchd(d: &Path) -> (Fake, Rc<RefCell<Launchd>>) {
        let f = Fake::new(d, Os::MacOs);
        for s in [Service::Hub, Service::Coord, Service::Console] {
            f.present
                .borrow_mut()
                .insert(service::system_unit_path(&f, s));
        }
        let state = Rc::new(RefCell::new(Launchd {
            loaded: [HUB, COORD, CONSOLE].map(String::from).into(),
            ..Default::default()
        }));
        let shared = state.clone();
        let present = f.present.clone();
        f.on(move |c| {
            let mut a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            if c.program == "sudo" {
                match a.remove(0) {
                    "launchctl" => {}
                    "rm" => {
                        let mut l = shared.borrow_mut();
                        if l.fail == Some("rm") {
                            l.fail = None;
                            return Output::failure(1, "interrupted");
                        }
                        if a[0] == "-f" {
                            present.borrow_mut().remove(Path::new(a[1]));
                        }
                        return Output::success("");
                    }
                    _ => return Output::success(""),
                }
            } else if c.program != "launchctl" {
                return Output::failure(1, "");
            }
            let mut l = shared.borrow_mut();
            let label = |t: &str| t.strip_prefix("system/").unwrap().to_string();
            if l.fail == Some(a[0]) {
                l.fail = None;
                return Output::failure(1, "interrupted");
            }
            match a.as_slice() {
                ["print", t] => {
                    match l.releasing.take() {
                        Some((name, 0)) => {
                            l.loaded.remove(&name);
                        }
                        Some((name, left)) => l.releasing = Some((name, left - 1)),
                        None => {}
                    }
                    if l.loaded.contains(&label(t)) {
                        Output::success("state = running")
                    } else {
                        Output::failure(113, "Could not find service")
                    }
                }
                ["bootout", t] => {
                    if std::mem::take(&mut l.gone) {
                        l.loaded.remove(&label(t));
                    }
                    if let Some(left) = l.linger.take() {
                        l.releasing = Some((label(t), left));
                        Output::success("")
                    } else if l.loaded.remove(&label(t)) {
                        Output::success("")
                    } else {
                        Output::failure(3, "No such process")
                    }
                }
                ["bootstrap", "system", plist] => {
                    let name = Path::new(plist).file_stem().unwrap().to_str().unwrap();
                    if std::mem::take(&mut l.race) {
                        l.loaded.insert(name.to_string());
                    }
                    if l.loaded.insert(name.to_string()) {
                        Output::success("")
                    } else {
                        Output::failure(5, "Bootstrap failed: 5: Input/output error")
                    }
                }
                ["kickstart", t] if l.loaded.contains(&label(t)) => Output::success(""),
                ["kickstart", _] => Output::failure(113, "Could not find service"),
                _ => panic!("unexpected {c}"),
            }
        });
        (f, state)
    }

    /// The root commands `control` ran since the last call, without `sudo launchctl`.
    fn ran(f: &Fake, verb: &str) -> (Result<Option<String>>, Vec<String>) {
        f.cmds.borrow_mut().clear();
        let result = control(f, verb, false);
        let runs = f
            .runs()
            .iter()
            .map(|r| r.strip_prefix("sudo launchctl ").unwrap().to_string())
            .collect();
        (result, runs)
    }

    fn load(label: &str) -> String {
        format!("bootstrap system /Library/LaunchDaemons/{label}.plist")
    }

    fn kick(label: &str) -> String {
        format!("kickstart system/{label}")
    }

    fn up(f: &Fake) -> (bool, String) {
        f.said.borrow_mut().clear();
        let su = hgl_ai_config::ServerUser {
            name: "_hgl-ai".into(),
            home: "/Library/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        };
        (status(f, &su, None), f.output())
    }

    /// hgl-ai#450: `stop` boots the daemons out, so `start` must load them again.
    #[test]
    fn macos_start_loads_the_daemons_stop_unloaded() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        let (result, runs) = ran(&f, "stop");
        result.unwrap();
        assert_eq!(
            runs,
            [CONSOLE, COORD, HUB].map(|s| format!("bootout system/{s}"))
        );
        let (ok, said) = up(&f);
        assert!(!ok, "{said}");
        for s in ["hub", "coord", "console"] {
            assert!(
                said.contains(&format!("{s} (system, as _hgl-ai): installed, not loaded")),
                "{said}"
            );
        }
        assert!(
            said.contains("slack (system, as _hgl-ai): not installed"),
            "{said}"
        );
        // Nothing is left to unload.
        let (result, runs) = ran(&f, "stop");
        result.unwrap();
        assert!(runs.is_empty(), "{runs:?}");
        // The printed steps load before they start, and run nothing.
        f.cmds.borrow_mut().clear();
        let script = control(&f, "start", true).unwrap().unwrap();
        let at = |s: String| script.find(&format!("sudo launchctl {s}")).expect(&script);
        assert!(at(load(HUB)) < at(kick(HUB)), "{script}");
        assert!(f.runs().is_empty());
        // Hub first; the absent Slack daemon is left alone.
        let (result, runs) = ran(&f, "start");
        result.unwrap();
        assert_eq!(
            runs,
            [HUB, COORD, CONSOLE]
                .into_iter()
                .flat_map(|s| [load(s), kick(s)])
                .collect::<Vec<_>>()
        );
        assert_eq!(l.borrow().loaded.len(), 3);
        assert!(up(&f).0);
        // Loaded daemons are only kickstarted.
        let (result, runs) = ran(&f, "start");
        result.unwrap();
        assert_eq!(runs, [HUB, COORD, CONSOLE].map(kick));
        // One unloaded among loaded ones.
        l.borrow_mut().loaded.remove(COORD);
        let (result, runs) = ran(&f, "start");
        result.unwrap();
        assert_eq!(runs, [kick(HUB), load(COORD), kick(COORD), kick(CONSOLE)]);
    }

    /// A `start` that failed part way, or lost a race to load a daemon, reports it; the
    /// next one finishes without loading anything twice.
    #[test]
    fn macos_start_resumes_after_a_failed_step() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        for (fail, race) in [
            (Some("bootstrap"), false),
            (Some("kickstart"), false),
            (None, true),
        ] {
            ran(&f, "stop").0.unwrap();
            l.borrow_mut().fail = fail;
            l.borrow_mut().race = race;
            let (result, runs) = ran(&f, "start");
            assert!(result.is_err(), "{fail:?} {race}: {runs:?}");
            assert_eq!(runs.first(), Some(&load(HUB)));
            assert!(!up(&f).0);
            let loaded = l.borrow().loaded.contains(HUB);
            let (result, runs) = ran(&f, "start");
            result.unwrap();
            assert_eq!(runs.contains(&load(HUB)), !loaded, "{runs:?}");
            assert!(up(&f).0);
        }
    }

    /// The root commands `uninstall` ran, without `sudo`.
    fn removed(f: &Fake, purge: bool) -> (Result<Option<String>>, Vec<String>) {
        let su = hgl_ai_config::ServerUser {
            name: "_hgl-ai".into(),
            home: "/Library/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        };
        f.cmds.borrow_mut().clear();
        let result = uninstall(f, &su, purge, false);
        let runs = f
            .runs()
            .iter()
            .map(|r| r.strip_prefix("sudo ").unwrap().to_string())
            .collect();
        (result, runs)
    }

    fn out(label: &str) -> String {
        format!("launchctl bootout system/{label}")
    }

    fn rm(label: &str) -> String {
        format!("rm -f /Library/LaunchDaemons/{label}.plist")
    }

    const PURGE: [&str; 2] = ["rm -rf /Library/hgl-ai", "sysadminctl -deleteUser _hgl-ai"];

    /// hgl-ai#461: one loaded, one unloaded and one absent daemon, besides the hub.
    #[test]
    fn macos_uninstall_boots_out_only_loaded_daemons() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        l.borrow_mut().loaded.remove(COORD);
        // The printed steps leave the unloaded daemon alone too, and run nothing.
        let su = hgl_ai_config::ServerUser {
            name: "_hgl-ai".into(),
            home: "/Library/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        };
        let script = uninstall(&f, &su, false, true).unwrap().unwrap();
        assert!(f.runs().is_empty());
        assert!(
            script.contains(&out(HUB)) && script.contains(&rm(COORD)),
            "{script}"
        );
        assert!(
            !script.contains(&out(COORD)) && !script.contains("slack"),
            "{script}"
        );
        let (result, runs) = removed(&f, true);
        result.unwrap();
        let mut want = vec![out(CONSOLE), rm(CONSOLE), rm(COORD), out(HUB), rm(HUB)];
        want.extend(PURGE.map(String::from));
        assert_eq!(runs, want);
        assert!(f.present.borrow().is_empty() && l.borrow().loaded.is_empty());
        // A second run finds nothing to remove.
        let (result, runs) = removed(&f, false);
        result.unwrap();
        assert!(runs.is_empty(), "{runs:?}");
    }

    /// A failed `bootout` still removes every plist, then is reported and purges
    /// nothing; the next run unloads the job that was left.
    #[test]
    fn macos_uninstall_reports_a_failed_bootout_after_removing_the_plists() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        l.borrow_mut().fail = Some("bootout");
        let (result, runs) = removed(&f, true);
        let why = result.unwrap_err().to_string();
        assert!(
            why.contains(CONSOLE) && why.contains("nothing purged"),
            "{why}"
        );
        assert!(!why.contains(HUB) && !why.contains(COORD), "{why}");
        assert_eq!(
            runs,
            [CONSOLE, COORD, HUB]
                .into_iter()
                .flat_map(|s| [out(s), rm(s)])
                .collect::<Vec<_>>()
        );
        assert!(f.present.borrow().is_empty());
        assert_eq!(l.borrow().loaded, BTreeSet::from([CONSOLE.to_string()]));
        let (result, runs) = removed(&f, true);
        result.unwrap();
        let mut want = vec![out(CONSOLE), rm(CONSOLE)];
        want.extend(PURGE.map(String::from));
        assert_eq!(runs, want);
        assert!(l.borrow().loaded.is_empty());
    }

    /// Another process loads `job` while the owner reads the step ending in `step`.
    fn load_at(f: &Fake, state: &Rc<RefCell<Launchd>>, step: &str, job: &'static str) {
        let (state, step) = (state.clone(), format!("{step}.plist"));
        let answer = f.respond.replace(Box::new(|_| Output::success("")));
        f.on(move |c| {
            if c.args.last().is_some_and(|a| a.ends_with(&step)) {
                state.borrow_mut().loaded.insert(job.into());
            }
            answer(c)
        });
    }

    /// Another process changes a job between the check and the step: gone is no
    /// failure, loaded again is one.
    #[test]
    fn macos_uninstall_checks_a_job_changed_under_it() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        l.borrow_mut().gone = true;
        removed(&f, false).0.unwrap();
        assert!(f.present.borrow().is_empty() && l.borrow().loaded.is_empty());

        // Loaded before its own `rm` (never loaded, or booted out by this run), or
        // after it, while the hub is removed.
        for (was_loaded, step) in [(false, COORD), (true, COORD), (true, HUB)] {
            let (f, l) = launchd(d.path());
            if !was_loaded {
                l.borrow_mut().loaded.remove(COORD);
            }
            load_at(&f, &l, step, COORD);
            let (result, runs) = removed(&f, true);
            let why = result.expect_err(step).to_string();
            assert!(why.contains(&format!("{COORD}: loaded")), "{why}");
            assert!(why.contains("nothing purged"), "{why}");
            assert!(!runs.iter().any(|r| r.contains("-rf")), "{runs:?}");
        }
    }

    /// `bootout` can return before launchd releases the job: wait for that, a bounded
    /// time.
    #[test]
    fn macos_uninstall_waits_for_a_booted_out_job_to_go() {
        let d = tempfile::tempdir().unwrap();
        for (left, released) in [(3, true), (u32::MAX, false)] {
            let (f, l) = launchd(d.path());
            // Only the hub is loaded: the last step before the purge.
            l.borrow_mut().loaded.retain(|j| j == HUB);
            l.borrow_mut().linger = Some(left);
            let (result, runs) = removed(&f, true);
            assert_eq!(result.is_ok(), released, "{result:?}");
            assert_eq!(runs.iter().any(|r| r.contains("-rf")), released);
            assert_eq!(f.slept.get(), if released { 3 } else { 50 });
        }
    }

    /// A run stopped between unloading a daemon and removing its plist is finished by
    /// the next one, which unloads nothing twice.
    #[test]
    fn macos_uninstall_resumes_after_a_failed_removal() {
        let d = tempfile::tempdir().unwrap();
        let (f, l) = launchd(d.path());
        l.borrow_mut().fail = Some("rm");
        let (result, runs) = removed(&f, false);
        assert!(result.is_err());
        assert_eq!(runs, [out(CONSOLE), rm(CONSOLE)]);
        let (result, runs) = removed(&f, false);
        result.unwrap();
        assert_eq!(
            runs,
            [rm(CONSOLE), out(COORD), rm(COORD), out(HUB), rm(HUB)]
        );
        assert!(f.present.borrow().is_empty() && l.borrow().loaded.is_empty());
    }

    /// A step not confirmed still stops everything after it.
    #[test]
    fn macos_uninstall_stops_at_a_declined_step() {
        let d = tempfile::tempdir().unwrap();
        let (f, _) = launchd(d.path());
        f.confirms.set(false);
        let (result, runs) = removed(&f, true);
        assert!(result.unwrap_err().to_string().contains("stopped before"));
        assert!(runs.is_empty(), "{runs:?}");
        assert_eq!(f.present.borrow().len(), 3);
    }

    #[test]
    fn macos_launch_daemons() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::MacOs, false);
        let mut o = opts(true);
        o.user = "_hgl-ai".into();
        o.home = PathBuf::from("/Library/hgl-ai");
        let script = install(&f, &o).unwrap().unwrap();
        assert!(script.contains("sysadminctl -addUser") && script.contains("NFSHomeDirectory"));
        assert!(script.contains("/Library/LaunchDaemons/io.github.hhenson.hgl-ai.hub.plist"));
        assert!(script.contains("sudo launchctl bootstrap system"));
        assert!(script.contains("# next, as yourself: hgl-ai client install"));
        assert!(script.contains("--no-builder --print-root-steps"));
        let plist = std::fs::read_to_string(
            f.env
                .home
                .join(".local/share/hgl-ai/system-units/io.github.hhenson.hgl-ai.coord.plist"),
        )
        .unwrap();
        assert!(
            plist.contains("<key>UserName</key>\n  <string>_hgl-ai</string>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>HOME</key>\n    <string>/Library/hgl-ai</string>"),
            "{plist}"
        );
        // launchd opens the logs as root: in a directory root owns, made before the
        // daemons (hgl-ai#63).
        assert!(
            plist.contains(
                "<key>StandardOutPath</key>\n  <string>/Library/Logs/hgl-ai/coord.log</string>"
            ),
            "{plist}"
        );
        assert!(!plist.contains("/Library/hgl-ai/.local"), "{plist}");
        let dir = script
            .find("sudo install -d -o root -g wheel -m 0755 /Library/Logs/hgl-ai\n")
            .expect(&script);
        let hub = script
            .find("/Library/LaunchDaemons/io.github.hhenson.hgl-ai.hub.plist")
            .unwrap();
        assert!(dir < hub, "{script}");
    }

    /// A printed script checks for a loaded daemon when applied, including on reuse.
    #[test]
    fn macos_printed_install_checks_for_loaded_daemons_when_applied() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(true);
        o.user = "_hgl-ai".into();
        o.home = PathBuf::from("/Library/hgl-ai");
        // An unloaded daemon with its plist installed (after `server stop`) has
        // nothing to unload either (hgl-ai#450).
        for (loaded, present) in [(true, true), (false, true), (false, false)] {
            let f = fake(d.path(), Os::MacOs, true);
            if present {
                f.present
                    .borrow_mut()
                    .insert(service::system_unit_path(&f, Service::Hub));
            }
            if !loaded {
                f.on(|c| match c.args.first().map(String::as_str) {
                    Some("print") => Output::failure(113, "Could not find service"),
                    Some("-un") => Output::success("owner\n"),
                    _ => Output::success(""),
                });
            }
            let script = install(&f, &o).unwrap().unwrap();
            let out = "if loaded system/io.github.hhenson.hgl-ai.hub; then sudo launchctl bootout system/io.github.hhenson.hgl-ai.hub; fi";
            let load = "sudo launchctl bootstrap system /Library/LaunchDaemons/io.github.hhenson.hgl-ai.hub.plist";
            assert!(
                script.find(out).unwrap() < script.find(load).unwrap(),
                "{script}"
            );
        }
    }
}

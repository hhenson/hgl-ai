//! User services (docs/design.md §6): `systemd --user` units on Linux, launchd
//! agents on macOS.

use std::path::{Path, PathBuf};

use crate::env::Os;
use crate::sys::{Cmd, System};
use crate::{Result, io_at, other, run_ok};

mod ab_units;
pub mod daemon_pair;
pub mod standby;
pub use ab_units::Slot;
pub(crate) use ab_units::slot_environments;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Service {
    Hub,
    Bridge,
    Coord,
    Console,
    Slack,
    Builder,
    Scheduler,
}

impl Service {
    pub const ALL: [Service; 7] = [
        Service::Hub,
        Service::Bridge,
        Service::Coord,
        Service::Console,
        Service::Slack,
        Service::Builder,
        Service::Scheduler,
    ];

    pub fn short(self) -> &'static str {
        match self {
            Service::Hub => "hub",
            Service::Bridge => "bridge",
            Service::Coord => "coord",
            Service::Console => "console",
            Service::Slack => "slack",
            Service::Builder => "builder",
            Service::Scheduler => "scheduler",
        }
    }
    /// `hgl-ai-<short>.service`
    pub fn unit(self) -> String {
        format!("hgl-ai-{}.service", self.short())
    }
    pub fn label_in(self, namespace: &str) -> String {
        format!("{namespace}.{}", self.short())
    }

    #[cfg(test)]
    pub fn label(self) -> String {
        self.label_in(
            hgl_ai_config::install::InstallProfile::legacy()
                .service_namespace
                .as_str(),
        )
    }
    fn description(self) -> &'static str {
        match self {
            Service::Hub => "hgl-ai hub (NATS JetStream)",
            Service::Bridge => "hgl-ai bridge",
            Service::Coord => "hgl-ai coordinator",
            Service::Console => "hgl-ai owner console",
            Service::Slack => "hgl-ai Slack Q&A adapter",
            Service::Builder => "hgl-ai builder",
            Service::Scheduler => "hgl-ai scheduler",
        }
    }
}

/// What one service runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub service: Service,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The file its output is appended to; `None`: the journal (systemd) or nowhere
    /// (launchd).
    pub log: Option<PathBuf>,
}

impl Spec {
    /// The hub supervisor: start `nats-server -c <data_dir>/nats.conf`, then provision it.
    pub fn hub(
        nats_server: &Path,
        hgl_ai: &Path,
        conf: &Path,
        data_dir: &Path,
        config: &Path,
    ) -> Spec {
        Spec {
            service: Service::Hub,
            program: hgl_ai.to_path_buf(),
            args: vec![
                "server".into(),
                "run".into(),
                "--nats-server".into(),
                nats_server.display().to_string(),
                "--nats-conf".into(),
                conf.display().to_string(),
            ],
            env: vec![("HGL_AI_CONFIG".into(), config.display().to_string())],
            log: Some(log_path(data_dir, Service::Hub)),
        }
    }

    /// `hgl-ai bridge run`, `hgl-ai gh coord run` or `hgl-ai console run`, with the
    /// install-time `PATH` (agent CLIs, `git`, `gh`) and the configuration in use.
    pub fn hgl_ai(service: Service, sys: &dyn System, data_dir: &Path) -> Spec {
        let env = sys.env();
        let exe = env.service_exe(sys);
        let args = match service {
            Service::Coord => vec!["gh", "coord", "run"],
            Service::Console => vec!["console", "run"],
            Service::Slack => vec!["slack", "run"],
            Service::Builder => vec!["builder", "run"],
            Service::Scheduler => vec!["scheduler", "run"],
            _ => vec!["bridge", "run"],
        };
        let mut vars = vec![
            ("PATH".into(), env.service_path(&exe)),
            (
                "HGL_AI_CONFIG".into(),
                env.config_path.display().to_string(),
            ),
        ];
        if matches!(service, Service::Bridge | Service::Builder) {
            vars.extend(
                env.account_paths
                    .overrides()
                    .filter(|(key, _)| {
                        service == Service::Bridge
                            || matches!(
                                *key,
                                "XDG_CONFIG_HOME"
                                    | "XDG_DATA_HOME"
                                    | "XDG_CACHE_HOME"
                                    | "CARGO_HOME"
                                    | "RUSTUP_HOME"
                            )
                    })
                    .map(|(k, p)| (k.into(), p.display().to_string())),
            );
        }
        Spec {
            service,
            env: vars,
            program: exe,
            args: args.into_iter().map(String::from).collect(),
            log: Some(log_path(data_dir, service)),
        }
    }
}

impl Spec {
    /// The service connects to the hub as its own hub user (`HGL_AI_HUB_CREDENTIAL`).
    pub fn with_credential(mut self, cred: Option<&Path>) -> Spec {
        if let Some(c) = cred {
            self.env.push((
                hgl_ai_config::CREDENTIAL_ENV.to_string(),
                c.display().to_string(),
            ));
        }
        self
    }
}

/// On macOS keep the namespace of an existing job, including an unloaded
/// plist or a loaded job whose plist is missing. Both slots share a namespace.
pub(crate) fn launchd_label(sys: &dyn System, service: Service, system: bool) -> String {
    let labels = launchd_labels(sys, service, system);
    labels.active.into_iter().next().unwrap_or(labels.preferred)
}

struct LaunchdLabels {
    pub preferred: String,
    pub active: Vec<String>,
}

fn launchd_labels(sys: &dyn System, service: Service, system: bool) -> LaunchdLabels {
    let profile = &sys.env().install;
    let preferred = service.label_in(&profile.service_namespace);
    let mut candidates = profile.namespaces();
    // If the profile allows just one spelling, there is no adoption decision.
    if candidates.nth(1).is_none() {
        return LaunchdLabels {
            preferred,
            active: Vec::new(),
        };
    }
    let (directory, domain) = if system {
        (
            PathBuf::from("/Library/LaunchDaemons"),
            Some("system".to_string()),
        )
    } else {
        (
            sys.env().home.join("Library/LaunchAgents"),
            uid(sys).ok().map(|id| format!("gui/{id}")),
        )
    };
    let installed = |label: &str| {
        sys.exists(&directory.join(format!("{label}.plist")))
            || domain
                .as_ref()
                .is_some_and(|domain| loaded(sys, &format!("{domain}/{label}")))
    };
    let active = profile
        .namespaces()
        .map(|ns| service.label_in(ns))
        .filter(|label| {
            installed(label)
                || (system
                    && daemon_pair::paired(service)
                    && installed(&daemon_pair::label(label, Slot::B)))
        })
        .collect();
    LaunchdLabels { preferred, active }
}

pub(crate) fn checked_launchd_label(
    sys: &dyn System,
    service: Service,
    system: bool,
) -> Result<String> {
    let labels = launchd_labels(sys, service, system);
    match labels.active.as_slice() {
        [] => Ok(labels.preferred),
        [label] => Ok(label.clone()),
        _ => Err(other(format!(
            "multiple launchd labels for {}: {}",
            service.short(),
            labels.active.join(", ")
        ))),
    }
}

pub(crate) fn daemon_path(label: &str) -> PathBuf {
    Path::new("/Library/LaunchDaemons").join(format!("{label}.plist"))
}

/// A system unit or LaunchDaemon installed for this service.
pub fn system_unit_path(sys: &dyn System, s: Service) -> PathBuf {
    match sys.env().os {
        Os::Linux => PathBuf::from("/etc/systemd/system").join(s.unit()),
        Os::MacOs => daemon_path(&launchd_label(sys, s, true)),
    }
}
/// Where a launch daemon's output goes: a directory root owns, so the server user
/// cannot plant a symlink that root (which opens `StandardOutPath`) would follow
/// (hgl-ai#63). Linux system units log to the journal.
pub const DAEMON_LOG_DIR: &str = "/Library/Logs/hgl-ai";

/// A system service's log file: macOS only.
pub fn system_log_path(os: Os, s: Service) -> Option<PathBuf> {
    match os {
        Os::Linux => None,
        Os::MacOs => Some(Path::new(DAEMON_LOG_DIR).join(format!("{}.log", s.short()))),
    }
}

/// How to read a system service's log, for messages.
pub fn system_log_hint(os: Os, s: Service) -> String {
    match os {
        Os::Linux => format!("`journalctl -u {}`", s.unit()),
        Os::MacOs if s == Service::Builder => {
            let log = format!("{DAEMON_LOG_DIR}/{}.log", s.short());
            format!(
                "`tail {log}` (for a private log, use `sudo tail {log}` until the next `client install`)"
            )
        }
        Os::MacOs => format!("`sudo tail {DAEMON_LOG_DIR}/{}.log`", s.short()),
    }
}

/// An installed system service's output setting, when it is a file root opens outside
/// a directory only root writes (an install before hgl-ai#63): `StandardOutput=append`,
/// `stdout path = <file>`. Read without privilege; `None` when it is safe, not
/// installed, or unknown.
pub fn system_log_unsafe(sys: &dyn System, s: Service) -> Option<String> {
    match sys.env().os {
        Os::Linux => {
            let o = sys
                .query(&Cmd::new("systemctl").args([
                    "show",
                    "-p",
                    "StandardOutput,StandardError",
                    &s.unit(),
                ]))
                .ok()
                .filter(|o| o.ok())?;
            o.stdout
                .lines()
                .filter_map(|l| l.trim().split_once('='))
                .find(|(_, v)| matches!(*v, "append" | "file" | "truncate"))
                .map(|(k, v)| format!("{k}={v}"))
        }
        Os::MacOs => {
            let o = sys
                .query(
                    &Cmd::new("launchctl")
                        .arg("print")
                        .arg(format!("system/{}", daemon_label(sys, s))),
                )
                .ok()
                .filter(|o| o.ok())?;
            let dir = Path::new(DAEMON_LOG_DIR);
            o.stdout
                .lines()
                .map(str::trim)
                .find(|l| match l.split_once(" = ") {
                    Some(("stdout path" | "stderr path", p)) => Path::new(p).parent() != Some(dir),
                    _ => false,
                })
                .map(str::to_string)
        }
    }
}

/// A system unit that runs `spec` as `user` (and `group`) with `HOME=home`. Its output
/// goes to the journal, whatever `spec.log` says: systemd opens an `append:` file as
/// root, and in the server user's directory that follows a symlink it plants
/// (hgl-ai#63).
pub fn render_systemd_system(spec: &Spec, user: &str, group: &str, home: &Path) -> String {
    let user_unit = render_systemd(&Spec {
        log: None,
        ..spec.clone()
    });
    let mut s = String::new();
    for line in user_unit.lines() {
        match line {
            "[Service]" => {
                s.push_str("[Service]\n");
                s.push_str(&format!("User={user}\nGroup={group}\nUMask=0077\n"));
                s.push_str(&format!("Environment=\"HOME={}\"\n", home.display()));
            }
            "[Unit]" => s.push_str("[Unit]\nAfter=network-online.target\n"),
            "WantedBy=default.target" => s.push_str("WantedBy=multi-user.target\n"),
            l => {
                s.push_str(l);
                s.push('\n');
            }
        }
    }
    // `Description=` follows `[Unit]` after the ordering line.
    s
}

/// A launch daemon that runs `spec` as `user` with `HOME=home`. Its output goes to
/// [`DAEMON_LOG_DIR`], whatever `spec.log` says: launchd opens `StandardOutPath` as
/// root (hgl-ai#63).
#[cfg(test)]
pub fn render_launchd_daemon(spec: &Spec, user: &str, home: &Path) -> String {
    render_launchd_daemon_as(spec, &spec.service.label(), user, home)
}

/// Render a system daemon at its resolved launchd label.
pub(crate) fn render_launchd_daemon_as(
    spec: &Spec,
    label: &str,
    user: &str,
    home: &Path,
) -> String {
    let mut sp = spec.clone();
    sp.log = system_log_path(Os::MacOs, spec.service);
    sp.env
        .insert(0, ("HOME".into(), home.display().to_string()));
    let session = if spec.service == Service::Bridge {
        "  <key>SessionCreate</key>\n  <true/>\n"
    } else {
        ""
    };
    let agent = render_launchd_as(&sp, label);
    agent.replacen(
        "  <key>ProgramArguments</key>",
        &format!(
            "  <key>UserName</key>\n  <string>{}</string>\n  <key>Umask</key>\n  <integer>63</integer>\n{session}  <key>ProgramArguments</key>",
            xml(user)
        ),
        1,
    )
}

/// A macOS system daemon's launchd label, following the selection journal for a pair.
pub(crate) fn daemon_label(sys: &dyn System, s: Service) -> String {
    let base = launchd_label(sys, s, true);
    if daemon_pair::paired(s) {
        daemon_pair::label(&base, daemon_pair::selected(sys, s))
    } else {
        base
    }
}

/// Read the counter for the slot serving this process. In a handover the other
/// slot can be running too, so the selected slot alone cannot identify it.
pub fn builder_restarts(
    sys: &dyn System,
    pid: u32,
    launchd_slot: Option<Slot>,
) -> Option<hgl_ai_proto::build::BuilderRestarts> {
    use hgl_ai_proto::build::BuilderRestarts;

    let query = |cmd: Cmd| {
        sys.query(&cmd.timeout(std::time::Duration::from_secs(3)))
            .ok()
            .filter(|out| out.ok())
            .map(|out| out.stdout)
    };
    let service = Service::Builder;
    match sys.env().os {
        Os::Linux => [Slot::A, Slot::B].into_iter().find_map(|slot| {
            let unit = slot.name(service);
            let out = query(user_systemctl(
                sys,
                &["show", "-p", "MainPID,NRestarts", &unit],
            ))?;
            let nrestarts = service_counter(&out, "MainPID=", pid, "NRestarts=")?;
            Some(BuilderRestarts::Systemd { unit, nrestarts })
        }),
        Os::MacOs => {
            let label = daemon_pair::label(&launchd_label(sys, service, true), launchd_slot?);
            let out = query(Cmd::new("launchctl").args(["print", &format!("system/{label}")]))?;
            let runs = service_counter(&out, "pid = ", pid, "runs = ")?;
            Some(BuilderRestarts::Launchd { label, runs })
        }
    }
}

fn service_counter(output: &str, pid_field: &str, pid: u32, count_field: &str) -> Option<u64> {
    let field = |prefix| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
    };
    if field(pid_field)?.parse::<u32>().ok()? != pid || pid == 0 {
        return None;
    }
    field(count_field)?.parse().ok()
}

/// The selected macOS daemon's plist.
pub(crate) fn daemon_plist(sys: &dyn System, s: Service) -> PathBuf {
    daemon_path(&daemon_label(sys, s))
}

pub(crate) fn daemon_property(sys: &dyn System, s: Service, key: &str) -> Option<String> {
    plist_property(sys, &daemon_plist(sys, s), key)
}

pub(crate) fn plist_property(sys: &dyn System, plist: &Path, key: &str) -> Option<String> {
    sys.query(
        &Cmd::new("plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(plist.display().to_string()),
    )
    .ok()
    .filter(|o| o.ok())
    .map(|o| o.stdout.trim().to_owned())
    .filter(|s| !s.is_empty())
}

/// The OS user an installed system service runs as (`User=`, `UserName`) and the
/// `HOME` it gives it (`Environment=HOME=`, `EnvironmentVariables.HOME`), read without
/// privilege; `None` when it is not installed or names no user.
pub fn system_account(sys: &dyn System, s: Service) -> Option<(String, Option<PathBuf>)> {
    let os = sys.env().os;
    let query = |c: Cmd| {
        sys.query(&c)
            .ok()
            .filter(|o| o.ok())
            .map(|o| o.stdout.trim().to_string())
    };
    let (user, home) = match os {
        Os::Linux => {
            let out = query(Cmd::new("systemctl").args([
                "show",
                "-p",
                "LoadState,User,Environment",
                &s.unit(),
            ]))?;
            let field = |k: &str| {
                out.lines()
                    .find_map(|l| l.trim().strip_prefix(k))
                    .map(str::to_string)
            };
            if field("LoadState=").as_deref() != Some("loaded") {
                return None;
            }
            let home = field("Environment=").and_then(|e| {
                e.split_whitespace()
                    .find_map(|w| w.strip_prefix("HOME="))
                    .map(str::to_string)
            });
            (field("User=")?, home)
        }
        Os::MacOs => (
            daemon_property(sys, s, "UserName")?,
            daemon_property(sys, s, "EnvironmentVariables.HOME"),
        ),
    };
    let home = home.filter(|h| h.starts_with('/')).map(PathBuf::from);
    (!user.is_empty()).then_some((user, home))
}

/// The `PATH` a user service's unit or agent records (the install-time `PATH`: agent
/// CLIs, `git`, `gh`; on Linux after the unit's drop-ins); `None` when it is not installed
/// or records none.
pub fn recorded_path(sys: &dyn System, s: Service) -> Option<String> {
    let env = sys.env();
    let mut path = unit_path(sys, s);
    if env.os == Os::Linux && ab_units::paired(s) {
        path.set_file_name(ab_units::selected(sys, s).ok()?.name(s));
    }
    if env.os == Os::MacOs && sys.exists(&daemon_plist(sys, s)) {
        path = daemon_plist(sys, s);
    }
    let path = match env.os {
        Os::Linux => systemd_environment(sys, &path, false)?.remove("PATH"),
        Os::MacOs => {
            let text = sys.read_to_string(&path).ok()?;
            let mut lines = text.lines().map(str::trim);
            lines.find(|l| *l == "<key>PATH</key>")?;
            lines.next().and_then(|l| {
                l.strip_prefix("<string>")
                    .and_then(|r| r.strip_suffix("</string>"))
                    .map(|v| {
                        v.replace("&quot;", "\"")
                            .replace("&gt;", ">")
                            .replace("&lt;", "<")
                            .replace("&amp;", "&")
                    })
            })
        }
    };
    path.filter(|p| !p.is_empty())
}

/// The environment a systemd unit file gives its process: its `[Service]` section's
/// `Environment=` lines, then its drop-ins' (`<unit>.d/*.conf`, in name order). A later
/// assignment wins and an empty `Environment=` clears the list, as in systemd; `%h` and
/// `%%` are expanded. `None` when the unit cannot be read. With `dropins_only`, the unit
/// file's own lines are skipped: what its drop-ins add.
pub(crate) fn systemd_environment(
    sys: &dyn System,
    unit: &Path,
    dropins_only: bool,
) -> Option<std::collections::BTreeMap<String, String>> {
    let text = sys.read_to_string(unit).ok()?;
    let mut texts = if dropins_only { vec![] } else { vec![text] };
    let name = unit.file_name()?.to_str()?;
    let dir = unit.with_file_name(format!("{name}.d"));
    for f in sys.list_dir(&dir).unwrap_or_default() {
        if f.ends_with(".conf")
            && let Ok(text) = sys.read_to_string(&dir.join(&f))
        {
            texts.push(text);
        }
    }
    let home = sys.env().home.display().to_string();
    let mut env = std::collections::BTreeMap::new();
    for text in &texts {
        let mut service = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                service = line == "[Service]";
                continue;
            }
            let Some(value) = line.strip_prefix("Environment=").filter(|_| service) else {
                continue;
            };
            let words = systemd_words(value);
            if words.is_empty() {
                env.clear();
            }
            for word in words {
                if let Some((k, v)) = word.split_once('=') {
                    env.insert(k.to_owned(), systemd_specifiers(v, &home));
                }
            }
        }
    }
    Some(env)
}

/// The words of a systemd assignment: split on white space outside quotes, with quotes
/// removed and backslash escapes taken literally.
fn systemd_words(s: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut any) = (Vec::new(), String::new(), None, false);
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => {
                word.extend(chars.next());
                any = true;
            }
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            (_, c) => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

/// `%h` (the home directory) and `%%`; other specifiers are kept as written.
fn systemd_specifiers(s: &str, home: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('%', Some('%')) => {
                chars.next();
                out.push('%');
            }
            ('%', Some('h')) => {
                chars.next();
                out.push_str(home);
            }
            _ => out.push(c),
        }
    }
    out
}

/// A system service's state, read without privilege.
pub fn system_state(sys: &dyn System, s: Service) -> State {
    match sys.env().os {
        Os::Linux => {
            let Ok(o) = sys.query(&Cmd::new("systemctl").args([
                "show",
                "-p",
                "LoadState,ActiveState",
                &s.unit(),
            ])) else {
                return State::NotInstalled;
            };
            let loaded = o.stdout.lines().any(|l| l.trim() == "LoadState=loaded");
            let active = o.stdout.lines().any(|l| l.trim() == "ActiveState=active");
            match (loaded, active) {
                (false, _) => State::NotInstalled,
                (true, true) => State::Running,
                (true, false) => State::Stopped,
            }
        }
        Os::MacOs => {
            let target = format!("system/{}", daemon_label(sys, s));
            match sys.query(&Cmd::new("launchctl").args(["print", &target])) {
                Ok(o) if o.ok() => {
                    if o.stdout.lines().any(|l| l.trim() == "state = running") {
                        State::Running
                    } else {
                        State::Stopped
                    }
                }
                // `print` knows only loaded jobs.
                _ if sys.exists(&daemon_plist(sys, s)) => State::Unloaded,
                _ => State::NotInstalled,
            }
        }
    }
}

pub fn log_path(data_dir: &Path, s: Service) -> PathBuf {
    data_dir.join("logs").join(format!("{}.log", s.short()))
}

/// Where the unit or agent file lives.
pub fn unit_path(sys: &dyn System, s: Service) -> PathBuf {
    let env = sys.env();
    match env.os {
        Os::Linux => env.xdg_config_home().join("systemd/user").join(s.unit()),
        Os::MacOs => env
            .home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", launchd_label(sys, s, false))),
    }
}

/// SIGHUP: drain for the incoming unit of an A/B pair (the bridge's, the builder's).
const HANDOVER_RELOAD: &str = "ExecReload=/bin/kill -HUP $MAINPID\n";

/// One quoted `Environment=` line.
pub(crate) fn systemd_env(k: &str, v: &str) -> String {
    let v = v
        .replace('%', "%%")
        .replace('\\', r"\\")
        .replace('"', "\\\"");
    format!("Environment=\"{k}={v}\"\n")
}

/// Quote one `ExecStart` word for systemd.
pub(crate) fn systemd_word(s: &str) -> String {
    let s = s.replace('%', "%%");
    if s.chars()
        .any(|c| c.is_whitespace() || "\"'\\;$".contains(c))
    {
        format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
    } else {
        s
    }
}

pub fn render_systemd(spec: &Spec) -> String {
    let mut exec: Vec<String> = std::iter::once(spec.program.display().to_string())
        .chain(spec.args.iter().cloned())
        .map(|w| systemd_word(&w))
        .collect();
    // Both units of a pair signal readiness (hgl-ai#1122) and drain on SIGHUP.
    let paired = ab_units::paired(spec.service);
    if paired {
        exec.push("--systemd-notify".into());
    }
    let mut s = format!(
        "# Written by hgl-ai; reinstalling rewrites it.\n\
         [Unit]\n\
         Description={}\n\
         \n\
         [Service]\n\
         Type={}\n\
         ExecStart={}\n",
        spec.service.description(),
        if paired { "notify" } else { "simple" },
        exec.join(" ")
    );
    if paired {
        s.push_str("NotifyAccess=main\n");
        s.push_str(HANDOVER_RELOAD);
    }
    for (k, v) in &spec.env {
        s.push_str(&systemd_env(k, v));
    }
    s.push_str("Restart=on-failure\nRestartSec=10\n");
    match &spec.log {
        Some(log) => {
            let log = log.display().to_string().replace('%', "%%");
            s.push_str(&format!(
                "StandardOutput=append:{log}\nStandardError=append:{log}\n"
            ));
        }
        None => s.push_str("StandardOutput=journal\nStandardError=journal\n"),
    }
    s.push_str("\n[Install]\nWantedBy=default.target\n");
    s
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
pub fn render_launchd(spec: &Spec) -> String {
    render_launchd_as(spec, &spec.service.label())
}

pub(crate) fn render_launchd_as(spec: &Spec, label: &str) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    s.push_str(&format!(
        "  <key>Label</key>\n  <string>{}</string>\n",
        xml(label)
    ));
    s.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for w in std::iter::once(spec.program.display().to_string()).chain(spec.args.iter().cloned()) {
        s.push_str(&format!("    <string>{}</string>\n", xml(&w)));
    }
    s.push_str("  </array>\n");
    if !spec.env.is_empty() {
        s.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (k, v) in &spec.env {
            s.push_str(&format!(
                "    <key>{}</key>\n    <string>{}</string>\n",
                xml(k),
                xml(v)
            ));
        }
        s.push_str("  </dict>\n");
    }
    s.push_str(
        "  <key>RunAtLoad</key>\n  <true/>\n\
         \x20 <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n\
         \x20 <key>ThrottleInterval</key>\n  <integer>10</integer>\n",
    );
    if let Some(log) = &spec.log {
        let log = xml(&log.display().to_string());
        s.push_str(&format!(
            "  <key>StandardOutPath</key>\n  <string>{log}</string>\n\
             \x20 <key>StandardErrorPath</key>\n  <string>{log}</string>\n"
        ));
    }
    s.push_str("</dict>\n</plist>\n");
    s
}

fn systemctl(args: &[&str]) -> Cmd {
    Cmd::new("systemctl")
        .arg("--user")
        .args(args.iter().copied())
}

/// `systemctl --user` for a query. Without `XDG_RUNTIME_DIR` and
/// `DBUS_SESSION_BUS_ADDRESS` (a plain `sudo -u NAME`) it cannot find the user's manager:
/// point it at `<runtime_root>/<uid>` when that exists.
pub(crate) fn user_systemctl(sys: &dyn System, args: &[&str]) -> Cmd {
    let cmd = systemctl(args);
    let dir = sys
        .env()
        .runtime_root
        .as_ref()
        .and_then(|root| uid(sys).ok().map(|u| root.join(u)))
        .filter(|d| sys.exists(d));
    match dir {
        Some(d) => {
            let d = d.display().to_string();
            cmd.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={d}/bus"))
                .env("XDG_RUNTIME_DIR", d)
        }
        None => cmd,
    }
}

/// The user's numeric id, for launchd domains and `loginctl`.
fn uid(sys: &dyn System) -> Result<String> {
    let o = sys
        .query(&Cmd::new("id").arg("-u"))
        .map_err(|e| other(format!("`id -u`: {e}")))?;
    let u = o.stdout.trim().to_string();
    if o.ok() && !u.is_empty() && u.chars().all(|c| c.is_ascii_digit()) {
        Ok(u)
    } else {
        Err(other("`id -u` failed"))
    }
}

fn launchd_target(sys: &dyn System, s: Service) -> Result<(String, String)> {
    let domain = format!("gui/{}", uid(sys)?);
    let target = format!("{domain}/{}", checked_launchd_label(sys, s, false)?);
    Ok((domain, target))
}

/// Write the unit, then enable and (re)start it.
pub fn install(sys: &dyn System, spec: &Spec) -> Result<()> {
    let env = sys.env();
    if let Some(logs) = spec.log.as_deref().and_then(Path::parent) {
        sys.mkdir(logs).map_err(io_at(logs))?;
    }
    match env.os {
        Os::Linux if ab_units::paired(spec.service) => ab_units::install(sys, spec)?,
        Os::Linux => {
            let path = unit_path(sys, spec.service);
            sys.write(&path, render_systemd(spec).as_bytes(), 0o644)
                .map_err(io_at(&path))?;
            let unit = spec.service.unit();
            run_ok(sys, &systemctl(&["daemon-reload"]))?;
            run_ok(sys, &systemctl(&["enable", &unit]))?;
            run_ok(sys, &systemctl(&["restart", &unit]))?;
        }
        Os::MacOs => {
            let _lock =
                if sys.dry_run() {
                    None
                } else {
                    Some(sys.macos_client_install_lock().map_err(|e| {
                        other(format!("cannot lock macOS service installation: {e}"))
                    })?)
                };
            let label = checked_launchd_label(sys, spec.service, false)?;
            let path = env
                .home
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist"));
            let domain = format!("gui/{}", uid(sys)?);
            let target = format!("{domain}/{label}");
            sys.write(&path, render_launchd_as(spec, &label).as_bytes(), 0o644)
                .map_err(io_at(&path))?;
            // Unload a previous copy; failure means it was not loaded.
            let _ = sys.run(&Cmd::new("launchctl").args(["bootout", &target]));
            run_ok(
                sys,
                &Cmd::new("launchctl").args(["bootstrap", &domain, &path.display().to_string()]),
            )?;
            run_ok(sys, &Cmd::new("launchctl").args(["enable", &target]))?;
            run_ok(
                sys,
                &Cmd::new("launchctl").args(["kickstart", "-k", &target]),
            )?;
        }
    }
    Ok(())
}

pub(crate) struct BridgeInstallGuard {
    exclusive: std::fs::File,
    generation: Option<std::fs::File>,
}

impl Drop for BridgeInstallGuard {
    fn drop(&mut self) {
        // A child forked by a parallel thread may still have the descriptor.
        let _ = self.exclusive.unlock();
        if let Some(binary) = &self.generation {
            let _ = binary.unlock();
        }
    }
}

/// Hold `path` exclusively until the guard drops; fails at once when another holds it.
pub(crate) fn lock_file(path: &Path) -> Result<BridgeInstallGuard> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_at(path))?;
    file.try_lock().map_err(|e| io_at(path)(e.into()))?;
    Ok(BridgeInstallGuard {
        exclusive: file,
        generation: None,
    })
}

/// Reserve the current generation of both A/B services across accounts.
/// D2 replaces the executable by rename. The automatic handovers then open
/// the new inode, even while D2 is still verifying the installed set.
/// Ownership moves into sudo stdin. Never explicitly unlock this open file
/// description. Its last close, including any privileged copies, releases it.
pub(crate) fn reserve_handover(sys: &dyn System) -> Result<Option<std::fs::File>> {
    let path = &sys.env().exe;
    let file = std::fs::File::open(path).map_err(io_at(path))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(io_at(path)(e)),
    }
}

/// Lock the units of `s` (the bridge's or the builder's) and finish or refuse an
/// interrupted or running handover, before the configuration its replacement reads.
pub(crate) fn prepare_install(sys: &dyn System, s: Service) -> Result<Option<BridgeInstallGuard>> {
    let guard = ab_units::lock(sys, s)?;
    if sys.env().os == Os::Linux {
        ab_units::prepare(sys, s)?;
    }
    Ok(guard)
}

/// Lock the units of `s` without checking for a handover.
pub(crate) fn lock_install(sys: &dyn System, s: Service) -> Result<Option<BridgeInstallGuard>> {
    ab_units::lock(sys, s)
}

/// Under the install lock of `s`: finish or undo an interrupted handover, then whether an
/// outgoing unit still drains (Linux A/B units).
pub fn recover_handover(sys: &dyn System, s: Service) -> Result<bool> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return Ok(false);
    }
    ab_units::recover(sys, s)
}

/// Under the install lock of `s` (held by the caller): finish or undo an interrupted
/// handover, then either wait for a draining outgoing unit up to `wait`'s deadline
/// (hgl-ai#1194) or refuse, naming the flag. The wait reports the outgoing unit's PID
/// and, for the bridge, the host's open turns under `work_root`; the builder's jobs are
/// on the hub, so it reports the PID only.
pub async fn settle_handover(
    sys: &dyn System,
    s: Service,
    wait: Option<tokio::time::Instant>,
    work_root: Option<&Path>,
) -> Result<()> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return Ok(());
    }
    if !ab_units::recover(sys, s)? {
        return Ok(());
    }
    if sys.dry_run() {
        // A dry run waits for nothing and changes nothing: refuse at once, the same
        // as without --wait (hgl-ai#1194).
        return Err(other(format!(
            "a {short} handover is in progress and a dry run cannot wait for it; \
             rerun without --dry-run — with `--wait[=DURATION]` to wait for the \
             outgoing {short}, or once it exits ({})",
            ab_units::status_hint(s),
            short = s.short(),
        )));
    }
    match wait {
        Some(deadline) => ab_units::wait_drained(sys, s, deadline, work_root).await,
        None => Err(other(format!(
            "{short} handover is in progress; rerun the install once the outgoing {short} \
             exits ({}), or rerun it with `--wait[=DURATION]` to wait for it",
            ab_units::status_hint(s),
            short = s.short(),
        ))),
    }
}

/// Start the other unit of `s` with the selected unit's file and drop-ins and hand over
/// to it: a configuration change with no new unit (Linux; hgl-ai#1122).
pub fn handover(sys: &dyn System, s: Service) -> Result<()> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return Err(other(format!(
            "a handover of the {} needs its two Linux service units",
            s.short()
        )));
    }
    let _lock = ab_units::lock(sys, s)?;
    ab_units::handover(sys, s)
}

/// The running `s` (the bridge or the builder) as process `pid` saw its binary replaced
/// (hgl-ai#1136): on Linux, start its other unit with this one's definition and drop-ins
/// and hand over to it as an install does (hgl-ai#176, hgl-ai#1122); this process then
/// gets SIGHUP. An error changes nothing the caller relies on: it drains and exits for its
/// service manager to restart it.
pub fn hand_over_on_upgrade(sys: &dyn System, s: Service, pid: u32) -> Result<()> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return Err(other(format!(
            "no second {} unit on this system",
            s.short()
        )));
    }
    let _lock = ab_units::lock(sys, s)?;
    ab_units::hand_over(sys, s, pid)
}

/// [`hand_over_on_upgrade`] for the bridge.
pub fn hand_over_bridge(sys: &dyn System, pid: u32) -> Result<()> {
    hand_over_on_upgrade(sys, Service::Bridge, pid)
}

/// The main PID of `s`'s selected unit under this user's manager (Linux A/B units);
/// `None` where the manager reports none, or on macOS.
pub(crate) fn running_pid(sys: &dyn System, s: Service) -> Option<u32> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return None;
    }
    ab_units::running_pid(sys, s).ok().flatten()
}

/// A unit of `s` running while the selection names the other, idle one (hgl-ai#1195).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SlotMismatch {
    /// The running unit and its process: `<unit>, PID <pid>`.
    pub running: String,
    pub running_pid: Option<u32>,
    pub selected: String,
}

/// Whether `s` (Linux A/B units) is served by the slot the selection does not name.
pub(crate) fn slot_mismatch(sys: &dyn System, s: Service) -> Option<SlotMismatch> {
    if sys.env().os != Os::Linux || !ab_units::paired(s) {
        return None;
    }
    ab_units::running_mismatch(sys, s)
        .ok()
        .flatten()
        .map(|running| ab_units::slot_mismatch(sys, s, running))
}

/// The selected unit of `s` and its process, for doctor (Linux A/B units).
pub(crate) fn service_detail(sys: &dyn System, s: Service) -> Option<String> {
    if sys.env().os == Os::Linux && ab_units::paired(s) {
        return ab_units::running_unit(sys, s).ok();
    }
    if s != Service::Bridge {
        return None;
    }
    let (_, target) = launchd_target(sys, Service::Bridge).ok()?;
    let out = sys
        .query(&Cmd::new("launchctl").args(["print", &target]))
        .ok()?;
    let pid = out
        .stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid = ")?.parse::<u32>().ok());
    Some(match pid {
        Some(pid) => format!("{target}, PID {pid}"),
        None => target,
    })
}

fn selected_unit(sys: &dyn System, s: Service) -> Result<String> {
    if sys.env().os == Os::Linux && ab_units::paired(s) {
        return Ok(ab_units::selected(sys, s)?.name(s));
    }
    Ok(s.unit())
}

/// Start `s`. For the Linux A/B units, the selected unit only: a running unselected slot is
/// adopted as selected and no second unit starts beside it (hgl-ai#1195).
pub fn start(sys: &dyn System, s: Service) -> Result<()> {
    match sys.env().os {
        Os::Linux if ab_units::paired(s) => ab_units::start(sys, s),
        Os::Linux => run_ok(
            sys,
            &user_systemctl(sys, &["start", &selected_unit(sys, s)?]),
        )
        .map(drop),
        Os::MacOs => {
            let (domain, target) = launchd_target(sys, s)?;
            if !loaded(sys, &target) {
                let path = unit_path(sys, s).display().to_string();
                run_ok(
                    sys,
                    &Cmd::new("launchctl").args(["bootstrap", &domain, &path]),
                )?;
            }
            run_ok(sys, &Cmd::new("launchctl").args(["kickstart", &target])).map(drop)
        }
    }
}

/// Make the running hub reread `conf` (users and permissions) without dropping its
/// connections: SIGHUP to the process in its pid file, when that process is the hub run
/// with `conf`. `false` when there is no pid file (an older `nats.conf`, or the hub is
/// down) or its process is not that hub. A delivered signal is not yet an applied change:
/// the caller checks that the hub serves the new file.
///
/// The process is checked and signalled through one handle on it (hgl-ai#407), never
/// `ps` and `kill PID`: a process that gets the pid after the check gets nothing.
pub fn reload_hub(sys: &dyn System, conf: &Path, store_dir: &Path) -> Result<bool> {
    let pid_file = crate::nats::pid_path(store_dir);
    if !sys.exists(&pid_file) {
        return Ok(false);
    }
    let pid = sys.read_to_string(&pid_file).map_err(io_at(&pid_file))?;
    let pid = pid.trim();
    // Digits only (no sign, no `0`, not 1): never a process group or every process.
    let Some(pid) = pid
        .chars()
        .all(|c| c.is_ascii_digit())
        .then(|| pid.parse::<u32>().ok())
        .flatten()
        .filter(|n| *n > 1)
    else {
        return Ok(false);
    };
    Ok(sys.signal_checked(pid, Some(libc::SIGHUP), &|id| is_hub(id, conf)))
}

/// The hub as the installer starts it ([`Spec::hub`]): an executable named `nats-server`
/// (resolved) whose arguments are exactly `-c CONF`, CONF the configured file. nats-server
/// takes the last of several `-c`, and other flags change what it serves, so any other
/// argument list is refused rather than interpreted.
fn is_hub(id: &crate::sys::Identity, conf: &Path) -> bool {
    let [_, flag, arg] = id.args.as_slice() else {
        return false;
    };
    let arg = Path::new(arg);
    let same = arg.is_absolute()
        && (arg == conf
            || std::fs::canonicalize(arg)
                .is_ok_and(|a| std::fs::canonicalize(conf).is_ok_and(|b| a == b)));
    flag == "-c" && same && id.exe.file_name() == Some(std::ffi::OsStr::new("nats-server"))
}

/// The hub's restart, as the installer recorded the kind of its units: the command, and
/// whether this process may run it (a system unit needs root). `None` without the unit.
fn hub_restart(sys: &dyn System, units: hgl_ai_config::Units) -> Option<(Cmd, bool)> {
    let os = sys.env().os;
    match units {
        hgl_ai_config::Units::User => {
            if !sys.exists(&unit_path(sys, Service::Hub)) {
                return None;
            }
            let cmd = match os {
                Os::Linux => user_systemctl(sys, &["restart", &Service::Hub.unit()]),
                Os::MacOs => {
                    let (_, target) = launchd_target(sys, Service::Hub).ok()?;
                    Cmd::new("launchctl").args(["kickstart", "-k", &target])
                }
            };
            Some((cmd, true))
        }
        hgl_ai_config::Units::System => {
            if !sys.exists(&system_unit_path(sys, Service::Hub)) {
                return None;
            }
            let cmd = match os {
                Os::Linux => Cmd::new("systemctl").args(["restart", &Service::Hub.unit()]),
                Os::MacOs => Cmd::new("launchctl").args([
                    "kickstart",
                    "-k",
                    &format!("system/{}", daemon_label(sys, Service::Hub)),
                ]),
            };
            Some((cmd, uid(sys).is_ok_and(|u| u == "0")))
        }
    }
}

/// Restart the hub through its installed unit, when this process may. `false`: not run
/// (no unit, or a system unit and not root); [`hub_restart_line`] says what to run.
pub fn restart_hub(sys: &dyn System, units: hgl_ai_config::Units) -> Result<bool> {
    match hub_restart(sys, units) {
        Some((cmd, true)) => run_ok(sys, &cmd).map(|_| true),
        _ => Ok(false),
    }
}

/// Whether [`restart_hub`] would run a restart here.
pub fn hub_restart_runs_here(sys: &dyn System, units: hgl_ai_config::Units) -> bool {
    matches!(hub_restart(sys, units), Some((_, true)))
}

/// What the person runs to restart the hub, for a change that is written but not applied.
pub fn hub_restart_line(sys: &dyn System, units: hgl_ai_config::Units) -> String {
    match hub_restart(sys, units) {
        Some((cmd, _)) if units == hgl_ai_config::Units::System => format!("sudo {cmd}"),
        Some((cmd, _)) => cmd.to_string(),
        None => "restart the hub (no hub service is installed here)".into(),
    }
}

/// Restart an installed service (it rereads its configuration and credential).
pub fn restart(sys: &dyn System, s: Service) -> Result<()> {
    match sys.env().os {
        Os::Linux => {
            let _lock = if ab_units::paired(s) {
                ab_units::lock(sys, s)?
            } else {
                None
            };
            run_ok(
                sys,
                &user_systemctl(sys, &["restart", &selected_unit(sys, s)?]),
            )
            .map(drop)
        }
        Os::MacOs => {
            let (_, target) = launchd_target(sys, s)?;
            run_ok(
                sys,
                &Cmd::new("launchctl").args(["kickstart", "-k", &target]),
            )
            .map(drop)
        }
    }
}

pub fn stop(sys: &dyn System, s: Service) -> Result<()> {
    match sys.env().os {
        Os::Linux if ab_units::paired(s) => ab_units::stop(sys, s),
        Os::Linux => run_ok(sys, &systemctl(&["stop", &s.unit()])).map(drop),
        Os::MacOs => {
            let (_, target) = launchd_target(sys, s)?;
            if loaded(sys, &target) {
                run_ok(sys, &Cmd::new("launchctl").args(["bootout", &target]))?;
            }
            Ok(())
        }
    }
}

/// Stop, disable and delete the unit. Absent is fine.
pub fn uninstall(sys: &dyn System, s: Service) -> Result<()> {
    let path = unit_path(sys, s);
    match sys.env().os {
        Os::Linux if ab_units::paired(s) => ab_units::uninstall(sys, s)?,
        Os::Linux => {
            if sys.exists(&path) {
                // Tolerate a unit systemd no longer knows.
                let _ = sys.run(&systemctl(&["disable", "--now", &s.unit()]));
            }
            sys.remove_file(&path).map_err(io_at(&path))?;
            run_ok(sys, &systemctl(&["daemon-reload"]))?;
        }
        Os::MacOs => {
            let (_, target) = launchd_target(sys, s)?;
            if loaded(sys, &target) {
                let _ = sys.run(&Cmd::new("launchctl").args(["bootout", &target]));
            }
            sys.remove_file(&path).map_err(io_at(&path))?;
        }
    }
    Ok(())
}

fn loaded(sys: &dyn System, target: &str) -> bool {
    sys.query(&Cmd::new("launchctl").args(["print", target]))
        .is_ok_and(|o| o.ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    /// A macOS launch daemon whose plist is installed but which launchd has not
    /// loaded (after `bootout`): `kickstart` needs `bootstrap` first. Only
    /// [`system_state`] reports it.
    Unloaded,
    Running,
    Stopped,
}

pub fn state(sys: &dyn System, s: Service) -> State {
    let Ok(unit) = selected_unit(sys, s) else {
        return State::Stopped;
    };
    let mut path = unit_path(sys, s);
    if sys.env().os == Os::Linux {
        path.set_file_name(&unit);
    }
    if !sys.exists(&path) {
        return State::NotInstalled;
    }
    let running = match sys.env().os {
        Os::Linux => sys
            .query(&user_systemctl(sys, &["is-active", &unit]))
            .is_ok_and(|o| o.stdout.trim() == "active"),
        Os::MacOs => match launchd_target(sys, s) {
            Ok((_, target)) => sys
                .query(&Cmd::new("launchctl").args(["print", &target]))
                .is_ok_and(|o| o.ok() && o.stdout.lines().any(|l| l.trim() == "state = running")),
            Err(_) => false,
        },
    };
    if running {
        State::Running
    } else {
        State::Stopped
    }
}

/// The command that starts a stopped service, for messages.
pub fn start_hint(sys: &dyn System, s: Service) -> String {
    match sys.env().os {
        Os::Linux => selected_unit(sys, s).map_or_else(
            |_| "hgl-ai client install".into(),
            |unit| format!("systemctl --user start {unit}"),
        ),
        Os::MacOs => format!(
            "launchctl kickstart gui/$(id -u)/{}",
            launchd_label(sys, s, false)
        ),
    }
}

/// Linux only: whether lingering is on, so user services survive logout.
/// `enable` runs `loginctl enable-linger` first. `None` on macOS or when unknown.
pub fn linger(sys: &dyn System, enable: bool) -> Result<Option<bool>> {
    if sys.env().os != Os::Linux {
        return Ok(None);
    }
    if enable {
        run_ok(sys, &Cmd::new("loginctl").arg("enable-linger"))?;
        if sys.dry_run() {
            return Ok(Some(true));
        }
    }
    let Ok(u) = uid(sys) else { return Ok(None) };
    let o =
        sys.query(&Cmd::new("loginctl").args(["show-user", &u, "--property=Linger", "--value"]));
    Ok(match o {
        Ok(o) if o.ok() => Some(o.stdout.trim() == "yes"),
        _ => None,
    })
}

/// A line reporting lingering, with the fix when it is off.
pub fn linger_line(state: Option<bool>) -> Option<String> {
    match state {
        Some(true) => Some("lingering: on (services survive logout)".into()),
        Some(false) => Some(
            "lingering: off; services stop at logout. Run `loginctl enable-linger` or pass --linger".into(),
        ),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use crate::sys::fake::Fake;

    #[test]
    fn service_restart_count_belongs_to_the_current_process() {
        let systemd = "MainPID=42\nNRestarts=2\n";
        assert_eq!(
            service_counter(systemd, "MainPID=", 42, "NRestarts="),
            Some(2)
        );
        assert_eq!(service_counter(systemd, "MainPID=", 43, "NRestarts="), None);
        let launchd = "\truns = 3\n\tpid = 24\n";
        assert_eq!(service_counter(launchd, "pid = ", 24, "runs = "), Some(3));
        assert_eq!(
            service_counter("\tpid = 24\n", "pid = ", 24, "runs = "),
            None
        );
    }

    fn bridge_spec() -> Spec {
        Spec {
            service: Service::Bridge,
            program: PathBuf::from("/opt/homebrew/opt/hgl-ai/bin/hgl-ai"),
            args: vec!["bridge".into(), "run".into()],
            env: vec![
                (
                    "PATH".into(),
                    "/opt/homebrew/opt/hgl-ai/bin:/usr/bin:/bin".into(),
                ),
                (
                    "HGL_AI_CONFIG".into(),
                    "/home/u/.config/hgl-ai/config.toml".into(),
                ),
            ],
            log: Some(PathBuf::from("/home/u/.local/share/hgl-ai/logs/bridge.log")),
        }
    }

    /// hgl-ai#1260: a daemon seat's OAuth token lives in a private file named by the
    /// config's `oauth_token_file`; the install never copies it into a unit or plist.
    #[test]
    fn rendered_services_carry_no_claude_token() {
        let d = tempfile::tempdir().unwrap();
        for os in [Os::Linux, Os::MacOs] {
            let f = Fake::new(&d.path().join(format!("{os:?}")), os);
            for service in [Service::Bridge, Service::Coord, Service::Console] {
                let spec = Spec::hgl_ai(service, &f, &f.env.home.join("data"));
                for text in [render_launchd(&spec), render_systemd(&spec)] {
                    assert!(!text.contains("OAUTH"), "{text}");
                    assert!(!text.contains("oauth_token"), "{text}");
                }
                let keys: Vec<_> = spec.env.iter().map(|(k, _)| k.as_str()).collect();
                assert_eq!(keys, ["PATH", "HGL_AI_CONFIG"]);
            }
        }
    }

    #[test]
    fn names() {
        assert_eq!(Service::Hub.unit(), "hgl-ai-hub.service");
        assert_eq!(Service::Coord.label(), "io.github.hhenson.hgl-ai.coord");
    }

    #[test]
    fn system_launchd_adopts_loaded_only_labels_and_keeps_builder_slots_together() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = Fake::new(dir.path(), Os::MacOs);
        f.env.install.service_namespace = "org.fixture.new".into();
        f.env.install.previous_service_namespaces = vec!["org.fixture.old".into()];
        f.on(|cmd| match cmd.line().as_str() {
            "launchctl print system/org.fixture.old.hub" => Output::success("state = running"),
            _ => Output::failure(113, ""),
        });
        assert_eq!(
            checked_launchd_label(&f, Service::Hub, true).unwrap(),
            "org.fixture.old.hub"
        );
        f.present
            .borrow_mut()
            .insert(daemon_path("org.fixture.old.builder-next"));
        assert_eq!(
            checked_launchd_label(&f, Service::Builder, true).unwrap(),
            "org.fixture.old.builder"
        );
        f.present
            .borrow_mut()
            .insert(daemon_path("org.fixture.new.hub"));
        let error = checked_launchd_label(&f, Service::Hub, true).unwrap_err();
        assert!(error.to_string().contains("multiple launchd labels"));
    }

    #[test]
    fn systemd_golden() {
        assert_eq!(
            render_systemd(&bridge_spec()),
            r#"# Written by hgl-ai; reinstalling rewrites it.
[Unit]
Description=hgl-ai bridge

[Service]
Type=notify
ExecStart=/opt/homebrew/opt/hgl-ai/bin/hgl-ai bridge run --systemd-notify
NotifyAccess=main
ExecReload=/bin/kill -HUP $MAINPID
Environment="PATH=/opt/homebrew/opt/hgl-ai/bin:/usr/bin:/bin"
Environment="HGL_AI_CONFIG=/home/u/.config/hgl-ai/config.toml"
Restart=on-failure
RestartSec=10
StandardOutput=append:/home/u/.local/share/hgl-ai/logs/bridge.log
StandardError=append:/home/u/.local/share/hgl-ai/logs/bridge.log

[Install]
WantedBy=default.target
"#
        );
        let hub = Spec::hub(
            Path::new("/my dir/nats-server"),
            Path::new("/my dir/hgl-ai"),
            Path::new("/d/nats.conf"),
            Path::new("/d"),
            Path::new("/c/config.toml"),
        );
        let text = render_systemd(&hub);
        assert!(
            text.contains(
                "ExecStart=\"/my dir/hgl-ai\" server run --nats-server \"/my dir/nats-server\" --nats-conf /d/nats.conf\n"
            ),
            "{text}"
        );
        assert!(text.contains("Environment=\"HGL_AI_CONFIG=/c/config.toml\""));
    }

    #[test]
    fn launchd_golden() {
        assert_eq!(
            render_launchd(&bridge_spec()),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.github.hhenson.hgl-ai.bridge</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/homebrew/opt/hgl-ai/bin/hgl-ai</string>
    <string>bridge</string>
    <string>run</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/opt/hgl-ai/bin:/usr/bin:/bin</string>
    <key>HGL_AI_CONFIG</key>
    <string>/home/u/.config/hgl-ai/config.toml</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>StandardOutPath</key>
  <string>/home/u/.local/share/hgl-ai/logs/bridge.log</string>
  <key>StandardErrorPath</key>
  <string>/home/u/.local/share/hgl-ai/logs/bridge.log</string>
</dict>
</plist>
"#
        );
    }

    /// System units never append to a file in the server user's home: root opens it
    /// and would follow a symlink planted there (hgl-ai#63). User units keep theirs.
    #[test]
    fn system_units_log_where_root_owns() {
        let spec = bridge_spec();
        let unit = render_systemd_system(&spec, "hgl-ai", "hgl-ai", Path::new("/var/lib/hgl-ai"));
        assert!(
            unit.contains("StandardOutput=journal\nStandardError=journal\n"),
            "{unit}"
        );
        assert!(!unit.contains("append:"), "{unit}");
        assert!(!unit.contains("/logs/"), "{unit}");
        assert!(render_systemd(&spec).contains("StandardOutput=append:/home/u/"));

        let plist = render_launchd_daemon(&spec, "_hgl-ai", Path::new("/Library/hgl-ai"));
        for key in ["StandardOutPath", "StandardErrorPath"] {
            assert!(
                plist.contains(&format!(
                    "<key>{key}</key>\n  <string>/Library/Logs/hgl-ai/bridge.log</string>"
                )),
                "{plist}"
            );
        }
        assert!(!plist.contains("/home/u/.local"), "{plist}");

        // No log file at all: the journal, or no output path.
        let none = Spec {
            log: None,
            ..bridge_spec()
        };
        assert!(render_systemd(&none).contains("StandardOutput=journal\n"));
        assert!(!render_launchd(&none).contains("StandardOutPath"));
    }

    /// A unit from before hgl-ai#63 is found without privilege.
    #[test]
    fn unsafe_system_logs_are_found() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let out = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let o = out.clone();
        f.on(move |_| Output::success(o.borrow().clone()));
        *out.borrow_mut() = "StandardOutput=append\nStandardError=append\n".into();
        assert_eq!(
            system_log_unsafe(&f, Service::Hub).as_deref(),
            Some("StandardOutput=append")
        );
        *out.borrow_mut() = "StandardOutput=journal\nStandardError=inherit\n".into();
        assert_eq!(system_log_unsafe(&f, Service::Hub), None);
        assert_eq!(
            f.cmds.borrow().last().unwrap().1.line(),
            "systemctl show -p StandardOutput,StandardError hgl-ai-hub.service"
        );
        f.on(|_| Output::failure(1, ""));
        assert_eq!(system_log_unsafe(&f, Service::Hub), None);

        let m = Fake::new(d.path(), Os::MacOs);
        let out = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let o = out.clone();
        m.on(move |_| Output::success(o.borrow().clone()));
        *out.borrow_mut() = "system/io.github.hhenson.hgl-ai.hub = {\n\
             \tstdout path = /Library/hgl-ai/.local/share/hgl-ai/logs/hub.log\n\
             \tstderr path = /Library/hgl-ai/.local/share/hgl-ai/logs/hub.log\n}\n"
            .into();
        assert_eq!(
            system_log_unsafe(&m, Service::Hub).as_deref(),
            Some("stdout path = /Library/hgl-ai/.local/share/hgl-ai/logs/hub.log")
        );
        *out.borrow_mut() = "\tstdout path = /Library/Logs/hgl-ai/hub.log\n\
             \tstderr path = /Library/Logs/hgl-ai/hub.log\n"
            .into();
        assert_eq!(system_log_unsafe(&m, Service::Hub), None);
        assert_eq!(
            system_log_hint(Os::Linux, Service::Coord),
            "`journalctl -u hgl-ai-coord.service`"
        );
        assert_eq!(
            system_log_hint(Os::MacOs, Service::Coord),
            "`sudo tail /Library/Logs/hgl-ai/coord.log`"
        );
        let hint = system_log_hint(Os::MacOs, Service::Builder);
        assert!(hint.starts_with(&format!("`tail {DAEMON_LOG_DIR}/builder.log`")));
        assert!(hint.contains(&format!("`sudo tail {DAEMON_LOG_DIR}/builder.log`")));
    }

    #[test]
    fn linux_install_and_state() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let data = f.env.home.join(".local/share/hgl-ai");
        let spec = Spec::hgl_ai(Service::Bridge, &f, &data);
        assert_eq!(spec.program, f.env.exe);
        install(&f, &spec).unwrap();
        let unit = f
            .env
            .home
            .join(".config/systemd/user/hgl-ai-bridge.service");
        assert!(
            std::fs::read_to_string(&unit)
                .unwrap()
                .contains("bridge run")
        );
        assert!(data.join("logs").is_dir());
        assert_eq!(
            f.runs(),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable hgl-ai-bridge.service",
                "systemctl --user restart hgl-ai-bridge.service",
                "systemctl --user daemon-reload",
            ]
        );
        f.on(|c| {
            if c.args.contains(&"is-active".to_string()) {
                Output::success("active\n")
            } else {
                Output::success("")
            }
        });
        assert_eq!(state(&f, Service::Bridge), State::Running);
        assert_eq!(state(&f, Service::Hub), State::NotInstalled);
        uninstall(&f, Service::Bridge).unwrap();
        assert!(!unit.exists());
        assert_eq!(state(&f, Service::Bridge), State::NotInstalled);
    }

    #[test]
    fn macos_install_uses_launchctl() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        f.on(|c| match c.args.first().map(String::as_str) {
            Some("-u") => Output::success("501\n"),
            Some("bootout") => Output::failure(3, "not loaded"),
            _ => Output::success(""),
        });
        let data = f.env.home.join(".local/share/hgl-ai");
        install(&f, &Spec::hgl_ai(Service::Coord, &f, &data)).unwrap();
        let plist = f
            .env
            .home
            .join("Library/LaunchAgents/io.github.hhenson.hgl-ai.coord.plist");
        assert!(
            std::fs::read_to_string(&plist)
                .unwrap()
                .contains("<string>coord</string>")
        );
        let runs = f.runs();
        assert_eq!(
            &runs[1..],
            [
                format!("launchctl bootstrap gui/501 {}", plist.display()),
                "launchctl enable gui/501/io.github.hhenson.hgl-ai.coord".into(),
                "launchctl kickstart -k gui/501/io.github.hhenson.hgl-ai.coord".into(),
            ]
        );
    }

    #[test]
    fn lingering() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        f.on(|c| match c.program.as_str() {
            "id" => Output::success("1000\n"),
            _ if c.args.first().map(String::as_str) == Some("show-user") => Output::success("no\n"),
            _ => Output::success(""),
        });
        assert_eq!(linger(&f, false).unwrap(), Some(false));
        assert!(f.runs().is_empty());
        linger(&f, true).unwrap();
        assert_eq!(f.runs(), ["loginctl enable-linger"]);
        assert!(linger_line(Some(false)).unwrap().contains("enable-linger"));
        let m = Fake::new(d.path(), Os::MacOs);
        assert_eq!(linger(&m, true).unwrap(), None);
    }

    /// The user a system service runs as, and its `HOME`, read without privilege on
    /// either OS.
    #[test]
    fn a_system_service_account() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        f.on(|c| match c.args.last().map(String::as_str) {
            Some("hgl-ai-hub.service") => Output::success(
                "LoadState=loaded\nEnvironment=HOME=/srv/hgl PATH=/usr/bin:/bin\nUser=hgl-ai\n",
            ),
            Some("hgl-ai-coord.service") => {
                Output::success("LoadState=loaded\nEnvironment=\nUser=agents\n")
            }
            Some("hgl-ai-console.service") => Output::success("LoadState=loaded\nUser=\n"),
            _ => Output::success("LoadState=not-found\nUser=\n"),
        });
        assert_eq!(
            system_account(&f, Service::Hub),
            Some(("hgl-ai".into(), Some("/srv/hgl".into())))
        );
        assert_eq!(
            system_account(&f, Service::Coord),
            Some(("agents".into(), None)),
            "no HOME="
        );
        assert_eq!(system_account(&f, Service::Console), None, "no User=");
        assert_eq!(system_account(&f, Service::Bridge), None, "not installed");
        let m = Fake::new(d.path(), Os::MacOs);
        m.on(|c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            let hub = "/Library/LaunchDaemons/io.github.hhenson.hgl-ai.hub.plist";
            match a.as_slice() {
                ["-extract", "UserName", "raw", "-o", "-", p] if *p == hub => {
                    Output::success("hgl-ai\n")
                }
                ["-extract", "EnvironmentVariables.HOME", "raw", "-o", "-", p] if *p == hub => {
                    Output::success("/Library/hgl-ai\n")
                }
                _ => Output::failure(1, "No value at that key path or invalid key path"),
            }
        });
        assert_eq!(
            system_account(&m, Service::Hub),
            Some(("hgl-ai".into(), Some("/Library/hgl-ai".into())))
        );
        assert_eq!(system_account(&m, Service::Coord), None);
        assert!(f.runs().is_empty() && m.runs().is_empty());
    }

    /// The `PATH` the bridge's unit or agent records, as `install_service` writes it.
    #[test]
    fn a_recorded_path() {
        let d = tempfile::tempdir().unwrap();
        for os in [Os::Linux, Os::MacOs] {
            let f = Fake::new(&d.path().join(format!("{os:?}")), os);
            assert_eq!(recorded_path(&f, Service::Bridge), None, "not installed");
            let mut spec = Spec::hgl_ai(Service::Bridge, &f, &f.env.home.join("data"));
            spec.env[0].1 = "/opt/a&b/bin:/usr/bin".into();
            let text = match os {
                Os::Linux => render_systemd(&spec),
                Os::MacOs => render_launchd(&spec),
            };
            let p = unit_path(&f, Service::Bridge);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            assert_eq!(
                recorded_path(&f, Service::Bridge).as_deref(),
                Some("/opt/a&b/bin:/usr/bin"),
                "{os:?}"
            );
        }
    }

    /// hgl-ai#713: a unit's environment as systemd gives it, drop-ins after the unit in
    /// name order, a later assignment winning and an empty one clearing the list.
    #[test]
    fn a_units_environment_follows_its_dropins() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let mut spec = Spec::hgl_ai(Service::Bridge, &f, &f.env.home.join("data"));
        spec.env[0].1 = "/a%b:/usr/bin".into();
        let unit = unit_path(&f, Service::Bridge);
        f.write(&unit, render_systemd(&spec).as_bytes(), 0o644)
            .unwrap();
        let env = |only| systemd_environment(&f, &unit, only).unwrap();
        assert_eq!(env(false)["PATH"], "/a%b:/usr/bin");
        assert!(env(true).is_empty());
        let dropins = unit.with_file_name("hgl-ai-bridge.service.d");
        f.write(
            &dropins.join("50-toolchain.conf"),
            b"# operator\n[Unit]\nEnvironment=IGNORED=1\n[Service]\n\
              Environment=PATH=%h/.local/bin:/usr/bin \"SDK=/opt/my sdk\" 'Q=a\\'b'\n",
            0o644,
        )
        .unwrap();
        f.write(
            &dropins.join("10-early.conf"),
            b"[Service]\nEnvironment=PATH=/early\n",
            0o644,
        )
        .unwrap();
        f.write(
            &dropins.join("70-off.conf.disabled"),
            b"[Service]\nEnvironment=X=1\n",
            0o644,
        )
        .unwrap();
        let home = f.env.home.display().to_string();
        let all = env(false);
        assert_eq!(all["PATH"], format!("{home}/.local/bin:/usr/bin"));
        assert_eq!(all["SDK"], "/opt/my sdk");
        assert_eq!(all["Q"], "a'b");
        assert!(!all.contains_key("IGNORED") && !all.contains_key("X"));
        assert_eq!(
            recorded_path(&f, Service::Bridge),
            Some(format!("{home}/.local/bin:/usr/bin"))
        );
        f.write(
            &dropins.join("80-reset.conf"),
            b"[Service]\nEnvironment=\n",
            0o644,
        )
        .unwrap();
        assert!(env(false).is_empty());
        assert_eq!(recorded_path(&f, Service::Bridge), None);
    }

    /// A plain `sudo -u NAME` leaves `XDG_RUNTIME_DIR` unset: `systemctl --user` is
    /// pointed at `/run/user/<uid>` when it exists, and left alone otherwise.
    #[test]
    fn user_state_without_a_session() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Fake::new(d.path(), Os::Linux);
        let unit = unit_path(&f, Service::Bridge);
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "").unwrap();
        let run = d.path().join("run/user");
        f.env.runtime_root = Some(run.clone());
        f.on(|c| match c.program.as_str() {
            "id" => Output::success("1000\n"),
            _ if c.env.iter().any(|(k, _)| k == "XDG_RUNTIME_DIR") => Output::success("active\n"),
            _ => Output::failure(3, "Failed to connect to bus: No medium found"),
        });
        assert_eq!(
            state(&f, Service::Bridge),
            State::Stopped,
            "no /run/user/1000"
        );
        std::fs::create_dir_all(run.join("1000")).unwrap();
        assert_eq!(state(&f, Service::Bridge), State::Running);
        let q = f.cmds.borrow();
        let (_, c) = q.iter().rfind(|(_, c)| c.program == "systemctl").unwrap();
        let dir = run.join("1000").display().to_string();
        assert!(
            c.env.contains(&("XDG_RUNTIME_DIR".into(), dir.clone())),
            "{c:?}"
        );
        assert!(
            c.env.contains(&(
                "DBUS_SESSION_BUS_ADDRESS".into(),
                format!("unix:path={dir}/bus")
            )),
            "{c:?}"
        );
    }

    /// Only the hub in the pid file, run as `nats-server -c CONF` with this CONF, gets
    /// SIGHUP; another NATS server, a second `-c`, other flags, a look-alike or an
    /// unidentifiable pid gets nothing (hgl-ai#407).
    #[test]
    fn a_reload_signals_only_the_configured_hub() {
        use crate::sys::Identity;
        let d = crate::sys::fake::canonical_tempdir();
        let f = Fake::new(d.path(), Os::MacOs);
        let home = &f.env.home;
        let store = home.join("nats");
        let conf = home.join("nats.conf");
        let other = home.join("other.conf");
        let link = home.join("nats-link.conf");
        std::fs::create_dir_all(&store).unwrap();
        for p in [&conf, &other] {
            std::fs::write(p, "").unwrap();
        }
        std::os::unix::fs::symlink(&conf, &link).unwrap();
        let pid_file = crate::nats::pid_path(&store);
        assert!(!reload_hub(&f, &conf, &store).unwrap(), "no pid file");
        let run = |exe: &str, args: &[&Path]| Identity {
            exe: exe.into(),
            args: std::iter::once(Path::new("nats-server"))
                .chain(args.iter().copied())
                .map(|a| a.as_os_str().to_owned())
                .collect(),
        };
        let bin = "/opt/homebrew/Cellar/nats-server/2.15.3/bin/nats-server";
        let c = Path::new("-c");
        let mut procs = f.procs.borrow_mut();
        procs.insert(4242, run(bin, &[c, &conf]));
        // The configuration through a link resolves to the same file.
        procs.insert(4243, run(bin, &[c, &link]));
        // Another hub on this host, with its own configuration.
        procs.insert(5151, run(bin, &[c, &other]));
        // The hub's configuration first, another one last: nats-server takes the last.
        procs.insert(5152, run(bin, &[c, &conf, c, &other]));
        procs.insert(
            5153,
            run(bin, &[c, &conf, Path::new("-p"), Path::new("4333")]),
        );
        procs.insert(5154, run(bin, &[Path::new("--config"), &conf]));
        procs.insert(5155, run(bin, &[c]));
        procs.insert(5156, run(bin, &[c, Path::new("nats.conf")]));
        // Look-alikes, and a binary replaced under the running hub (Linux).
        procs.insert(6161, run("/tmp/not-nats-server", &[c, &conf]));
        procs.insert(6162, run("/bin/sleep", &[c, &conf]));
        procs.insert(6163, run("/usr/bin/nats-server (deleted)", &[c, &conf]));
        procs.insert(1, run(bin, &[c, &conf]));
        drop(procs);
        for refused in [
            "",
            "5151",
            "5152",
            "5153",
            "5154",
            "5155",
            "5156",
            "6161",
            "6162",
            "6163",
            "7171",
            "0",
            "1",
            "-1",
            "+4242",
            "4242 5151",
            "4242x",
            "99999999999",
        ] {
            std::fs::write(&pid_file, format!("{refused}\n")).unwrap();
            assert!(!reload_hub(&f, &conf, &store).unwrap(), "{refused:?}");
        }
        assert_eq!(f.runs(), Vec::<String>::new(), "nothing signalled");
        for (text, pid) in [(" 4242\n", 4242), ("4243", 4243)] {
            std::fs::write(&pid_file, text).unwrap();
            assert!(reload_hub(&f, &conf, &store).unwrap(), "{text:?}");
            assert_eq!(
                f.runs().last().unwrap(),
                &format!("signal {} {pid}", libc::SIGHUP)
            );
        }
        // A dry run checks the process and signals nothing.
        let before = f.runs().len();
        assert!(reload_hub(&crate::DryRun::new(&f), &conf, &store).unwrap());
        assert_eq!(f.runs().len(), before);
        assert!(f.output().contains("would send signal"));
    }
}

//! Owner-run installation of the macOS bridge and builder LaunchDaemons.

use std::fmt::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};

use super::ClientOpts;
use crate::service::{self, Service, Slot, Spec, daemon_pair};
use crate::sys::shell_quote;
use crate::{Cmd, Result, System, other};

const ACCOUNT_STEPS: &str = include_str!("../macos-account.sh");
const STEPS: &str = concat!(
    include_str!("../macos-launchd.sh"),
    include_str!("macos-install.sh")
);
pub(crate) const OWNER_KEY: &str = "HGL_AI_CLIENT_OWNER";
const SYSTEM_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// The internal first argument of the hgl-ai binary that runs [`install_lock`].
pub const INSTALL_LOCK_ARG: &str = "__install-lock";

/// `__install-lock DIR`: take DIR's exclusive lock without waiting and become
/// `/bin/sh -eu`, which keeps it until its processes exit. Returns only on failure.
pub fn install_lock(args: impl IntoIterator<Item = std::ffi::OsString>) -> i32 {
    let fail = |why: String| {
        eprintln!("hgl-ai: {why}");
        1
    };
    let Some(dir) = args.into_iter().next() else {
        return fail("no directory to lock".into());
    };
    let dir = match std::fs::File::open(&dir) {
        Ok(file) => file,
        Err(e) => return fail(format!("open {}: {e}", Path::new(&dir).display())),
    };
    if let Err(e) = dir.try_lock() {
        return fail(format!("another service install is active: {e}"));
    }
    // The shell inherits the descriptor, and so the lock.
    if let Err(e) = rustix::io::fcntl_setfd(&dir, rustix::io::FdFlags::empty()) {
        return fail(format!("cannot retain lock: {e}"));
    }
    let e = std::process::Command::new("/bin/sh").arg("-eu").exec();
    fail(format!("cannot run install: {e}"))
}

// Hold the same kernel lock through account lookup, migration and bootstrap, even
// when the owner applies a previously printed script. Process exit releases it.
pub(crate) fn locked(exe: &str) -> String {
    format!(
        "{} {INSTALL_LOCK_ARG} /Library/LaunchDaemons <<'HGL_CLIENT_INSTALL'",
        shell_quote(exe)
    )
}

pub(crate) use hgl_ai_config::install::account_name;

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.contains(char::is_control))
        .ok_or_else(|| other("invalid path for macOS client installation"))
}

struct Account<'a> {
    name: &'a str,
    home: PathBuf,
    service: Service,
    paths: hgl_ai_config::AccountPaths,
}

impl<'a> Account<'a> {
    fn new(
        sys: &dyn System,
        name: &'a str,
        service: Service,
        owner: &str,
        configured_home: Option<&Path>,
    ) -> Result<Self> {
        if !account_name(name) || name == "root" || name == owner {
            return Err(other(
                "use a dedicated non-admin account for each client daemon",
            ));
        }
        let home = configured_home
            .map(Path::to_path_buf)
            .or_else(|| crate::system::home_of(sys, name))
            .unwrap_or_else(|| PathBuf::from("/Library").join(name));
        if !hgl_ai_config::install::account_home(&home) {
            return Err(other("invalid macOS client account home"));
        }
        path_arg(&home)?;
        Ok(Self {
            paths: sys.env().install.target_paths.for_home(&home),
            name,
            home,
            service,
        })
    }

    fn path(&self, exe: &str) -> String {
        let bin = Path::new(exe).parent().expect("absolute executable path");
        format!(
            "{}/.local/bin:{}:{SYSTEM_PATH}",
            self.home.display(),
            bin.display()
        )
    }

    fn plan_configuration(
        &self,
        preflight: &mut String,
        sys: &dyn System,
        exe: &str,
        o: &ClientOpts,
        token: Option<&str>,
        builder: Option<&str>,
    ) -> Result<String> {
        let home = path_arg(&self.home)?;
        let dir = self.paths.config_dir(&self.home);
        let dest = dir.join("hub.token");
        let source = token
            .map(|t| std::path::absolute(sys.env().expand(t)).map_err(crate::io_at(Path::new(t))))
            .transpose()?;
        let source = source.filter(|p| p != &dest);
        let token_path = if source.is_some() {
            "-"
        } else {
            path_arg(&dest)?
        };
        let path = self.path(exe);
        let mut as_role = Cmd::new("sudo")
            .args(["-u", self.name, "/usr/bin/env", "-i"])
            .arg(format!("HOME={home}"))
            .arg(format!("USER={}", self.name))
            .arg(format!("LOGNAME={}", self.name))
            .arg(format!("PATH={path}"));
        as_role = as_role.arg(format!(
            "HGL_AI_CONFIG={}",
            path_arg(&dir.join("config.toml"))?
        ));
        for (key, value) in self.paths.overrides() {
            as_role = as_role.arg(format!("{key}={}", path_arg(value)?));
        }
        let mut cmd = Cmd::new(exe).args([
            "client",
            "configure-daemon",
            "--hub",
            &o.hub,
            "--host",
            &o.host,
            "--token-file",
            token_path,
        ]);
        if self.service == Service::Builder {
            cmd = cmd.arg("--builder");
        } else {
            if let Some(user) = builder {
                cmd = cmd.args(["--builder-user", user]);
            }
            if let Some(work) = &o.work_root {
                cmd = cmd.args(["--work-root", path_arg(Path::new(work))?]);
            }
        }
        // Supplied files are opened by the owner, installed copies by the role.
        // Authenticate both before creating accounts or replacing either service.
        let input = if let Some(source) = source {
            let path = shell_quote(path_arg(&source)?);
            writeln!(
                preflight,
                "[ -f {path} ] && [ -r {path} ] || fail 'cannot read supplied {} credential'",
                self.service.short()
            )
            .unwrap();
            writeln!(preflight, "{cmd} --check-credential < {path}").unwrap();
            path
        } else {
            let flag = if self.service == Service::Builder {
                "--builder-token-file"
            } else {
                "--token-file"
            };
            let name = self.name;
            let path = shell_quote(path_arg(&dest)?);
            writeln!(preflight, "id -u {name} >/dev/null 2>&1 && sudo -u {name} test -f {path} && sudo -u {name} test -r {path} || fail 'supply {flag} for the {}'", self.service.short()).unwrap();
            writeln!(
                preflight,
                "(cd / && {as_role} {cmd} --check-credential) < /dev/null"
            )
            .unwrap();
            "/dev/null".into()
        };
        Ok(format!("(cd / && {as_role} {cmd}) < {input}\n"))
    }

    fn daemon(&self, script: &mut String, exe: &str, owner: &str, label: &str) {
        let config = self.paths.config_dir(&self.home).join("config.toml");
        let mut args = vec![
            self.service.short().into(),
            "run".into(),
            "--require-seatbelt".into(),
        ];
        if self.service == Service::Bridge {
            args.push("--daemon".into());
            args.push("--record-sign-in".into());
        }
        let spec = Spec {
            service: self.service,
            program: exe.into(),
            args,
            env: vec![
                ("PATH".into(), self.path(exe)),
                ("HGL_AI_CONFIG".into(), config.display().to_string()),
                (OWNER_KEY.into(), owner.into()),
            ]
            .into_iter()
            .chain(
                self.paths
                    .overrides()
                    .map(|(key, p)| (key.into(), p.display().to_string())),
            )
            .collect(),
            log: None,
        };
        let data = self.paths.data_dir(&self.home);
        for slot in [Slot::A, Slot::B] {
            let plist = daemon_pair::render(&spec, label, slot, self.name, &self.home, &data);
            write_plist_function(script, self.service, slot, &plist);
        }
        let short = self.service.short();
        script.push_str(&daemon_pair::script_account(self.service, self.name, &data));
        writeln!(script, "pair_busy=${short}_busy\npair_daemon").unwrap();
    }
}

fn write_plist_function(script: &mut String, service: Service, slot: Slot, plist: &str) {
    writeln!(
        script,
        "{}_plist_{}() {{\n    cat <<'HGL_PLIST'\n{plist}HGL_PLIST\n}}",
        service.short(),
        slot.letter()
    )
    .unwrap();
}

pub(super) fn validate_options(o: &ClientOpts) -> Result<()> {
    // The script and its confirmation must never contain inline credentials.
    if !o.hub.split_once("://").is_some_and(|(scheme, address)| {
        matches!(scheme, "nats" | "tls" | "ws" | "wss")
            && !address.is_empty()
            && address.len() <= 1024
            && address
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_:[]/".contains(&c))
    }) {
        return Err(other("use a hub URL without inline credentials"));
    }
    hgl_ai_config::Config::new(&o.host)
        .validate()
        .map_err(|_| other("invalid host label"))?;
    Ok(())
}

pub fn install(
    sys: &dyn System,
    o: &ClientOpts,
    user: Option<&str>,
    builder_token: Option<&str>,
    print_only: bool,
) -> Result<()> {
    validate_options(o)?;
    let owner = crate::doctor::user_name(sys)
        .filter(|s| account_name(s) && s != "root")
        .ok_or_else(|| other("run macOS client install as the owner, from their login"))?;
    let owner_home =
        crate::system::home_of(sys, &owner).ok_or_else(|| other("cannot find the owner's home"))?;
    let profile = &sys.env().install;
    let bridge_label = service::checked_launchd_label(sys, Service::Bridge, true)?;
    let builder_label = service::checked_launchd_label(sys, Service::Builder, true)?;
    let bridge_installed = service::daemon_property(sys, Service::Bridge, "UserName");
    let builder_installed = service::daemon_property(sys, Service::Builder, "UserName");
    let bridge_user = user
        .or(bridge_installed.as_deref())
        .unwrap_or(&profile.macos_bridge.user);
    let builder_user = o
        .builder_user
        .as_deref()
        .or(builder_installed.as_deref())
        .unwrap_or(&profile.macos_builder.user);
    let bridge = Account::new(
        sys,
        bridge_user,
        Service::Bridge,
        &owner,
        (bridge_user == profile.macos_bridge.user && bridge_installed.is_none())
            .then_some(profile.macos_bridge.home.as_path()),
    )?;
    let builder = o
        .builder
        .then(|| {
            Account::new(
                sys,
                builder_user,
                Service::Builder,
                &owner,
                (builder_user == profile.macos_builder.user && builder_installed.is_none())
                    .then_some(profile.macos_builder.home.as_path()),
            )
        })
        .transpose()?;
    if builder
        .as_ref()
        .is_some_and(|b| b.name == bridge.name || b.home == bridge.home)
    {
        return Err(other("use separate bridge and builder accounts and homes"));
    }
    let exe = sys.env().service_exe(sys);
    if !exe.is_absolute() || exe.file_name().is_none() || exe.starts_with(&owner_home) {
        return Err(other(
            "install hgl-ai in a shared executable directory, accessible to both role accounts",
        ));
    }
    let exe = path_arg(&exe)?;
    let mut script = format!(
        "#!/bin/sh\n{}\n{ACCOUNT_STEPS}\n{STEPS}\n{}{}owner_home={}\n",
        locked(exe),
        daemon_pair::script_vars(Service::Bridge, &bridge_label),
        daemon_pair::script_vars(Service::Builder, &builder_label),
        shell_quote(path_arg(&owner_home)?)
    );
    writeln!(
        script,
        "[ \"$(id -un)\" = {} ] || fail 'run this script as the installing owner'",
        shell_quote(&owner)
    )
    .unwrap();
    script.push_str("registered=$(dscl . -read \"/Users/$(id -un)\" NFSHomeDirectory)\n");
    script.push_str("[ \"$registered\" = \"NFSHomeDirectory: $owner_home\" ] && [ -d \"$owner_home\" ] || fail 'owner home changed'\n");
    let labels = |service: Service| profile.namespaces().map(move |ns| service.label_in(ns));
    let server_labels = [
        Service::Hub,
        Service::Coord,
        Service::Console,
        Service::Slack,
        Service::Scheduler,
    ]
    .into_iter()
    .flat_map(labels)
    .collect::<Vec<_>>()
    .join(" ");
    let agent_labels = [Service::Bridge, Service::Builder]
        .into_iter()
        .flat_map(labels)
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(
        script,
        "server_labels={}\nagent_labels={}",
        shell_quote(&server_labels),
        shell_quote(&agent_labels)
    )
    .unwrap();
    verify_namespace(&mut script, sys, Service::Bridge, &bridge_label);
    verify_namespace(&mut script, sys, Service::Builder, &builder_label);
    for (base, implicit) in [
        (&bridge_label, user.is_none().then_some(bridge.name)),
        (
            &builder_label,
            builder
                .as_ref()
                .filter(|_| o.builder_user.is_none())
                .map(|b| b.name),
        ),
    ] {
        for slot in [Slot::A, Slot::B] {
            let label = daemon_pair::label(base, slot);
            writeln!(
                script,
                "verify_daemon {label} {}",
                shell_quote(implicit.unwrap_or_default())
            )
            .unwrap();
        }
    }
    let accounts = || std::iter::once(&bridge).chain(builder.iter());
    script.push_str("for_accounts() {\n");
    for account in accounts() {
        writeln!(
            script,
            "  \"$1\" {} {}",
            account.name,
            shell_quote(path_arg(&account.home)?)
        )
        .unwrap();
    }
    script.push_str("}\nfor_accounts check_account\n");
    let separate = builder
        .as_ref()
        .map(|b| format!("separate_accounts {} {}\n", bridge.name, b.name))
        .unwrap_or_default();
    script.push_str(&separate);
    writeln!(script, "check_log_directory {}", service::DAEMON_LOG_DIR).unwrap();
    let mut logs = format!("log_directory {}\n", service::DAEMON_LOG_DIR);
    for account in accounts() {
        let log =
            service::system_log_path(crate::Os::MacOs, account.service).expect("macOS daemon log");
        writeln!(script, "check_log {}", log.display()).unwrap();
        writeln!(
            logs,
            "job_log {} {} {}",
            account.name,
            log.display(),
            account.service.short()
        )
        .unwrap();
    }
    for label in [&bridge_label, &builder_label] {
        writeln!(
            script,
            "loaded gui/\"$(id -u)\"/{label} || :\nloaded system/{label} || :\nloaded system/{} || :",
            daemon_pair::label(label, Slot::B)
        )
        .unwrap();
    }

    let mut configure = bridge.plan_configuration(
        &mut script,
        sys,
        exe,
        o,
        Some(&o.token_file),
        builder.as_ref().map(|b| b.name),
    )?;
    if let Some(b) = &builder {
        configure.push_str(&b.plan_configuration(&mut script, sys, exe, o, builder_token, None)?);
    }
    // Finish or undo interrupted handovers before writing new configuration.
    for account in accounts() {
        script.push_str(&daemon_pair::script_account(
            account.service,
            account.name,
            &account.paths.data_dir(&account.home),
        ));
        writeln!(
            script,
            "pair_prepare\n{}_busy=$pair_busy",
            account.service.short()
        )
        .unwrap();
    }
    script.push_str("for_accounts create_account\n");
    script.push_str(&separate);
    script.push_str("for_accounts prepare_home\n");
    script.push_str(&configure);
    script.push_str(&logs);
    script.push_str("retire_agents\n");
    if builder.is_none() {
        script.push_str("builder_pair\npair_remove\n");
    }
    for account in accounts() {
        let label = if account.service == Service::Bridge {
            &bridge_label
        } else {
            &builder_label
        };
        account.daemon(&mut script, exe, &owner, label);
    }
    apply(sys, script, print_only, Some(&o.hub))
}

// A saved script must recheck alternate labels under the installation lock.
pub(crate) fn verify_namespace(
    script: &mut String,
    sys: &dyn System,
    service: Service,
    selected: &str,
) {
    for label in sys
        .env()
        .install
        .namespaces()
        .map(|ns| service.label_in(ns))
    {
        if label != selected {
            writeln!(
                script,
                "reject_other_label {label} {}",
                service::daemon_path(&label).display()
            )
            .unwrap();
            if daemon_pair::paired(service) {
                let next = daemon_pair::label(&label, Slot::B);
                writeln!(
                    script,
                    "reject_other_label {next} {}",
                    service::daemon_path(&next).display()
                )
                .unwrap();
            }
        }
    }
}

fn apply(sys: &dyn System, script: String, print_only: bool, hub: Option<&str>) -> Result<()> {
    let (action, preview_flag) = if hub.is_some() {
        ("client install", "--print-root-steps")
    } else {
        ("client uninstall", "--dry-run")
    };
    apply_as(sys, script, print_only, action, preview_flag, hub)
}

fn apply_as(
    sys: &dyn System,
    mut script: String,
    print_only: bool,
    action: &str,
    preview_flag: &str,
    hub: Option<&str>,
) -> Result<()> {
    script.push_str("HGL_CLIENT_INSTALL");
    sys.say(&script);
    if print_only {
        return Ok(());
    }
    if !sys.confirm(&format!("Run these macOS {action} steps?")) {
        return Err(other(format!("{action} cancelled")));
    }
    let output = sys
        .run(&Cmd::new("/bin/sh").args(["-c", &script]).terminal())
        .map_err(|_| other(format!("cannot run macOS {action} script")))?;
    if output.code == Some(10)
        && let Some(url) = hub
    {
        return Err(hgl_ai_bus::BusError::Unreachable {
            url: url.to_owned(),
            reason: "daemon account could not connect".into(),
        }
        .into());
    }
    if !output.ok() {
        // sudo and the configured programs may write private information to stderr.
        return Err(other(format!(
            "macOS {action} failed ({}). Use {preview_flag} to review the steps",
            output.status_text()
        )));
    }
    Ok(())
}

/// Whether any client LaunchDaemon plist is installed.
pub fn present(sys: &dyn System) -> bool {
    [Service::Bridge, Service::Builder]
        .into_iter()
        .any(|service| {
            let base = service::launchd_label(sys, service, true);
            [Slot::A, Slot::B]
                .into_iter()
                .any(|slot| sys.exists(&daemon_pair::plist(&base, slot)))
        })
}

/// Remove managed daemons and clean files only inside their own accounts.
pub fn uninstall(sys: &dyn System, purge: bool, print_only: bool) -> Result<()> {
    let builder_label = service::checked_launchd_label(sys, Service::Builder, true)?;
    let bridge_label = service::checked_launchd_label(sys, Service::Bridge, true)?;
    let exe = sys.env().service_exe(sys);
    let lock = locked(path_arg(&exe)?);
    let mut script = format!("#!/bin/sh\n{lock}\n{ACCOUNT_STEPS}\n{STEPS}\n");
    verify_namespace(&mut script, sys, Service::Builder, &builder_label);
    verify_namespace(&mut script, sys, Service::Bridge, &bridge_label);
    for (service, base, slot) in [
        (Service::Builder, &builder_label, Slot::A),
        (Service::Builder, &builder_label, Slot::B),
        (Service::Bridge, &bridge_label, Slot::A),
        (Service::Bridge, &bridge_label, Slot::B),
    ] {
        let label = daemon_pair::label(base, slot);
        let plist = daemon_pair::plist(base, slot);
        let dest = path_arg(&plist)?;
        // Read identities under the same lock as installation. A partial
        // uninstall keeps its plist until the role user's cleanup succeeds.
        writeln!(script, "if [ -f {dest} ]; then").unwrap();
        writeln!(
            script,
            "  owner=$(plutil -extract EnvironmentVariables.{OWNER_KEY} raw -o - {dest})"
        )
        .unwrap();
        script.push_str(
            "  [ \"$(id -un)\" = \"$owner\" ] || fail 'run uninstall as the installing owner'\n",
        );
        writeln!(script, "  role=$(plutil -extract UserName raw -o - {dest})").unwrap();
        writeln!(
            script,
            "  home=$(plutil -extract EnvironmentVariables.HOME raw -o - {dest})"
        )
        .unwrap();
        script.push_str("  role_uid=$(id -u \"$role\"); [ \"$role_uid\" != 0 ] && [ \"$role_uid\" != \"$(id -u)\" ] || fail 'unsafe daemon UID'\n");
        writeln!(script, "  unload system/{label}").unwrap();
        let legacy = hgl_ai_config::AccountPaths::default().data_dir(Path::new("$home"));
        writeln!(script, "  xdg=$(plutil -extract EnvironmentVariables.XDG_DATA_HOME raw -o - {dest} 2>/dev/null) || xdg=''").unwrap();
        writeln!(
            script,
            "  if [ -n \"$xdg\" ]; then data=\"$xdg/hgl-ai\"; else data=\"{}\"; fi",
            legacy.display()
        )
        .unwrap();
        let ready = daemon_pair::ready_file(service, Path::new("$data"), slot);
        writeln!(script, "  sudo -u \"$role\" rm -f \"{}\"", ready.display()).unwrap();
        if service == Service::Bridge {
            for rt in hgl_ai_proto::Runtime::ALL {
                let native = hgl_ai_config::account_paths::runtime(*rt);
                let subdir = Path::new(&native.home).join(&native.skills).join("hgl-ai");
                writeln!(
                    script,
                    "  sudo -u \"$role\" rm -rf \"$home/{}\"",
                    subdir.display()
                )
                .unwrap();
            }
        }
        if purge {
            writeln!(
                script,
                "  config=$(plutil -extract EnvironmentVariables.HGL_AI_CONFIG raw -o - {dest})"
            )
            .unwrap();
            script.push_str("  sudo -u \"$role\" rm -f \"$config\" \"${config%/*}/hub.token\"\n");
        }
        writeln!(script, "  sudo rm -f {dest}\nfi").unwrap();
    }
    for service in [Service::Builder, Service::Bridge] {
        let journal = daemon_pair::journal_path(service);
        writeln!(
            script,
            "sudo rm -f {}",
            shell_quote(&journal.display().to_string())
        )
        .unwrap();
    }
    apply(sys, script, print_only, None)
}

/// Hand over to the other LaunchDaemon using the selected slot's plist. Run as
/// the installing owner. `print_only` prints the root steps.
pub fn handover(sys: &dyn System, service: Service, print_only: bool) -> Result<()> {
    if !daemon_pair::paired(service) {
        return Err(other("handover requires a paired client LaunchDaemon"));
    }
    let short = service.short();
    let action = format!("{short} handover");
    let journal = daemon_pair::journal_path(service);
    let slot = match sys.read_to_string(&journal) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(other(format!(
                "this {short} was installed without a second daemon; rerun `hgl-ai client install` to enable handover",
            )));
        }
        Err(e) => return Err(crate::io_at(&journal)(e)),
        Ok(text) => Slot::parse(text.trim()).ok_or_else(|| {
            other(format!(
                "an interrupted {short} handover needs recovery by `hgl-ai client install`"
            ))
        })?,
    };
    let base = service::checked_launchd_label(sys, service, true)?;
    let plist = daemon_pair::plist(&base, slot);
    let text = sys.read_to_string(&plist).map_err(crate::io_at(&plist))?;
    if !text.ends_with('\n')
        || text
            .lines()
            .any(|line| matches!(line, "HGL_PLIST" | "HGL_CLIENT_INSTALL"))
    {
        return Err(other(format!(
            "invalid {short} plist; rerun `hgl-ai client install`"
        )));
    }
    let role = service::plist_property(sys, &plist, "UserName")
        .filter(|u| account_name(u))
        .ok_or_else(|| other(format!("cannot read the {short} daemon's UserName")))?;
    let home = service::plist_property(sys, &plist, "EnvironmentVariables.HOME")
        .map(PathBuf::from)
        .ok_or_else(|| other(format!("cannot read the {short} daemon's HOME")))?;
    path_arg(&home)?;
    let paths = hgl_ai_config::AccountPaths::capture(|key| {
        (key == "XDG_DATA_HOME")
            .then(|| service::plist_property(sys, &plist, "EnvironmentVariables.XDG_DATA_HOME"))
            .flatten()
            .map(Into::into)
    });
    let data = paths.data_dir(&home);
    let standby = daemon_pair::retarget(&text, service, &base, slot, &data)?;
    let mut script = format!(
        "#!/bin/sh\n{}\n{ACCOUNT_STEPS}\n{STEPS}\n{}{}",
        locked(path_arg(&sys.env().service_exe(sys))?),
        daemon_pair::script_vars(service, &base),
        daemon_pair::script_account(service, &role, &data)
    );
    verify_namespace(&mut script, sys, service, &base);
    for s in [Slot::A, Slot::B] {
        // The plists' owner is the one running this.
        writeln!(
            script,
            "verify_daemon {} {role}",
            daemon_pair::label(&base, s)
        )
        .unwrap();
    }
    let selected = daemon_pair::label(&base, slot);
    writeln!(
        script,
        "[ \"$(pair_read_journal)\" = {} ] || fail 'the selected {short} daemon changed; rerun hgl-ai {action}'",
        slot.letter()
    )
    .unwrap();
    script.push_str("pair_prepare\n");
    writeln!(
        script,
        "[ -z \"$pair_busy\" ] || fail 'a {short} handover is in progress'"
    )
    .unwrap();
    writeln!(
        script,
        "[ -n \"$(daemon_pid {selected})\" ] || fail 'the {short} ({selected}) is not running; start it with sudo launchctl kickstart system/{selected}'"
    )
    .unwrap();
    for (s, text) in [(slot, &text), (slot.other(), &standby)] {
        write_plist_function(&mut script, service, s, text);
    }
    writeln!(script, "{short}_plist_{} | cmp -s - \"$(plist_path {selected})\" || fail 'the selected {short} plist changed; rerun hgl-ai {action}'", slot.letter()).unwrap();
    script.push_str("pair_daemon handover\n");
    apply_as(sys, script, print_only, &action, "--dry-run", None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fake::Fake;
    use crate::{Os, Output};
    #[cfg(feature = "integration-tests")]
    use std::{fs, process::Command};

    #[test]
    fn uninstall_failure_names_its_preview_flag_and_omits_process_output() {
        let dir = tempfile::tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::MacOs);
        f.on(|_| Output::failure(1, "private subprocess output"));
        let error = uninstall(&f, false, false).unwrap_err().to_string();
        assert!(
            f.output()
                .contains("Run these macOS client uninstall steps?")
        );
        assert!(error.contains("client uninstall failed") && error.contains("--dry-run"));
        assert!(!error.contains("private subprocess output"));
    }

    /// What a redirected script runs for its lock, with the directory after `--`;
    /// nothing in an ordinary run.
    #[test]
    fn lock_helper() {
        let mut args = std::env::args_os().skip_while(|a| a != "--");
        if args.next().is_some() {
            std::process::exit(install_lock(args));
        }
    }

    /// Redirect system paths of a printed script into the fixture. The fixture path itself
    /// is held aside: a builder whose scratch lives under /Library (mac256 runs steps in
    /// /Library/_hgl-build/...) would otherwise have its own path rewritten a second time.
    /// The shell still executes the emitted account checks, redirections, lock, plist
    /// writes and migration.
    #[cfg(feature = "integration-tests")]
    fn redirect(script: &str, fixture: &Path) -> String {
        const HELD: &str = "@fixture@";
        let fixture_text = fixture.to_str().unwrap();
        script
            // This test binary runs `install_lock`, as the hgl-ai binary does.
            .replace(
                "/usr/local/bin/hgl-ai __install-lock /Library/LaunchDaemons",
                "@lock@ /Library/LaunchDaemons",
            )
            .replace(
                "/usr/local/bin/hgl-ai client configure-daemon",
                "fixture_configure",
            )
            .replace(fixture_text, HELD)
            .replace("/Library/", &format!("{HELD}/Library/"))
            .replace(
                &format!("$owner_home{HELD}/Library/"),
                "$owner_home/Library/",
            )
            .replace(HELD, fixture_text)
            .replace(
                "@lock@ ",
                &format!(
                    "{} --exact client::macos::tests::lock_helper --nocapture -- ",
                    shell_quote(std::env::current_exe().unwrap().to_str().unwrap())
                ),
            )
            .replace(
                "export PATH",
                &format!(
                    "export PATH\nfixture={}\n{}",
                    shell_quote(fixture_text),
                    include_str!("macos-test.sh")
                ),
            )
    }

    #[cfg(feature = "integration-tests")]
    #[test]
    fn bridge_install_and_handover_preview_migrate_the_incumbent_and_recover() {
        let dir = crate::sys::fake::canonical_tempdir();
        let fixture = dir.path().join("Library");
        fs::create_dir_all(&fixture).unwrap();
        let mut f = Fake::new(&fixture, Os::MacOs);
        let namespace = "org.fixture.coordination";
        let base = Service::Bridge.label_in(namespace);
        let next = daemon_pair::label(&base, Slot::B);
        let service_home = Path::new("/Library/fixture-seat-home");
        f.env.install.service_namespace = namespace.into();
        f.env.install.target_paths.config_home = Some("role-config".into());
        f.env.install.target_paths.data_home = Some("role-data".into());
        f.env.account_paths = hgl_ai_config::AccountPaths::capture(|key| {
            (key == "CODEX_HOME").then(|| "/fixture/installer-codex".into())
        });
        f.env.install.macos_bridge.user = "_bot".into();
        f.env.install.macos_bridge.home = service_home.into();
        f.env.exe = "/usr/local/bin/hgl-ai".into();
        let owner_home = f.env.home.clone();
        f.on(move |cmd| {
            let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
            match (cmd.program.as_str(), args.as_slice()) {
                ("id", ["-un"]) => Output::success("owner"),
                ("dscl", [".", "-read", "/Users/owner", "NFSHomeDirectory"]) => {
                    Output::success(format!("NFSHomeDirectory: {}", owner_home.display()))
                }
                ("dscl", [".", "-read", "/Users/_bot", "NFSHomeDirectory"])
                | ("plutil", ["-extract", "EnvironmentVariables.HOME", ..]) => {
                    if cmd.program == "dscl" {
                        Output::success("NFSHomeDirectory: /Library/fixture-seat-home")
                    } else {
                        Output::success("/Library/fixture-seat-home")
                    }
                }
                ("plutil", ["-extract", "EnvironmentVariables.XDG_DATA_HOME", ..]) => {
                    Output::success("/Library/fixture-seat-home/role-data")
                }
                ("plutil", ["-extract", "UserName", ..]) => Output::success("_bot"),
                _ => Output::failure(113, "not found"),
            }
        });
        let daemons = fixture.join("Library/LaunchDaemons");
        let journal = fixture.join("Library/Logs/hgl-ai/bridge.slot");
        let plist = |label: &str| daemons.join(format!("{label}.plist"));
        let job = |label: &str| fixture.join(format!("system.{label}"));
        let hup = |label: &str| fixture.join(format!("hup.{label}"));
        let run = |script: &str| Command::new("sh").args(["-c", script]).output().unwrap();
        let mut opts = super::super::tests::opts();
        opts.builder = false;
        fs::create_dir_all(&daemons).unwrap();
        fs::write(f.env.home.join("hub.token"), "private seat fixture").unwrap();

        install(&f, &opts, None, None, true).unwrap();
        assert!(f.runs().is_empty());
        assert!(!f.output().contains("private seat fixture"));
        assert!(!job(&base).exists());
        assert!(!f.output().contains("/fixture/installer-codex"));
        let script = redirect(&f.output(), &fixture);
        let installed = run(&script);
        assert!(installed.status.success(), "{installed:?}");
        let target = fixture.join("Library/fixture-seat-home");
        assert_eq!(
            fs::read_to_string(target.join("role-config/hgl-ai/hub.token")).unwrap(),
            "private seat fixture"
        );
        assert!(target.join("role-data/hgl-ai/bridge-a.ready").is_file());
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert!(
            fs::read_to_string(plist(&next))
                .unwrap()
                .contains("--launchd-slot")
        );
        assert!(!job(&next).exists());

        // Emulate the singular daemon of a client installed before bridge slots.
        let old = fs::read_to_string(plist(&base)).unwrap();
        let mut lines = old.lines();
        let mut legacy = String::new();
        while let Some(line) = lines.next() {
            if line.trim() == "<string>--launchd-slot</string>"
                || line.trim() == "<string>--ready-file</string>"
            {
                lines.next();
            } else {
                writeln!(legacy, "{line}").unwrap();
            }
        }
        fs::write(plist(&base), legacy).unwrap();
        fs::remove_file(plist(&next)).unwrap();
        fs::remove_file(&journal).unwrap();
        let old_job = fs::read_to_string(job(&base)).unwrap();

        fs::write(fixture.join("not-ready.bridge"), "").unwrap();
        let failed = run(&script);
        assert!(!failed.status.success(), "{failed:?}");
        assert!(String::from_utf8_lossy(&failed.stderr).contains("did not become ready"));
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert_eq!(fs::read_to_string(job(&base)).unwrap(), old_job);
        assert!(!job(&next).exists());
        assert!(!hup(&base).exists());
        fs::remove_file(fixture.join("not-ready.bridge")).unwrap();
        fs::remove_file(&journal).unwrap();

        let lost_reply = fixture.join("lost-bootstrap-reply.bridge");
        fs::write(&lost_reply, "").unwrap();
        let migrated = run(&script);
        assert!(migrated.status.success(), "{migrated:?}");
        fs::remove_file(lost_reply).unwrap();
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert_eq!(fs::read_to_string(hup(&base)).unwrap(), "HUP\n");
        assert_eq!(fs::read_to_string(job(&base)).unwrap(), old_job);
        let selected_plist = fs::read_to_string(plist(&next)).unwrap();
        let fixture_library = format!("{}/Library/", fixture.display());
        f.system_files
            .borrow_mut()
            .insert(daemon_pair::journal_path(Service::Bridge), "b\n".into());
        f.system_files.borrow_mut().insert(
            daemon_pair::plist(&base, Slot::B),
            selected_plist.replace(&fixture_library, "/Library/"),
        );
        assert_eq!(service::daemon_label(&f, Service::Bridge), next);
        assert!(present(&f));

        f.said.borrow_mut().clear();
        handover(&f, Service::Bridge, true).unwrap();
        assert!(f.runs().is_empty());
        assert!(!hup(&next).exists());
        let handover_script = redirect(&f.output(), &fixture);
        // An old turn still runs. Do not start a third instance or overwrite its slot.
        let busy = run(&handover_script);
        assert!(!busy.status.success(), "{busy:?}");
        assert_eq!(fs::read_to_string(job(&base)).unwrap(), old_job);
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");

        fs::remove_file(job(&base)).unwrap();
        fs::write(plist(&next), format!("{selected_plist}\n")).unwrap();
        let changed = run(&handover_script);
        assert!(!changed.status.success(), "{changed:?}");
        assert!(String::from_utf8_lossy(&changed.stderr).contains("plist changed"));
        assert!(!job(&base).exists());
        fs::write(plist(&next), selected_plist).unwrap();

        // Once the old bridge finishes, the preview can hand back to A.
        let handed = run(&handover_script);
        assert!(handed.status.success(), "{handed:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert_eq!(fs::read_to_string(hup(&next)).unwrap(), "HUP\n");
        assert!(job(&next).exists(), "the outgoing bridge still runs");
        let stale = run(&handover_script);
        assert!(!stale.status.success(), "{stale:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert_eq!(fs::read_to_string(hup(&next)).unwrap(), "HUP\n");
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn printed_daemons_migrate_login_jobs_and_resume_after_interruption() {
        use std::io::Write as _;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = crate::sys::fake::canonical_tempdir();
        // A builder's scratch may sit under /Library (mac256: /Library/_hgl-build/...).
        // Keep the fixture there too, so every run exercises the script's rewrite.
        let fixture = dir.path().join("Library");
        fs::create_dir_all(&fixture).unwrap();
        let mut f = Fake::new(&fixture, Os::MacOs);
        let installed_namespace = "org.fixture.coordination";
        f.env.install.service_namespace = installed_namespace.into();
        f.env.install.macos_bridge.user = "_bot".into();
        f.env.install.macos_bridge.home = "/Library/fixture-seat-home".into();
        f.env.install.macos_builder.user = "_build".into();
        f.env.install.macos_builder.home = "/Library/fixture-build-home".into();
        let bridge_label = Service::Bridge.label_in(installed_namespace);
        let builder_label = Service::Builder.label_in(installed_namespace);
        f.env.exe = "/usr/local/bin/hgl-ai".into();
        let owner_home = f.env.home.clone();
        let record = crate::sys::fake::dscl_user("owner");
        let owner_lookup = format!("dscl . -read {record} NFSHomeDirectory");
        f.on(move |cmd| match cmd.line().as_str() {
            "id -un" => Output::success("owner"),
            line if line == owner_lookup => {
                Output::success(format!("NFSHomeDirectory: {}", owner_home.display()))
            }
            _ => Output::failure(1, "not found"),
        });
        let mut opts = super::super::tests::opts();
        let agents = f.env.home.join("Library/LaunchAgents");
        for d in [agents.clone(), fixture.join("Library/LaunchDaemons")] {
            fs::create_dir_all(d).unwrap();
        }
        for s in [Service::Bridge, Service::Builder] {
            fs::write(agents.join(format!("{}.plist", s.label())), "old").unwrap();
            fs::write(fixture.join(format!("gui.{}", s.label())), "loaded").unwrap();
        }
        let seat_file = f.env.home.join("seat '$(false).cred");
        opts.token_file = seat_file.display().to_string();
        fs::write(seat_file, "private seat fixture").unwrap();
        fs::write(f.env.home.join("builder.cred"), "private builder fixture").unwrap();
        let printed = |o: &ClientOpts, token: Option<&str>| {
            f.said.borrow_mut().clear();
            install(&f, o, None, token, true).unwrap();
            assert!(f.runs().is_empty());
            let script = f.output();
            assert!(
                !script.contains("private seat fixture")
                    && !script.contains("private builder fixture")
            );
            redirect(&script, &fixture)
        };
        let run = |script: &str| Command::new("sh").args(["-c", script]).output().unwrap();
        // hgl-ai#1252: sysadminctl refuses a role account unless its UID is free
        // in 450-499. A full range fails before anything is created, naming it.
        let mut occupied = Vec::new();
        for uid in 450..=499 {
            let user = format!("_full{uid}");
            fs::write(fixture.join(format!("user.{user}")), "").unwrap();
            fs::write(fixture.join(format!("uid.{user}")), format!("{uid}\n")).unwrap();
            occupied.push(user);
        }
        let crowded = run(&printed(&opts, Some("~/builder.cred")));
        assert!(!crowded.status.success());
        assert!(
            String::from_utf8_lossy(&crowded.stderr).contains("no free UID in 450-499"),
            "{crowded:?}"
        );
        assert!(!fixture.join("created").exists());
        for user in &occupied {
            fs::remove_file(fixture.join(format!("user.{user}"))).unwrap();
            fs::remove_file(fixture.join(format!("uid.{user}"))).unwrap();
        }
        let script = printed(&opts, Some("~/builder.cred"));
        assert_eq!(fs::read_dir(&agents).unwrap().count(), 2);
        let lock = fs::File::open(fixture.join("Library/LaunchDaemons")).unwrap();
        lock.try_lock().unwrap();
        assert!(!run(&script).status.success());
        assert_eq!(fs::read_dir(&agents).unwrap().count(), 2);
        drop(lock);
        let assert_agents_intact = || {
            for service in [Service::Bridge, Service::Builder] {
                let label = service.label();
                assert_eq!(
                    fs::read(agents.join(format!("{label}.plist"))).unwrap(),
                    b"old"
                );
                assert_eq!(
                    fs::read(fixture.join(format!("gui.{label}"))).unwrap(),
                    b"loaded"
                );
            }
        };
        let refused = run(&printed(&opts, None));
        assert!(!refused.status.success());
        let refused_stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            refused_stderr.contains("--builder-token-file"),
            "status {:?}: {refused_stderr}",
            refused.status
        );
        assert_agents_intact();
        assert!(!fixture.join("created").exists());
        let builder_file = f.env.home.join("builder.cred");
        fs::write(&builder_file, "wrong role").unwrap();
        assert!(!run(&script).status.success());
        assert_agents_intact();
        assert!(!fixture.join("created").exists());
        fs::write(builder_file, "private builder fixture").unwrap();

        // An unsafe existing builder must be found before creating the bridge account.
        fs::write(fixture.join("user._build"), "").unwrap();
        fs::write(fixture.join("admin"), "").unwrap();
        assert!(!run(&script).status.success());
        assert!(!fixture.join(format!("system.{bridge_label}")).exists());
        assert_agents_intact();
        assert!(!fixture.join("created").exists());
        fs::remove_file(fixture.join("admin")).unwrap();
        let builder_home = fixture.join("Library/fixture-build-home");
        fs::write(&builder_home, "unexpected file").unwrap();
        let unexpected_home = run(&script);
        assert!(!unexpected_home.status.success());
        assert_agents_intact();
        assert!(!fixture.join("created").exists(), "{unexpected_home:?}");
        fs::remove_file(builder_home).unwrap();
        fs::remove_file(fixture.join("user._build")).unwrap();
        // As on the reporting host, one role UID is already taken: the bridge
        // takes 451 and the builder 452.
        fs::write(fixture.join("user._taken"), "").unwrap();
        fs::write(fixture.join("uid._taken"), "450\n").unwrap();
        for server in [
            Service::Hub,
            Service::Coord,
            Service::Console,
            Service::Slack,
        ] {
            let plist = fixture.join(format!("Library/LaunchDaemons/{}.plist", server.label()));
            fs::write(&plist, "server account alias UID 520").unwrap();
            let denied = run(&script);
            assert!(!denied.status.success(), "{server:?}");
            assert!(
                String::from_utf8_lossy(&denied.stderr)
                    .contains(&format!("_bot runs the {} service", server.short()))
            );
            assert_agents_intact();
            assert!(!fixture.join("input._bot").exists());
            fs::remove_file(plist).unwrap();
        }
        let missing_logs = script
            .lines()
            .filter(|line| !line.starts_with("job_log _"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(run(&missing_logs).status.success());
        assert_eq!(
            fs::read_to_string(fixture.join(format!("system.{bridge_label}")))
                .unwrap()
                .trim(),
            "last exit code = 78"
        );
        fs::write(fixture.join("interrupt"), "").unwrap();
        let interrupted = run(&script);
        assert!(!interrupted.status.success());
        assert!(
            fixture.join(format!("system.{bridge_label}")).exists(),
            "{interrupted:?}"
        );
        fs::remove_file(fixture.join("interrupt")).unwrap();
        let log_dir = fixture.join("Library/Logs/hgl-ai");
        let bridge_log = log_dir.join("bridge.log");
        fs::write(&bridge_log, "previous output").unwrap();
        let builder_log = log_dir.join("builder.log");
        let builder_group = fixture.join("log-group.builder.log");
        let check_logs = || {
            assert_eq!(fs::metadata(&builder_log).unwrap().mode() & 0o7777, 0o640);
            assert_eq!(fs::read_to_string(&builder_group).unwrap().trim(), "admin");
            assert_eq!(fs::metadata(&bridge_log).unwrap().mode() & 0o7777, 0o600);
            assert_eq!(
                fs::read_to_string(fixture.join("log-group.bridge.log"))
                    .unwrap()
                    .trim(),
                "staff"
            );
        };
        check_logs();
        fs::remove_file(&builder_log).unwrap();
        // A planted link must never make the privileged setup change its target.
        let protected = fixture.join("private-data");
        fs::write(&protected, "private").unwrap();
        let original_mode = fs::metadata(&protected).unwrap().permissions();
        std::os::unix::fs::symlink(&protected, &builder_log).unwrap();
        assert!(!run(&script).status.success());
        assert_eq!(fs::read_to_string(&protected).unwrap(), "private");
        assert_eq!(
            fs::metadata(&protected).unwrap().permissions(),
            original_mode
        );
        fs::remove_file(&builder_log).unwrap();
        let result = run(&script);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read_to_string(&bridge_log).unwrap(), "previous output");
        assert_eq!(fs::read_dir(&agents).unwrap().count(), 0);
        assert_eq!(
            fs::read_to_string(fixture.join("created")).unwrap(),
            "_bot\n_build\n"
        );
        // hgl-ai#1252: the first free role UIDs, and the homes `-roleAccount`
        // ignored at creation, registered by the script and hidden from login.
        for (user, uid, home) in [
            ("_bot", "451", "fixture-seat-home"),
            ("_build", "452", "fixture-build-home"),
        ] {
            assert_eq!(
                fs::read_to_string(fixture.join(format!("uid.{user}"))).unwrap(),
                format!("{uid}\n")
            );
            assert_eq!(
                fs::read_to_string(fixture.join(format!("home.{user}"))).unwrap(),
                format!("{}/Library/{home}\n", fixture.display())
            );
            assert_eq!(
                fs::read_to_string(fixture.join(format!("hidden.{user}"))).unwrap(),
                "1\n"
            );
        }
        for (s, label, user, credential) in [
            (
                Service::Bridge,
                &bridge_label,
                "_bot",
                "private seat fixture",
            ),
            (
                Service::Builder,
                &builder_label,
                "_build",
                "private builder fixture",
            ),
        ] {
            let path = fixture.join(format!("Library/LaunchDaemons/{label}.plist"));
            let plist = fs::read_to_string(path).unwrap();
            assert_eq!(
                plist.contains("<key>SessionCreate</key>\n  <true/>"),
                s == Service::Bridge
            );
            assert_eq!(
                plist.contains("<string>--daemon</string>"),
                s == Service::Bridge
            );
            assert_eq!(
                plist.contains("<string>--record-sign-in</string>"),
                s == Service::Bridge
            );
            assert!(plist.contains(&format!("<key>UserName</key>\n  <string>{user}</string>")));
            assert!(plist.contains(&format!(
                "<string>{}</string>\n    <string>run</string>",
                s.short()
            )));
            assert!(
                fs::read_to_string(fixture.join(format!("system.{label}")))
                    .unwrap()
                    .starts_with("\tstate = running\n")
            );
            assert!(!fixture.join(format!("gui.{}", s.label())).exists());
            assert_eq!(
                fs::read_to_string(fixture.join(format!("input.{user}"))).unwrap(),
                credential
            );
        }
        // hgl-ai#1122: the first install over a single builder daemon restarts it as
        // the first of two; the second daemon stays disabled.
        let (a, b) = (
            daemon_pair::label(&builder_label, Slot::A),
            daemon_pair::label(&builder_label, Slot::B),
        );
        let journal = fixture.join("Library/Logs/hgl-ai/builder.slot");
        let daemons = fixture.join("Library/LaunchDaemons");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert!(fixture.join(format!("disabled.{b}")).exists());
        assert!(!fixture.join(format!("system.{b}")).exists());
        assert!(
            fs::read_to_string(daemons.join(format!("{b}.plist")))
                .unwrap()
                .contains("<string>--launchd-slot</string>\n    <string>b</string>")
        );
        let file = |name: String| fs::read_to_string(fixture.join(name)).unwrap_or_default();
        let ready = |slot: &str| {
            file(format!(
                "Library/fixture-build-home/.local/share/hgl-ai/builder-{slot}.ready"
            ))
        };
        let pid = |label: &str| {
            file(format!("system.{label}"))
                .lines()
                .find_map(|l| l.trim().strip_prefix("pid = ").map(str::to_owned))
                .unwrap()
        };
        let first_pid = pid(&a);
        assert_eq!(ready("a"), format!("{first_pid}\n"), "the daemon's PID");

        // Repair the old private log in place while the incumbent still has it open.
        fs::write(&builder_log, "previous failure").unwrap();
        fs::write(&builder_group, "staff").unwrap();
        fs::set_permissions(&builder_log, fs::Permissions::from_mode(0o600)).unwrap();
        let mut open_log = fs::OpenOptions::new()
            .append(true)
            .open(&builder_log)
            .unwrap();
        // A failed group change must not grant read access to the old group.
        let fail_group = fixture.join("fail-chgrp");
        fs::write(&fail_group, "").unwrap();
        assert!(!run(&printed(&opts, None)).status.success());
        assert_eq!(open_log.metadata().unwrap().mode() & 0o7777, 0o600);
        fs::remove_file(fail_group).unwrap();

        // Reinstalling hands over: the second daemon starts, writes its ready file, and
        // only then the first gets SIGHUP and is disabled; it drains, still loaded.
        let reused = run(&printed(&opts, None));
        assert!(reused.status.success(), "{reused:?}");
        check_logs();
        assert_eq!(
            fs::metadata(&builder_log).unwrap().ino(),
            open_log.metadata().unwrap().ino()
        );
        assert_eq!(
            fs::read_to_string(&builder_log).unwrap(),
            "previous failure"
        );
        assert!(
            String::from_utf8_lossy(&reused.stdout)
                .contains(&format!("builder: handed over to {b}"))
        );
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert_eq!(file(format!("hup.{a}")), "HUP\n");
        assert!(fixture.join(format!("disabled.{a}")).exists());
        assert!(!fixture.join(format!("disabled.{b}")).exists());
        assert_eq!(pid(&a), first_pid, "still draining");
        assert!(file(format!("system.{b}")).contains("state = running"));
        assert_eq!(ready("b"), format!("{}\n", pid(&b)));
        let incoming = pid(&b);
        let next = fs::read_to_string(daemons.join(format!("{b}.plist"))).unwrap();
        assert!(next.contains(&format!("<key>Label</key>\n  <string>{b}</string>")));
        assert!(next.contains("<string>--launchd-slot</string>\n    <string>b</string>"));

        // While the outgoing one drains, an install configures and leaves the builder be.
        let busy = run(&printed(&opts, None));
        assert!(busy.status.success(), "{busy:?}");
        assert!(String::from_utf8_lossy(&busy.stderr).contains("a handover is in progress"));
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert_eq!(file(format!("hup.{a}")), "HUP\n");
        assert_eq!(pid(&b), incoming, "the builder left alone");
        assert_eq!(pid(&a), first_pid);

        // The outgoing one finished. An incoming one that never becomes ready is
        // abandoned: the running one stays selected and is never signalled.
        fs::write(
            fixture.join(format!("system.{a}")),
            "\tstate = not running\n\tlast exit code = 0\n",
        )
        .unwrap();
        fs::write(fixture.join("not-ready"), "").unwrap();
        let failed = run(&printed(&opts, None));
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("did not become ready"));
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert!(!fixture.join(format!("system.{a}")).exists(), "unloaded");
        assert!(fixture.join(format!("disabled.{a}")).exists());
        assert!(!fixture.join(format!("hup.{b}")).exists());
        fs::remove_file(fixture.join("not-ready")).unwrap();

        // `builder handover`: the other daemon from the selected one's own plist, as
        // launchd has it (unredirected).
        let fixture_library = format!("{}/Library/", fixture.display());
        f.system_files
            .borrow_mut()
            .insert(daemon_pair::journal_path(Service::Builder), "b\n".into());
        f.system_files.borrow_mut().insert(
            daemon_pair::plist(&builder_label, Slot::B),
            next.replace(&fixture_library, "/Library/"),
        );
        let owner_home = f.env.home.clone();
        let owner_lookup = format!(
            "dscl . -read {} NFSHomeDirectory",
            crate::sys::fake::dscl_user("owner")
        );
        f.on(move |cmd| {
            let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
            match a.as_slice() {
                ["-extract", "UserName", .., path] if path.ends_with(".builder-next.plist") => {
                    Output::success("_build\n")
                }
                ["-extract", "EnvironmentVariables.HOME", .., path]
                    if path.ends_with(".builder-next.plist") =>
                {
                    Output::success("/Library/fixture-build-home\n")
                }
                [".", "-read", "/Users/_build", "NFSHomeDirectory"] => {
                    Output::success("NFSHomeDirectory: /Library/fixture-build-home")
                }
                ["-un"] => Output::success("owner"),
                _ if cmd.line() == owner_lookup => {
                    Output::success(format!("NFSHomeDirectory: {}", owner_home.display()))
                }
                _ => Output::failure(1, "not found"),
            }
        });
        f.said.borrow_mut().clear();
        handover(&f, Service::Builder, true).unwrap();
        let handed = run(&redirect(&f.output(), &fixture));
        assert!(handed.status.success(), "{handed:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert_eq!(file(format!("hup.{b}")), "HUP\n");
        let first = fs::read_to_string(daemons.join(format!("{a}.plist"))).unwrap();
        assert_eq!(
            first,
            daemon_pair::retarget(
                &next,
                Service::Builder,
                &builder_label,
                Slot::B,
                &fixture.join("Library/fixture-build-home/.local/share/hgl-ai")
            )
            .unwrap()
        );

        // An install interrupted after the incoming daemon was ready finishes the switch.
        fs::write(&journal, "start b\n").unwrap();
        fs::write(
            fixture.join(format!("system.{b}")),
            "\tstate = running\n\tpid = 200\n",
        )
        .unwrap();
        fs::write(
            fixture.join("Library/fixture-build-home/.local/share/hgl-ai/builder-b.ready"),
            "200\n",
        )
        .unwrap();
        let resumed = run(&printed(&opts, None));
        assert!(resumed.status.success(), "{resumed:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert_eq!(file(format!("hup.{a}")), "HUP\nHUP\n");
        assert!(String::from_utf8_lossy(&resumed.stderr).contains("a handover is in progress"));

        let archive = |prefix: &str| {
            fs::read_dir(&log_dir)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .unwrap()
                .path()
        };
        // After the outgoing slot exits, replace the builder account. Its old
        // descriptor must keep writing only to the private archive.
        fs::remove_file(fixture.join(format!("system.{a}"))).unwrap();
        check_logs();
        let mut replacement = opts.clone();
        replacement.builder_user = Some("_build2".into());
        let replaced = run(&printed(&replacement, Some("~/builder.cred")));
        assert!(replaced.status.success(), "{replaced:?}");
        assert_ne!(
            fs::read(fixture.join("uid._build")).unwrap(),
            fs::read(fixture.join("uid._build2")).unwrap()
        );
        let previous = archive("builder.log.previous.");
        assert_eq!(fs::metadata(&previous).unwrap().mode() & 0o7777, 0o600);
        open_log.write_all(b" and final output").unwrap();
        assert_eq!(
            fs::read_to_string(previous).unwrap(),
            "previous failure and final output"
        );
        assert!(fs::read(&builder_log).unwrap().is_empty());
        assert_eq!(file("log-owner.builder.log".into()).trim(), "_build2");
        check_logs();

        fs::write(fixture.join("log-owner.bridge.log"), "owner").unwrap();
        opts.builder = false;
        let result = run(&printed(&opts, Some("~/builder.cred")));
        assert!(result.status.success(), "{result:?}");
        assert!(fs::read(&bridge_log).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(archive("bridge.log.previous.")).unwrap(),
            "previous output"
        );
        assert!(!fixture.join(format!("system.{builder_label}")).exists());
        for label in [&a, &b] {
            assert!(!daemons.join(format!("{label}.plist")).exists());
            assert!(!fixture.join(format!("system.{label}")).exists());
        }
        assert!(!journal.exists());

        let bridge_path = service::daemon_path(&bridge_label);
        f.system_files.borrow_mut().insert(
            bridge_path,
            fs::read_to_string(daemons.join(format!("{bridge_label}.plist"))).unwrap(),
        );
        f.env.install.service_namespace = "org.fixture.replacement".into();
        f.env.install.previous_service_namespaces = vec![installed_namespace.into()];
        let owner_home = f.env.home.clone();
        let bridge_home = f.env.install.macos_bridge.home.clone();
        f.on(move |cmd| {
            let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
            match (cmd.program.as_str(), args.as_slice()) {
                ("id", ["-un"]) => Output::success("owner"),
                ("dscl", [".", "-read", "/Users/owner", "NFSHomeDirectory"]) => {
                    Output::success(format!("NFSHomeDirectory: {}", owner_home.display()))
                }
                ("dscl", [".", "-read", "/Users/_bot", "NFSHomeDirectory"]) => {
                    Output::success(format!("NFSHomeDirectory: {}", bridge_home.display()))
                }
                ("plutil", ["-extract", "UserName", .., path])
                    if path.ends_with(".coordination.bridge.plist") =>
                {
                    Output::success("_bot")
                }
                _ => Output::failure(1, "not found"),
            }
        });
        f.said.borrow_mut().clear();
        install(&f, &opts, None, None, true).unwrap();
        let adopted = redirect(&f.output(), &fixture);
        for _ in 0..2 {
            let result = run(&adopted);
            assert!(result.status.success(), "{result:?}");
            let registered = fs::read_dir(&fixture)
                .unwrap()
                .flatten()
                .filter(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("system.") && name.ends_with(".bridge")
                })
                .count();
            assert_eq!(registered, 1);
            assert!(fixture.join(format!("system.{bridge_label}")).exists());
            assert!(
                !daemons
                    .join("org.fixture.replacement.bridge.plist")
                    .exists()
            );
        }
    }
}

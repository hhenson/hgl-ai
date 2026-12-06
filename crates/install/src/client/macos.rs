//! Owner-run installation of the macOS bridge and builder LaunchDaemons.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::ClientOpts;
use crate::service::{self, Service, Slot, Spec, daemon_pair};
use crate::sys::shell_quote;
use crate::{Cmd, Result, System, other};

const STEPS: &str = include_str!("macos-install.sh");
pub(crate) const OWNER_KEY: &str = "HGL_AI_CLIENT_OWNER";
const SYSTEM_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

// Hold the same kernel lock through account lookup, migration and bootstrap, even
// when the owner applies a previously printed script. Process exit releases it.
const LOCK: &str = r#"/usr/bin/perl -MFcntl=:flock,F_SETFD -e '
open(my $dir, "<", "/Library/LaunchDaemons") or die "open LaunchDaemons: $!";
flock($dir, LOCK_EX | LOCK_NB) or die "another client install is active: $!";
fcntl($dir, F_SETFD, 0) or die "cannot retain lock: $!";
exec("/bin/sh", "-eu") or die "cannot run install: $!";' <<'HGL_CLIENT_INSTALL'"#;

pub(crate) fn account_name(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.contains(char::is_control))
        .ok_or_else(|| other("invalid path for macOS client installation"))
}

struct Account<'a> {
    name: &'a str,
    home: PathBuf,
    service: Service,
}

impl<'a> Account<'a> {
    fn new(sys: &dyn System, name: &'a str, service: Service, owner: &str) -> Result<Self> {
        if !account_name(name) || name == "root" || name == owner {
            return Err(other(
                "use a dedicated non-admin account for each client daemon",
            ));
        }
        let home = crate::system::home_of(sys, name)
            .unwrap_or_else(|| PathBuf::from(format!("/Library/{name}")));
        path_arg(&home)?;
        Ok(Self {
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
        let dir = self.home.join(".config/hgl-ai");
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
        let as_role = Cmd::new("sudo")
            .args(["-u", self.name, "/usr/bin/env", "-i"])
            .arg(format!("HOME={home}"))
            .arg(format!("USER={}", self.name))
            .arg(format!("LOGNAME={}", self.name))
            .arg(format!("PATH={path}"));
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

    fn daemon(&self, script: &mut String, exe: &str, owner: &str) {
        let home = self.home.display();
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
                (
                    "HGL_AI_CONFIG".into(),
                    format!("{home}/.config/hgl-ai/config.toml"),
                ),
                (OWNER_KEY.into(), owner.into()),
            ],
            log: None,
        };
        if self.service == Service::Builder {
            // Two daemons that hand over to each other (hgl-ai#1122).
            for slot in [Slot::A, Slot::B] {
                writeln!(
                    script,
                    "builder_plist_{}() {{\n    cat <<'HGL_PLIST'\n{}HGL_PLIST\n}}",
                    slot.letter(),
                    daemon_pair::render(&spec, slot, self.name, &self.home)
                )
                .unwrap();
            }
            script.push_str("builder_daemon\n");
            return;
        }
        writeln!(
            script,
            "daemon {} <<'HGL_PLIST'\n{}HGL_PLIST",
            self.service.label(),
            service::render_launchd_daemon(&spec, self.name, &self.home)
        )
        .unwrap();
    }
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
    let bridge_user = user
        .map(str::to_owned)
        .or_else(|| service::daemon_property(sys, Service::Bridge, "UserName"));
    let bridge = Account::new(
        sys,
        bridge_user.as_deref().unwrap_or("_hgl-bot"),
        Service::Bridge,
        &owner,
    )?;
    let builder_user = o
        .builder_user
        .clone()
        .or_else(|| service::daemon_property(sys, Service::Builder, "UserName"));
    let builder = o
        .builder
        .then(|| {
            Account::new(
                sys,
                builder_user.as_deref().unwrap_or("_hgl-build"),
                Service::Builder,
                &owner,
            )
        })
        .transpose()?;
    if builder.as_ref().is_some_and(|b| b.name == bridge.name) {
        return Err(other("use separate bridge and builder accounts"));
    }
    let exe = sys.env().service_exe(sys);
    if !exe.is_absolute() || exe.file_name().is_none() || exe.starts_with(&owner_home) {
        return Err(other(
            "install hgl-ai in a shared executable directory, accessible to both role accounts",
        ));
    }
    let exe = path_arg(&exe)?;
    let mut script = format!(
        "#!/bin/sh\n{LOCK}\n{STEPS}\n{}owner_home={}\n",
        daemon_pair::script_vars(),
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
    for (service, implicit) in [
        (Service::Bridge, user.is_none().then_some(bridge.name)),
        (
            Service::Builder,
            builder
                .as_ref()
                .filter(|_| o.builder_user.is_none())
                .map(|b| b.name),
        ),
    ] {
        let labels = match service {
            Service::Builder => vec![daemon_pair::label(Slot::A), daemon_pair::label(Slot::B)],
            _ => vec![service.label()],
        };
        for label in labels {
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
        writeln!(logs, "job_log {} {}", account.name, log.display()).unwrap();
    }
    for s in [Service::Bridge, Service::Builder] {
        let label = s.label();
        writeln!(
            script,
            "loaded gui/\"$(id -u)\"/{label} || :\nloaded system/{label} || :"
        )
        .unwrap();
    }
    writeln!(script, "loaded system/{} || :", daemon_pair::label(Slot::B)).unwrap();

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
    if let Some(b) = &builder {
        // An interrupted handover is finished or undone before new configuration.
        path_arg(&b.home)?;
        script.push_str(&daemon_pair::script_account(b.name, &b.home));
        script.push_str("builder_prepare\n");
    }
    script.push_str("for_accounts create_account\n");
    script.push_str(&separate);
    script.push_str("for_accounts prepare_home\n");
    script.push_str(&configure);
    script.push_str(&logs);
    script.push_str("retire_agents\n");
    // A running builder hands over in `builder_daemon` instead (hgl-ai#1122).
    writeln!(script, "unload system/{}", Service::Bridge.label()).unwrap();
    if builder.is_none() {
        script.push_str("builder_remove\n");
    }
    for account in accounts() {
        account.daemon(&mut script, exe, &owner);
    }
    apply(sys, script, print_only, Some(&o.hub))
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

/// Remove managed daemons and clean files only inside their own accounts.
pub fn uninstall(sys: &dyn System, purge: bool, print_only: bool) -> Result<()> {
    let mut script = format!("#!/bin/sh\n{LOCK}\n{STEPS}\n{}", daemon_pair::script_vars());
    // The builder's two daemons (hgl-ai#1122), then the bridge's.
    for (service, label, plist) in [
        (
            Service::Builder,
            daemon_pair::label(Slot::A),
            daemon_pair::plist(Slot::A),
        ),
        (
            Service::Builder,
            daemon_pair::label(Slot::B),
            daemon_pair::plist(Slot::B),
        ),
        (
            Service::Bridge,
            Service::Bridge.label(),
            service::system_unit_path(crate::Os::MacOs, Service::Bridge),
        ),
    ] {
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
        if service == Service::Builder {
            let ready = |slot| daemon_pair::ready_file(Path::new("$home"), slot);
            writeln!(
                script,
                "  sudo -u \"$role\" rm -f \"{}\" \"{}\"",
                ready(Slot::A).display(),
                ready(Slot::B).display()
            )
            .unwrap();
        }
        if service == Service::Bridge {
            for rt in hgl_ai_proto::Runtime::ALL {
                let dir = crate::skill::skill_dir(sys.env(), *rt);
                let subdir = dir
                    .strip_prefix(&sys.env().home)
                    .expect("skill beneath home");
                writeln!(
                    script,
                    "  sudo -u \"$role\" rm -rf \"$home/{}\"",
                    subdir.display()
                )
                .unwrap();
            }
        }
        if purge {
            script.push_str("  sudo -u \"$role\" rm -f \"$home/.config/hgl-ai/config.toml\" \"$home/.config/hgl-ai/hub.token\"\n");
        }
        writeln!(script, "  sudo rm -f {dest}\nfi").unwrap();
    }
    script.push_str("sudo rm -f \"$builder_journal\"\n");
    apply(sys, script, print_only, None)
}

/// `builder handover` on macOS (hgl-ai#1122): start the builder's other LaunchDaemon
/// with the selected one's plist (the same binary, arguments and environment; a new
/// configuration file is read at its start) and hand over to it, as `client install`
/// does. Run as the installing owner; `print_only` prints the root steps.
pub fn handover(sys: &dyn System, print_only: bool) -> Result<()> {
    let journal = daemon_pair::journal_path();
    let slot = match sys.read_to_string(&journal) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(other(
                "this builder was installed without a second daemon; rerun `hgl-ai client install` to enable handover",
            ));
        }
        Err(e) => return Err(crate::io_at(&journal)(e)),
        Ok(text) => Slot::parse(text.trim()).ok_or_else(|| {
            other("a builder handover is in progress or was interrupted; rerun `hgl-ai client install` once the outgoing builder has finished (`hgl-ai builder list`)")
        })?,
    };
    let plist = daemon_pair::plist(slot);
    let mut text = sys.read_to_string(&plist).map_err(crate::io_at(&plist))?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let role = service::daemon_property(sys, Service::Builder, "UserName")
        .filter(|u| account_name(u))
        .ok_or_else(|| other("cannot read the builder daemon's UserName"))?;
    let home = service::daemon_property(sys, Service::Builder, "EnvironmentVariables.HOME")
        .map(PathBuf::from)
        .ok_or_else(|| other("cannot read the builder daemon's HOME"))?;
    let standby = daemon_pair::retarget(&text, slot, &home)?;
    path_arg(&home)?;
    let mut script = format!(
        "#!/bin/sh\n{LOCK}\n{STEPS}\n{}{}",
        daemon_pair::script_vars(),
        daemon_pair::script_account(&role, &home)
    );
    for s in [Slot::A, Slot::B] {
        // The plists' owner is the one running this.
        writeln!(script, "verify_daemon {} {role}", daemon_pair::label(s)).unwrap();
    }
    let selected = daemon_pair::label(slot);
    writeln!(
        script,
        "[ \"$(journal)\" = {} ] || fail 'the selected builder daemon changed; rerun hgl-ai builder handover'",
        slot.letter()
    )
    .unwrap();
    script.push_str("builder_prepare\n");
    script.push_str("[ -z \"$builder_busy\" ] || fail 'a builder handover is in progress'\n");
    writeln!(
        script,
        "[ -n \"$(daemon_pid {selected})\" ] || fail 'the builder ({selected}) is not running; start it with sudo launchctl kickstart system/{selected}'"
    )
    .unwrap();
    for (s, text) in [(slot, &text), (slot.other(), &standby)] {
        writeln!(
            script,
            "builder_plist_{}() {{\n    cat <<'HGL_PLIST'\n{text}HGL_PLIST\n}}",
            s.letter()
        )
        .unwrap();
    }
    script.push_str("builder_daemon\n");
    apply_as(
        sys,
        script,
        print_only,
        "builder handover",
        "--dry-run",
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fake::Fake;
    use crate::{Os, Output};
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

    /// Redirect system paths of a printed script into the fixture. The fixture path itself
    /// is held aside: a builder whose scratch lives under /Library (mac256 runs steps in
    /// /Library/_hgl-build/...) would otherwise have its own path rewritten a second time.
    /// The shell still executes the emitted account checks, redirections, lock, plist
    /// writes and migration.
    fn redirect(script: &str, fixture: &Path) -> String {
        const HELD: &str = "@fixture@";
        let fixture_text = fixture.to_str().unwrap();
        script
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
                "export PATH",
                &format!(
                    "export PATH\nfixture={}\n{}",
                    shell_quote(fixture_text),
                    include_str!("macos-test.sh")
                ),
            )
    }

    #[test]
    fn printed_daemons_migrate_login_jobs_and_resume_after_interruption() {
        let dir = tempfile::tempdir().unwrap();
        // A builder's scratch may sit under /Library (mac256: /Library/_hgl-build/...).
        // Keep the fixture there too, so every run exercises the script's rewrite.
        let fixture = dir.path().join("Library");
        fs::create_dir_all(&fixture).unwrap();
        let mut f = Fake::new(&fixture, Os::MacOs);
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
        opts.builder_user = Some("_build".into());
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
            install(&f, o, Some("_bot"), token, true).unwrap();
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
        assert!(
            !fixture
                .join(format!("system.{}", Service::Bridge.label()))
                .exists()
        );
        assert_agents_intact();
        assert!(!fixture.join("created").exists());
        fs::remove_file(fixture.join("admin")).unwrap();
        let builder_home = fixture.join("Library/_build");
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
            fs::read_to_string(fixture.join(format!("system.{}", Service::Bridge.label())))
                .unwrap()
                .trim(),
            "last exit code = 78"
        );
        fs::write(fixture.join("interrupt"), "").unwrap();
        let interrupted = run(&script);
        assert!(!interrupted.status.success());
        assert!(
            fixture
                .join(format!("system.{}", Service::Bridge.label()))
                .exists(),
            "{interrupted:?}"
        );
        fs::remove_file(fixture.join("interrupt")).unwrap();
        let log_dir = fixture.join("Library/Logs/hgl-ai");
        let bridge_log = log_dir.join("bridge.log");
        fs::write(&bridge_log, "previous output").unwrap();
        let builder_log = log_dir.join("builder.log");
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
        for (user, uid) in [("_bot", "451"), ("_build", "452")] {
            assert_eq!(
                fs::read_to_string(fixture.join(format!("uid.{user}"))).unwrap(),
                format!("{uid}\n")
            );
            assert_eq!(
                fs::read_to_string(fixture.join(format!("home.{user}"))).unwrap(),
                format!("{}/Library/{user}\n", fixture.display())
            );
            assert_eq!(
                fs::read_to_string(fixture.join(format!("hidden.{user}"))).unwrap(),
                "1\n"
            );
        }
        for (s, user, credential) in [
            (Service::Bridge, "_bot", "private seat fixture"),
            (Service::Builder, "_build", "private builder fixture"),
        ] {
            let path = fixture.join(format!("Library/LaunchDaemons/{}.plist", s.label()));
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
                fs::read_to_string(fixture.join(format!("system.{}", s.label())))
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
        let (a, b) = (daemon_pair::label(Slot::A), daemon_pair::label(Slot::B));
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
                "Library/_build/.local/share/hgl-ai/builder-{slot}.ready"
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

        // Reinstalling hands over: the second daemon starts, writes its ready file, and
        // only then the first gets SIGHUP and is disabled; it drains, still loaded.
        let reused = run(&printed(&opts, None));
        assert!(reused.status.success(), "{reused:?}");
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
            .insert(daemon_pair::journal_path(), "b\n".into());
        f.system_files.borrow_mut().insert(
            daemon_pair::plist(Slot::B),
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
                ["-extract", "UserName", ..] => Output::success("_build\n"),
                ["-extract", "EnvironmentVariables.HOME", ..] => {
                    Output::success("/Library/_build\n")
                }
                ["-un"] => Output::success("owner"),
                _ if cmd.line() == owner_lookup => {
                    Output::success(format!("NFSHomeDirectory: {}", owner_home.display()))
                }
                _ => Output::failure(1, "not found"),
            }
        });
        f.said.borrow_mut().clear();
        handover(&f, true).unwrap();
        let handed = run(&redirect(&f.output(), &fixture));
        assert!(handed.status.success(), "{handed:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "a\n");
        assert_eq!(file(format!("hup.{b}")), "HUP\n");
        let first = fs::read_to_string(daemons.join(format!("{a}.plist"))).unwrap();
        assert_eq!(
            first,
            daemon_pair::retarget(&next, Slot::B, &fixture.join("Library/_build")).unwrap()
        );

        // An install interrupted after the incoming daemon was ready finishes the switch.
        fs::write(&journal, "start b\n").unwrap();
        fs::write(
            fixture.join(format!("system.{b}")),
            "\tstate = running\n\tpid = 200\n",
        )
        .unwrap();
        fs::write(
            fixture.join("Library/_build/.local/share/hgl-ai/builder-b.ready"),
            "200\n",
        )
        .unwrap();
        let resumed = run(&printed(&opts, None));
        assert!(resumed.status.success(), "{resumed:?}");
        assert_eq!(fs::read_to_string(&journal).unwrap(), "b\n");
        assert_eq!(file(format!("hup.{a}")), "HUP\nHUP\n");
        assert!(String::from_utf8_lossy(&resumed.stderr).contains("a handover is in progress"));
        fs::write(fixture.join("log-owner.bridge.log"), "owner").unwrap();
        opts.builder = false;
        let result = run(&printed(&opts, Some("~/builder.cred")));
        assert!(result.status.success(), "{result:?}");
        assert!(fs::read(&bridge_log).unwrap().is_empty());
        let archived = fs::read_dir(log_dir)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("bridge.log.previous.")
            })
            .unwrap();
        assert_eq!(
            fs::read_to_string(archived.path()).unwrap(),
            "previous output"
        );
        assert!(
            !fixture
                .join(format!("system.{}", Service::Builder.label()))
                .exists()
        );
        for label in [&a, &b] {
            assert!(!daemons.join(format!("{label}.plist")).exists());
            assert!(!fixture.join(format!("system.{label}")).exists());
        }
        assert!(!journal.exists());
    }
}

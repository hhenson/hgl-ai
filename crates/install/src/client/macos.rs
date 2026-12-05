//! Owner-run installation of the macOS bridge and builder LaunchDaemons.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::ClientOpts;
use crate::service::{self, Service, Spec};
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
        "#!/bin/sh\n{LOCK}\n{STEPS}\nowner_home={}\n",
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
        writeln!(
            script,
            "verify_daemon {} {}",
            service.label(),
            shell_quote(implicit.unwrap_or_default())
        )
        .unwrap();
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
    script.push_str("for_accounts create_account\n");
    script.push_str(&separate);
    script.push_str("for_accounts prepare_home\n");
    script.push_str(&configure);
    script.push_str(&logs);
    script.push_str("retire_agents\n");
    for s in [Service::Bridge, Service::Builder] {
        writeln!(script, "unload system/{}", s.label()).unwrap();
    }
    if builder.is_none() {
        writeln!(
            script,
            "sudo rm -f {}",
            service::system_unit_path(crate::Os::MacOs, Service::Builder).display()
        )
        .unwrap();
    }
    for account in accounts() {
        account.daemon(&mut script, exe, &owner);
    }
    apply(sys, script, print_only, Some(&o.hub))
}

fn apply(sys: &dyn System, mut script: String, print_only: bool, hub: Option<&str>) -> Result<()> {
    script.push_str("HGL_CLIENT_INSTALL");
    sys.say(&script);
    if print_only {
        return Ok(());
    }
    let (action, preview_flag) = if hub.is_some() {
        ("install", "--print-root-steps")
    } else {
        ("uninstall", "--dry-run")
    };
    if !sys.confirm(&format!("Run these macOS client {action} steps?")) {
        return Err(other(format!("client {action} cancelled")));
    }
    let output = sys
        .run(&Cmd::new("/bin/sh").args(["-c", &script]).terminal())
        .map_err(|_| other(format!("cannot run macOS client {action} script")))?;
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
            "macOS client {action} failed ({}). Use {preview_flag} to review the steps",
            output.status_text()
        )));
    }
    Ok(())
}

/// Remove managed daemons and clean files only inside their own accounts.
pub fn uninstall(sys: &dyn System, purge: bool, print_only: bool) -> Result<()> {
    let mut script = format!("#!/bin/sh\n{LOCK}\n{STEPS}\n");
    for service in [Service::Builder, Service::Bridge] {
        let plist = service::system_unit_path(crate::Os::MacOs, service);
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
        writeln!(script, "  unload system/{}", service.label()).unwrap();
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
    apply(sys, script, print_only, None)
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
            // Redirect system paths into the fixture. The fixture path itself is
            // held aside: a builder whose scratch lives under /Library (mac256 runs
            // steps in /Library/_hgl-build/...) would otherwise have its own path
            // rewritten a second time. The shell still executes the emitted account
            // checks, redirections, lock, plist writes and migration.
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
        };
        let run = |script: &str| Command::new("sh").args(["-c", script]).output().unwrap();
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
        assert!(!run(&script).status.success());
        assert_agents_intact();
        assert!(!fixture.join("created").exists());
        fs::remove_file(builder_home).unwrap();
        fs::remove_file(fixture.join("user._build")).unwrap();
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
                plist.contains("<string>--record-sign-in</string>"),
                s == Service::Bridge
            );
            assert!(plist.contains(&format!("<key>UserName</key>\n  <string>{user}</string>")));
            assert!(plist.contains(&format!(
                "<string>{}</string>\n    <string>run</string>",
                s.short()
            )));
            assert_eq!(
                fs::read_to_string(fixture.join(format!("system.{}", s.label())))
                    .unwrap()
                    .trim(),
                "state = running"
            );
            assert!(!fixture.join(format!("gui.{}", s.label())).exists());
            assert_eq!(
                fs::read_to_string(fixture.join(format!("input.{user}"))).unwrap(),
                credential
            );
        }
        let reused = run(&printed(&opts, None));
        assert!(reused.status.success(), "{reused:?}");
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
        assert!(
            !fixture
                .join(format!(
                    "Library/LaunchDaemons/{}.plist",
                    Service::Builder.label()
                ))
                .exists()
        );
    }
}

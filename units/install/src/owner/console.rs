//! `install console FILE`: put the console under a login of its own (hgl-ai#3931). Root
//! writes the program, the service and the login's home. The key is made by that login and
//! never leaves it. Root keeps the public half, and the hub's login tells the hub by a reload.
use super::*;
use crate::console::{Files, HOST_FILE, Handover, NAME, SERVICE};
use std::os::unix::fs::{DirBuilderExt, chown};

const UNITS: &str = "/etc/systemd/system";
const MARK: &str = "# Written by hgl-ai install console.\n";
/// Below this port only root, or a service that it lets, can listen.
const PRIVILEGED: &str = "/proc/sys/net/ipv4/ip_unprivileged_port_start";

fn console_login() -> String {
    "hgl-v3-console".into()
}
fn restart_wait() -> String {
    "10s".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// The v3 service login, which has the hub.
    account: String,
    /// The console's own.
    #[serde(default = "console_login")]
    login: String,
    /// Further logins of this host under which agents run, such as v2's.
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default = "health_wait")]
    health_wait: String,
    #[serde(default = "step_wait")]
    step_wait: String,
    /// Before the host starts a console again that failed.
    #[serde(default = "restart_wait")]
    restart_wait: String,
    /// The two waits of the hub's profile for its reload.
    #[serde(default = "crate::reload_seconds")]
    reload_seconds: u32,
    #[serde(default = "crate::reload_check_ms")]
    reload_check_ms: u32,
    program: Program,
    /// `[console]` of its host file.
    settings: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Program {
    path: PathBuf,
    sha256: String,
    manifest: PathBuf,
}

struct User {
    uid: u32,
    gid: u32,
    home: PathBuf,
}

impl Plan {
    fn read(path: &Path) -> Result<Self> {
        let plan: Self = owners_file(path)?;
        ensure!(
            account_ok(&plan.account) && account_ok(&plan.login) && plan.account != plan.login,
            "account and login must be two users of this host, neither of them root"
        );
        wait(&plan.health_wait)?;
        wait(&plan.step_wait)?;
        wait(&plan.restart_wait)?;
        ensure!(
            plan.agents
                .iter()
                .all(|a| account_ok(a) && *a != plan.login),
            "agents must be users of this host, neither root nor {}",
            plan.login
        );
        Ok(plan)
    }

    /// The files of the providers, which the owner puts there.
    fn secrets(&self, home: &Path) -> Vec<(String, PathBuf)> {
        let of = |provider: &str, key: &str| {
            let path = self.settings.get("sign_in")?.get(provider)?.get(key)?;
            let path = path.as_str()?;
            let path = match path.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => path.into(),
            };
            Some((format!("sign_in.{provider}.{key}"), path))
        };
        [
            of("github", "secret_file"),
            of("google", "secret_file"),
            of("apple", "key_file"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

fn unit(login: &str, home: &str, program: &str, restart: Duration) -> String {
    let restart = restart.as_secs_f64();
    format!(
        "{MARK}[Unit]\nDescription=HGL v3 console\nWants=network-online.target\n\
        After=network-online.target\n\n\
        [Service]\nType=exec\nUser={login}\nWorkingDirectory={home}\nUMask=0077\n\
        Environment=HOME={home}\nEnvironment=HGL_AI_HOST_FILE={home}/{HOST_FILE}\n\
        ExecStart={program}\nRestart=on-failure\nRestartSec={restart}\n\
        AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE\n\
        NoNewPrivileges=yes\nProtectSystem=strict\nReadWritePaths={home}\nPrivateTmp=yes\n\
        PrivateDevices=yes\nProtectKernelTunables=yes\nProtectKernelModules=yes\n\
        ProtectControlGroups=yes\nRestrictSUIDSGID=yes\n\n\
        [Install]\nWantedBy=multi-user.target\n"
    )
}

impl Owner<'_> {
    fn user(&self, name: &str) -> Result<User> {
        let out = self.sys.run(&Cmd::new("getent").args(["passwd", name]))?;
        ensure!(
            out.ok(),
            "this host has no user {name}. This command makes none"
        );
        let fields: Vec<_> = out.stdout.trim().split(':').collect();
        let [_, _, uid, gid, _, home, _] = fields[..] else {
            bail!("unreadable entry of the user {name}");
        };
        ensure!(
            home.starts_with('/')
                && home.len() > 1
                && home.split('/').skip(1).all(|part| !part.is_empty()
                    && !part.starts_with('.')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "{name} has no usable home: {home}"
        );
        Ok(User {
            uid: uid.parse()?,
            gid: gid.parse()?,
            home: home.into(),
        })
    }

    /// Nobody else is let into the console's login, as far as this host's rules say.
    fn no_way_in(&self, plan: &Plan, own: &User) -> Result<()> {
        let login = &plan.login;
        let groups = self.run(
            Cmd::new("id").args(["-G", login]),
            "reading the login's groups",
        )?;
        ensure!(
            groups.trim() == own.gid.to_string(),
            "{login} is in further groups. It may have its own alone"
        );
        let rule = format!("/etc/sudoers.d/hgl-v3-{login}");
        ensure!(
            self.at(Path::new(&rule)).symlink_metadata().is_err(),
            "{rule} lets the bridge run agents as {login}"
        );
        let mut agents = vec![plan.account.clone()];
        agents.extend(plan.agents.iter().cloned());
        self.no_rule_for(login, agents)
    }

    /// While the console is stopped, an agent of this host could take its port and stand in
    /// for the page, behind the same proxy. It cannot take one of these. That says nothing of
    /// the name's other ports, which get the session's cookie too (hgl-ai#4030).
    fn port(&self, settings: &toml::Table) -> Result<i64> {
        let port = settings.get("port").and_then(|v| v.as_integer());
        let port = port.context("settings.port is missing")?;
        let first = fs::read_to_string(self.at(Path::new(PRIVILEGED)))
            .with_context(|| format!("cannot read {PRIVILEGED}"))?;
        let first: i64 = first.trim().parse()?;
        ensure!(
            (1..first).contains(&port),
            "settings.port is {port}. It must be from 1 to {}: any program of this host can \
             listen on the others, and stand in for the page while the console is stopped",
            first - 1
        );
        Ok(port)
    }

    fn own_home(&self, own: &User) -> Result<()> {
        self.protected(&own.home)?;
        let at = self.at(&own.home);
        if at.symlink_metadata().is_err() {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&at)
                .with_context(|| format!("cannot make {}", own.home.display()))?;
        }
        let m = at.symlink_metadata()?;
        // Also what an interrupted run left before the next line.
        if m.is_dir() && m.uid() == self.uid && fs::read_dir(&at)?.next().is_none() {
            chown(&at, Some(own.uid), Some(own.gid))?;
        }
        self.closed_home(own)
    }

    fn closed_home(&self, own: &User) -> Result<()> {
        let m = self.at(&own.home).symlink_metadata()?;
        ensure!(
            m.is_dir() && m.uid() == own.uid && m.mode() & 0o7777 == 0o700,
            "{} must be the console login's own directory, with mode 0700",
            own.home.display()
        );
        Ok(())
    }

    pub fn console(&self, file: &Path) -> Result<()> {
        ensure!(
            unsafe { libc::geteuid() } == self.uid,
            "run this command as root: it works for two users of this host"
        );
        let plan = Plan::read(file)?;
        let limit = wait(&plan.step_wait)?;
        let (account, login) = (plan.account.as_str(), plan.login.as_str());
        report!("Checking first. A refusal here has changed nothing.");
        let program = self.reviewed(&plan.program.path, &plan.program.sha256, "the console")?;
        let manifest = fs::read_to_string(&plan.program.manifest)
            .with_context(|| format!("cannot read {}", plan.program.manifest.display()))?;
        crate::client::console_manifest(&manifest)?;
        let port = self.port(&plan.settings)?;
        let own = self.user(login)?;
        let hubs = self.user(account)?;
        ensure!(
            own.uid != 0
                && own.uid != hubs.uid
                && !own.home.starts_with(&hubs.home)
                && !hubs.home.starts_with(&own.home),
            "{login} must be a user of its own, with a home of its own outside {account}'s"
        );
        self.no_way_in(&plan, &own)?;
        self.protected(&own.home)?;
        if self.at(&own.home).symlink_metadata().is_ok() {
            let empty = fs::read_dir(self.at(&own.home))?.next().is_none();
            if !empty {
                self.closed_home(&own)?;
            }
        }
        let place = Path::new(UNITS).join(SERVICE);
        let there = self.there(&place)?;
        ensure!(
            there
                .as_ref()
                .is_none_or(|t| t.starts_with(MARK.as_bytes())),
            "{} is not this command's file",
            place.display()
        );
        ensure!(
            self.at(&place.with_extension("service.d"))
                .symlink_metadata()
                .is_err(),
            "{SERVICE} has overrides, which this command does not know"
        );

        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        // Where only root writes: this file alone says which key is the console's, and whose
        // hub it is for. The host has one console, so another hub's is not taken over.
        let kept = Path::new(STATE).join(crate::hub::kept_file(NAME));
        let before = self.there(&kept)?;
        if let Some(bytes) = &before {
            let of = crate::hub::kept(std::str::from_utf8(bytes)?)
                .with_context(|| format!("cannot read {}", kept.display()))?;
            ensure!(
                of.account == account && of.home == hubs.home,
                "the console of this host is for the hub of {} in {}, by {}",
                of.account,
                of.home.display(),
                kept.display()
            );
        }

        let this = text(&this)?;
        let v3 = || Ok::<_, anyhow::Error>(self.as_user(account, None, text(&hubs.home)?));
        let page = || Ok::<_, anyhow::Error>(self.as_user(login, None, text(&own.home)?));
        let mut unread = vec![];
        for (what, path) in plan.secrets(&own.home) {
            let cmd = page()?.args(["/usr/bin/test", "-r"]).arg(text(&path)?);
            if !self.sys.run(&cmd)?.ok() {
                unread.push(format!("{what} ({})", path.display()));
            }
        }
        ensure!(
            unread.is_empty(),
            "{login} cannot read: {}. This command does not make these",
            unread.join(", ")
        );
        let hub_text = self.run(
            v3()?.arg(this).args(["install", "profile"]),
            "reading the running v3 hub's settings",
        )?;
        let mut hub: Profile =
            toml::from_str(&hub_text).map_err(|_| anyhow::anyhow!("invalid hub profile"))?;
        hub.reload_seconds = plan.reload_seconds;
        hub.reload_check_ms = plan.reload_check_ms;
        hub.validate()?;
        let hub_text = toml::to_string(&hub)?;
        ensure!(hub.account == account, "the v3 hub belongs to another user");
        let given = Files {
            url: hub.url(),
            settings: plan.settings.clone(),
        };
        crate::console::check(&own.home, &given)?;
        report!("v3 hub:");
        self.install(v3()?.arg(this), &["prepare"], hub_text.clone(), limit)?;

        report!("Every check passed. Now the changes.");
        made.keep();
        let change = || -> Result<()> {
            self.own_home(&own)?;
            let said = self.ask(page()?.arg(this), &["console-key"], String::new(), limit)?;
            let key = said.first().context("the console's login gave no key")?;
            let given_key = Handover {
                login: login.into(),
                key: crate::hub::public_key(key)?,
            };
            let wanted = toml::to_string(&crate::hub::Kept {
                account: account.into(),
                home: hubs.home.clone(),
                key: given_key.key.clone(),
            })?;
            if before.as_deref() != Some(wanted.as_bytes()) {
                self.place(&kept, wanted.as_bytes(), 0o644, RenameFlags::empty())?;
            }
            let input = serde_json::to_string(&given_key)?;
            self.install(v3()?.arg(this), &["console-handover"], input, limit)?;
            self.install(v3()?.arg(this), &["apply"], hub_text.clone(), limit)?;
            report!("console:");
            let input = serde_json::to_string(&given)?;
            self.install(page()?.arg(this), &["console-files"], input, limit)?;

            let name = format!("{NAME}-{}", &plan.program.sha256[..12]);
            let installed = Path::new(LIBEXEC).join(&name);
            self.put(&installed, &program, 0o755)?;
            let restart = wait(&plan.restart_wait)?;
            let wanted = unit(login, text(&own.home)?, text(&installed)?, restart);
            if there.as_deref() != Some(wanted.as_bytes()) {
                self.place(&place, wanted.as_bytes(), 0o644, RenameFlags::empty())?;
            }
            for words in [
                &["daemon-reload"][..],
                &["enable", "--quiet", SERVICE],
                // It may run from before, with another program or port.
                &["restart", SERVICE],
            ] {
                let cmd = Cmd::new("systemctl").args(words.iter().copied());
                self.run(
                    cmd.time_limit(Some(limit)),
                    &format!("systemctl {}", words[0]),
                )?;
            }
            let ask = ["console-health", plan.health_wait.as_str()];
            // The installer ends its own wait first, and says why.
            let within = wait(&plan.health_wait)? + limit;
            self.install(v3()?.arg(this), &ask, String::new(), within)?;
            for old in fs::read_dir(self.at(Path::new(LIBEXEC)))? {
                let old = old?;
                let other = old.file_name();
                let other = other.to_string_lossy();
                if other.starts_with(&format!("{NAME}-")) && other != name {
                    fs::remove_file(old.path())?;
                }
            }
            Ok(())
        };
        change().map_err(|e| {
            anyhow::anyhow!(
                "{e:#}\nThe console may be stopped. Correct the cause and run the same command \
                 again: it goes on from here. The other v3 services run on"
            )
        })?;
        report!(
            "The console runs as {login} on 127.0.0.1:{port}. It sends no request yet. \
             Waits: health_wait {}, step_wait {}, restart_wait {}, reload_seconds {}, \
             reload_check_ms {}",
            plan.health_wait,
            plan.step_wait,
            plan.restart_wait,
            plan.reload_seconds,
            plan.reload_check_ms
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    /// The host as the command sees it: two users, and their halves of the work played.
    struct Host {
        dir: OwnedDir,
        ran: RefCell<Vec<(String, String)>>,
        refuse: Cell<Option<&'static str>>,
        groups: Cell<&'static str>,
        sudo: Cell<&'static str>,
        home: Cell<&'static str>,
        key: String,
    }
    use std::cell::Cell;

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let input = match &cmd.input {
                Input::Secret(b) => String::from_utf8(b.clone()).unwrap(),
                _ => String::new(),
            };
            let words = line.split(" --json install ").nth(1);
            let me = unsafe { libc::geteuid() };
            let out = if self.refuse.get().is_some_and(|r| line.contains(r)) {
                Output::failure(1, "")
            } else if line == "getent passwd svc" {
                Output::success("svc:x:7:7::/home/svc:/usr/sbin/nologin\n")
            } else if line == "getent passwd page" {
                let home = self.home.get();
                let gid = unsafe { libc::getegid() };
                Output::success(format!("page:x:{me}:{gid}::{home}:/usr/sbin/nologin\n"))
            } else if line.starts_with("id -G ") {
                let own = unsafe { libc::getegid() };
                Output::success(format!("{own}{}\n", self.groups.get()))
            } else if line.starts_with("sudo ") {
                let user = line.rsplit(' ').next().unwrap();
                let head = format!("User {user} may run the following commands on h:\n");
                match self.sudo.get() {
                    "" => {
                        Output::success(format!("User {user} is not allowed to run sudo on h.\n"))
                    }
                    rule => Output::success(head + "    " + rule + "\n"),
                }
            } else if line.ends_with(" install profile") {
                Output::success(format!(
                    "# hgl-v3-{}\nmachine = \"m\"\naccount = \"svc\"\nuid = 7\n\
                     home = \"/home/svc\"\nhost = \"one\"\nlisten = \"10.0.0.7\"\n\
                     loopback = \"127.0.0.1\"\nclient = 4322\nlocal = 4323\nmonitor = 8323\n\
                     memory_mib = 4096\nfile_mib = 65536\n",
                    "a".repeat(64)
                ))
            } else if words == Some("console-key") {
                let said = serde_json::json!({"ok": true, "messages": [self.key]});
                Output::success(said.to_string())
            } else if words.is_some() {
                Output::success(r#"{"ok":true,"messages":[]}"#)
            } else {
                assert!(
                    line.starts_with("systemctl ") || line.contains(" /usr/bin/test -r "),
                    "{line}"
                );
                Output::success("")
            };
            self.ran.borrow_mut().push((line, input));
            Ok(out)
        }
    }

    const UNIT: &str = "base/etc/systemd/system/hgl-v3-console.service";
    const HOME: &str = "base/var/lib/page";
    const KEPT: &str = "base/etc/hgl-v3/console-key.toml";
    const USERS: &str = "[settings.sign_in]\nusers = [{ email = 'o@example.com' }]\n";

    impl Host {
        fn new() -> Self {
            let host = Self {
                dir: OwnedDir::new("own-login").unwrap(),
                ran: Default::default(),
                refuse: Default::default(),
                groups: Default::default(),
                sudo: Default::default(),
                home: Cell::new("/var/lib/page"),
                key: hgl_ai_kit::hub::cred::Credential::generate(NAME)
                    .unwrap()
                    .public_key(),
            };
            for dir in ["etc/systemd/system", "etc/sudoers.d", "var/lib"] {
                fs::create_dir_all(host.file("base").join(dir)).unwrap();
            }
            let sys = host.file("base/proc/sys/net/ipv4");
            fs::create_dir_all(&sys).unwrap();
            fs::write(sys.join("ip_unprivileged_port_start"), "1024\n").unwrap();
            for dir in walk(host.dir.path()) {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::write(host.file("installer"), "installer").unwrap();
            fs::write(host.file("console"), "console 1").unwrap();
            // The console is for Linux alone, and these tests run on every host.
            let manifest = include_str!("../../../console/unit.toml");
            let mut manifest: toml::Table = toml::from_str(manifest).unwrap();
            let here = crate::client::platform();
            manifest.insert("platforms".into(), vec![here].into());
            fs::write(host.file("unit.toml"), manifest.to_string()).unwrap();
            host.plan(&format!("port = 900\n{USERS}"));
            host
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn plan(&self, settings: &str) {
            let program = self.file("console");
            let text = format!(
                "account = \"svc\"\nlogin = \"page\"\n[program]\npath = {program:?}\n\
                 sha256 = \"{}\"\nmanifest = {:?}\n[settings]\n{settings}",
                digest(&fs::read(&program).unwrap()),
                self.file("unit.toml")
            );
            let file = self.file("plan.toml");
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn run(&self) -> std::result::Result<Vec<String>, String> {
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: self.file("installer"),
            };
            owner
                .console(&self.file("plan.toml"))
                .map_err(|e| e.to_string())?;
            // As whom, and what.
            let short = |line: &str| {
                let last = line.rsplit(" install ").next().unwrap();
                match line.strip_prefix("runuser -u ") {
                    Some(rest) => format!("{}: {last}", rest.split(' ').next().unwrap()),
                    None => line.to_owned(),
                }
            };
            Ok(self.ran.borrow().iter().map(|(l, _)| short(l)).collect())
        }

        fn untouched(&self) -> bool {
            !self.file(UNIT).exists()
                && !self.file(HOME).exists()
                && !self.file("base/usr").exists()
                && !self
                    .ran
                    .borrow()
                    .iter()
                    .any(|(l, _)| l.contains("console-") || l.starts_with("systemctl"))
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut all = vec![dir.to_owned()];
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                all.extend(walk(&path));
            }
        }
        all
    }

    #[test]
    fn the_key_stays_with_its_login_and_the_service_starts_last() {
        let host = Host::new();
        let steps = host.run().unwrap();
        assert_eq!(
            steps[4..],
            [
                "svc: profile",
                "svc: prepare",
                "page: console-key",
                "svc: console-handover",
                "svc: apply",
                "page: console-files",
                "systemctl daemon-reload",
                "systemctl enable --quiet hgl-v3-console.service",
                "systemctl restart hgl-v3-console.service",
                "svc: console-health 60s",
            ]
        );
        let home = host.file(HOME).symlink_metadata().unwrap();
        assert_eq!(home.mode() & 0o7777, 0o700);
        let unit = fs::read_to_string(host.file(UNIT)).unwrap();
        let program = digest(b"console 1");
        for line in [
            "User=page".to_owned(),
            "Environment=HGL_AI_HOST_FILE=/var/lib/page/host.toml".into(),
            format!("ExecStart={LIBEXEC}/console-{}", &program[..12]),
            "NoNewPrivileges=yes".into(),
        ] {
            assert!(unit.lines().any(|l| l == line), "{line}");
        }
        // Root keeps the public half where no agent can put another.
        let kept = host.file(KEPT);
        let of = crate::hub::kept(&fs::read_to_string(&kept).unwrap()).unwrap();
        assert_eq!((of.account.as_str(), of.key), ("svc", host.key.clone()));
        assert_eq!(of.home, Path::new("/home/svc"));
        assert_eq!(kept.metadata().unwrap().mode() & 0o7777, 0o644);
        assert!(unit.contains("\nRestartSec=10\n"));
        // The hub's login is told the public half, and the console's login the settings.
        let ran = host.ran.borrow();
        let input = |word: &str| {
            let found = ran.iter().find(|(l, _)| l.ends_with(word));
            found.unwrap().1.clone()
        };
        let told: Handover = serde_json::from_str(&input("console-handover")).unwrap();
        assert_eq!((told.login, told.key), ("page".into(), host.key.clone()));
        let files: Files = serde_json::from_str(&input("console-files")).unwrap();
        assert_eq!(files.url, "nats://10.0.0.7:4322");
        assert!(files.settings.contains_key("sign_in"));
    }

    #[test]
    fn a_newer_program_takes_the_place_of_the_older_one() {
        let host = Host::new();
        host.run().unwrap();
        // A file of the login's own is there now.
        fs::write(host.file(HOME).join("host.toml"), "x").unwrap();
        host.run().unwrap();
        fs::write(host.file("console"), "console 2").unwrap();
        host.plan(&format!("port = 901\n{USERS}"));
        host.run().unwrap();
        let names: Vec<_> = fs::read_dir(host.file(&format!("base{LIBEXEC}")))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let name = format!("console-{}", &digest(b"console 2")[..12]);
        assert_eq!(names, [name.as_str()]);
        assert!(fs::read_to_string(host.file(UNIT)).unwrap().contains(&name));
    }

    #[test]
    fn a_login_that_an_agent_could_use_is_refused_before_anything() {
        let refused = |change: &dyn Fn(&Host), why: &str| {
            let host = Host::new();
            change(&host);
            let said = host.run().unwrap_err();
            assert!(said.contains(why), "{said}");
            assert!(host.untouched(), "{why}");
        };
        refused(&|h| h.groups.set(" 27"), "further groups");
        refused(&|h| h.sudo.set("(page) /bin/true"), "sudo lets svc");
        refused(&|h| h.sudo.set("nonsense"), "does not say clearly");
        refused(
            &|h| {
                let file = h.file("plan.toml");
                let plan = fs::read_to_string(&file).unwrap();
                fs::write(&file, format!("agents = [\"page\"]\n{plan}")).unwrap();
            },
            "agents must be users",
        );
        refused(
            &|h| fs::write(h.file("base/etc/sudoers.d/hgl-v3-page"), "").unwrap(),
            "lets the bridge run agents",
        );
        refused(&|h| h.home.set("/home/svc/page"), "a home of its own");
        refused(&|h| h.refuse.set(Some("passwd page")), "has no user page");
        // An agent could take any of these ports while the console is stopped.
        for port in ["8445", "1024", "0", "-1"] {
            refused(&|h| h.plan(&format!("port = {port}\n")), "from 1 to 1023");
        }
        refused(&|h| h.plan("url = 'https://x'\n"), "port is missing");
        refused(
            &|h| h.plan(&format!("port = 900\n{USERS}dir = '/home/svc'\n")),
            "may not have dir",
        );
        // Where nobody signs in, whoever reaches the page would be who asks.
        for none in [
            "",
            "[settings.sign_in]\n",
            "[settings.sign_in]\nusers = []\n",
        ] {
            refused(&|h| h.plan(&format!("port = 900\n{none}")), "names no user");
        }
        let secret =
            &format!("port = 900\n{USERS}[settings.sign_in.github]\nsecret_file = '~/github'\n");
        refused(
            &|h| {
                h.plan(secret);
                h.refuse.set(Some("test -r /var/lib/page/github"));
            },
            "sign_in.github.secret_file (/var/lib/page/github)",
        );
        refused(&|h| h.refuse.set(Some("install prepare")), "prepare");
        refused(
            &|h| fs::write(h.file("console"), "another").unwrap(),
            "not the reviewed file",
        );
        // Another program's service, and a directory that others may open.
        let host = Host::new();
        fs::write(host.file(UNIT), "[Service]\n").unwrap();
        fs::set_permissions(host.file(UNIT), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(host.run().unwrap_err().contains("not this command's file"));
        let host = Host::new();
        fs::create_dir(host.file(HOME)).unwrap();
        fs::write(host.file(HOME).join("x"), "").unwrap();
        fs::set_permissions(host.file(HOME), fs::Permissions::from_mode(0o750)).unwrap();
        assert!(host.run().unwrap_err().contains("mode 0700"));
    }

    #[test]
    fn the_console_of_another_hub_is_not_taken_over() {
        let host = Host::new();
        host.run().unwrap();
        host.run().unwrap();
        let mine = fs::read_to_string(host.file(KEPT)).unwrap();
        for (from, to) in [("\"svc\"", "\"other\""), ("/home/svc", "/home/other")] {
            let other = mine.replace(from, to);
            assert_ne!(other, mine);
            fs::write(host.file(KEPT), &other).unwrap();
            let said = host.run().unwrap_err();
            assert!(said.contains("is for the hub of"), "{said}");
            assert_eq!(fs::read_to_string(host.file(KEPT)).unwrap(), other);
            let ran = host.ran.borrow();
            let changed = |l: &str| l.contains("console-") || l.starts_with("systemctl");
            assert!(!ran.iter().any(|(l, _)| changed(l)));
        }
    }

    #[test]
    fn a_failure_on_the_way_says_so_and_the_next_run_goes_on() {
        for step in ["console-handover", "apply", "console-files", "restart"] {
            let host = Host::new();
            host.refuse.set(Some(step));
            let said = host.run().unwrap_err();
            assert!(said.contains("run the same command again"), "{said}");
            host.refuse.set(None);
            host.run().unwrap();
        }
    }
}

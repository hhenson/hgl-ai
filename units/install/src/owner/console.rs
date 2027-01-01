//! `install console FILE`: put the console under a login of its own (hgl-ai#3931). Root
//! writes the program, the service and the login's home. The key is made by that login and
//! never leaves it. Root keeps the public half, and the hub's login tells the hub by a reload.
use super::*;
use crate::console::{Files, HOST_FILE, Handover, NAME, service};
use std::os::unix::fs::{DirBuilderExt, chown};

const UNITS: &str = "/etc/systemd/system";
/// Below this port only root, or a service that it lets, can listen.
const PRIVILEGED: &str = "/proc/sys/net/ipv4/ip_unprivileged_port_start";

fn console_login() -> String {
    "hgl-v3-console".into()
}
pub(super) fn restart_wait() -> String {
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
pub(super) struct Program {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    pub(super) manifest: PathBuf,
}

/// The first line of a service that `install <name>` wrote.
fn mark(name: &str) -> String {
    format!("# Written by hgl-ai install {name}.\n")
}

/// The two logins of a command, and the further ones with agents.
pub(super) fn logins(account: &str, login: &str, agents: &[String]) -> Result<()> {
    ensure!(
        account_ok(account) && account_ok(login) && account != login,
        "account and login must be two users of this host, neither of them root"
    );
    ensure!(
        agents.iter().all(|a| account_ok(a) && a != login),
        "agents must be users of this host, neither root nor {login}"
    );
    Ok(())
}

/// What a service under a login of its own is started with.
pub(super) struct Service<'a> {
    pub(super) name: &'a str,
    pub(super) login: &'a str,
    pub(super) home: &'a str,
    pub(super) restart: Duration,
    /// The one right of root that it has, if any.
    pub(super) capability: &'a str,
}

pub(super) struct User {
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) home: PathBuf,
    shell: String,
    /// `x` where the password is in the shadow file.
    password: String,
}

/// What a login that nobody signs in to has as its shell.
const NO_SHELL: [&str; 6] = [
    "/usr/sbin/nologin",
    "/sbin/nologin",
    "/usr/bin/nologin",
    "/bin/nologin",
    "/usr/bin/false",
    "/bin/false",
];

impl Plan {
    fn read(path: &Path, uid: u32) -> Result<Self> {
        let plan: Self = owners_file(path, uid)?;
        logins(&plan.account, &plan.login, &plan.agents)?;
        wait(&plan.health_wait)?;
        wait(&plan.step_wait)?;
        wait(&plan.restart_wait)?;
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

fn unit(of: &Service, program: &str) -> String {
    let Service {
        name, login, home, ..
    } = of;
    let (mark, restart) = (mark(name), of.restart.as_secs_f64());
    let ambient = match of.capability {
        "" => String::new(),
        right => format!("AmbientCapabilities={right}\n"),
    };
    let bounds = of.capability;
    format!(
        "{mark}[Unit]\nDescription=HGL v3 {name}\nWants=network-online.target\n\
        After=network-online.target\n\n\
        [Service]\nType=exec\nUser={login}\nWorkingDirectory={home}\nUMask=0077\n\
        Environment=HOME={home}\nEnvironment=HGL_AI_HOST_FILE={home}/{HOST_FILE}\n\
        ExecStart={program}\nRestart=on-failure\nRestartSec={restart}\n\
        {ambient}CapabilityBoundingSet={bounds}\n\
        NoNewPrivileges=yes\nProtectSystem=strict\nReadWritePaths={home}\nPrivateTmp=yes\n\
        PrivateDevices=yes\nProtectKernelTunables=yes\nProtectKernelModules=yes\n\
        ProtectControlGroups=yes\nRestrictSUIDSGID=yes\n\n\
        [Install]\nWantedBy=multi-user.target\n"
    )
}

/// The name of an installed file by what it holds.
pub(super) fn content_name(name: &str, bytes: &[u8]) -> String {
    format!("{name}-{}", &digest(bytes)[..12])
}

impl Owner<'_> {
    pub(super) fn user(&self, name: &str) -> Result<User> {
        let out = self.sys.run(&Cmd::new("getent").args(["passwd", name]))?;
        ensure!(
            out.ok(),
            "this host has no user {name}. This command makes none"
        );
        let fields: Vec<_> = out.stdout.trim().split(':').collect();
        let [_, password, uid, gid, _, home, shell] = fields[..] else {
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
            shell: shell.into(),
            password: password.into(),
        })
    }

    /// Nobody can sign in as this login: `useradd --system` with no shell makes it so. No
    /// message shows what stands for its password.
    fn no_sign_in(&self, login: &str, own: &User) -> Result<()> {
        ensure!(
            NO_SHELL.contains(&&*own.shell),
            "{login} has the login shell {:?}. Take it away: usermod --shell /usr/sbin/nologin \
             {login}",
            own.shell
        );
        let out = self.sys.run(&Cmd::new("getent").args(["shadow", login]))?;
        let hash = out.stdout.trim().split(':').nth(1);
        let hash = hash.filter(|_| out.ok() && own.password == "x");
        ensure!(
            hash.is_some_and(|h| h.starts_with(['!', '*'])),
            "{login} may have a usable password. Lock it: usermod --lock {login}"
        );
        Ok(())
    }

    /// The login of a service and that of the hub: two users, with homes apart.
    pub(super) fn apart(&self, login: &str, account: &str) -> Result<(User, User)> {
        let (own, hubs) = (self.user(login)?, self.user(account)?);
        ensure!(
            own.uid != 0
                && own.uid != hubs.uid
                && !own.home.starts_with(&hubs.home)
                && !hubs.home.starts_with(&own.home),
            "{login} must be a user of its own, with a home of its own outside {account}'s"
        );
        Ok((own, hubs))
    }

    /// Neither this login nor its home is that of another service with a login of its own: the
    /// two would share `host.toml`, and each other's keys (hgl-ai#4646).
    pub(super) fn one_service(&self, name: &str, login: &str, own: &User) -> Result<()> {
        for other in crate::hub::APART.iter().filter(|other| **other != name) {
            // The first that its login gets, so it also shows a run that was cut off.
            let key = own.home.join(crate::console::key_file(other));
            ensure!(
                seen(&self.at(&key))?.is_none(),
                "{} is there, so {login} is the login of the {other}. The {name} needs a login \
                 and a home of its own",
                key.display()
            );
            let service = service(other);
            let text = match fs::read_to_string(self.at(&Path::new(UNITS).join(&service))) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                text => text.with_context(|| format!("cannot read {service}"))?,
            };
            let Some(theirs) = crate::console::user_of(&text) else {
                continue;
            };
            // Two names can be one user. A service of a user that is gone shares nothing.
            let there = Cmd::new("getent").args(["passwd", &theirs]);
            let same = theirs == login
                || self.sys.run(&there)?.ok() && {
                    let theirs = self.user(&theirs)?;
                    theirs.uid == own.uid || theirs.home == own.home
                };
            ensure!(
                !same,
                "{service} runs as {theirs}, which has the user or the home of {login}. The \
                 {name} needs a login and a home of its own"
            );
        }
        Ok(())
    }

    /// Nobody else is let into this login, as far as this host's rules say.
    pub(super) fn no_way_in(
        &self,
        login: &str,
        own: &User,
        account: &str,
        agents: &[String],
    ) -> Result<()> {
        let groups = self.run(
            Cmd::new("id").args(["-G", login]),
            "reading the login's groups",
        )?;
        ensure!(
            groups.trim() == own.gid.to_string(),
            "{login} is in further groups. It may have its own alone"
        );
        self.no_sign_in(login, own)?;
        let rule = format!("/etc/sudoers.d/hgl-v3-{login}");
        ensure!(
            seen(&self.at(Path::new(&rule)))?.is_none(),
            "{rule} lets the bridge run agents as {login}"
        );
        let mut all = vec![account.to_owned()];
        all.extend(agents.iter().cloned());
        self.no_rule_for(login, all)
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
            first > 1,
            "any program of this host can listen on every port, since {PRIVILEGED} is {first}. So \
             one could stand in for the page while the console is stopped. Set it back first: \
             sysctl net.ipv4.ip_unprivileged_port_start=1024, and where the host sets it at boot"
        );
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
        if seen(&at)?.is_none() {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&at)
                .with_context(|| format!("cannot make {}", own.home.display()))?;
        }
        if self.unclaimed(own)? {
            chown(&at, Some(own.uid), Some(own.gid))?;
        }
        self.closed_home(own)
    }

    /// An empty home of root's, as a run leaves it that is interrupted before the `chown`.
    fn unclaimed(&self, own: &User) -> Result<bool> {
        let at = self.at(&own.home);
        let m = look(&at)?;
        Ok(m.is_dir()
            && m.uid() == self.uid
            && m.mode() & 0o7777 == 0o700
            && fs::read_dir(&at)?.next().is_none())
    }

    /// What a provider gave the owner: a plain file of the login's own, in its home, that it
    /// alone can read.
    fn secret_file(&self, own: &User, path: &Path) -> Result<()> {
        let inside = path.strip_prefix(&own.home).ok().filter(|rest| {
            let plain = |part| matches!(part, std::path::Component::Normal(_));
            rest.components().next().is_some() && rest.components().all(plain)
        });
        let home = own.home.display();
        let inside = inside.with_context(|| format!("it is not in {home}"))?;
        let real = |path: &Path, none: &str| match fs::canonicalize(self.at(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("{none}"),
            real => real.with_context(|| format!("cannot find where {} leads", path.display())),
        };
        let home = real(&own.home, &format!("{home} is not there"))?;
        let real = real(path, "it is not there")?;
        ensure!(real == home.join(inside), "it is reached by a link");
        let m = look(&real)?;
        let mode = m.mode() & 0o7777;
        // What its owner may do beyond that is the owner's own affair.
        let found = Found::new(&m).file().one_link().owner(own.uid);
        let found = found
            .also(
                mode & 0o400 != 0,
                format!("its mode {mode:04o} does not let its owner read it"),
            )
            .also(
                mode & 0o077 == 0,
                format!("its mode {mode:04o} gives others access"),
            );
        if let Some(wrong) = found.wrong() {
            bail!("it must be a plain file that the login alone can use: {wrong}");
        }
        Ok(())
    }

    pub(super) fn closed_home(&self, own: &User) -> Result<()> {
        let m = look(&self.at(&own.home))?;
        let found = Found::new(&m).folder().owner(own.uid).exactly(0o700);
        if let Some(wrong) = found.wrong() {
            bail!(
                "{} must be the login's own directory, with mode 0700: {wrong}",
                own.home.display()
            );
        }
        Ok(())
    }

    /// The service of `name` as it is here, which must be this program's own.
    pub(super) fn own_service(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let service = service(name);
        let place = Path::new(UNITS).join(&service);
        let there = self.there(&place)?;
        ensure!(
            there
                .as_ref()
                .is_none_or(|t| t.starts_with(mark(name).as_bytes())),
            "{} is not this command's file",
            place.display()
        );
        ensure!(
            seen(&self.at(&place.with_extension("service.d")))?.is_none(),
            "{service} has overrides, which this command does not know"
        );
        Ok(there)
    }

    /// What root keeps of the key of `name`: this file alone, where only root writes, says
    /// which key it is and whose hub it is for. The host has one service of the name, so
    /// another hub's is not taken over.
    pub(super) fn kept_key(
        &self,
        name: &str,
        account: &str,
        home: &Path,
    ) -> Result<Option<Vec<u8>>> {
        let kept = Path::new(STATE).join(crate::hub::kept_file(name));
        let before = self.there(&kept)?;
        if let Some(bytes) = &before {
            let of = crate::hub::kept(std::str::from_utf8(bytes)?)
                .with_context(|| format!("cannot read {}", kept.display()))?;
            ensure!(
                of.account == account && of.home == home,
                "the {name} of this host is for the hub of {} in {}, by {}",
                of.account,
                of.home.display(),
                kept.display()
            );
        }
        Ok(before)
    }

    /// Set `login` apart, take the public half of its key, and give what the hub's login is told of it.
    pub(super) fn keep_key(
        &self,
        name: &str,
        said: &[String],
        login: &str,
        (account, home): (&str, &Path),
        before: Option<&[u8]>,
    ) -> Result<String> {
        let key = said
            .first()
            .with_context(|| format!("the login of {name} gave no key"))?;
        let given = Handover {
            login: login.into(),
            key: crate::hub::public_key(key)?,
        };
        let wanted = toml::to_string(&crate::hub::Kept {
            account: account.into(),
            home: home.into(),
            key: given.key.clone(),
        })?;
        // No sign-in under this login begins from here on. The handover sees those before.
        let apart = Path::new(STATE).join(crate::hub::login_file(name));
        let line = format!("{login}\n");
        if self.there(&apart)?.as_deref() != Some(line.as_bytes()) {
            self.place(&apart, line.as_bytes(), 0o644, RenameFlags::empty())?;
        }
        if before != Some(wanted.as_bytes()) {
            let kept = Path::new(STATE).join(crate::hub::kept_file(name));
            self.place(&kept, wanted.as_bytes(), 0o644, RenameFlags::empty())?;
        }
        Ok(serde_json::to_string(&given)?)
    }

    /// The settings of the hub that runs here for `account`, with this run's two waits.
    pub(super) fn hub(
        &self,
        ask: Cmd,
        account: &str,
        reload_seconds: u32,
        reload_check_ms: u32,
    ) -> Result<Profile> {
        let text = self.run(
            ask.args(["install", "profile"]),
            "reading the running v3 hub's settings",
        )?;
        let mut hub: Profile =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid hub profile"))?;
        hub.reload_seconds = reload_seconds;
        hub.reload_check_ms = reload_check_ms;
        hub.validate()?;
        ensure!(hub.account == account, "the v3 hub belongs to another user");
        Ok(hub)
    }

    /// Install the program and start its service, also where it runs from before with
    /// another program or other settings.
    pub(super) fn serve(
        &self,
        of: &Service,
        program: &[u8],
        there: Option<&[u8]>,
        limit: Duration,
    ) -> Result<()> {
        let service = service(of.name);
        let installed = Path::new(LIBEXEC).join(content_name(of.name, program));
        self.put(&installed, program, 0o755)?;
        let wanted = unit(of, text(&installed)?);
        if there != Some(wanted.as_bytes()) {
            let place = Path::new(UNITS).join(&service);
            self.place(&place, wanted.as_bytes(), 0o644, RenameFlags::empty())?;
        }
        for words in [
            &["daemon-reload"][..],
            &["enable", "--quiet", &service],
            &["restart", &service],
        ] {
            let cmd = Cmd::new("systemctl").args(words.iter().copied());
            self.run(
                cmd.time_limit(Some(limit)),
                &format!("systemctl {}", words[0]),
            )?;
        }
        Ok(())
    }

    /// Remove the earlier files of `name`: all but those in `keep`.
    pub(super) fn only(&self, name: &str, keep: &[&str]) -> Result<()> {
        for old in fs::read_dir(self.at(Path::new(LIBEXEC)))? {
            let old = old?;
            let other = old.file_name();
            let other = other.to_string_lossy();
            if other.starts_with(&format!("{name}-")) && !keep.contains(&&*other) {
                fs::remove_file(old.path())?;
            }
        }
        Ok(())
    }

    pub fn console(&self, file: &Path) -> Result<()> {
        self.as_root()?;
        let plan = Plan::read(file, self.uid)?;
        let limit = wait(&plan.step_wait)?;
        let (account, login) = (plan.account.as_str(), plan.login.as_str());
        report!("Checking first. A refusal here has changed nothing.");
        let program = self.reviewed(&plan.program.path, &plan.program.sha256, "the console")?;
        let manifest = fs::read_to_string(&plan.program.manifest)
            .with_context(|| format!("cannot read {}", plan.program.manifest.display()))?;
        crate::client::own_manifest(NAME, &manifest)?;
        let port = self.port(&plan.settings)?;
        let (own, hubs) = self.apart(login, account)?;
        self.one_service(NAME, login, &own)?;
        self.no_way_in(login, &own, account, &plan.agents)?;
        self.protected(&own.home)?;
        if seen(&self.at(&own.home))?.is_some() && !self.unclaimed(&own)? {
            self.closed_home(&own)?;
        }
        let mut wrong = vec![];
        for (what, path) in plan.secrets(&own.home) {
            if let Err(e) = self.secret_file(&own, &path) {
                wrong.push(format!("{what} ({}): {e:#}", path.display()));
            }
        }
        ensure!(
            wrong.is_empty(),
            "{}. The owner puts these there, this command does not make them",
            wrong.join("; ")
        );
        let there = self.own_service(NAME)?;

        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        let before = self.kept_key(NAME, account, &hubs.home)?;

        let this = text(&this)?;
        let v3 = || Ok::<_, anyhow::Error>(self.as_user(account, None, text(&hubs.home)?));
        let page = || Ok::<_, anyhow::Error>(self.as_user(login, None, text(&own.home)?));
        let hub = self.hub(
            v3()?.arg(this),
            account,
            plan.reload_seconds,
            plan.reload_check_ms,
        )?;
        let hub_text = toml::to_string(&hub)?;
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
            let of = (account, hubs.home.as_path());
            let input = self.keep_key(NAME, &said, login, of, before.as_deref())?;
            self.install(v3()?.arg(this), &["console-handover"], input, limit)?;
            self.install(v3()?.arg(this), &["apply"], hub_text.clone(), limit)?;
            report!("console:");
            let input = serde_json::to_string(&given)?;
            self.install(page()?.arg(this), &["console-files"], input, limit)?;

            let service = Service {
                name: NAME,
                login,
                home: text(&own.home)?,
                restart: wait(&plan.restart_wait)?,
                // The page is on a port below 1024.
                capability: "CAP_NET_BIND_SERVICE",
            };
            self.serve(&service, &program, there.as_deref(), limit)?;
            let ask = ["console-health", plan.health_wait.as_str()];
            // The installer ends its own wait first, and says why.
            let within = wait(&plan.health_wait)? + limit;
            self.install(v3()?.arg(this), &ask, String::new(), within)?;
            self.only(NAME, &[&content_name(NAME, &program)])?;
            Ok(())
        };
        change().map_err(|e| {
            anyhow::anyhow!(
                "{e:#}\nThe console may be stopped. Correct the cause and run the same command \
                 again: it goes on from here. The other v3 services run on"
            )
        })?;
        report!(
            "The console runs as {login} on 127.0.0.1:{port}. \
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
        shell: Cell<&'static str>,
        shadow: Cell<&'static str>,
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
                let shell = self.shell.get();
                Output::success(format!("page:x:{me}:{gid}::{home}:{shell}\n"))
            } else if line == "getent shadow page" {
                Output::success(format!("page:{}:20000::::::\n", self.shadow.get()))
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
                assert!(line.starts_with("systemctl "), "{line}");
                Output::success("")
            };
            self.ran.borrow_mut().push((line, input));
            Ok(out)
        }
    }

    const UNIT: &str = "base/etc/systemd/system/hgl-v3-console.service";
    const HOME: &str = "base/var/lib/page";
    const KEPT: &str = "base/etc/hgl-v3/console-key.toml";
    const APART: &str = "base/etc/hgl-v3/console-login";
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
                shell: Cell::new("/usr/sbin/nologin"),
                shadow: Cell::new("!"),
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
            // One of this test's own: the console's is for Linux alone, and may change.
            let manifest = format!(
                "name = \"console\"\njob = \"Shows the fleet.\"\nplatforms = [\"{}\"]\n\
                 provides = []\nconsumes = []\ncommands = [\"console\"]\n",
                crate::client::platform()
            );
            fs::write(host.file("unit.toml"), manifest).unwrap();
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
    fn the_login_of_the_release_is_refused_before_any_change() {
        let host = Host::new();
        let unit = host.file("base/etc/systemd/system/hgl-v3-release.service");
        fs::write(&unit, "[Service]\nUser=page\n").unwrap();
        let said = host.run().unwrap_err();
        assert!(said.contains("release.service runs as page"), "{said}");
        assert!(host.untouched());

        // Of a release whose first run was cut off before its service.
        let host = Host::new();
        let home = host.file(HOME);
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        for file in ["release.cred", "host.toml"] {
            fs::write(home.join(file), "[release]\n").unwrap();
        }
        let said = host.run().unwrap_err();
        assert!(said.contains("the login of the release"), "{said}");
        let kept = fs::read_to_string(home.join("host.toml")).unwrap();
        assert_eq!(kept, "[release]\n");
        assert!(!host.file(UNIT).exists() && !host.file(KEPT).exists());
    }

    #[test]
    fn the_key_stays_with_its_login_and_the_service_starts_last() {
        let host = Host::new();
        let steps = host.run().unwrap();
        assert_eq!(
            steps[5..],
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
        refused(
            &|h| h.plan("port = 900\n[settings.sign_in]\nusers = [{ email = '' }]\n"),
            "without an email",
        );
        let every = |h: &Host, first: &str| {
            fs::write(h.file("base").join(&PRIVILEGED[1..]), first).unwrap()
        };
        for first in ["0\n", "1\n"] {
            refused(&|h| every(h, first), "can listen on every port");
        }
        // Nobody signs in as it.
        refused(&|h| h.shell.set("/bin/bash"), "login shell \"/bin/bash\"");
        refused(&|h| h.shell.set(""), "login shell \"\"");
        for hash in ["", "$y$j9T$secret"] {
            let why = "may have a usable password. Lock it: usermod --lock page";
            refused(&|h| h.shadow.set(hash), why);
        }
        refused(&|h| h.refuse.set(Some("shadow page")), "usable password");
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
        let said = host.run().unwrap_err();
        let wanted = "/var/lib/page must be the login's own directory, with mode 0700: its mode is \
                      0750, not 0700";
        assert!(said.contains(wanted), "{said}");
    }

    #[test]
    fn a_home_that_is_not_the_logins_own_is_refused_with_the_checks() {
        let host = Host::new();
        let home = host.file(HOME);
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        let said = host.run().unwrap_err();
        let wanted = "/var/lib/page must be the login's own directory, with mode 0700: its mode is \
                      0755, not 0700";
        assert!(said.contains(wanted), "{said}");
        let ran = host.ran.borrow();
        assert!(!ran.iter().any(|(l, _)| l.contains(" install ")));
        drop(ran);
        // As an interrupted run leaves it.
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        host.run().unwrap();
    }

    /// Each is refused, with why, before anything changes.
    #[test]
    fn a_providers_secret_is_a_file_of_the_logins_own_in_its_home() {
        let host = Host::new();
        let home = host.file(HOME);
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let put = |path: &Path, mode| {
            fs::write(path, "s3cret").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let elsewhere = host.file("base/var/lib/other");
        put(&elsewhere, 0o600);
        put(&home.join("open"), 0o640);
        std::os::unix::fs::symlink(&elsewhere, home.join("link")).unwrap();
        put(&home.join("own"), 0o600);
        put(&home.join("shut"), 0o200);
        put(&home.join("both"), 0o600);
        fs::hard_link(home.join("both"), home.join("second")).unwrap();
        put(&home.join("both"), 0o040);
        put(&home.join("read"), 0o400);
        let go = |path: &str| {
            host.plan(&format!(
                "port = 900\n{USERS}[settings.sign_in.github]\nsecret_file = '{path}'\n"
            ));
            host.run()
        };
        for (path, why) in [
            ("/var/lib/other", "not in /var/lib/page"),
            ("/var/lib/page/../other", "not in /var/lib/page"),
            ("other", "not in /var/lib/page"),
            ("~/none", "not there"),
            ("~/link", "by a link"),
            ("~/open", "its mode 0640 gives others access"),
            ("~/shut", "its mode 0200 does not let its owner read it"),
            (
                "~/both",
                "can use: it has 2 hard links, not 1, and its mode 0040 does not let its owner \
                 read it, and its mode 0040 gives others access",
            ),
            // Another failure is no absence.
            (
                "~/own/below",
                "cannot find where /var/lib/page/own/below leads: ",
            ),
            ("~/own/below", "os error 20"),
        ] {
            let said = go(path).unwrap_err();
            assert!(
                said.contains("sign_in.github.secret_file") && said.contains(why),
                "{path}: {said}"
            );
            assert!(!said.contains("s3cret") && !host.file(KEPT).exists());
        }
        go("~/own").unwrap();
        // Its owner needs to read it, and no more.
        go("~/read").unwrap();
        go("/var/lib/page/own").unwrap();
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
            // Before the handover, so also while there is no service yet.
            assert_eq!(fs::read_to_string(host.file(APART)).unwrap(), "page\n");
            assert_eq!(host.file(UNIT).exists(), step == "restart");
            host.refuse.set(None);
            host.run().unwrap();
        }
    }
}

//! `install release FILE`: put the unit release under a login of its own, as the console is
//! (hgl-ai#4347, the design on hgl-ai#4341, section 4). That login alone holds what publishes:
//! the key of the GitHub App, which the owner puts there and this command only looks for, and
//! the token of a forge user that may push release tags, and the `main` of the repositories
//! that change on GitHub first. On the forge nobody but that user and the owner makes a
//! release tag. Nothing here speaks to GitHub.
use super::{
    console::{Program, Service, content_name, logins, restart_wait},
    *,
};
use crate::{
    access::release::{Request, Step},
    client::own_manifest,
    release::{Files, Forge, GitHub, NAME, list},
};

fn release_login() -> String {
    "hgl-v3-release".into()
}
fn release_user() -> String {
    "v3-release".into()
}
fn main_branch() -> String {
    "main".into()
}
fn app_key() -> String {
    "github-app.pem".into()
}
fn forge_token() -> String {
    "forge.token".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// The v3 service login, which has the hub.
    account: String,
    /// The unit's own.
    #[serde(default = "release_login")]
    login: String,
    /// Further logins of this host under which agents run, such as v2's.
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default = "health_wait")]
    health_wait: String,
    #[serde(default = "step_wait")]
    step_wait: String,
    /// Before the host starts a service again that failed.
    #[serde(default = "restart_wait")]
    restart_wait: String,
    /// The two waits of the hub's profile for its reload.
    #[serde(default = "crate::reload_seconds")]
    reload_seconds: u32,
    #[serde(default = "crate::reload_check_ms")]
    reload_check_ms: u32,
    program: Program,
    /// The reviewed release list. The rights on the forge come from it.
    list: Policy,
    github: App,
    forge: OnForge,
    #[serde(default)]
    limits: Limits,
    /// Further settings of the unit, `[release]` of its host file.
    #[serde(default)]
    settings: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    app_id: u64,
    #[serde(default = "app_key")]
    key_file: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnForge {
    api_base: String,
    /// The owner's user there. The repositories of the list are its own.
    owner: String,
    /// The unit's own user.
    #[serde(default = "release_user")]
    user: String,
    #[serde(default = "main_branch")]
    main: String,
    #[serde(default = "forge_token")]
    token_file: String,
    #[serde(default = "forge_service")]
    service: String,
    /// Only where the forge's settings do not say it.
    database: Option<PathBuf>,
}

impl Plan {
    fn read(path: &Path, uid: u32) -> Result<Self> {
        let plan: Self = owners_file(path, uid)?;
        logins(&plan.account, &plan.login, &plan.agents)?;
        for text in [&plan.health_wait, &plan.step_wait, &plan.restart_wait] {
            wait(text)?;
        }
        plan.limits.validate()?;
        let forge = &plan.forge;
        access::site(&forge.api_base)?;
        ensure!(
            account_ok(&forge.user),
            "invalid forge user name {:?}",
            forge.user
        );
        ensure!(
            !forge.user.eq_ignore_ascii_case(&forge.owner),
            "forge.user must be a user of the unit's own, not the owner's"
        );
        ensure!(
            forge
                .main
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !forge.main.is_empty(),
            "forge.main is no name of a branch"
        );
        Ok(plan)
    }

    fn files(&self, home: &str, url: String, list: PathBuf) -> Result<Files> {
        // A name alone is of the login's home.
        let file = |name: &str, what: &str| {
            let path = match name.starts_with("~/") {
                true => name.into(),
                false => Path::new(home).join(name),
            };
            under(home, text(&path)?, what)
        };
        let key_file = file(&self.github.key_file, "github.key_file")?;
        let token_file = file(&self.forge.token_file, "forge.token_file")?;
        let own = [
            crate::console::key_file(NAME),
            crate::console::HOST_FILE.into(),
        ];
        let own = own.map(|name| Path::new(home).join(name));
        ensure!(
            key_file != token_file && !own.contains(&key_file) && !own.contains(&token_file),
            "github.key_file and forge.token_file must be two files of their own"
        );
        Ok(Files {
            url,
            list,
            github: GitHub {
                app_id: self.github.app_id,
                key_file,
            },
            forge: Forge {
                api_base: self.forge.api_base.clone(),
                owner: self.forge.owner.clone(),
                user: self.forge.user.clone(),
                main: self.forge.main.clone(),
                token_file,
            },
            settings: self.settings.clone(),
        })
    }
}

impl Owner<'_> {
    pub fn release(&self, file: &Path) -> Result<()> {
        self.as_root()?;
        let plan = Plan::read(file, self.uid)?;
        let left = RefCell::new(None);
        let system = plan.limits.within(self.sys);
        let result = self.with(&system).put_release(&plan, &left);
        ended(result, left.take())
    }

    fn put_release(&self, plan: &Plan, left: &RefCell<Option<String>>) -> Result<()> {
        let limit = wait(&plan.step_wait)?;
        let (account, login) = (plan.account.as_str(), plan.login.as_str());
        report!("{}", plan.limits.shown());
        report!(
            "Checking first. Until every check passes, the one change is a temporary \
             administrator on the forge. The last line says what became of it."
        );
        let program = self.reviewed(&plan.program.path, &plan.program.sha256, "the release")?;
        let manifest = fs::read_to_string(&plan.program.manifest)
            .with_context(|| format!("cannot read {}", plan.program.manifest.display()))?;
        own_manifest(NAME, &manifest)?;
        let list_text = self.reviewed(&plan.list.path, &plan.list.sha256, "the release list")?;
        let listed = list(std::str::from_utf8(&list_text)?, &plan.forge.owner)?;
        let (own, hubs) = self.apart(login, account)?;
        self.one_service(NAME, login, &own)?;
        self.no_way_in(login, &own, account, &plan.agents)?;
        self.protected(&own.home)?;
        self.closed_home(&own).with_context(|| {
            format!("make the home of {login}, and put the key of the App there first")
        })?;
        let there = self.own_service(NAME)?;

        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        let before = self.kept_key(NAME, account, &hubs.home)?;
        let this = text(&this)?;
        let (own_home, hub_home) = (text(&own.home)?, text(&hubs.home)?);
        let v3 = || self.as_user(account, None, hub_home).arg(this);
        let bare = || self.as_user(login, None, own_home);
        let unit = || bare().arg(this);
        let hub = self.hub(v3(), account, plan.reload_seconds, plan.reload_check_ms)?;
        let hub_text = toml::to_string(&hub)?;
        let list_name = content_name("release-list", &list_text) + ".toml";
        let list_place = Path::new(LIBEXEC).join(&list_name);
        let given = plan.files(own_home, hub.url(), list_place.clone())?;
        let given_text = serde_json::to_string(&given)?;
        self.install(unit(), &["release-check"], given_text.clone(), limit)?;
        report!("v3 hub:");
        self.install(v3(), &["prepare"], hub_text.clone(), limit)?;

        report!("forge:");
        let running = self.running(&plan.forge.service)?;
        let database = match &plan.forge.database {
            Some(database) => database.clone(),
            None => crate::forge::places(&running.ini)?.1,
        };
        let token_file = text(&given.forge.token_file)?;
        let is_there = bare().args(["/usr/bin/test", "-e", token_file]);
        let writes: Vec<_> = listed.tags.keys().chain(&listed.mains).cloned().collect();
        let row = crate::forge::rights::row(crate::forge::rights::ForgeRole::Release);
        let request = Request {
            step: Step::Check,
            door: running.door(&database, &plan.forge.api_base, plan.limits)?,
            main: plan.forge.main.clone(),
            user: access::User {
                name: plan.forge.user.clone(),
                repositories: writes.iter().chain(&listed.reads).cloned().collect(),
                writes,
                scopes: row.scopes.join(","),
                has_token: self.sys.run(&is_there)?.ok(),
            },
            owner: plan.forge.owner.clone(),
            tags: listed.tags,
            mains: listed.mains,
        };
        let git = || {
            self.as_user(&running.user, Some(&running.pid), "/")
                .arg(this)
        };
        let ask_forge = |step: Step| -> Result<Vec<String>> {
            let request = Request {
                step,
                ..request.clone()
            };
            let request = serde_json::to_string(&request)?;
            self.ask(git(), &["release-forge"], request, limit)
        };
        let on_forge = |step: Step| -> Result<()> {
            self.go_on()?;
            for line in ask_forge(step)? {
                report!("  {line}");
            }
            Ok(())
        };
        let close = || ask_forge(Step::Close);
        let temporary = Temporary {
            close: &close,
            name: &request.door.administrator,
            left,
        };
        on_forge(Step::Open)?;
        on_forge(Step::Check)?;

        report!("Every check passed. Now the changes.");
        made.keep();
        let lacks = || -> Result<bool> {
            let words = ["release-token-lacks", token_file];
            let said = self.ask(unit(), &words, serde_json::to_string(&request)?, limit)?;
            Ok(!said.is_empty())
        };
        let rights = || -> Result<()> {
            report!("forge:");
            on_forge(Step::Grant)?;
            let user = &request.user;
            if !user.has_token || lacks()? {
                let label = format!("hgl-v3-{}", &hgl_ai_kit::hub::new_id()[..8]);
                let ask = git()
                    .args(["install", "release-token", &label])
                    .secret(serde_json::to_string(&request)?);
                let token = self.run(ask, "making a token on the forge")?;
                let token = format!("{}\n", access::token(&token)?);
                let words = ["secret", token_file, "--replace"];
                self.install(unit(), &words, token, limit)?;
                report!(
                    "  made the token {label} of {} ({}), kept in {token_file}",
                    user.name,
                    user.scopes
                );
                if user.has_token {
                    report!("  the earlier one lacked a right. Remove it on the forge");
                }
                ensure!(!lacks()?, "the forge does not let {} push", user.name);
            }
            Ok(())
        };
        let change = || -> Result<()> {
            rights()?;
            // Nothing after this needs the administrator.
            drop(temporary);
            let said = self.ask(unit(), &["release-key"], String::new(), limit)?;
            let of = (account, hubs.home.as_path());
            let input = self.keep_key(NAME, &said, login, of, before.as_deref())?;
            report!("v3 hub:");
            self.install(v3(), &["release-handover"], input, limit)?;
            self.install(v3(), &["apply"], hub_text.clone(), limit)?;
            report!("release:");
            self.put(&list_place, &list_text, 0o644)?;
            self.install(unit(), &["release-files"], given_text.clone(), limit)?;
            let service = Service {
                name: NAME,
                login,
                home: own_home,
                restart: wait(&plan.restart_wait)?,
                capability: "",
            };
            self.serve(&service, &program, there.as_deref(), limit)?;
            let ask = ["release-health", plan.health_wait.as_str()];
            // The installer ends its own wait first, and says why.
            let within = wait(&plan.health_wait)? + limit;
            self.install(v3(), &ask, String::new(), within)?;
            self.only(NAME, &[&content_name(NAME, &program), &list_name])
        };
        change().map_err(|e| {
            anyhow::anyhow!(
                "{e:#}\nThe release may be stopped. Correct the cause and run the same command \
                 again: it goes on from here. The other v3 services run on"
            )
        })?;
        report!(
            "The release runs as {login}. Waits: health_wait {}, step_wait {}, restart_wait {}, \
             reload_seconds {}, reload_check_ms {}",
            plan.health_wait,
            plan.step_wait,
            plan.restart_wait,
            plan.reload_seconds,
            plan.reload_check_ms
        );
        report!(
            "NOT CHECKED, since this command does not ask GitHub: the rights of the App {} there, \
             and its place in the bypass list of each {} rule. See the README, \"The release\"",
            plan.github.app_id,
            plan.forge.main
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::cell::Cell;

    const LIST: &str = include_str!(
        "../../../../contracts/release/file.release.release.v1.examples/ok/every-repository.json"
    );
    const TOKEN: &str = "tok9";
    const UNIT: &str = "base/etc/systemd/system/hgl-v3-release.service";
    const HOME: &str = "base/var/lib/own";
    const KEPT: &str = "base/etc/hgl-v3/release-key.toml";

    /// The host as the command sees it: three users, and their parts of the work played.
    struct Host {
        dir: OwnedDir,
        /// Each command with its input, and which one fails.
        ran: RefCell<Vec<(String, String)>>,
        refuse: Cell<Option<&'static str>>,
        groups: Cell<&'static str>,
        sudo: Cell<&'static str>,
        home: Cell<&'static str>,
        /// The home of the console's login.
        page: Cell<&'static str>,
        /// The token is there, and what it lacks until it is made anew.
        token: Cell<bool>,
        lacks: Cell<bool>,
        key: String,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            assert!(!line.contains(TOKEN), "{line}");
            let input = match &cmd.input {
                Input::Secret(b) => String::from_utf8(b.clone()).unwrap(),
                _ => String::new(),
            };
            let words = line.split(" install ").nth(1).unwrap_or_default();
            let me = unsafe { (libc::geteuid(), libc::getegid()) };
            let said = |lines: &[&str]| {
                Output::success(serde_json::json!({"ok": true, "messages": lines}).to_string())
            };
            let refused = self.refuse.get();
            let out = if refused.is_some_and(|r| line.contains(r) || input.contains(r)) {
                Output {
                    code: Some(1),
                    ..Output::success(r#"{"ok":false,"error":"refused"}"#)
                }
            } else if line == "getent passwd svc" {
                Output::success("svc:x:7:7::/home/svc:/usr/sbin/nologin\n")
            } else if line == "getent passwd own" {
                let home = self.home.get();
                Output::success(format!("own:x:{}:{}::{home}:/bin/false\n", me.0, me.1))
            } else if line == "getent passwd page" {
                let home = self.page.get();
                Output::success(format!("page:x:{}:9::{home}:/bin/false\n", me.0 + 1))
            } else if line == "getent passwd twin" {
                Output::success(format!("twin:x:{}:9::/var/lib/twin:/bin/false\n", me.0))
            } else if line == "getent passwd gone" {
                Output::failure(2, "")
            } else if line == "getent shadow own" {
                Output::success("own:!*:20000::::::\n")
            } else if line.starts_with("id -G ") {
                Output::success(format!("{}{}\n", me.1, self.groups.get()))
            } else if line.starts_with("sudo ") {
                let user = line.rsplit(' ').next().unwrap();
                Output::success(match self.sudo.get() {
                    "" => format!("User {user} is not allowed to run sudo on h.\n"),
                    rule => {
                        format!("User {user} may run the following commands on h:\n    {rule}\n")
                    }
                })
            } else if line.starts_with("systemctl show ") {
                Output::success(
                    "User=git\nMainPID=42\nActiveState=active\nWorkingDirectory=/f\n\
                     ControlGroup=/c\nExecStart={ path=/f/bin ; argv[]=/f/bin web --config \
                     /f/app.ini ; ignore_errors=no }\n",
                )
            } else if line.contains(" /usr/bin/test -e ") {
                match self.token.get() {
                    true => Output::success(""),
                    false => Output::failure(1, ""),
                }
            } else if words == "profile" {
                Output::success(format!(
                    "# hgl-v3-{}\nmachine = \"m\"\naccount = \"svc\"\nuid = 7\n\
                     home = \"/home/svc\"\nhost = \"one\"\nlisten = \"10.0.0.7\"\n\
                     loopback = \"127.0.0.1\"\nclient = 4322\nlocal = 4323\nmonitor = 8323\n\
                     memory_mib = 4096\nfile_mib = 65536\n",
                    "a".repeat(64)
                ))
            } else if words.starts_with("release-token hgl-v3-") {
                self.lacks.set(false);
                Output::success(format!("{TOKEN}\n"))
            } else if words.starts_with("release-token-lacks ") {
                said(if self.lacks.get() {
                    &["write:repository"]
                } else {
                    &[]
                })
            } else if words == "release-key" {
                said(&[&self.key])
            } else if words.starts_with("secret ") {
                self.token.set(true);
                said(&[])
            } else if words == "release-forge" {
                let request: Request = serde_json::from_str(&input).unwrap();
                said(&[&format!("{:?}", request.step)])
            } else if !words.is_empty() {
                said(&[])
            } else {
                assert!(line.starts_with("systemctl "), "{line}");
                Output::success("")
            };
            self.ran.borrow_mut().push((line, input));
            Ok(out)
        }
    }

    impl Host {
        fn new() -> Self {
            let host = Self {
                dir: OwnedDir::new("own-release").unwrap(),
                ran: Default::default(),
                refuse: Default::default(),
                groups: Default::default(),
                sudo: Default::default(),
                home: Cell::new("/var/lib/own"),
                page: Cell::new("/var/lib/page"),
                token: Default::default(),
                lacks: Default::default(),
                key: hgl_ai_kit::hub::cred::Credential::generate(NAME)
                    .unwrap()
                    .public_key(),
            };
            let base = host.file("base");
            for dir in ["etc/systemd/system", "etc/sudoers.d", "var/lib/own", "f"] {
                fs::create_dir_all(base.join(dir)).unwrap();
            }
            for dir in [
                "",
                "etc",
                "etc/systemd",
                "etc/systemd/system",
                "var",
                "var/lib",
            ] {
                fs::set_permissions(base.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::set_permissions(host.file(HOME), fs::Permissions::from_mode(0o700)).unwrap();
            let ini = "[repository]\nROOT = /f/repos\n[database]\nDB_TYPE = sqlite3\n\
                       PATH = /f/data/forge.db\n";
            fs::write(base.join("f/app.ini"), ini).unwrap();
            fs::write(host.file("installer"), "installer").unwrap();
            fs::write(host.file("release"), "release 1").unwrap();
            let list: toml::Table = serde_json::from_str(LIST).unwrap();
            fs::write(host.file("list.toml"), toml::to_string(&list).unwrap()).unwrap();
            let manifest = format!(
                "name = \"release\"\njob = \"x\"\nplatforms = [\"{}\"]\nprovides = []\n\
                 consumes = []\ncommands = [\"release\"]\n",
                crate::client::platform()
            );
            fs::write(host.file("unit.toml"), manifest).unwrap();
            host.plan(|_| ());
            host
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn plan(&self, change: impl Fn(&mut toml::Table)) {
            let sha = |name: &str| digest(&fs::read(self.file(name)).unwrap());
            let text = format!(
                "account = \"svc\"\nlogin = \"own\"\n[program]\npath = {:?}\nsha256 = \"{}\"\n\
                 manifest = {:?}\n[list]\npath = {:?}\nsha256 = \"{}\"\n[github]\napp_id = 7\n\
                 [forge]\napi_base = \"http://f/api/v1\"\nowner = \"o\"\n[settings]\nx = 1\n",
                self.file("release"),
                sha("release"),
                self.file("unit.toml"),
                self.file("list.toml"),
                sha("list.toml"),
            );
            let mut plan: toml::Table = toml::from_str(&text).unwrap();
            change(&mut plan);
            let file = self.file("plan.toml");
            fs::write(&file, plan.to_string()).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        /// Each step of the installer and of the host's manager, and as whom.
        fn run(&self) -> std::result::Result<Vec<String>, String> {
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: self.file("installer"),
            };
            let done = owner.release(&self.file("plan.toml"));
            done.map_err(|e| e.to_string())?;
            Ok(self.steps())
        }

        fn steps(&self) -> Vec<String> {
            let ran = self.ran.borrow();
            let short = |(line, input): &(String, String)| {
                let Some((_, last)) = line.split_once(" install ") else {
                    return line.starts_with("systemctl ").then(|| line.clone());
                };
                let (_, user) = line.split_once("runuser -u ").unwrap();
                let user = user.split(' ').next().unwrap();
                let last = last.split(" /").next().unwrap();
                let last = last.split(" hgl-v3-").next().unwrap();
                let step = match last {
                    "release-forge" => {
                        let r: Request = serde_json::from_str(input).unwrap();
                        format!(" {:?}", r.step)
                    }
                    _ => String::new(),
                };
                Some(format!("{user}: {last}{step}"))
            };
            ran.iter().filter_map(short).collect()
        }

        fn input(&self, word: &str) -> String {
            let ran = self.ran.borrow();
            let found = ran.iter().rfind(|(line, _)| line.contains(word));
            found.expect(word).1.clone()
        }
    }

    #[test]
    fn the_checks_come_first_the_forge_next_and_the_service_last() {
        let host = Host::new();
        assert_eq!(
            host.run().unwrap(),
            [
                "svc: profile",
                "own: release-check",
                "svc: prepare",
                "systemctl show -p User,MainPID,ExecStart,ActiveState,WorkingDirectory,\
                 ControlGroup -- forgejo.service",
                "git: release-forge Open",
                "git: release-forge Check",
                "git: release-forge Grant",
                "git: release-token",
                "own: secret",
                "own: release-token-lacks",
                "git: release-forge Close",
                "own: release-key",
                "svc: release-handover",
                "svc: apply",
                "own: release-files",
                "systemctl daemon-reload",
                "systemctl enable --quiet hgl-v3-release.service",
                "systemctl restart hgl-v3-release.service",
                "svc: release-health 60s",
            ]
        );
        // The token goes from the forge's user to the unit's login through this process alone.
        assert_eq!(host.input(" install secret "), format!("{TOKEN}\n"));
        assert!(!host.input("release-files").contains(TOKEN));
        let r: Request = serde_json::from_str(&host.input("release-token ")).unwrap();
        assert_eq!(r.user.name, "v3-release");
        assert_eq!(r.user.scopes, "read:user,write:repository");
        assert_eq!(r.mains, ["o/homebrew-hgraph"]);
        assert!(r.tags.contains_key("o/hgl-ai") && r.user.writes.contains(&"o/hgl-ai".into()));
        assert!(r.user.repositories.len() > r.user.writes.len());
        assert_eq!(r.door.admin_token, Path::new("/f/data/.hgl-v3-admin-token"));

        let files: Files = serde_json::from_str(&host.input("release-files")).unwrap();
        assert_eq!(files.url, "nats://10.0.0.7:4322");
        assert_eq!(
            files.github.key_file,
            Path::new("/var/lib/own/github-app.pem")
        );
        let list = fs::read(
            host.file("base")
                .join(files.list.strip_prefix("/").unwrap()),
        );
        assert_eq!(list.unwrap(), fs::read(host.file("list.toml")).unwrap());
        let kept = crate::hub::kept(&fs::read_to_string(host.file(KEPT)).unwrap()).unwrap();
        assert_eq!((kept.account.as_str(), kept.key), ("svc", host.key.clone()));
        let unit = fs::read_to_string(host.file(UNIT)).unwrap();
        for line in [
            "User=own",
            "Environment=HGL_AI_HOST_FILE=/var/lib/own/host.toml",
            "CapabilityBoundingSet=",
            "NoNewPrivileges=yes",
            "RestartSec=10",
        ] {
            assert!(unit.lines().any(|l| l == line), "{line}");
        }
        assert!(!unit.contains("AmbientCapabilities"));
    }

    #[test]
    fn a_newer_program_and_list_take_the_place_of_the_older_ones() {
        let host = Host::new();
        host.run().unwrap();
        let again = host.run().unwrap();
        assert!(
            !again.iter().any(|s| s.starts_with("git: release-token")),
            "{again:?}"
        );
        fs::write(host.file("release"), "release 2").unwrap();
        let list = fs::read_to_string(host.file("list.toml")).unwrap();
        fs::write(host.file("list.toml"), format!("# newer\n{list}")).unwrap();
        host.plan(|_| ());
        host.run().unwrap();
        let all = fs::read_dir(host.file(&format!("base{LIBEXEC}"))).unwrap();
        let mut all: Vec<_> = all
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        let list = fs::read(host.file("list.toml")).unwrap();
        let mut wanted = [
            content_name(NAME, b"release 2"),
            content_name("release-list", &list) + ".toml",
        ];
        wanted.sort();
        assert_eq!(all, wanted);
        // A token that lacks a right is made anew.
        host.lacks.set(true);
        let steps = host.run().unwrap();
        assert!(steps.contains(&"git: release-token".into()), "{steps:?}");
    }

    #[test]
    fn a_refusal_changes_nothing_and_the_administrator_goes() {
        type Change = fn(&Host);
        let refusals: [(Change, &str); 15] = [
            (|h| h.groups.set(" 27"), "further groups"),
            (|h| h.sudo.set("(own) /bin/true"), "sudo lets svc"),
            (|h| h.sudo.set("nonsense"), "does not say clearly"),
            (|h| h.home.set("/home/svc/own"), "a home of its own"),
            (
                |h| {
                    let mode = fs::Permissions::from_mode(0o750);
                    fs::set_permissions(h.file(HOME), mode).unwrap();
                },
                "make the home of own",
            ),
            (
                |h| fs::remove_dir(h.file(HOME)).unwrap(),
                "make the home of own",
            ),
            (
                |h| fs::write(h.file("base/etc/sudoers.d/hgl-v3-own"), "").unwrap(),
                "lets the bridge run agents",
            ),
            (
                |h| fs::write(h.file("release"), "another").unwrap(),
                "not the reviewed file",
            ),
            (
                |h| fs::write(h.file("list.toml"), "release = []").unwrap(),
                "the release list is not the reviewed file",
            ),
            (
                |h| h.plan(|p| p["forge"]["owner"] = "V3-Release".into()),
                "not the owner's",
            ),
            (
                |h| {
                    h.plan(|p| {
                        let github = p["github"].as_table_mut().unwrap();
                        github.insert("key_file".into(), "/home/svc/app.pem".into());
                    })
                },
                "github.key_file must be under /var/lib/own",
            ),
            (
                |h| {
                    h.plan(|p| {
                        let forge = p["forge"].as_table_mut().unwrap();
                        forge.insert("token_file".into(), "github-app.pem".into());
                    })
                },
                "two files of their own",
            ),
            (|h| h.refuse.set(Some("release-check")), "refused"),
            (|h| h.refuse.set(Some("install prepare")), "refused"),
            (|h| h.refuse.set(Some(r#""step":"check""#)), "refused"),
        ];
        for (change, why) in refusals {
            let host = Host::new();
            change(&host);
            let said = host.run().unwrap_err();
            assert!(said.contains(why), "{why}: {said}");
            let steps = host.steps();
            for part in [
                "Grant",
                "release-key",
                "release-handover",
                "apply",
                "secret",
            ] {
                assert!(!steps.iter().any(|s| s.contains(part)), "{why}: {steps:?}");
            }
            assert!(!host.file(UNIT).exists() && !host.file(KEPT).exists());
            assert!(!host.file("base/usr").exists(), "{why}");
            let on = |step: &str| steps.iter().any(|s| s.ends_with(step));
            assert_eq!(on("release-forge Open"), on("release-forge Close"), "{why}");
        }
    }

    /// The settings of the one would take the place of the other's (hgl-ai#4646).
    #[test]
    fn a_login_or_home_of_the_console_is_refused_before_any_change() {
        let console = |h: &Host, user: &str| {
            let unit = h.file("base/etc/systemd/system/hgl-v3-console.service");
            fs::write(unit, format!("[Service]\nUser={user}\n")).unwrap();
        };
        type Change<'a> = &'a dyn Fn(&Host);
        let refusals: [(Change, &str); 4] = [
            // Of a console whose first run was cut off before its service.
            (
                &|h| fs::write(h.file(HOME).join("console.cred"), "").unwrap(),
                "own is the login of the console",
            ),
            (&|h| console(h, "own"), "runs as own"),
            (&|h| console(h, "twin"), "runs as twin"),
            (
                &|h| {
                    console(h, "page");
                    h.page.set("/var/lib/own");
                },
                "runs as page",
            ),
        ];
        for (change, why) in refusals {
            let host = Host::new();
            change(&host);
            let settings = host.file(HOME).join("host.toml");
            fs::write(&settings, "[console]\n").unwrap();
            let said = host.run().unwrap_err();
            assert!(said.contains(why), "{why}: {said}");
            assert!(said.contains("a home of its own"), "{said}");
            assert_eq!(host.steps(), Vec::<String>::new(), "{why}");
            assert_eq!(fs::read_to_string(&settings).unwrap(), "[console]\n");
            assert!(!host.file(UNIT).exists() && !host.file(KEPT).exists());
        }
        for user in ["page", "gone"] {
            let host = Host::new();
            console(&host, user);
            host.run().unwrap();
        }
    }

    #[test]
    fn a_failure_on_the_way_says_so_and_the_next_run_goes_on() {
        for step in [
            r#""step":"grant""#,
            "release-token hgl",
            "install secret",
            "release-key",
            "release-handover",
            "install apply",
            "release-files",
            "systemctl restart",
            "release-health",
        ] {
            let host = Host::new();
            host.refuse.set(Some(step));
            let said = host.run().unwrap_err();
            assert!(said.contains("run the same command again"), "{said}");
            // Whatever failed, the administrator is gone, and nothing is on a line.
            let steps = host.steps();
            assert!(
                steps.contains(&"git: release-forge Close".into()),
                "{step}: {steps:?}"
            );
            host.refuse.set(None);
            host.run().unwrap();
        }
    }

    #[test]
    fn the_release_of_another_hub_and_another_programs_service_stay() {
        let host = Host::new();
        host.run().unwrap();
        let mine = fs::read_to_string(host.file(KEPT)).unwrap();
        fs::write(host.file(KEPT), mine.replace("/home/svc", "/home/other")).unwrap();
        assert!(host.run().unwrap_err().contains("is for the hub of"));
        let host = Host::new();
        fs::write(host.file(UNIT), "[Service]\n").unwrap();
        fs::set_permissions(host.file(UNIT), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(host.run().unwrap_err().contains("not this command's file"));
    }
}

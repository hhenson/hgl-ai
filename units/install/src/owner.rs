//! `install landing FILE`: the one step that the owner runs, as root, for v3's
//! first landing (#3266, #2426). Root only writes the protected files. What
//! belongs to the v3 service user or to the forge's user is done as that user.
use crate::{
    Profile,
    client::{Policy, digest},
    receiver,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

/// v3's own copy of the landing rules, beside no file of v2.
fn policy_path() -> PathBuf {
    "/etc/hgl-v3/landing.toml".into()
}
fn forge_service() -> String {
    "forgejo.service".into()
}
fn health_wait() -> String {
    "60s".into()
}
fn step_wait() -> String {
    "10m".into()
}
const LIBEXEC: &str = "/usr/local/libexec/hgl-v3";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The v3 service login.
    account: String,
    /// Where the landing rules go.
    #[serde(default = "policy_path")]
    policy: PathBuf,
    /// How long a started service has to report its health.
    #[serde(default = "health_wait")]
    health_wait: String,
    /// How long one step may take.
    #[serde(default = "step_wait")]
    step_wait: String,
    /// The reviewed landing rules.
    landing: Policy,
    /// The services to stage and start, as `install stage` takes them.
    program: BTreeMap<String, toml::Table>,
    receiver: Receiver,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receiver {
    path: PathBuf,
    sha256: String,
    #[serde(default = "forge_service")]
    service: String,
    repositories: Vec<String>,
    /// The v3 lander's own user on the forge.
    lander: String,
    /// Only where the forge's settings do not say it.
    root: Option<PathBuf>,
    database: Option<PathBuf>,
    state: Option<PathBuf>,
    #[serde(default)]
    settings: toml::Table,
}

#[derive(Serialize)]
struct Stage<'a> {
    host: &'a str,
    machine: &'a str,
    user: &'a str,
    endpoint: &'a str,
    landing: Policy,
    program: &'a BTreeMap<String, toml::Table>,
}

pub struct Owner<'a> {
    pub sys: &'a dyn System,
    /// Root, and the directory `/`. The tests have their own.
    pub uid: u32,
    pub base: PathBuf,
    pub installer: PathBuf,
}

struct Forge {
    user: String,
    pid: String,
    request: receiver::Request,
}

fn wait(text: &str) -> Result<Duration> {
    hgl_ai_kit::settings::parse_duration(text)
        .filter(|d| !d.is_zero())
        .with_context(|| format!("{text:?} is not a wait such as 60s or 10m"))
}

fn account_ok(name: &str) -> bool {
    !name.is_empty()
        && name != "root"
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("a path is not UTF-8")
}

impl Plan {
    fn read(path: &Path) -> Result<Self> {
        let m = fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            m.is_file() && m.len() <= 1 << 20 && m.mode() & 0o022 == 0,
            "{} can be changed by others",
            path.display()
        );
        let plan: Self = toml::from_str(&fs::read_to_string(path)?)
            .map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e.message()))?;
        ensure!(account_ok(&plan.account), "invalid account");
        for unit in ["lander", "rules"] {
            ensure!(
                plan.program.contains_key(unit),
                "{} names no {unit}, which the first landing needs",
                path.display()
            );
        }
        for unit in plan.program.keys() {
            ensure!(
                crate::hub::APPLICATIONS.contains(&unit.as_str()),
                "{unit} is not a v3 service of this host"
            );
        }
        ensure!(
            !plan.receiver.repositories.is_empty(),
            "receiver.repositories is empty"
        );
        wait(&plan.health_wait)?;
        wait(&plan.step_wait)?;
        Ok(plan)
    }

    /// The lander first: then nothing that v3 states can come before it.
    fn order(&self) -> Vec<&str> {
        std::iter::once("lander")
            .chain(
                self.program
                    .keys()
                    .map(String::as_str)
                    .filter(|n| *n != "lander"),
            )
            .collect()
    }

    /// Files that the services read as their own user, each with its use.
    fn service_files(&self, home: &str) -> Result<Vec<(String, PathBuf)>> {
        let mut out = Vec::new();
        for (unit, table) in &self.program {
            for key in ["path", "manifest"] {
                let path = table.get(key).and_then(|v| v.as_str());
                let path = path.with_context(|| format!("program.{unit} has no {key}"))?;
                out.push((format!("program.{unit}.{key}"), path.into()));
            }
            let settings = table.get("settings").and_then(|v| v.as_table());
            for (key, value) in settings.into_iter().flatten() {
                let nested = value.get("credential").and_then(|v| v.as_str());
                let file = value.as_str().filter(|_| key.ends_with("_file"));
                if let Some(path) = nested.or(file) {
                    let path = match path.strip_prefix("~/") {
                        Some(rest) => format!("{home}/{rest}"),
                        None => path.to_owned(),
                    };
                    out.push((format!("program.{unit}.settings.{key}"), path.into()));
                }
            }
        }
        out.push(("landing.path".into(), self.landing.path.clone()));
        Ok(out)
    }
}

impl Owner<'_> {
    fn at(&self, path: &Path) -> PathBuf {
        self.base.join(path.strip_prefix("/").unwrap_or(path))
    }

    fn run(&self, cmd: Cmd, what: &str) -> Result<String> {
        let out = self
            .sys
            .run(&cmd)
            .with_context(|| format!("cannot run {}", cmd.program))?;
        ensure!(!out.timed_out, "{what} took too long");
        ensure!(out.ok() && !out.stdout_invalid, "{what} failed");
        Ok(out.stdout)
    }

    fn as_user(&self, user: &str, pid: Option<&str>, home: &str) -> Cmd {
        // In the forge service's own view of the files, not only the host's.
        let cmd = match pid {
            Some(pid) => Cmd::new("nsenter").args(["--target", pid, "--mount", "--", "runuser"]),
            None => Cmd::new("runuser"),
        };
        cmd.args(["-u", user, "--", "/usr/bin/env", "-i"])
            .arg(format!("HOME={home}"))
            .arg("PATH=/usr/bin:/bin:/usr/sbin:/sbin")
            .cwd("/")
            .bounded_output(1 << 20)
    }

    /// Run this installer as another user and pass on what it says.
    fn install(&self, cmd: Cmd, words: &[&str], input: String, limit: Duration) -> Result<()> {
        let cmd = cmd
            .arg(text(&self.installer)?)
            .args(["--json", "install"])
            .args(words.iter().copied())
            .secret(input)
            .limit(limit);
        let out = self.sys.run(&cmd)?;
        let what = words.join(" ");
        ensure!(!out.timed_out, "`install {what}` took too long");
        let said: serde_json::Value = serde_json::from_str(&out.stdout)
            .map_err(|_| anyhow::anyhow!("`install {what}` gave no answer"))?;
        if let Some(why) = said["error"].as_str() {
            bail!("{why}");
        }
        ensure!(out.ok() && said["ok"] == true, "`install {what}` failed");
        for line in said["messages"].as_array().into_iter().flatten() {
            report!("  {}", line.as_str().unwrap_or_default());
        }
        Ok(())
    }

    /// Everything on the way to a file that root installs.
    fn protected(&self, path: &Path) -> Result<()> {
        for dir in path.ancestors().skip(1) {
            let dir = self.at(dir);
            if let Ok(m) = dir.symlink_metadata() {
                ensure!(
                    m.is_dir() && m.uid() == self.uid && m.mode() & 0o022 == 0,
                    "{} is not a directory that only root can change",
                    dir.display()
                );
            }
            if dir == self.base {
                break;
            }
        }
        Ok(())
    }

    /// True if the same file is there. Another one is never replaced.
    fn has(&self, path: &Path, bytes: &[u8]) -> Result<bool> {
        self.protected(path)?;
        let at = self.at(path);
        let Ok(m) = at.symlink_metadata() else {
            return Ok(false);
        };
        ensure!(
            m.is_file()
                && m.uid() == self.uid
                && m.mode() & 0o022 == 0
                && m.nlink() == 1
                && fs::read(&at)? == bytes,
            "{} is already there and differs from the reviewed file. Nothing was replaced",
            path.display()
        );
        Ok(true)
    }

    fn put(&self, path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
        if self.has(path, bytes)? {
            report!("{} is already there", path.display());
            return Ok(());
        }
        let at = self.at(path);
        let dir = at.parent().context("no directory")?;
        for missing in dir
            .ancestors()
            .take_while(|d| !d.exists())
            .collect::<Vec<_>>()
            .iter()
            .rev()
        {
            fs::create_dir(missing)?;
            fs::set_permissions(missing, fs::Permissions::from_mode(0o755))?;
        }
        let stage = dir.join(format!(".hgl-v3-{}", hgl_ai_kit::hub::new_id()));
        let done = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&stage)?;
            file.write_all(bytes)?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()?;
            renameat_with(CWD, &stage, CWD, &at, RenameFlags::NOREPLACE)?;
            Ok(())
        })();
        if done.is_err() {
            let _ = fs::remove_file(&stage);
        }
        done?;
        fs::File::open(dir)?.sync_all()?;
        report!("installed {}", path.display());
        Ok(())
    }

    fn reviewed(&self, path: &Path, sha256: &str, what: &str) -> Result<Vec<u8>> {
        let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            digest(&bytes) == sha256,
            "{what} is not the reviewed file: {}",
            path.display()
        );
        Ok(bytes)
    }

    fn forge(&self, plan: &Plan, profile: &Profile, program: PathBuf) -> Result<Forge> {
        let r = &plan.receiver;
        let shown = self.run(
            Cmd::new("systemctl")
                .args(["show", "-p", "User,MainPID,ExecStart,ActiveState", "--"])
                .arg(&r.service),
            "reading the forge's service",
        )?;
        let field = |name: &str| {
            shown
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
                .to_owned()
        };
        let (user, pid) = (field("User"), field("MainPID"));
        ensure!(
            field("ActiveState") == "active"
                && account_ok(&user)
                && pid.parse::<u32>().is_ok_and(|n| n > 1),
            "{} does not run under a user of its own",
            r.service
        );
        let places = match (&r.root, &r.database) {
            (Some(root), Some(database)) => (root.clone(), database.clone()),
            _ => {
                let exec = field("ExecStart");
                let argv = exec
                    .split_once("argv[]=")
                    .and_then(|(_, a)| a.split_once(" ;"))
                    .map(|(a, _)| a)
                    .unwrap_or_default();
                let mut words = argv
                    .split(' ')
                    .skip_while(|w| !matches!(*w, "--config" | "-c"));
                let file = words
                    .nth(1)
                    .context("the forge's service names no settings file")?;
                let ini = fs::read_to_string(self.at(Path::new(file)))
                    .context("cannot read the forge's settings")?;
                let (root, database) = crate::forge::places(&ini)?;
                (
                    r.root.clone().unwrap_or(root),
                    r.database.clone().unwrap_or(database),
                )
            }
        };
        let state = match &r.state {
            Some(state) => state.clone(),
            None => places
                .1
                .parent()
                .context("no database directory")?
                .join("hgl-receiver"),
        };
        ensure!(
            state.is_absolute() && !state.starts_with(&places.0),
            "the receiver's state must be outside the repositories"
        );
        Ok(Forge {
            request: receiver::Request {
                program,
                sha256: r.sha256.clone(),
                root: places.0,
                database: places.1,
                state,
                repositories: r.repositories.clone(),
                lander: r.lander.clone(),
                url: profile.url(),
                landing: plan.policy.clone(),
                settings: r.settings.clone(),
                credential: None,
            },
            user,
            pid,
        })
    }

    pub fn landing(&self, file: &Path) -> Result<()> {
        ensure!(
            unsafe { libc::geteuid() } == self.uid,
            "run this command as root: it works for two users of this host"
        );
        let plan = Plan::read(file)?;
        let limit = wait(&plan.step_wait)?;
        let account = plan.account.as_str();

        report!("Checking first. Nothing is changed until every check passes.");
        let policy = self.reviewed(&plan.landing.path, &plan.landing.sha256, "the landing file")?;
        let rules = crate::doctor::reviewed_policy(std::str::from_utf8(&policy)?)?;
        for repo in &plan.receiver.repositories {
            let name = repo.rsplit('/').next().unwrap_or_default();
            ensure!(
                rules
                    .get("github")
                    .and_then(|g| g.get("gate")?.get(name))
                    .is_some(),
                "the landing file has no rules for {name}"
            );
        }
        ensure!(
            plan.policy.is_absolute() && !plan.policy.starts_with("/etc/hgl-ai"),
            "v3's landing rules may not go into v2's directory"
        );
        self.has(&plan.policy, &policy)?;
        let receiver = self.reviewed(
            &plan.receiver.path,
            &plan.receiver.sha256,
            "the receiver program",
        )?;
        // Named by content, so that a push in flight keeps the program it has.
        let installed =
            Path::new(LIBEXEC).join(format!("receiver-{}", &plan.receiver.sha256[..12]));
        self.has(&installed, &receiver)?;

        let entry = self.run(
            Cmd::new("getent").args(["passwd", account]),
            "looking up the v3 service user",
        )?;
        let home = entry
            .trim()
            .split(':')
            .nth(5)
            .filter(|h| h.starts_with('/'))
            .context("the v3 service user has no home")?;
        let v3 = || self.as_user(account, None, home);
        let unread = |cmd: &dyn Fn() -> Cmd, files: &[(String, PathBuf)]| -> Result<Vec<String>> {
            let mut out = Vec::new();
            for (what, path) in files {
                let cmd = cmd().args(["/usr/bin/test", "-r"]).arg(text(path)?);
                if !self.sys.run(&cmd)?.ok() {
                    out.push(format!("{what} ({})", path.display()));
                }
            }
            Ok(out)
        };
        let installer = ("this installer".to_owned(), self.installer.clone());
        let mut files = plan.service_files(home)?;
        files.push(installer.clone());
        let missing = unread(&v3, &files)?;
        ensure!(
            missing.is_empty(),
            "{account} cannot read: {}. This command makes no credential and no token",
            missing.join(", ")
        );
        for (unit, table) in &plan.program {
            let get = |key: &str| table.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            self.reviewed(Path::new(get("path")), get("sha256"), unit)?;
        }
        let profile = self.run(
            v3().arg(text(&self.installer)?)
                .args(["install", "profile"]),
            "reading the running v3 hub's settings",
        )?;
        let hub: Profile =
            toml::from_str(&profile).map_err(|_| anyhow::anyhow!("invalid hub profile"))?;
        hub.validate()?;
        ensure!(hub.account == account, "the v3 hub belongs to another user");
        report!("v3 hub:");
        self.install(v3(), &["prepare"], profile.clone(), limit)?;

        self.install(v3(), &["first-event"], String::new(), limit)?;

        let mut forge = self.forge(&plan, &hub, plan.receiver.path.clone())?;
        let forge_home = "/";
        let (user, pid) = (forge.user.clone(), forge.pid.clone());
        let git = || self.as_user(&user, Some(&pid), forge_home);
        let files = [
            installer,
            ("receiver.path".to_owned(), plan.receiver.path.clone()),
        ];
        let missing = unread(&git, &files)?;
        ensure!(
            missing.is_empty(),
            "the forge's user {user} cannot read: {}",
            missing.join(", ")
        );
        report!("forge:");
        let ask = |r: &receiver::Request| Ok::<_, anyhow::Error>(serde_json::to_string(r)?);
        self.install(git(), &["receiver"], ask(&forge.request)?, limit)?;

        report!("Every check passed. Now the changes.");
        let change = || -> Result<()> {
            self.put(&plan.policy, &policy, 0o644)?;
            self.put(&installed, &receiver, 0o755)?;
            report!("v3 hub:");
            self.install(v3(), &["apply"], profile, limit)?;
            report!(
                "v3 services (each has {} to report its health):",
                plan.health_wait
            );
            let stage = toml::to_string(&Stage {
                host: &hub.host,
                machine: &hub.machine,
                user: account,
                endpoint: &hub.url(),
                landing: Policy {
                    path: plan.policy.clone(),
                    sha256: plan.landing.sha256.clone(),
                },
                program: &plan.program,
            })?;
            self.install(v3(), &["stage"], stage, limit)?;
            let mut words = vec!["start", plan.health_wait.as_str()];
            words.extend(plan.order());
            self.install(v3(), &words, String::new(), limit)?;
            // From the v3 user to the forge's user through this process alone.
            let key = self.run(
                v3().arg(text(&self.installer)?)
                    .args(["install", "receiver-key"]),
                "reading the receiver's key",
            )?;
            forge.request.credential = Some(key);
            forge.request.program = installed;
            report!("forge:");
            self.install(git(), &["receiver"], ask(&forge.request)?, limit)?;
            Ok(())
        };
        change().context("Stopped. What was changed is named above and can stay. Correct this, then run the same command again")?;
        report!("Done. v3 can judge landings. v2 was not changed, and this command can run again.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::cell::RefCell;

    const RULES: &str = include_str!(
        "../../../contracts/lander/file.lander.landing.v1.examples/ok/tiers-and-bar.json"
    );
    const KEY: &str = "the receiver's private key";

    /// The host's commands, played. `refuse` names one that fails.
    struct Host {
        dir: OwnedDir,
        ran: RefCell<Vec<(String, String)>>,
        refuse: RefCell<Option<&'static str>>,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let input = match &cmd.input {
                Input::Secret(b) => String::from_utf8(b.clone()).unwrap(),
                _ => String::new(),
            };
            let refused = self.refuse.borrow().is_some_and(|r| line.contains(r));
            let words = line.split(" --json install ").nth(1).map(str::to_owned);
            let out = if refused && words.is_some() {
                let mut out = Output::success(r#"{"ok":false,"error":"played refusal"}"#);
                out.code = Some(1);
                out
            } else if refused {
                Output::failure(1, "")
            } else if words.is_some() {
                Output::success(r#"{"ok":true,"messages":["fine"]}"#)
            } else if line.starts_with("getent ") {
                Output::success("svc:x:7:7::/home/svc:/bin/sh\n")
            } else if line.starts_with("systemctl show ") {
                Output::success(
                    "User=git\nMainPID=77\nActiveState=active\nExecStart={ path=/f ; \
                     argv[]=/f web --config /etc/f/app.ini ; ignore_errors=no }\n",
                )
            } else if line.ends_with(" install profile") {
                Output::success(
                    "machine = \"m\"\naccount = \"svc\"\nuid = 7\nhome = \"/home/svc\"\n\
                     host = \"one\"\nlisten = \"10.0.0.7\"\nloopback = \"127.0.0.1\"\n\
                     client = 4322\nlocal = 4323\nmonitor = 8323\nmemory_mib = 4096\n\
                     file_mib = 65536\n",
                )
            } else if line.ends_with(" install receiver-key") {
                Output::success(KEY)
            } else {
                assert!(line.contains(" /usr/bin/test -r "), "{line}");
                Output::success("")
            };
            self.ran
                .borrow_mut()
                .push((words.unwrap_or_else(|| line.clone()), input));
            assert!(!line.contains(KEY), "a key on a command line");
            Ok(out)
        }
    }

    impl Host {
        fn new() -> Self {
            let dir = OwnedDir::new("owner").unwrap();
            let at = |p: &str| dir.path().join(p);
            fs::create_dir_all(at("base/etc/f")).unwrap();
            for d in ["", "base", "base/etc", "base/etc/f"] {
                fs::set_permissions(at(d), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let ini = "[database]\nDB_TYPE = sqlite3\nPATH = /f/data/f.db\n\
                       [repository]\nROOT = /f/repos\n";
            fs::write(at("base/etc/f/app.ini"), ini).unwrap();
            let rules: serde_json::Value = serde_json::from_str(RULES).unwrap();
            fs::write(at("landing.toml"), toml::to_string(&rules).unwrap()).unwrap();
            for name in ["lander", "rules", "receiver"] {
                fs::write(at(name), name).unwrap();
            }
            let host = Self {
                dir,
                ran: Default::default(),
                refuse: Default::default(),
            };
            host.plan(|_| {});
            host
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Write the owner's file, with one change.
        fn plan(&self, change: impl Fn(&mut toml::Table)) {
            let program = |name: &str| {
                let path = self.file(name);
                format!(
                    "path = {:?}\nsha256 = \"{}\"\n",
                    path,
                    digest(&fs::read(&path).unwrap())
                )
            };
            let repo = serde_json::from_str::<serde_json::Value>(RULES).unwrap();
            let gates = repo["github"]["gate"].as_object().unwrap();
            let text = format!(
                "account = \"svc\"\n[landing]\n{}[program.lander]\nmanifest = \"/m\"\n{}\
                 [program.lander.settings]\ntoken_file = \"~/token\"\n\
                 [program.rules]\nmanifest = \"/m\"\n{}[receiver]\nlander = \"v3-lander\"\n\
                 repositories = [\"o/{}\"]\n{}",
                program("landing.toml"),
                program("lander"),
                program("rules"),
                gates.keys().next().unwrap(),
                program("receiver"),
            );
            let mut table: toml::Table = toml::from_str(&text).unwrap();
            change(&mut table);
            let file = self.file("plan.toml");
            fs::write(&file, toml::to_string(&table).unwrap()).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn run(&self) -> std::result::Result<Vec<String>, String> {
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: "/i/hgl-ai-install".into(),
            };
            owner
                .landing(&self.file("plan.toml"))
                .map_err(|e| format!("{e:#}"))?;
            Ok(self.steps())
        }

        /// What ran as another user, without the looks at files.
        fn steps(&self) -> Vec<String> {
            let ran = self.ran.borrow();
            let lines = ran.iter().map(|(l, _)| l.as_str());
            lines
                .filter(|l| !l.contains(" /usr/bin/test -r "))
                .map(|l| l.rsplit(" install ").next().unwrap().to_owned())
                .collect()
        }

        fn untouched(&self) -> bool {
            !self.file("base/etc/hgl-v3").exists() && !self.file("base/usr").exists()
        }
    }

    #[test]
    fn every_check_comes_before_the_first_change_and_a_second_run_is_the_same() {
        let host = Host::new();
        let wanted = [
            "getent passwd svc",
            "profile",
            "prepare",
            "first-event",
            "systemctl show -p User,MainPID,ExecStart,ActiveState -- forgejo.service",
            "receiver",
            "apply",
            "stage",
            "start 60s lander rules",
            "receiver-key",
            "receiver",
        ];
        assert_eq!(host.run().unwrap(), wanted);
        let policy = host.file("base/etc/hgl-v3/landing.toml");
        let program = host.file(&format!(
            "base{LIBEXEC}/receiver-{}",
            &digest(b"receiver")[..12]
        ));
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!((mode(&policy), mode(&program)), (0o644, 0o755));
        assert_eq!(fs::read(&program).unwrap(), b"receiver");

        // The key reaches the forge's user on a pipe, and only after the check.
        let requests: Vec<receiver::Request> = host
            .ran
            .borrow()
            .iter()
            .filter(|(l, _)| l == "receiver")
            .map(|(_, input)| serde_json::from_str(input).unwrap())
            .collect();
        assert_eq!(requests[0].credential, None);
        assert_eq!(requests[1].credential.as_deref(), Some(KEY));
        assert_eq!(requests[1].state, Path::new("/f/data/hgl-receiver"));
        assert!(requests[1].program.starts_with(LIBEXEC));
        let ran = host.ran.borrow();
        let stage = &ran.iter().find(|(l, _)| l == "stage").unwrap().1;
        assert!(stage.contains("/etc/hgl-v3/landing.toml"), "{stage}");
        drop(ran);

        assert_eq!(host.run().unwrap(), wanted);
    }

    #[test]
    fn a_refused_check_leaves_everything_as_it_was() {
        let host = Host::new();
        for step in [
            "getent",
            "/usr/bin/test -r /home/svc/token",
            "install profile",
            "install prepare",
            "install first-event",
            "systemctl",
            "install receiver",
        ] {
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(host.untouched() && !why.contains("Stopped."), "{step}");
            let reasons = ["played refusal", "failed", "cannot read"];
            assert!(reasons.iter().any(|r| why.contains(r)), "{step}: {why}");
            assert!(!host.steps().iter().any(|s| s == "apply"), "{step}");
            if step.contains("token") {
                assert!(why.contains("program.lander.settings.token_file"), "{why}");
            }
        }
        host.refuse.replace(None);
        type Change = fn(&mut toml::Table);
        let bad: [(&str, Change); 6] = [
            ("not the reviewed file", |t| {
                t["landing"]["sha256"] = "0".into();
            }),
            ("receiver program", |t| {
                t["receiver"]["sha256"] = "0".into();
            }),
            ("no rules for other", |t| {
                t["receiver"]["repositories"] = vec!["o/other"].into();
            }),
            ("names no rules", |t| {
                t["program"].as_table_mut().unwrap().remove("rules");
            }),
            ("v2's directory", |t| {
                t.insert("policy".into(), "/etc/hgl-ai/landing.toml".into());
            }),
            ("not a wait", |t| {
                t.insert("health_wait".into(), "soon".into());
            }),
        ];
        for (reason, change) in bad {
            host.plan(change);
            let why = host.run().unwrap_err();
            assert!(why.contains(reason) && host.untouched(), "{reason}: {why}");
        }
    }

    #[test]
    fn a_stop_in_the_middle_says_so_and_the_next_run_finishes() {
        let host = Host::new();
        for step in ["install apply", "install stage", "install start"] {
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(why.contains("run the same command again"), "{why}");
            assert!(why.contains("played refusal"), "{why}");
            assert_eq!(host.steps().iter().filter(|s| *s == "receiver").count(), 1);
        }
        host.refuse.replace(None);
        host.run().unwrap();

        // Other landing rules that are already in force are never replaced.
        let policy = host.file("base/etc/hgl-v3/landing.toml");
        fs::write(&policy, "other").unwrap();
        let why = host.run().unwrap_err();
        assert!(why.contains("differs from the reviewed file"), "{why}");
        assert_eq!(fs::read(&policy).unwrap(), b"other");
        assert_eq!(host.steps(), Vec::<String>::new());

        // Nor is a file put where others can write.
        fs::remove_file(&policy).unwrap();
        let dir = policy.parent().unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(host.run().unwrap_err().contains("only root can change"));
        assert!(!policy.exists());
    }
}

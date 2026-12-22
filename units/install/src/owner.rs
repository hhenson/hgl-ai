//! `install landing FILE`: the one step that the owner runs, as root, for v3's
//! first landing (#3266, #2426). Root only writes the protected files. What
//! belongs to the v3 service user or to the forge's user is done as that user.
use crate::{
    Profile,
    access::{self, Step},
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
    path::{Component, Path, PathBuf},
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
fn adaptor_user() -> String {
    "v3-forge".into()
}
const LIBEXEC: &str = "/usr/local/libexec/hgl-v3";
/// Work directories of a run, removed at its end or by the next one.
const WORK: &str = ".run-";
/// The rights of each token (FORGE-4). The lander only pushes with Git.
const LANDER_SCOPES: &str = "write:repository";
const ADAPTOR_READS: &str = "read:user,read:issue,read:repository";
/// It makes pull requests only where a Ready may write.
const ADAPTOR_WRITES: &str = "read:user,read:issue,write:repository";
/// Pass a producer's bytes to a file that only root can read.
const TO_FILE: &str = r#"umask 077; out=$1; shift; "$@" >"$out""#;
/// Unpack as root with none of the producer's owners or modes.
const TO_DIR: &str = r#"umask 077; out=$1; shift
"$@" | tar --no-same-owner --no-same-permissions -xf - -C "$out""#;
/// SQLite writes the copy as the forge's user, in a directory of its own.
const DUMP: &str = r#"umask 077; t=$(mktemp -d "$2/hgl-snapshot.XXXXXXXX") || exit 1
trap 'rm -rf "$t"' EXIT
cd "$t" && sqlite3 -batch -readonly -init /dev/null "$1" ".timeout 30000" ".backup copy.db" >&2 &&
cat copy.db"#;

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
    forge: Forges,
    snapshot: Snapshot,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forges {
    /// An administrator's token file that only the forge's user can read.
    admin_token: PathBuf,
    /// The adaptor's own user. The lander's is `receiver.lander`.
    #[serde(default = "adaptor_user")]
    adaptor: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    /// Root's own directory, better on another disk.
    dir: PathBuf,
    /// The installer that made the running hub. A newer one refuses its store.
    installer: Policy,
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
    hosts: Option<String>,
    user: String,
    pid: String,
    ini: String,
    request: receiver::Request,
    access: access::Request,
}

/// The three files that hold what this command makes for v3's services.
struct Secrets {
    lander: PathBuf,
    adaptor: PathBuf,
    hook: PathBuf,
}

/// What a snapshot needs of this run.
struct Snap<'a> {
    dir: &'a Path,
    home: &'a str,
    forge: &'a Forge,
    /// The v3 user with this installer and without it, and the forge's user.
    v3: &'a dyn Fn() -> Cmd,
    plain: &'a dyn Fn() -> Cmd,
    git: &'a dyn Fn() -> Cmd,
    limit: Duration,
}

/// Directories that this run made. They go again if it changed nothing.
#[derive(Default)]
struct Made(Vec<PathBuf>);
impl Made {
    fn dirs(&mut self, owner: &Owner, path: &Path) -> Result<()> {
        owner.protected(&path.join("x"))?;
        let at = owner.at(path);
        let missing: Vec<_> = at.ancestors().take_while(|d| !d.exists()).collect();
        for dir in missing.into_iter().rev() {
            fs::create_dir(dir)?;
            self.0.push(dir.into());
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }
    fn keep(&mut self) {
        self.0.clear();
    }
}
impl Drop for Made {
    fn drop(&mut self) {
        for dir in self.0.iter().rev() {
            // Only an empty one.
            let _ = fs::remove_dir(dir);
        }
    }
}

/// A directory of this run alone, gone with it.
struct Work(PathBuf);
impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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
        for unit in ["lander", "rules", "forge"] {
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
        let made = self.secrets(home)?;
        out.retain(|(_, p)| ![&made.lander, &made.adaptor, &made.hook].contains(&p));
        Ok(out)
    }

    fn setting(&self, unit: &str, keys: &[&str]) -> Result<&toml::Value> {
        let mut value = self.program[unit].get("settings");
        for key in keys {
            value = value.and_then(|v| v.get(key));
        }
        value.with_context(|| format!("program.{unit}.settings has no {}", keys.join(".")))
    }

    fn word(&self, unit: &str, keys: &[&str]) -> Result<&str> {
        let value = self.setting(unit, keys)?.as_str();
        value.with_context(|| format!("program.{unit}.settings.{} is no text", keys.join(".")))
    }

    fn secrets(&self, home: &str) -> Result<Secrets> {
        let path = |unit: &str, keys: &[&str]| -> Result<PathBuf> {
            let text = self.word(unit, keys)?;
            let path = match text.strip_prefix("~/") {
                Some(rest) => Path::new(home).join(rest),
                None => text.into(),
            };
            let plain = path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::RootDir));
            ensure!(
                plain && path.starts_with(home) && path != Path::new(home),
                "program.{unit}.settings.{} must be under {home}",
                keys.join(".")
            );
            Ok(path)
        };
        let made = Secrets {
            lander: path("lander", &["forge", "credential"])?,
            adaptor: path("forge", &["token_file"])?,
            hook: path("forge", &["secret_file"])?,
        };
        ensure!(
            made.lander != made.adaptor && made.adaptor != made.hook && made.hook != made.lander,
            "two of the services' secret files are the same"
        );
        Ok(made)
    }

    /// `owner/name` of each repository that the adaptor watches.
    fn watched(&self) -> Result<Vec<String>> {
        let owner = self.word("forge", &["owner"])?;
        let all = self.setting("forge", &["repositories"])?.as_array();
        let all: Vec<String> = all
            .into_iter()
            .flatten()
            .filter_map(|v| Some(format!("{owner}/{}", v.as_str()?)))
            .collect();
        for repo in &self.receiver.repositories {
            ensure!(
                all.contains(repo) && receiver::valid_repository(repo),
                "program.forge.settings does not watch {repo}"
            );
        }
        for repo in &all {
            ensure!(receiver::valid_repository(repo), "invalid name {repo:?}");
        }
        Ok(all)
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
        // The forge's: in its service's own view of the files, not the host's.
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
            .args(["--json", "install"])
            .args(words.iter().copied())
            .secret(input)
            .time_limit(Some(limit));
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

    fn forge(
        &self,
        plan: &Plan,
        url: String,
        program: PathBuf,
        [lander_token, adaptor_token]: [bool; 2],
    ) -> Result<Forge> {
        let r = &plan.receiver;
        let shown = self.run(
            Cmd::new("systemctl")
                .args([
                    "show",
                    "-p",
                    "User,MainPID,ExecStart,ActiveState,WorkingDirectory",
                    "--",
                ])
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
        let exec = field("ExecStart");
        let argv = exec
            .split_once("argv[]=")
            .and_then(|(_, a)| a.split_once(" ;"))
            .map(|(a, _)| a)
            .unwrap_or_default();
        let binary = argv.split(' ').next().unwrap_or_default();
        let file = argv
            .split(' ')
            .skip_while(|w| !matches!(*w, "--config" | "-c"))
            .nth(1)
            .context("the forge's service names no settings file")?;
        let ini = fs::read_to_string(self.at(Path::new(file)))
            .context("cannot read the forge's settings")?;
        let places = match (&r.root, &r.database) {
            (Some(root), Some(database)) => (root.clone(), database.clone()),
            _ => {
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
        let main = r.settings.get("main").and_then(|v| v.as_str());
        let writes = plan
            .setting("forge", &["ready"])
            .is_ok_and(|v| v.as_array().is_some_and(|rows| !rows.is_empty()));
        let events = plan.setting("forge", &["events"])?.as_array();
        let access = access::Request {
            step: Step::Check,
            forge: binary.into(),
            config: file.into(),
            work: field("WorkingDirectory").into(),
            admin_token: plan.forge.admin_token.clone(),
            api: plan.word("forge", &["api_base"])?.into(),
            main: main.unwrap_or("main").into(),
            lander: access::User {
                name: r.lander.clone(),
                repositories: r.repositories.clone(),
                scopes: LANDER_SCOPES.into(),
                has_token: lander_token,
            },
            adaptor: access::User {
                name: plan.forge.adaptor.clone(),
                repositories: plan.watched()?,
                scopes: if writes {
                    ADAPTOR_WRITES
                } else {
                    ADAPTOR_READS
                }
                .into(),
                has_token: adaptor_token,
            },
            hook: access::Hook {
                url: plan.word("forge", &["url"])?.into(),
                events: events
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                secret: None,
            },
        };
        for name in [&access.lander.name, &access.adaptor.name] {
            ensure!(account_ok(name), "invalid forge user name {name:?}");
        }
        Ok(Forge {
            hosts: crate::forge::webhook_hosts(&ini)?,
            access,
            ini: file.into(),
            request: receiver::Request {
                program,
                sha256: r.sha256.clone(),
                root: places.0,
                database: places.1,
                state,
                repositories: r.repositories.clone(),
                lander: r.lander.clone(),
                url,
                landing: plan.policy.clone(),
                settings: r.settings.clone(),
                credential: None,
                undo: false,
            },
            user,
            pid,
        })
    }

    /// A directory of this run alone, for the programs that other users run
    /// and for copies of data. What an interrupted run left goes first.
    fn work(&self, parent: &Path, mode: u32) -> Result<Work> {
        self.protected(&parent.join("x"))?;
        let parent = self.at(parent);
        for old in fs::read_dir(&parent)? {
            let old = old?;
            if old.file_name().to_string_lossy().starts_with(WORK) {
                fs::remove_dir_all(old.path())?;
            }
        }
        let dir = parent.join(format!("{WORK}{}", hgl_ai_kit::hub::new_id()));
        fs::create_dir(&dir)?;
        let work = Work(dir);
        fs::set_permissions(&work.0, fs::Permissions::from_mode(mode))?;
        Ok(work)
    }

    /// Copy a reviewed program where the other users can run and not change it.
    fn program(&self, work: &Work, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = work.0.join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&path)?;
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    /// One copy of the forge's database and the stopped hub's store, checked by
    /// the installer that fits that hub. A finished one is never taken again.
    fn snapshot(&self, s: &Snap, name: &str, generation: &str, installer: &Path) -> Result<()> {
        let done = s.dir.join(format!("{name}-{}", &generation[..12]));
        if self.at(&done).join("manifest.json").is_file() {
            report!("snapshot {} is already there", done.display());
            return Ok(());
        }
        let work = self.work(s.dir, 0o700)?;
        let (from, to) = (work.0.join("source"), work.0.join("copy"));
        for dir in [&from, &to] {
            fs::create_dir(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let pipe = |script: &str, out: &Path, from: Cmd, what: &str| -> Result<()> {
            let cmd = Cmd::new("bash")
                .args(["-o", "pipefail", "-c", script, "sh"])
                .arg(text(out)?)
                .args(from.argv())
                .cwd("/")
                .time_limit(Some(s.limit));
            self.run(cmd, what).map(drop)
        };
        report!("v3 hub: stopped for a moment, for the snapshot");
        self.install((s.v3)(), &["hub", "stop"], String::new(), s.limit)?;
        let copied = pipe(
            TO_DIR,
            &from,
            (s.plain)().args(["tar", "-cf", "-", "-C"]).args([
                format!("{}/.local/share/hgl-v3/nats", s.home),
                "store".into(),
            ]),
            "copying the v3 hub's store",
        );
        self.install((s.v3)(), &["hub", "start"], String::new(), s.limit)?;
        copied?;
        let place = s.forge.request.state.parent().context("no directory")?;
        pipe(
            TO_FILE,
            &from.join("forge.db"),
            (s.git)()
                .args(["sh", "-c", DUMP, "sh"])
                .arg(text(&s.forge.request.database)?)
                .arg(text(place)?),
            "copying the forge's database",
        )?;
        let ini = fs::read(self.at(Path::new(&s.forge.ini)))?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(from.join("app.ini"))?
            .write_all(&ini)?;
        self.install(
            Cmd::new(text(installer)?).cwd("/").bounded_output(1 << 20),
            &["backup", text(&from)?, text(&to)?],
            String::new(),
            s.limit,
        )?;
        renameat_with(CWD, &to, CWD, self.at(&done), RenameFlags::NOREPLACE)?;
        fs::File::open(self.at(s.dir))?.sync_all()?;
        report!("snapshot {}", done.display());
        Ok(())
    }

    pub fn landing(&self, file: &Path, undo: bool) -> Result<()> {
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
        let receiver = self.reviewed(
            &plan.receiver.path,
            &plan.receiver.sha256,
            "the receiver program",
        )?;
        // Named by content, so that a push in flight keeps the program it has.
        let installed =
            Path::new(LIBEXEC).join(format!("receiver-{}", &plan.receiver.sha256[..12]));
        if !undo {
            self.has(&plan.policy, &policy)?;
        }
        self.has(&installed, &receiver)?;
        let before = &plan.snapshot.installer;
        let before = self.reviewed(&before.path, &before.sha256, "the earlier installer")?;

        let mut made = Made::default();
        made.dirs(self, Path::new(LIBEXEC))?;
        let lock = fs::File::open(self.at(Path::new(LIBEXEC)))?;
        lock.try_lock()
            .map_err(|_| anyhow::anyhow!("another run of this command is not done yet"))?;
        let work = self.work(Path::new(LIBEXEC), 0o755)?;
        let this = self.program(&work, "hgl-ai-install", &fs::read(&self.installer)?)?;
        let before = self.program(&work, "hgl-ai-install-before", &before)?;
        let trial = self.program(&work, "hgl-ai-receiver", &receiver)?;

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
        let this = text(&this)?;
        let plain = || self.as_user(account, None, home);
        let v3 = || plain().arg(this);
        if undo {
            return self.undo(&plan, trial, this, limit);
        }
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
        let missing = unread(&plain, &plan.service_files(home)?)?;
        ensure!(
            missing.is_empty(),
            "{account} cannot read: {}. This command does not make these",
            missing.join(", ")
        );
        let secrets = plan.secrets(home)?;
        let there = |path: &Path| -> Result<bool> {
            Ok(unread(&plain, &[(String::new(), path.into())])?.is_empty())
        };
        let has = [there(&secrets.lander)?, there(&secrets.adaptor)?];
        let has_secret = there(&secrets.hook)?;
        for (unit, table) in &plan.program {
            let get = |key: &str| table.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            self.reviewed(Path::new(get("path")), get("sha256"), unit)?;
        }
        // The profile, after a line with the hub's generation.
        let profile = || -> Result<(String, String)> {
            let text = self.run(
                v3().args(["install", "profile"]),
                "reading the running v3 hub's settings",
            )?;
            let generation = text
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("# hgl-v3-"));
            let generation = generation
                .filter(|g| g.len() >= 12 && g.bytes().all(|b| b.is_ascii_hexdigit()))
                .context("the v3 hub has no generation")?;
            Ok((generation.to_owned(), text.clone()))
        };
        let (generation, hub_text) = profile()?;
        let hub: Profile =
            toml::from_str(&hub_text).map_err(|_| anyhow::anyhow!("invalid hub profile"))?;
        hub.validate()?;
        ensure!(hub.account == account, "the v3 hub belongs to another user");
        report!("v3 hub:");
        self.install(v3(), &["prepare"], hub_text.clone(), limit)?;
        // Verify refuses exactly while an apply has something to do.
        let upgrade = self
            .install(v3(), &["verify"], hub_text.clone(), limit)
            .is_err();
        self.install(v3(), &["first-event"], String::new(), limit)?;
        let dir = &plan.snapshot.dir;
        ensure!(
            dir.is_absolute() && self.at(dir).is_dir(),
            "snapshot.dir {} is no directory",
            dir.display()
        );
        self.protected(&dir.join("x"))?;

        let forge = self.forge(&plan, hub.url(), trial, has)?;
        ensure!(
            access::reaches_loopback(forge.hosts.as_deref()),
            "the forge sends no webhook to this host itself. Add `loopback` to \
             [webhook] ALLOWED_HOST_LIST in {} and restart {}",
            forge.ini,
            plan.receiver.service
        );
        let (user, pid) = (forge.user.clone(), forge.pid.clone());
        let git_plain = || self.as_user(&user, Some(&pid), "/");
        let git = || git_plain().arg(this);
        report!("forge:");
        let ask = |r: &receiver::Request| Ok::<_, anyhow::Error>(serde_json::to_string(r)?);
        let access = |r: &access::Request, step: Step| -> Result<()> {
            let r = access::Request { step, ..r.clone() };
            self.install(git(), &["access"], serde_json::to_string(&r)?, limit)
        };
        access(&forge.access, Step::Check)?;
        self.install(git(), &["receiver"], ask(&forge.request)?, limit)?;

        report!("Every check passed. Now the changes.");
        made.keep();
        let change = || -> Result<()> {
            self.put(&plan.policy, &policy, 0o644)?;
            self.put(&installed, &receiver, 0o755)?;
            let snap = Snap {
                dir,
                home,
                forge: &forge,
                v3: &v3,
                plain: &plain,
                git: &git_plain,
                limit,
            };
            if upgrade {
                self.snapshot(&snap, "before", &generation, &before)?;
                report!("v3 hub:");
                self.install(v3(), &["apply"], hub_text.clone(), limit)?;
            }
            let (generation, _) = profile()?;
            self.snapshot(&snap, "after", &generation, Path::new(this))?;

            report!("forge:");
            access(&forge.access, Step::Users)?;
            let keep = |path: &Path, secret: String, what: &str| -> Result<()> {
                let words = ["secret", text(path)?];
                self.install(v3(), &words, secret, limit)?;
                report!("  made {what}, kept in {}", path.display());
                Ok(())
            };
            let lander = (&forge.access.lander, &secrets.lander, true);
            for (user, path, git_login) in
                [lander, (&forge.access.adaptor, &secrets.adaptor, false)]
            {
                if user.has_token {
                    continue;
                }
                let label = format!("hgl-v3-{}", &hgl_ai_kit::hub::new_id()[..8]);
                let cmd = git()
                    .args(["install", "token", &user.name, &label])
                    .secret(serde_json::to_string(&forge.access)?);
                let token = self.run(cmd, "making a token on the forge")?;
                let token = access::token(&token)?;
                // Git takes a token only as a password.
                let text = if git_login {
                    use base64::Engine;
                    let login = format!("{}:{token}", user.name);
                    let login = base64::engine::general_purpose::STANDARD.encode(login);
                    format!("Basic {login}\n")
                } else {
                    format!("{token}\n")
                };
                let what = format!("token {label} of {} ({})", user.name, user.scopes);
                keep(path, text, &what)?;
            }
            if !has_secret {
                let id = hgl_ai_kit::hub::new_id;
                let secret = format!("{}{}\n", id(), id());
                keep(&secrets.hook, secret, "the webhook secret")?;
            }
            let secret = self.run(
                plain().arg("/usr/bin/cat").arg(text(&secrets.hook)?),
                "reading the webhook secret",
            )?;
            let mut hooked = forge.access.clone();
            hooked.hook.secret = Some(secret.trim_end().to_owned());
            access(&hooked, Step::Hook)?;

            report!("v3 services:");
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

            // From the v3 user to the forge's user through this process alone.
            let key = self.run(
                v3().args(["install", "receiver-key"]),
                "reading the receiver's key",
            )?;
            let mut request = forge.request.clone();
            request.credential = Some(key);
            request.program = installed.clone();
            report!("forge:");
            self.install(git(), &["receiver"], ask(&request)?, limit)?;
            access(&forge.access, Step::Allow)?;

            report!(
                "v3 services (each has {} to report its health):",
                plan.health_wait
            );
            let mut words = vec!["start", plan.health_wait.as_str()];
            words.extend(plan.order());
            self.install(v3(), &words, String::new(), limit)
        };
        change().map_err(|e| {
            anyhow::anyhow!(
                "{e:#}. Stopped. What was changed is named above and can stay. \
                 Correct this, then run the same command again"
            )
        })?;
        report!("Done. v3 can judge landings. This command can run again, or with --undo.");
        Ok(())
    }

    /// First the lander's right to push main, then the hook that guards it.
    fn undo(&self, plan: &Plan, program: PathBuf, this: &str, limit: Duration) -> Result<()> {
        let forge = self.forge(plan, String::new(), program, [false; 2])?;
        let git = || self.as_user(&forge.user, Some(&forge.pid), "/").arg(this);
        let access = access::Request {
            step: Step::Undo,
            ..forge.access.clone()
        };
        self.install(git(), &["access"], serde_json::to_string(&access)?, limit)
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}. The hook stays: without it the v3 lander could push main unchecked"
                )
            })?;
        let request = receiver::Request {
            undo: true,
            ..forge.request.clone()
        };
        self.install(
            git(),
            &["receiver"],
            serde_json::to_string(&request)?,
            limit,
        )?;
        report!(
            "Done. The v3 lander cannot push main any more. Its users, tokens, webhook and \
             services stay. Run the command without --undo to switch the hook on again."
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::cell::{Cell, RefCell};

    const RULES: &str = include_str!(
        "../../../contracts/lander/file.lander.landing.v1.examples/ok/tiers-and-bar.json"
    );
    const KEY: &str = "the receiver's private key";

    /// The host's commands, played. `refuse` names one that fails.
    struct Host {
        dir: OwnedDir,
        ran: RefCell<Vec<(String, String)>>,
        refuse: RefCell<Option<&'static str>>,
        /// The secret files of the v3 user, and whether the hub is upgraded.
        kept: RefCell<BTreeMap<String, String>>,
        applied: Cell<bool>,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let input = match &cmd.input {
                Input::Secret(b) => String::from_utf8(b.clone()).unwrap(),
                _ => String::new(),
            };
            for secret in [KEY, "tok1", "tok2"] {
                assert!(!line.contains(secret), "a secret on a command line");
            }
            let last = line.rsplit(' ').next().unwrap();
            let refused = self.refuse.borrow().is_some_and(|r| line.contains(r));
            let words = line.split(" --json install ").nth(1).map(str::to_owned);
            let out = if let Some(words) = &words {
                let first = words.split(' ').next().unwrap();
                match first {
                    "secret" if !refused => {
                        let old = self.kept.borrow_mut().insert(last.into(), input.clone());
                        assert!(old.is_none(), "a secret was replaced");
                    }
                    "backup" => fs::write(Path::new(last).join("manifest.json"), "{}")?,
                    "apply" if !refused => self.applied.set(true),
                    _ => (),
                }
                if refused || first == "verify" && !self.applied.get() {
                    let mut out = Output::success(r#"{"ok":false,"error":"played refusal"}"#);
                    out.code = Some(1);
                    out
                } else {
                    Output::success(r#"{"ok":true,"messages":["fine"]}"#)
                }
            } else if refused {
                Output::failure(1, "")
            } else if line.starts_with("getent ") {
                Output::success("svc:x:7:7::/home/svc:/bin/sh\n")
            } else if line.starts_with("systemctl show ") {
                Output::success(
                    "User=git\nMainPID=77\nActiveState=active\nWorkingDirectory=/f\n\
                     ExecStart={ path=/f/bin ; \
                     argv[]=/f/bin web --config /etc/f/app.ini ; ignore_errors=no }\n",
                )
            } else if line.starts_with("bash ") {
                let at = cmd.args.iter().position(|a| a == "sh").unwrap() + 1;
                let out = Path::new(&cmd.args[at]);
                if line.contains(" tar -cf ") {
                    fs::create_dir(out.join("store"))?;
                } else {
                    fs::write(out, "database")?;
                }
                Output::success("")
            } else if line.ends_with(" install profile") {
                Output::success(format!(
                    "# hgl-v3-{}\nmachine = \"m\"\naccount = \"svc\"\nuid = 7\n\
                     home = \"/home/svc\"\n\
                     host = \"one\"\nlisten = \"10.0.0.7\"\nloopback = \"127.0.0.1\"\n\
                     client = 4322\nlocal = 4323\nmonitor = 8323\nmemory_mib = 4096\n\
                     file_mib = 65536\n",
                    if self.applied.get() { "b" } else { "a" }.repeat(64)
                ))
            } else if line.ends_with(" install receiver-key") {
                Output::success(KEY)
            } else if line.contains(" install token v3-lander ") {
                Output::success("tok1\n")
            } else if line.contains(" install token v3-forge ") {
                Output::success("tok2\n")
            } else if line.contains(" /usr/bin/cat ") {
                Output::success(self.kept.borrow()[last].clone())
            } else {
                assert!(line.contains(" /usr/bin/test -r "), "{line}");
                let made = ["/lander.auth", "/forge.token", "/hook.secret"];
                if made.iter().any(|m| last.ends_with(m)) && !self.kept.borrow().contains_key(last)
                {
                    Output::failure(1, "")
                } else {
                    Output::success("")
                }
            };
            self.ran.borrow_mut().push((words.unwrap_or(line), input));
            Ok(out)
        }
    }

    impl Host {
        fn new() -> Self {
            let dir = OwnedDir::new("owner").unwrap();
            let at = |p: &str| dir.path().join(p);
            fs::create_dir_all(at("base/etc/f")).unwrap();
            fs::create_dir_all(at("base/backup")).unwrap();
            for d in ["", "base", "base/etc", "base/etc/f", "base/backup"] {
                fs::set_permissions(at(d), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let host = Self {
                ran: Default::default(),
                refuse: Default::default(),
                kept: Default::default(),
                applied: Default::default(),
                dir,
            };
            host.ini("loopback");
            let rules: serde_json::Value = serde_json::from_str(RULES).unwrap();
            fs::write(host.file("landing.toml"), toml::to_string(&rules).unwrap()).unwrap();
            for name in [
                "lander",
                "rules",
                "forge",
                "receiver",
                "before",
                "installer",
            ] {
                fs::write(host.file(name), name).unwrap();
            }
            host.plan(|_| {});
            host
        }

        fn ini(&self, hosts: &str) {
            let ini = format!(
                "[database]\nDB_TYPE = sqlite3\nPATH = /f/data/f.db\n\
                 [repository]\nROOT = /f/repos\n[webhook]\nALLOWED_HOST_LIST = {hosts}\n"
            );
            fs::write(self.file("base/etc/f/app.ini"), ini).unwrap();
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Write the owner's file, with one change.
        fn plan(&self, change: impl Fn(&mut toml::Table)) {
            let program = |name: &str| {
                let path = self.file(name);
                let sha256 = digest(&fs::read(&path).unwrap());
                format!("path = {path:?}\nsha256 = \"{sha256}\"\n")
            };
            let repo = serde_json::from_str::<serde_json::Value>(RULES).unwrap();
            let gates = repo["github"]["gate"].as_object().unwrap();
            let repo = gates.keys().next().unwrap();
            let text = format!(
                "account = \"svc\"\n[landing]\n{}[program.lander]\nmanifest = \"/m\"\n{}\
                 [program.lander.settings.forge]\nurl = \"http://f/{{repo}}\"\n\
                 credential = \"~/s/lander.auth\"\n\
                 [program.lander.settings.mirror]\ncredential = \"~/mirror\"\n\
                 [program.rules]\nmanifest = \"/m\"\n{}\
                 [program.forge]\nmanifest = \"/m\"\n{}\
                 [program.forge.settings]\nurl = \"http://127.0.0.1:9/h\"\n\
                 events = [\"issues\"]\nsecret_file = \"~/s/hook.secret\"\n\
                 token_file = \"~/s/forge.token\"\napi_base = \"http://127.0.0.1:3/api/v1\"\n\
                 owner = \"o\"\nrepositories = [\"{repo}\"]\n\
                 [receiver]\nlander = \"v3-lander\"\nrepositories = [\"o/{repo}\"]\n{}\
                 [forge]\nadmin_token = \"/f/admin.token\"\n\
                 [snapshot]\ndir = \"/backup\"\n[snapshot.installer]\n{}",
                program("landing.toml"),
                program("lander"),
                program("rules"),
                program("forge"),
                program("receiver"),
                program("before"),
            );
            let mut table: toml::Table = toml::from_str(&text).unwrap();
            change(&mut table);
            let file = self.file("plan.toml");
            fs::write(&file, toml::to_string(&table).unwrap()).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn go(&self, undo: bool) -> std::result::Result<Vec<String>, String> {
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: self.file("installer"),
            };
            owner
                .landing(&self.file("plan.toml"), undo)
                .map_err(|e| e.to_string())?;
            // No program or copy of a run outlives it.
            for dir in ["base/backup", &format!("base{LIBEXEC}")] {
                for entry in fs::read_dir(self.file(dir)).unwrap() {
                    let name = entry.unwrap().file_name();
                    assert!(!name.to_str().unwrap().starts_with(WORK), "{name:?}");
                }
            }
            Ok(self.steps())
        }

        fn run(&self) -> std::result::Result<Vec<String>, String> {
            self.go(false)
        }

        /// What ran for another user, in short, without the looks at files.
        fn steps(&self) -> Vec<String> {
            let ran = self.ran.borrow();
            let all = ran
                .iter()
                .filter(|(l, _)| !l.contains(" /usr/bin/test -r "));
            all.map(|(l, input)| {
                let l = l.rsplit(" install ").next().unwrap();
                let word = l.split(' ').next().unwrap();
                match word {
                    "access" => {
                        let r: access::Request = serde_json::from_str(input).unwrap();
                        format!("access {:?}", r.step)
                    }
                    "receiver" => {
                        let r: receiver::Request = serde_json::from_str(input).unwrap();
                        let does = match (r.undo, r.credential) {
                            (true, _) => "off",
                            (_, Some(_)) => "on",
                            _ => "check",
                        };
                        format!("receiver {does}")
                    }
                    "bash" if l.contains(" tar -cf ") => "copy store".into(),
                    "bash" => "copy database".into(),
                    "token" => l.split(' ').take(2).collect::<Vec<_>>().join(" "),
                    "secret" => l.replace("/home/svc/s/", ""),
                    "hub" | "start" => l.to_owned(),
                    "runuser" => "read secret".into(),
                    _ => word.to_owned(),
                }
            })
            .collect()
        }

        fn untouched(&self) -> bool {
            !self.file("base/etc/hgl-v3").exists()
                && !self.file("base/usr").exists()
                && fs::read_dir(self.file("base/backup")).unwrap().count() == 0
                && self.kept.borrow().is_empty()
        }
    }

    const CHECKS: [&str; 8] = [
        "getent",
        "profile",
        "prepare",
        "verify",
        "first-event",
        "systemctl",
        "access Check",
        "receiver check",
    ];
    const COPY: [&str; 5] = [
        "hub stop",
        "copy store",
        "hub start",
        "copy database",
        "backup",
    ];

    #[test]
    fn every_check_comes_first_and_a_second_run_makes_nothing_new() {
        let host = Host::new();
        let first: Vec<&str> = CHECKS
            .into_iter()
            .chain(COPY)
            .chain(["apply", "profile"])
            .chain(COPY)
            .chain([
                "access Users",
                "token v3-lander",
                "secret lander.auth",
                "token v3-forge",
                "secret forge.token",
                "secret hook.secret",
                "read secret",
                "access Hook",
                "stage",
                "receiver-key",
                "receiver on",
                "access Allow",
                "start 60s lander forge rules",
            ])
            .collect();
        assert_eq!(host.run().unwrap(), first);
        let policy = host.file("base/etc/hgl-v3/landing.toml");
        let program = host.file(&format!(
            "base{LIBEXEC}/receiver-{}",
            &digest(b"receiver")[..12]
        ));
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!((mode(&policy), mode(&program)), (0o644, 0o755));
        assert_eq!(fs::read(&program).unwrap(), b"receiver");
        // The earlier installer reads the earlier hub, this one the new hub.
        for (name, g, by) in [("before", "a", "-before "), ("after", "b", "-install ")] {
            let dir = host.file(&format!("base/backup/{name}-{}", g.repeat(12)));
            assert_eq!(mode(&dir), 0o700);
            assert!(dir.join("manifest.json").exists(), "{by}");
        }

        let kept = host.kept.borrow().clone();
        // `v3-lander:tok1`, as Git's HTTP login.
        assert_eq!(
            kept["/home/svc/s/lander.auth"],
            "Basic djMtbGFuZGVyOnRvazE=\n"
        );
        assert_eq!(kept["/home/svc/s/forge.token"], "tok2\n");
        assert!(kept["/home/svc/s/hook.secret"].len() > 60);
        let input = |word: &str, n: usize| {
            let ran = host.ran.borrow();
            let mut all = ran.iter().filter(|(l, _)| l == word);
            all.nth(n).unwrap().1.clone()
        };
        let hook: access::Request = serde_json::from_str(&input("access", 2)).unwrap();
        let secret = kept["/home/svc/s/hook.secret"].trim_end();
        assert_eq!(hook.hook.secret.as_deref(), Some(secret));
        // Each token has its own user, and only the rights that it needs.
        assert_eq!(hook.lander.scopes, "write:repository");
        assert_eq!(hook.adaptor.scopes, ADAPTOR_READS);
        assert_eq!(
            (hook.api.as_str(), hook.main.as_str()),
            ("http://127.0.0.1:3/api/v1", "main")
        );
        let on: receiver::Request = serde_json::from_str(&input("receiver", 1)).unwrap();
        assert_eq!(on.credential.as_deref(), Some(KEY));
        assert_eq!(on.state, Path::new("/f/data/hgl-receiver"));
        assert!(on.program.starts_with(LIBEXEC));
        assert!(input("stage", 0).contains("/etc/hgl-v3/landing.toml"));

        let again: Vec<&str> = CHECKS
            .into_iter()
            .chain([
                "profile",
                "access Users",
                "read secret",
                "access Hook",
                "stage",
                "receiver-key",
                "receiver on",
                "access Allow",
                "start 60s lander forge rules",
            ])
            .collect();
        assert_eq!(host.run().unwrap(), again);
        assert_eq!(*host.kept.borrow(), kept);

        // The lander loses its right before the hook goes.
        let off = ["getent", "systemctl", "access Undo", "receiver off"];
        assert_eq!(host.go(true).unwrap(), off);
        host.refuse.replace(Some("install access"));
        let why = host.go(true).unwrap_err();
        assert!(why.contains("The hook stays"), "{why}");
        assert_eq!(host.steps(), off[..3]);
    }

    #[test]
    fn a_refused_check_leaves_everything_as_it_was() {
        let host = Host::new();
        for step in [
            "getent",
            "/usr/bin/test -r /home/svc/mirror",
            "install profile",
            "install prepare",
            "install first-event",
            "systemctl",
            "install access",
            "install receiver",
        ] {
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(host.untouched() && !why.contains("Stopped."), "{step}");
            assert!(!host.steps().iter().any(|s| s == "apply"), "{step}");
            let reasons = ["played refusal", "failed", "cannot read"];
            assert!(reasons.iter().any(|r| why.contains(r)), "{step}: {why}");
            if step.contains("mirror") {
                assert!(why.contains("program.lander.settings.mirror"), "{why}");
            }
        }
        host.refuse.replace(None);
        host.ini("external");
        let why = host.run().unwrap_err();
        assert!(
            why.contains("ALLOWED_HOST_LIST") && host.untouched(),
            "{why}"
        );
        host.ini("loopback");
        type Change = fn(&mut toml::Table);
        let bad: [(&str, Change); 11] = [
            ("not the reviewed file", |t| {
                t["landing"]["sha256"] = "0".into();
            }),
            ("receiver program", |t| {
                t["receiver"]["sha256"] = "0".into();
            }),
            ("earlier installer", |t| {
                t["snapshot"]["installer"]["sha256"] = "0".into();
            }),
            ("snapshot.dir", |t| {
                t["snapshot"]["dir"] = "/none".into();
            }),
            ("no rules for other", |t| {
                t["receiver"]["repositories"] = vec!["o/other"].into();
            }),
            ("does not watch", |t| {
                t["program"]["forge"]["settings"]["owner"] = "p".into();
            }),
            ("must be under /home/svc", |t| {
                t["program"]["forge"]["settings"]["token_file"] = "~/../x".into();
            }),
            ("names no rules", |t| {
                t["program"].as_table_mut().unwrap().remove("rules");
            }),
            ("v2's directory", |t| {
                t.insert("policy".into(), "/etc/hgl-ai/landing.toml".into());
            }),
            ("invalid forge user", |t| {
                t["receiver"]["lander"] = "-x".into();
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
        for step in [
            " tar -cf ",
            "install apply",
            "install token v3-forge",
            "secret /home/svc/s/forge.token",
            "install stage",
            "install receiver-key",
            "install start",
        ] {
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(why.contains("run the same command again"), "{why}");
            assert!(
                why.contains("played refusal") || why.contains("failed"),
                "{why}"
            );
            // The hub that was stopped for a copy runs again.
            let hub = |verb: &str| {
                let steps = host.steps();
                steps
                    .iter()
                    .filter(|s| **s == format!("hub {verb}"))
                    .count()
            };
            assert_eq!(hub("stop"), hub("start"), "{step}");
            assert!(!host.steps().iter().any(|s| s == "access Allow") || step == "install start");
        }
        host.refuse.replace(None);
        // Made once only, whichever run got that far.
        let kept = host.kept.borrow().clone();
        host.run().unwrap();
        assert_eq!((kept.len(), &kept), (3, &*host.kept.borrow()));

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

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use crate::sys::RealSystem;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    #[test]
    fn copies_are_private_whole_and_leave_nothing_with_the_forge() {
        let dir = OwnedDir::new("copies").unwrap();
        let at = |p: &str| dir.path().join(p).to_str().unwrap().to_owned();
        for d in ["hub/store/a", "out", "forge"] {
            fs::create_dir_all(at(d)).unwrap();
        }
        fs::write(at("hub/store/a/1.blk"), "records").unwrap();
        fs::set_permissions(at("hub/store/a/1.blk"), fs::Permissions::from_mode(0o644)).unwrap();
        let database = at("forge/f.db");
        let sql = |file: &str, query: &str| {
            let cmd = Cmd::new("sqlite3").args([file, query]);
            RealSystem.run(&cmd).unwrap().stdout
        };
        sql(
            &database,
            "pragma journal_mode = wal; create table t (n); insert into t values (7);",
        );
        let run = |script: &str, out: String, from: &[&str]| {
            let cmd = Cmd::new("bash")
                .args(["-o", "pipefail", "-c", script, "sh"])
                .arg(out)
                .args(from.iter().copied());
            RealSystem.run(&cmd).unwrap().ok()
        };
        assert!(run(
            TO_DIR,
            at("out"),
            &["tar", "-cf", "-", "-C", &at("hub"), "store"]
        ));
        assert!(run(
            TO_FILE,
            at("out/forge.db"),
            &["sh", "-c", DUMP, "sh", &database, &at("forge")]
        ));
        let mode = |p: &str| fs::metadata(at(p)).unwrap().mode() & 0o777;
        assert_eq!(fs::read(at("out/store/a/1.blk")).unwrap(), b"records");
        assert_eq!(
            (mode("out/store"), mode("out/store/a/1.blk")),
            (0o700, 0o600)
        );
        assert_eq!(mode("out/forge.db"), 0o600);
        assert_eq!(sql(&at("out/forge.db"), "select n from t"), "7\n");
        let left = fs::read_dir(at("forge")).unwrap().flatten();
        assert!(left.into_iter().all(|e| !e.path().is_dir()));
        // A producer that fails is never taken for an empty store or database.
        assert!(!run(
            TO_DIR,
            at("out"),
            &["tar", "-cf", "-", "-C", &at("none"), "store"]
        ));
        let none = at("none.db");
        assert!(!run(
            TO_FILE,
            at("out/none.db"),
            &["sh", "-c", DUMP, "sh", &none, &at("forge")]
        ));
    }
}

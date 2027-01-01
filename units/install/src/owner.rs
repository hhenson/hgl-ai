//! `install landing FILE`: the one step that the owner runs, as root, for v3's
//! first landing (#3266, #2426). Root only writes the protected files. What
//! belongs to the v3 service user or to the forge's user is done as that user.
use crate::{
    Profile,
    access::{self, Step},
    client::{Policy, Repin, digest},
    files::DirectoryLock,
    limits::Limits,
    receiver,
    refusal::{Found, look, seen},
    sys::{Cmd, System},
    worker::{Login, Worker, basic},
};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

mod console;
mod pairs;
mod release;
mod sudo;
mod window;

/// Set by a signal to stop. A run then ends at its next step, and still
/// deletes its temporary administrator and starts what it stopped.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// For the program's main thread, before a run. A child has the default again.
pub fn stop_by_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let handler = stop as extern "C" fn(libc::c_int);
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
}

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
fn worker_user() -> String {
    "v3-worker".into()
}
fn feed_rows() -> NonZeroU32 {
    const { NonZeroU32::new(500).unwrap() }
}
fn snapshots() -> PathBuf {
    "/var/backups/hgl-v3".into()
}
/// Root's own record of what this command changed in the forge's settings.
const STATE: &str = "/etc/hgl-v3";
/// The settings as they were, for `--undo`.
const BEFORE: &str = "app.ini.before";
/// The settings changed and the forge has not started with them yet.
const RESTART: &str = "restart-forge";
/// A replacement of the landing rules that has not ended.
const CHANGE: &str = "policy-change";
/// Git commands that change nothing. A restart may cut them off.
const READS: [&str; 14] = [
    "upload-pack",
    "pack-objects",
    "cat-file",
    "rev-list",
    "rev-parse",
    "log",
    "show",
    "diff",
    "diff-tree",
    "for-each-ref",
    "ls-tree",
    "archive",
    "blame",
    "grep",
];
const LIBEXEC: &str = "/usr/local/libexec/hgl-v3";
/// Work directories of a run, removed at its end or by the next one.
const WORK: &str = ".run-";
/// The rights of each token (FORGE-4). The lander and the workers only push with Git.
const PUSH_SCOPES: &str = "write:repository";
const ADAPTOR_READS: &str = "read:user,read:issue,read:repository";
/// It makes pull requests, and sets their tier label, only where a Ready may write.
const ADAPTOR_WRITES: &str = "read:user,write:issue,write:repository";
/// Pass a producer's bytes to a file that only root can read.
const TO_FILE: &str = r#"umask 077; out=$1; shift; "$@" >"$out""#;
/// Unpack as root with none of the producer's owners or modes.
const TO_DIR: &str = r#"umask 077; out=$1; shift
"$@" | tar --no-same-owner --no-same-permissions -xf - -C "$out""#;
/// SQLite writes the copy as the forge's user, in a directory of its own.
const DUMP: &str = r#"umask 077; t=$(mktemp -d "$2/hgl-snapshot.XXXXXXXX") || exit 1
trap 'rm -rf "$t"' EXIT
cd "$t" && sqlite3 -batch -readonly -init /dev/null "$1" ".timeout $3" ".backup copy.db" >&2 &&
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
    #[serde(default)]
    forge: Forges,
    #[serde(default)]
    snapshot: Snapshot,
    #[serde(default)]
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forges {
    /// The adaptor's own user. The lander's is `receiver.lander`.
    #[serde(default = "adaptor_user")]
    adaptor: String,
    /// The workers' own user. It pushes the task branches.
    #[serde(default = "worker_user")]
    worker: String,
    /// The login of that user, which Git of the v3 user reads. By default beside
    /// the adaptor's token, where the go-live put the one that it replaces.
    worker_file: Option<String>,
    /// `owner/name` of each further repository that a build reads.
    #[serde(default)]
    worker_reads: Vec<String>,
    /// So many of the newest rows of a repository's activity feed are compared,
    /// to find accounts whose pushes the adaptor cannot see.
    #[serde(default = "feed_rows")]
    feed_rows: NonZeroU32,
}
impl Default for Forges {
    fn default() -> Self {
        Self {
            adaptor: adaptor_user(),
            worker: worker_user(),
            worker_file: None,
            worker_reads: Vec::new(),
            feed_rows: feed_rows(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    /// Root's own directory, better on another disk. Made if missing.
    #[serde(default = "snapshots")]
    dir: PathBuf,
    /// An earlier after-snapshot generation accepted on runs without a hub upgrade.
    accept: Option<String>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            dir: snapshots(),
            accept: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receiver {
    path: PathBuf,
    sha256: String,
    #[serde(default = "forge_service")]
    service: String,
    repositories: Vec<String>,
    /// Those of them where v2 can land too. This command never gives v3's lander the right to
    /// push there: `install window` does.
    #[serde(default)]
    shared: Vec<String>,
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
    worker: Worker,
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
    /// Of the running service. A restart changes it.
    pid: RefCell<String>,
    group: String,
    service: String,
    ini: String,
    request: receiver::Request,
    access: access::Request,
}

/// The forge as its running service has it.
struct Running {
    user: String,
    pid: String,
    group: String,
    program: PathBuf,
    work: PathBuf,
    /// Its settings file, and what that holds.
    file: String,
    ini: String,
}
impl Running {
    /// The way in for a run, whose administrator's token goes beside `state`.
    fn door(&self, state: &Path, api: &str, limits: Limits) -> Result<access::Door> {
        Ok(access::Door {
            forge: self.program.clone(),
            config: self.file.clone().into(),
            work: self.work.clone(),
            admin_token: state
                .parent()
                .context("no directory")?
                .join(".hgl-v3-admin-token"),
            administrator: format!("{}{}", access::TEMPORARY, &hgl_ai_kit::hub::new_id()[..8]),
            api: api.into(),
            limits,
        })
    }
}

/// The files that hold what this command makes for v3's services.
struct Secrets {
    lander: PathBuf,
    adaptor: PathBuf,
    hook: PathBuf,
    worker: PathBuf,
}

/// What a later run needs to end a replacement of the landing rules.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    /// The services that it stopped, and starts again.
    readers: Vec<String>,
    /// The digest of the new rules.
    to: String,
    /// The rules before, whole.
    rules: String,
}

/// The temporary administrator of a run. It goes at the end, however that is.
struct Temporary<'a> {
    close: &'a dyn Fn() -> Result<Vec<String>>,
    name: &'a str,
    left: &'a RefCell<Option<String>>,
}
impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        let left = match (self.close)() {
            Ok(said) => said.last().cloned(),
            Err(e) => Some(format!(
                "NOT REMOVED: {e:#}. The forge may still have the temporary administrator {}. \
                 Run the command again: it deletes it first. Or as the forge's user: \
                 forgejo admin user delete --username {0}",
                self.name
            )),
        };
        self.left.replace(left);
    }
}

/// The end of a run, with what became of its administrator as the last line.
fn ended(result: Result<()>, left: Option<String>) -> Result<()> {
    match (result, left) {
        (Ok(()), Some(left)) => report!("{left}"),
        (Err(e), Some(left)) => bail!("{e:#}\n{left}"),
        (result, None) => return result,
    }
    Ok(())
}

/// What a snapshot needs of this run.
struct Snap<'a> {
    dir: &'a Path,
    installer: &'a Path,
    home: &'a str,
    forge: &'a Forge,
    /// The v3 user with this installer and without it, and the forge's user.
    v3: &'a dyn Fn() -> Cmd,
    plain: &'a dyn Fn() -> Cmd,
    git: &'a dyn Fn() -> Cmd,
    limit: Duration,
    lock_seconds: u32,
}

/// Where the snapshot of a generation of the hub is.
fn snapshot(dir: &Path, name: &str, generation: &str) -> PathBuf {
    dir.join(format!("{name}-{}", &generation[..12]))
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

/// The lock of the directory `path`, or `busy` where another holds it. It is given back when
/// it is dropped, also while a child that starts meanwhile has a copy of its descriptor.
fn locked(path: &Path, busy: &str) -> Result<DirectoryLock> {
    let dir = fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    DirectoryLock::acquire(dir).map_err(|e| match e.downcast_ref() {
        Some(fs::TryLockError::WouldBlock) => anyhow::anyhow!("{busy}"),
        _ => anyhow::anyhow!("cannot lock {}: {e}", path.display()),
    })
}

fn wait(text: &str) -> Result<Duration> {
    hgl_ai_kit::settings::parse_duration(text)
        .filter(|d| !d.is_zero())
        .with_context(|| format!("{text:?} is not a wait such as 60s or 10m"))
}

/// A file of the owner's plan that belongs under `home`.
fn under(home: &str, text: &str, what: &str) -> Result<PathBuf> {
    let path = match text.strip_prefix("~/") {
        Some(rest) => Path::new(home).join(rest),
        None => text.into(),
    };
    let plain = path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::RootDir));
    ensure!(
        plain && path.starts_with(home) && path != Path::new(home),
        "{what} must be under {home}"
    );
    Ok(path)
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

/// The file that the owner gives a command, which nobody but `uid`, root, may change. It
/// names what root restarts and what the forge runs.
/// The forge's settings at `path`, which the forge knows as `ini`.
fn forge_settings(path: &Path, ini: &str) -> Result<(String, fs::Metadata)> {
    let mut file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot read {ini}"))?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().one_link().at_most(1 << 20);
    if let Some(wrong) = found.wrong() {
        bail!("{ini} is not a plain file that can be its settings: {wrong}");
    }
    let mut text = String::new();
    let read = std::io::Read::read_to_string(&mut file, &mut text);
    read.with_context(|| format!("cannot read {ini}"))?;
    Ok((text, m))
}

fn owners_file<T: serde::de::DeserializeOwned>(path: &Path, uid: u32) -> Result<T> {
    let mut file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot read {}, or it is a link", path.display()))?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().at_most(1 << 20).owner(uid).closed();
    if let Some(wrong) = found.wrong() {
        bail!(
            "{} must be a plain file of root's that no other user can change: {wrong}",
            path.display()
        );
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text)?;
    toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e.message()))
}

impl Plan {
    fn read(path: &Path, uid: u32) -> Result<Self> {
        let plan: Self = owners_file(path, uid)?;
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
        let sha256 = &plan.receiver.sha256;
        ensure!(
            sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "receiver.sha256 is no SHA-256"
        );
        for repo in &plan.receiver.shared {
            ensure!(
                plan.receiver.repositories.contains(repo),
                "receiver.shared names {repo}, and receiver.repositories does not"
            );
        }
        wait(&plan.health_wait)?;
        wait(&plan.step_wait)?;
        plan.limits.validate()?;
        Ok(plan)
    }

    /// What each program's build is stated to hold. `stage` would refuse one
    /// that lacks its statement, but only after the first changes.
    fn stated(&self) -> Result<BTreeMap<&str, Vec<String>>> {
        let mut out = BTreeMap::new();
        for (unit, table) in &self.program {
            let includes = match table.get("includes") {
                Some(value) => value
                    .clone()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("program.{unit}.includes is no list of names"))?,
                None => vec![],
            };
            crate::components::sufficient(unit, &includes)?;
            out.insert(unit.as_str(), includes);
        }
        Ok(out)
    }

    /// The limit of the step that starts `count` services: each has `health_wait` for its
    /// report, besides the step's own time.
    fn starting(&self, count: usize) -> Result<Duration> {
        Ok(wait(&self.step_wait)? + wait(&self.health_wait)? * u32::try_from(count)?)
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
        let path = |unit: &str, keys: &[&str]| {
            let what = format!("program.{unit}.settings.{}", keys.join("."));
            under(home, self.word(unit, keys)?, &what)
        };
        let adaptor = path("forge", &["token_file"])?;
        let made = Secrets {
            lander: path("lander", &["forge", "credential"])?,
            hook: path("forge", &["secret_file"])?,
            worker: match &self.forge.worker_file {
                Some(file) => under(home, file, "forge.worker_file")?,
                None => adaptor.with_file_name("worker.git"),
            },
            adaptor,
        };
        let all = [&made.lander, &made.adaptor, &made.hook, &made.worker];
        ensure!(
            all.into_iter().collect::<BTreeSet<_>>().len() == all.len(),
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

    /// Those of them that a `[[forge.ready]]` row names. The forge lets nobody
    /// label a pull request without the right to write there.
    fn writes(&self, watched: &[String]) -> Result<Vec<String>> {
        let owner = self.word("forge", &["owner"])?;
        let rows = self.setting("forge", &["ready"]).ok();
        let mut all = Vec::new();
        for row in rows.and_then(|v| v.as_array()).into_iter().flatten() {
            let repo = row.get("repo").and_then(|v| v.as_str());
            let repo = repo.context("a row of program.forge.settings.ready names no repository")?;
            let repo = format!("{owner}/{repo}");
            ensure!(
                watched.contains(&repo),
                "program.forge.settings does not watch {repo}, which a row of ready names"
            );
            if !all.contains(&repo) {
                all.push(repo);
            }
        }
        Ok(all)
    }

    /// The workers push where a Ready opens a pull request and where v3 lands.
    /// Further repositories of the builds they only read.
    fn worker(&self, writes: &[String], has_token: bool) -> Result<access::User> {
        let mut own = self.receiver.repositories.clone();
        own.extend(
            writes
                .iter()
                .filter(|r| !own.contains(r))
                .cloned()
                .collect::<Vec<_>>(),
        );
        let mut all = own.clone();
        for repo in &self.forge.worker_reads {
            ensure!(
                receiver::valid_repository(repo),
                "forge.worker_reads: {repo:?} is no owner/name"
            );
            if !all.contains(repo) {
                all.push(repo.clone());
            }
        }
        Ok(access::User {
            name: self.forge.worker.clone(),
            repositories: all,
            writes: own,
            scopes: PUSH_SCOPES.into(),
            has_token,
        })
    }
}

impl Owner<'_> {
    fn at(&self, path: &Path) -> PathBuf {
        self.base.join(path.strip_prefix("/").unwrap_or(path))
    }

    fn go_on(&self) -> Result<()> {
        let stopped = STOP.load(Ordering::Relaxed);
        #[cfg(test)]
        let stopped = stopped || tests::STOPPED.get();
        ensure!(!stopped, "stopped by a signal");
        Ok(())
    }

    fn run(&self, cmd: Cmd, what: &str) -> Result<String> {
        self.go_on()?;
        self.finish(cmd, what)
    }

    /// Also after a signal: for what must not stay half done.
    fn finish(&self, cmd: Cmd, what: &str) -> Result<String> {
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
        self.go_on()?;
        for line in self.ask(cmd, words, input, limit)? {
            report!("  {line}");
        }
        Ok(())
    }

    /// The same, also after a signal, and the caller passes on what it says.
    fn ask(&self, cmd: Cmd, words: &[&str], input: String, limit: Duration) -> Result<Vec<String>> {
        let cmd = cmd
            .args(["--json", "install"])
            .args(words.iter().copied())
            .secret(input)
            .time_limit(Some(limit));
        let out = self.sys.run(&cmd)?;
        let what = words.join(" ");
        ensure!(
            !out.timed_out,
            "`install {what}` took more than {} s, which step_wait gives it, and health_wait \
             for each program that starts",
            limit.as_secs()
        );
        let said: serde_json::Value = serde_json::from_str(&out.stdout)
            .map_err(|_| anyhow::anyhow!("`install {what}` gave no answer"))?;
        if let Some(why) = said["error"].as_str() {
            bail!("{why}");
        }
        ensure!(out.ok() && said["ok"] == true, "`install {what}` failed");
        let lines = said["messages"].as_array().into_iter().flatten();
        Ok(lines
            .map(|l| l.as_str().unwrap_or_default().to_owned())
            .collect())
    }

    /// Missing directories on the way to `path`, and `path` with `mode`.
    fn dirs(&self, path: &Path, mode: u32) -> Result<()> {
        self.protected(&path.join("x"))?;
        let at = self.at(path);
        let missing: Vec<_> = at.ancestors().take_while(|d| !d.exists()).collect();
        for dir in missing.into_iter().rev() {
            fs::create_dir(dir)?;
            let mode = if dir == at { mode } else { 0o755 };
            fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    /// Everything on the way to a file that root installs.
    fn protected(&self, path: &Path) -> Result<()> {
        for dir in path.ancestors().skip(1) {
            let dir = self.at(dir);
            if let Some(m) = seen(&dir)? {
                let found = Found::new(&m).folder().owner(self.uid).closed();
                if let Some(wrong) = found.wrong() {
                    bail!(
                        "{} is not a directory that only root can change: {wrong}",
                        dir.display()
                    );
                }
            }
            if dir == self.base {
                break;
            }
        }
        Ok(())
    }

    /// Root's own file, if it is there.
    fn there(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        self.protected(path)?;
        let at = self.at(path);
        let Some(m) = seen(&at)? else {
            return Ok(None);
        };
        let found = Found::new(&m).file().owner(self.uid).closed().one_link();
        if let Some(wrong) = found.wrong() {
            bail!(
                "{} is not a plain file that only root can change: {wrong}",
                path.display()
            );
        }
        let bytes = fs::read(&at);
        Ok(Some(bytes.with_context(|| {
            format!("cannot read {}", path.display())
        })?))
    }

    /// True if the same file is there. Another one is never replaced.
    fn has(&self, path: &Path, bytes: &[u8]) -> Result<bool> {
        let Some(there) = self.there(path)? else {
            return Ok(false);
        };
        ensure!(
            there == bytes,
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
        self.place(path, bytes, mode, RenameFlags::NOREPLACE)
    }

    fn place(&self, path: &Path, bytes: &[u8], mode: u32, flags: RenameFlags) -> Result<()> {
        let at = self.at(path);
        self.dirs(path.parent().context("no directory")?, 0o755)?;
        let dir = at.parent().context("no directory")?;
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
            renameat_with(CWD, &stage, CWD, &at, flags)?;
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

    /// The forge's service, which must run, and its settings.
    fn running(&self, service: &str) -> Result<Running> {
        let shown = self.service(service)?;
        let field = |name: &str| shown_field(&shown, name);
        let (user, pid) = (field("User"), field("MainPID"));
        ensure!(
            field("ActiveState") == "active"
                && account_ok(&user)
                && pid.parse::<u32>().is_ok_and(|n| n > 1),
            "{service} does not run under a user of its own"
        );
        let exec = field("ExecStart");
        let argv = exec
            .split_once("argv[]=")
            .and_then(|(_, a)| a.split_once(" ;"))
            .map(|(a, _)| a)
            .unwrap_or_default();
        let program = argv.split(' ').next().unwrap_or_default();
        let file = argv
            .split(' ')
            .skip_while(|w| !matches!(*w, "--config" | "-c"))
            .nth(1)
            .context("the forge's service names no settings file")?;
        let ini = fs::read_to_string(self.at(Path::new(file)))
            .context("cannot read the forge's settings")?;
        Ok(Running {
            user,
            pid,
            group: field("ControlGroup"),
            program: program.into(),
            work: field("WorkingDirectory").into(),
            file: file.into(),
            ini,
        })
    }

    fn forge(
        &self,
        plan: &Plan,
        url: String,
        program: PathBuf,
        [lander_token, adaptor_token, worker_token]: [bool; 3],
        undo: bool,
    ) -> Result<Forge> {
        let r = &plan.receiver;
        self.go_on()?;
        let running = self.running(&r.service)?;
        let ini = &running.ini;
        let places = match (&r.root, &r.database) {
            (Some(root), Some(database)) => (root.clone(), database.clone()),
            _ => {
                let (root, database) = crate::forge::places(ini)?;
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
        let watched = plan.watched()?;
        // An undo gives no right, so what the ready rows name does not count.
        let writes = if undo { vec![] } else { plan.writes(&watched)? };
        let events = plan.setting("forge", &["events"])?.as_array();
        let worker = plan.worker(&writes, worker_token)?;
        let access = access::Request {
            step: Step::Check,
            door: running.door(&state, plan.word("forge", &["api_base"])?, plan.limits)?,
            wait: wait(&plan.health_wait)?.as_secs().max(1),
            main: main.unwrap_or("main").into(),
            lander: access::User {
                name: r.lander.clone(),
                repositories: r.repositories.clone(),
                writes: r.repositories.clone(),
                scopes: PUSH_SCOPES.into(),
                has_token: lander_token,
            },
            adaptor: access::User {
                name: plan.forge.adaptor.clone(),
                repositories: watched,
                scopes: if writes.is_empty() {
                    ADAPTOR_READS
                } else {
                    ADAPTOR_WRITES
                }
                .into(),
                writes,
                has_token: adaptor_token,
            },
            worker,
            database: places.1.clone(),
            feed_rows: plan.forge.feed_rows.get(),
            retires: !undo,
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
        let users = [&access.lander, &access.adaptor, &access.worker];
        for name in users.map(|u| &u.name) {
            ensure!(account_ok(name), "invalid forge user name {name:?}");
        }
        Ok(Forge {
            hosts: crate::forge::webhook_hosts(ini)?,
            access,
            ini: running.file.clone(),
            request: receiver::Request {
                program,
                sha256: r.sha256.clone(),
                root: places.0,
                database: places.1,
                state,
                repositories: r.repositories.clone(),
                lander: r.lander.clone(),
                worker: plan.forge.worker.clone(),
                url,
                landing: plan.policy.clone(),
                settings: r.settings.clone(),
                credential: None,
                undo: false,
                limits: plan.limits,
                git_home: Some(crate::forge::git_home(ini, &running.work)?),
            },
            user: running.user,
            pid: RefCell::new(running.pid),
            group: running.group,
            service: r.service.clone(),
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

    fn taken(&self, snapshot: &Path) -> bool {
        self.at(snapshot).join("manifest.json").is_file()
    }

    /// One copy of the forge's database and the stopped hub's store, with that
    /// hub's own record of buckets, by which this installer checks it. A
    /// finished one is never taken again.
    fn snapshot(&self, s: &Snap, name: &str, generation: &str) -> Result<()> {
        let done = snapshot(s.dir, name, generation);
        if self.taken(&done) {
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
        let private = |name: &str, bytes: &[u8]| -> Result<()> {
            let mut new = fs::OpenOptions::new();
            let new = new.write(true).create_new(true).mode(0o600);
            Ok(new.open(from.join(name))?.write_all(bytes)?)
        };
        let buckets = self.run(
            (s.v3)().args(["install", "buckets"]),
            "reading the v3 hub's record of buckets",
        )?;
        private(crate::plan::BUCKETS, buckets.as_bytes())?;
        report!("v3 hub: stopped for a moment, for the snapshot");
        let stopped = self.install((s.v3)(), &["hub", "stop"], String::new(), s.limit);
        let copied = stopped.and_then(|()| {
            pipe(
                TO_DIR,
                &from,
                (s.plain)().args(["tar", "-cf", "-", "-C"]).args([
                    format!("{}/.local/share/hgl-v3/nats", s.home),
                    "store".into(),
                ]),
                "copying the v3 hub's store",
            )
        });
        // Whatever went wrong, and also after a signal.
        let started = self.ask((s.v3)(), &["hub", "start"], String::new(), s.limit);
        copied?;
        started?;
        let place = s.forge.request.state.parent().context("no directory")?;
        pipe(
            TO_FILE,
            &from.join("forge.db"),
            (s.git)()
                .args(["sh", "-c", DUMP, "sh"])
                .arg(text(&s.forge.request.database)?)
                .arg(text(place)?)
                .arg((u64::from(s.lock_seconds) * 1000).to_string()),
            &format!(
                "copying the forge's database, which may be locked for {} s \
                 (limits.lock_seconds),",
                s.lock_seconds
            ),
        )?;
        let ini = fs::read(self.at(Path::new(&s.forge.ini)))?;
        private("app.ini", &ini)?;
        self.install(
            Cmd::new(text(s.installer)?)
                .cwd("/")
                .bounded_output(1 << 20),
            &["backup", text(&from)?, text(&to)?],
            String::new(),
            s.limit,
        )?;
        renameat_with(CWD, &to, CWD, self.at(&done), RenameFlags::NOREPLACE)?;
        fs::File::open(self.at(s.dir))?.sync_all()?;
        report!("snapshot {}", done.display());
        Ok(())
    }

    fn service(&self, name: &str) -> Result<String> {
        let fields = "User,MainPID,ExecStart,ActiveState,WorkingDirectory,ControlGroup";
        self.finish(
            Cmd::new("systemctl")
                .args(["show", "-p", fields, "--"])
                .arg(name),
            "reading the forge's service",
        )
    }

    /// The forge's settings, read as what they are: a plain file that the
    /// forge's user may have replaced.
    fn settings(&self, forge: &Forge) -> Result<(String, fs::Metadata)> {
        forge_settings(&self.at(Path::new(&forge.ini)), &forge.ini)
    }

    /// Replace the forge's settings in one step, with the same owner and mode.
    fn write_settings(&self, forge: &Forge, text: &str) -> Result<()> {
        let (_, m) = self.settings(forge)?;
        let path = self.at(Path::new(&forge.ini));
        let dir = path.parent().context("no directory")?;
        let new = dir.join(format!(".hgl-v3-{}", hgl_ai_kit::hub::new_id()));
        let done = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&new)?;
            file.write_all(text.as_bytes())?;
            std::os::unix::fs::fchown(&file, Some(m.uid()), Some(m.gid()))?;
            file.set_permissions(fs::Permissions::from_mode(m.mode() & 0o7777))?;
            file.sync_all()?;
            fs::rename(&new, &path)?;
            Ok(fs::File::open(dir)?.sync_all()?)
        })();
        if done.is_err() {
            let _ = fs::remove_file(&new);
        }
        done
    }

    /// Root's own file, of this command alone. It may replace an older one.
    fn note(&self, name: &str, text: &str) -> Result<()> {
        self.dirs(Path::new(STATE), 0o755)?;
        let dir = self.at(Path::new(STATE));
        let new = dir.join(format!(".hgl-v3-{}", hgl_ai_kit::hub::new_id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&new, dir.join(name))?;
        Ok(fs::File::open(dir)?.sync_all()?)
    }

    /// Wait until the forge runs no Git command that may write: no push, no
    /// merge, no landing's own. A restart would cut it off.
    fn quiet(&self, forge: &Forge, limit: Duration) -> Result<()> {
        let between = u64::from(forge.access.door.limits.retry_seconds);
        ensure!(
            forge.group.starts_with('/') && forge.group.len() > 1,
            "{} has no control group",
            forge.service
        );
        let procs = format!("/sys/fs/cgroup{}/cgroup.procs", forge.group);
        for look in 0..=limit.as_secs().div_ceil(between) {
            let procs = fs::read_to_string(self.at(Path::new(&procs)))
                .context("cannot see what the forge runs")?;
            let busy = procs.lines().any(|pid| {
                // One that has ended meanwhile is gone.
                let line = self.at(Path::new(&format!("/proc/{pid}/cmdline")));
                let line = fs::read(line).unwrap_or_default();
                let words: Vec<_> = line.split(|b| *b == 0).filter(|w| !w.is_empty()).collect();
                let reads = words
                    .iter()
                    .any(|w| READS.iter().any(|r| r.as_bytes() == *w));
                pid != *forge.pid.borrow() && !words.is_empty() && !reads
            });
            if !busy && !self.serves(&forge.access.door.forge)? {
                return Ok(());
            }
            if look == 0 {
                report!("waiting until no push or merge runs on the forge");
            }
            let sleep = Cmd::new("sleep").arg(between.to_string());
            let limit = Duration::from_secs(between * 2);
            self.run(sleep.time_limit(Some(limit)), "waiting")?;
        }
        bail!(
            "the forge was never without a push or merge for {} seconds",
            limit.as_secs()
        )
    }

    /// Whether a login of the host's own sshd runs `forgejo serv`, outside the service's
    /// control group. It may be a fetch, which ends too.
    fn serves(&self, forge: &Path) -> Result<bool> {
        for entry in fs::read_dir(self.at(Path::new("/proc")))? {
            let entry = entry?;
            let pid = entry.file_name();
            if !pid.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            // One that has ended meanwhile is gone.
            let line = fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let mut words = line.split(|b| *b == 0);
            let program = words.next().unwrap_or_default();
            if program == forge.as_os_str().as_encoded_bytes() && words.any(|w| w == b"serv") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn restart(
        &self,
        forge: &Forge,
        limit: Duration,
        works: &dyn Fn() -> Result<Vec<String>>,
    ) -> Result<()> {
        let restart = Cmd::new("systemctl").args(["restart", "--"]);
        self.finish(
            restart.arg(&forge.service).time_limit(Some(limit)),
            "restarting the forge",
        )?;
        let pid = shown_field(&self.service(&forge.service)?, "MainPID");
        ensure!(
            pid.parse::<u32>().is_ok_and(|n| n > 1),
            "the forge did not start"
        );
        forge.pid.replace(pid);
        for line in works()? {
            report!("  {line}");
        }
        fs::remove_file(self.at(Path::new(STATE)).join(RESTART))?;
        Ok(())
    }

    /// Give the forge other settings and restart it once, when no push runs.
    /// If it then does not work, the earlier settings come back.
    fn change_settings(
        &self,
        forge: &Forge,
        new: &str,
        limit: Duration,
        works: &dyn Fn() -> Result<Vec<String>>,
    ) -> Result<()> {
        let (old, _) = self.settings(forge)?;
        self.quiet(forge, limit)?;
        self.note(RESTART, "")?;
        if old != new {
            self.write_settings(forge, new)?;
        }
        report!("restarting {} once", forge.service);
        let Err(why) = self.restart(forge, limit, works) else {
            return Ok(());
        };
        if old == new {
            return Err(why);
        }
        let back = self
            .write_settings(forge, &old)
            .and_then(|()| self.restart(forge, limit, works));
        match back {
            Ok(()) => bail!("{why:#}. The forge runs again with its earlier settings"),
            Err(e) => bail!(
                "{why:#}. THE FORGE MAY BE DOWN: putting its earlier settings back failed too: \
                 {e:#}. They are in {STATE}/{BEFORE}. Copy them to {} and restart {}",
                forge.ini,
                forge.service
            ),
        }
    }

    fn restart_is_due(&self) -> bool {
        self.at(Path::new(STATE)).join(RESTART).exists()
    }

    /// `undo` takes the hook off again. The last line of all says what is left
    /// of the run's administrator token.
    pub fn landing(&self, file: &Path, undo: bool) -> Result<()> {
        let left = RefCell::new(None);
        self.as_root()?;
        let plan = Plan::read(file, self.uid)?;
        let system = plan.limits.within(self.sys);
        let result = self.with(&system).go(plan, undo, &left);
        ended(result, left.take())
    }

    fn as_root(&self) -> Result<()> {
        ensure!(
            unsafe { libc::geteuid() } == self.uid,
            "run this command as root: it works for two users of this host"
        );
        Ok(())
    }

    /// The same owner, whose commands `system` runs.
    fn with<'s>(&self, system: &'s dyn System) -> Owner<'s> {
        Owner {
            sys: system,
            uid: self.uid,
            base: self.base.clone(),
            installer: self.installer.clone(),
        }
    }

    /// The reviewed landing rules, checked against their contract.
    fn rules(&self, plan: &Plan) -> Result<Vec<u8>> {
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
        Ok(policy)
    }

    /// The lock of this command, a directory of this run and this installer in it.
    fn begin(&self, made: &mut Made) -> Result<(DirectoryLock, Work, PathBuf)> {
        made.dirs(self, Path::new(LIBEXEC))?;
        let lock = locked(
            &self.at(Path::new(LIBEXEC)),
            "another run of this command is not done yet",
        )?;
        let work = self.work(Path::new(LIBEXEC), 0o755)?;
        let this = self.program(&work, "hgl-ai-install", &fs::read(&self.installer)?)?;
        Ok((lock, work, this))
    }

    fn home(&self, account: &str) -> Result<String> {
        let entry = self.run(
            Cmd::new("getent").args(["passwd", account]),
            "looking up the v3 service user",
        )?;
        let home = entry.trim().split(':').nth(5);
        let home = home.filter(|h| h.starts_with('/'));
        Ok(home.context("the v3 service user has no home")?.to_owned())
    }

    fn unfinished(&self) -> Result<Option<Change>> {
        let Some(bytes) = self.there(&Path::new(STATE).join(CHANGE))? else {
            return Ok(None);
        };
        let change = toml::from_str(std::str::from_utf8(&bytes)?);
        Ok(Some(change.map_err(|_| {
            anyhow::anyhow!("{STATE}/{CHANGE} is not this command's record")
        })?))
    }

    /// Replace the landing rules that are in force, and nothing else. No reader
    /// runs from before the file changes until the host has its new pin, so
    /// each has the new rules, or the old ones again after a failure.
    pub fn replace_policy(&self, file: &Path) -> Result<()> {
        self.as_root()?;
        let plan = Plan::read(file, self.uid)?;
        let system = plan.limits.within(self.sys);
        self.with(&system).replace(plan)
    }

    fn replace(&self, plan: Plan) -> Result<()> {
        let limit = wait(&plan.step_wait)?;
        report!("{}", plan.limits.shown());
        report!("Checking first. A refusal here has changed nothing.");
        let new = self.rules(&plan)?;
        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        let this = text(&this)?;
        let home = self.home(&plan.account)?;
        let ask_for = |words: &[&str], input: String, limit: Duration| {
            let v3 = self.as_user(&plan.account, None, &home).arg(this);
            self.ask(v3, words, input, limit)
        };
        let ask = |words: &[&str], input: String| ask_for(words, input, limit);

        let open = self.unfinished()?;
        let now = self.there(&plan.policy)?.with_context(|| {
            let path = plan.policy.display();
            format!("{path} is not there. install landing FILE makes it")
        })?;
        let old = match &open {
            Some(change) => change.rules.clone().into_bytes(),
            None => now.clone(),
        };
        ensure!(
            now == new || now == old,
            "an earlier replacement of {} has not ended. End it first, with the rules of \
             SHA-256 {}",
            plan.policy.display(),
            digest(&now)
        );
        let mut known = vec![digest(&old), digest(&new)];
        known.extend(open.as_ref().map(|change| change.to.clone()));
        let pin = |now: &[u8], write: bool| -> Result<()> {
            let request = Repin {
                path: plan.policy.clone(),
                now: digest(now),
                known: known.clone(),
                write,
            };
            ask(&["policy-pin"], serde_json::to_string(&request)?).map(drop)
        };
        pin(&now, false)?;
        if open.is_none() && now == new {
            report!("These landing rules are already in force. Nothing was changed.");
            return Ok(());
        }
        let running = ask(&["readers", "running"], String::new())?;
        let stopped = open.iter().flat_map(|change| &change.readers);
        let stopped: Vec<_> = stopped.chain(&running).collect();
        let readers: Vec<String> = crate::doctor::POLICY_READERS
            .into_iter()
            .filter(|name| stopped.iter().any(|s| s == name))
            .map(str::to_owned)
            .collect();
        let start = |names: &[String]| -> Result<()> {
            let mut words = vec!["start", plan.health_wait.as_str()];
            words.extend(names.iter().map(String::as_str));
            for line in ask_for(&words, String::new(), plan.starting(names.len())?)? {
                report!("  {line}");
            }
            Ok(())
        };
        // With no name it only looks whether the hub would let one start.
        if !readers.is_empty() {
            start(&[])?;
        }

        report!("Every check passed. Now the changes.");
        made.keep();
        let change = Change {
            readers: readers.clone(),
            to: digest(&new),
            rules: String::from_utf8(old.clone()).context("the old landing rules are no text")?,
        };
        if open.is_some() {
            // The run before may have left the pin on either side.
            pin(&now, true)?;
        }
        self.note(CHANGE, &toml::to_string(&change)?)?;
        let put = |rules: &[u8]| -> Result<()> {
            if self.there(&plan.policy)?.as_deref() != Some(rules) {
                ask(&["readers", "stop"], String::new())?;
                self.place(&plan.policy, rules, 0o644, RenameFlags::empty())?;
            }
            pin(rules, true)?;
            if !readers.is_empty() {
                report!(
                    "{} (each has {} to report its health):",
                    readers.join(", "),
                    plan.health_wait
                );
                start(&readers)?;
            }
            Ok(fs::remove_file(self.at(Path::new(STATE)).join(CHANGE))?)
        };
        let Err(why) = self.go_on().and_then(|()| put(&new)) else {
            report!(
                "Done. The landing rules have SHA-256 {}, before {}. The same command puts \
                 the earlier ones back, from their own reviewed file.",
                digest(&new),
                digest(&old)
            );
            return Ok(());
        };
        match put(&old) {
            Ok(()) => bail!("{why:#}. The earlier landing rules are in force again"),
            Err(e) => bail!(
                "{why:#}. PUTTING THE EARLIER LANDING RULES BACK FAILED TOO: {e:#}. These may \
                 be stopped, and do not start them by hand: {}. Correct this, then run the same \
                 command again",
                if readers.is_empty() {
                    "none".into()
                } else {
                    readers.join(", ")
                }
            ),
        }
    }

    fn go(&self, plan: Plan, undo: bool, left: &RefCell<Option<String>>) -> Result<()> {
        let limit = wait(&plan.step_wait)?;
        let account = plan.account.as_str();

        report!("{CONDITION}");
        report!("{}", plan.limits.shown());
        report!(
            "Checking first. Until every check passes, the one change is a temporary \
             administrator on the forge. The last line says what became of it."
        );
        let policy = self.rules(&plan)?;
        let receiver = self.reviewed(
            &plan.receiver.path,
            &plan.receiver.sha256,
            "the receiver program",
        )?;
        // Named by content, so that a push in flight keeps the program it has.
        let installed =
            Path::new(LIBEXEC).join(format!("receiver-{}", &plan.receiver.sha256[..12]));
        if !undo {
            plan.stated()?;
            ensure!(
                self.unfinished()?.is_none(),
                "a replacement of the landing rules has not ended. Run it again first: \
                 install landing FILE --policy"
            );
            self.has(&plan.policy, &policy).map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}. Only install landing FILE --policy replaces landing rules in force"
                )
            })?;
        }
        self.has(&installed, &receiver)?;

        let mut made = Made::default();
        let (_lock, work, this) = self.begin(&mut made)?;
        let withheld = match undo {
            true => Vec::new(),
            false => self.withheld(&plan.receiver)?,
        };
        let trial = self.program(&work, "hgl-ai-receiver", &receiver)?;

        let home = self.home(account)?;
        let home = home.as_str();
        let this = text(&this)?;
        let plain = || self.as_user(account, None, home);
        let v3 = || plain().arg(this);
        if undo {
            return self.undo(&plan, trial, this, limit, left);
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
        let git_login = |token: Option<String>, words: &[&str]| -> Result<Vec<String>> {
            let mut all = vec!["git-login", text(&secrets.worker)?];
            all.extend(words);
            let login = Login {
                api: plan.word("forge", &["api_base"])?.into(),
                owner: plan.word("forge", &["owner"])?.into(),
                user: plan.forge.worker.clone(),
                token,
            };
            self.go_on()?;
            self.ask(v3(), &all, serde_json::to_string(&login)?, limit)
        };
        let holds = git_login(None, &[])?;
        let has = [
            there(&secrets.lander)?,
            there(&secrets.adaptor)?,
            holds == [plan.forge.worker.as_str()],
        ];
        let has_secret = there(&secrets.hook)?;
        for (unit, table) in &plan.program {
            let get = |key: &str| table.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            self.reviewed(Path::new(get("path")), get("sha256"), unit)?;
        }
        // The profile, after a line with the hub's generation, and one with that of what it
        // has by now where a reload changed it. A snapshot has the name of the latter.
        let profile = || -> Result<([String; 2], String)> {
            let text = self.run(
                v3().args(["install", "profile"]),
                "reading the running v3 hub's settings",
            )?;
            let after = |mark: &str| {
                let mut lines = text.lines().take(2);
                let generation = lines.find_map(|l| l.strip_prefix(mark))?;
                let sha =
                    generation.len() >= 12 && generation.bytes().all(|b| b.is_ascii_hexdigit());
                sha.then(|| generation.to_owned())
            };
            let started = after("# hgl-v3-").context("the v3 hub has no generation")?;
            let now = after("# now hgl-v3-").unwrap_or_else(|| started.clone());
            Ok(([now, started], text.clone()))
        };
        let (generations, hub_text) = profile()?;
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
        let stated = serde_json::to_string(&plan.stated()?)?;
        self.install(v3(), &["admission"], stated, limit)?;
        let dir = &plan.snapshot.dir;
        ensure!(
            dir.is_absolute() && (self.at(dir).is_dir() || !self.at(dir).exists()),
            "snapshot.dir {} is no directory",
            dir.display()
        );
        self.protected(&dir.join("x"))?;
        // Each snapshot stops the hub, which a running service would lose.
        // So one from before a reload is enough where this run does not change the hub.
        let mut accepted = None;
        if !upgrade && let Some(generation) = &plan.snapshot.accept {
            ensure!(
                generation.len() >= 12 && generation.bytes().all(|b| b.is_ascii_hexdigit()),
                "snapshot.accept must contain at least 12 hexadecimal digits"
            );
            let path = snapshot(dir, "after", generation);
            ensure!(
                self.taken(&path),
                "snapshot.accept names {}, which is not there",
                path.display()
            );
            accepted = Some(path);
        }
        let after = |generation: &String| self.taken(&snapshot(dir, "after", generation));
        let copied = !upgrade && (accepted.is_some() || generations.iter().any(after));
        if !copied {
            self.install(v3(), &["hub", "free"], String::new(), limit)?;
        }

        let forge = self.forge(&plan, hub.url(), trial, has, false)?;
        let open = access::reaches_loopback(forge.hosts.as_deref());
        report!("forge:");
        if !open {
            crate::forge::with_loopback(&self.settings(&forge)?.0)?;
            report!(
                "{} sends no webhook to this host itself. `loopback` will be added to \
                 [webhook] ALLOWED_HOST_LIST in {}, with one restart",
                forge.service,
                forge.ini
            );
        }
        let git_plain = || self.as_user(&forge.user, Some(&forge.pid.borrow()), "/");
        let git = || git_plain().arg(this);
        let ask = |r: &receiver::Request| Ok::<_, anyhow::Error>(serde_json::to_string(r)?);
        let access = |r: &access::Request, step: Step| -> Result<()> {
            let r = access::Request { step, ..r.clone() };
            self.install(git(), &["access"], serde_json::to_string(&r)?, limit)
        };
        let ask_within = |step: Step, limit: Duration| -> Result<Vec<String>> {
            let r = access::Request {
                step,
                ..forge.access.clone()
            };
            self.ask(git(), &["access"], serde_json::to_string(&r)?, limit)
        };
        let ask_forge = |step: Step| ask_within(step, limit);
        // The forge has `health_wait` to answer, besides the step's own time.
        let answers = || ask_within(Step::Pushes, plan.starting(1)?);
        let close = || ask_forge(Step::Close);
        let _temporary = Temporary {
            close: &close,
            name: &forge.access.door.administrator,
            left,
        };
        access(&forge.access, Step::Open)?;
        let mains = ask_forge(Step::Mains)?;
        let still = || same_mains(&mains, &ask_forge(Step::Mains)?);
        access(&forge.access, Step::Check)?;
        self.install(git(), &["receiver"], ask(&forge.request)?, limit)?;

        report!("Every check passed. Now the changes.");
        made.keep();
        // Whether this run has stopped the adaptor.
        let down = Cell::new(false);
        let change = || -> Result<Vec<String>> {
            self.put(&plan.policy, &policy, 0o644)?;
            self.put(&installed, &receiver, 0o755)?;
            self.dirs(dir, 0o700)?;
            let snap = Snap {
                dir,
                installer: Path::new(this),
                home,
                forge: &forge,
                v3: &v3,
                plain: &plain,
                git: &git_plain,
                limit,
                lock_seconds: plan.limits.lock_seconds,
            };
            if upgrade {
                self.snapshot(&snap, "before", &generations[0])?;
                report!("v3 hub:");
                self.install(v3(), &["apply"], hub_text.clone(), limit)?;
            }
            if let Some(path) = &accepted {
                report!("accepted snapshot {}", path.display());
            } else if copied {
                report!("the snapshot from after the hub's upgrade is already there");
            } else {
                let ([now, _], _) = profile()?;
                self.snapshot(&snap, "after", &now)?;
            }

            report!("forge:");
            if !open || self.restart_is_due() {
                still()?;
                let (old, _) = self.settings(&forge)?;
                let mut new = old.clone();
                if !open {
                    new = crate::forge::with_loopback(&old)?;
                    self.note(BEFORE, &old)?;
                    report!("kept a copy of {} in {STATE}/{BEFORE}", forge.ini);
                }
                self.change_settings(&forge, &new, limit, &|| answers())?;
            }
            access(&forge.access, Step::Users)?;
            // Not every account that may write pushes a task's branch, so what
            // this finds, or cannot find out, stops nothing. A signal does.
            self.go_on()?;
            let mut unseen = ask_forge(Step::Feed).unwrap_or_else(|e| {
                let warning = access::WARNING;
                vec![format!(
                    "{warning}whether the adaptor sees all activity is not known: {e:#}"
                )]
            });
            for line in &unseen {
                report!("  {line}");
            }
            unseen.retain(|line| line.starts_with(access::WARNING));
            let keep = |path: &Path, secret: String, what: &str, replace: bool| -> Result<()> {
                let words = ["secret", text(path)?, "--replace"];
                let words = &words[..if replace { 3 } else { 2 }];
                self.install(v3(), words, secret, limit)?;
                report!("  {what} is in {}", path.display());
                Ok(())
            };
            // It works from here on, whatever becomes of its file.
            let token = |user: &access::User| -> Result<(String, String)> {
                let label = format!("hgl-v3-{}", &hgl_ai_kit::hub::new_id()[..8]);
                let cmd = git()
                    .args(["install", "token", &user.name, &label])
                    .secret(serde_json::to_string(&forge.access)?);
                let token = self.run(cmd, "making a token on the forge")?;
                report!("  made token {label} of {} ({})", user.name, user.scopes);
                Ok((access::token(&token)?.to_owned(), label))
            };
            let lost = |user: &access::User, label: &str| {
                format!(
                    "the token {label} of {} works and may be in no file: remove it on the forge",
                    user.name
                )
            };
            let fresh = |user: &access::User, path: &Path, git: bool| -> Result<String> {
                let (token, label) = token(user)?;
                let text = if git {
                    basic(&user.name, &token)
                } else {
                    token
                };
                keep(path, format!("{text}\n"), "it", user.has_token)
                    .with_context(|| lost(user, &label))?;
                Ok(label)
            };
            let (lander, adaptor) = (&forge.access.lander, &forge.access.adaptor);
            if !lander.has_token {
                fresh(lander, &secrets.lander, true)?;
            }
            // One of an earlier run can lack a right that this one gives.
            let mut lacks = Vec::new();
            if adaptor.has_token {
                let words = ["token-lacks", text(&secrets.adaptor)?];
                lacks = self.ask(v3(), &words, serde_json::to_string(&forge.access)?, limit)?;
            } else {
                fresh(adaptor, &secrets.adaptor, false)?;
            }
            if !has_secret {
                let id = hgl_ai_kit::hub::new_id;
                let secret = format!("{}{}\n", id(), id());
                keep(&secrets.hook, secret, "the new webhook secret", false)?;
            }
            let worker = &forge.access.worker;
            let lacking = || {
                let words = ["token-lacks", text(&secrets.worker)?, "--git"];
                let said = self.ask(v3(), &words, serde_json::to_string(&forge.access)?, limit)?;
                Ok::<_, anyhow::Error>(!said.is_empty())
            };
            let mut new = None;
            if !worker.has_token || lacking()? {
                new = Some(token(worker)?);
            }
            let made = new.is_some();
            let (new, label) = new.unzip();
            let kept = git_login(new, &["--keep"]);
            let kept = match &label {
                Some(label) => kept.with_context(|| lost(worker, label)),
                None => kept,
            };
            for line in kept? {
                report!("  {line}");
            }
            ensure!(
                !made || !lacking()?,
                "the forge does not let {} push with its new token",
                worker.name
            );
            // Only now can the workers do without the token of the go-live.
            access(&forge.access, Step::Retire)?;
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
                worker: Worker {
                    user: worker.name.clone(),
                    file: secrets.worker.clone(),
                    api: forge.access.door.api.clone(),
                    main: forge.access.main.clone(),
                    writes: worker.writes.clone(),
                    reads: worker
                        .repositories
                        .iter()
                        .filter(|r| !worker.writes.contains(r))
                        .cloned()
                        .collect(),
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
            let mut given = forge.access.clone();
            given.lander.repositories.retain(|r| !withheld.contains(r));
            access(&given, Step::Allow)?;
            for repo in &withheld {
                report!(
                    "  {repo} is shared with v2, so this command changes nothing of who may \
                     push there. install window FILE --to v3 gives v3 the right"
                );
            }
            // Before the v3 lander starts, which may move main itself.
            still()?;

            if !lacks.is_empty() {
                report!(
                    "The token of {} lacks {}. It gets a new one:",
                    adaptor.name,
                    lacks.join(", ")
                );
                // It reads its token at its start alone. A run that is stopped
                // from here on leaves it stopped, and the next one starts it.
                self.go_on()?;
                down.set(true);
                self.install(v3(), &["stop", "forge"], String::new(), limit)?;
                let label = fresh(adaptor, &secrets.adaptor, false)?;
                report!(
                    "  the earlier one still works. Remove each token of {} but {label} on \
                     the forge",
                    adaptor.name
                );
            }
            report!(
                "v3 services (each has {} to report its health):",
                plan.health_wait
            );
            let mut words = vec!["start", plan.health_wait.as_str()];
            words.extend(plan.order());
            let limit = plan.starting(plan.program.len())?;
            self.install(v3(), &words, String::new(), limit)?;
            Ok(unseen)
        };
        let unseen = change().map_err(|e| {
            let adaptor = if down.get() {
                " The adaptor (hgl-v3-forge.service) was stopped for its new token and may \
                 stay so until a run ends well."
            } else {
                ""
            };
            anyhow::anyhow!(
                "{e:#}. Stopped. What was changed is named above and can stay.{adaptor} \
                 Correct this, then run the same command again"
            )
        })?;
        report!("Done. v3 can judge landings. This command can run again, or with --undo.");
        for line in unseen {
            report!("{line}");
        }
        Ok(())
    }

    /// First the lander's right to push main, then the hook that guards it.
    fn undo(
        &self,
        plan: &Plan,
        program: PathBuf,
        this: &str,
        limit: Duration,
        left: &RefCell<Option<String>>,
    ) -> Result<()> {
        let forge = self.forge(plan, String::new(), program, [false; 3], true)?;
        let git = || {
            let pid = forge.pid.borrow();
            self.as_user(&forge.user, Some(&pid), "/").arg(this)
        };
        let ask_forge = |step: Step| -> Result<Vec<String>> {
            let r = access::Request {
                step,
                ..forge.access.clone()
            };
            self.ask(git(), &["access"], serde_json::to_string(&r)?, limit)
        };
        let close = || ask_forge(Step::Close);
        let _temporary = Temporary {
            close: &close,
            name: &forge.access.door.administrator,
            left,
        };
        let hook_stays = |e: anyhow::Error| {
            anyhow::anyhow!(
                "{e:#}. The hook stays: without it the v3 lander could push main unchecked"
            )
        };
        let open = access::Request {
            step: Step::Open,
            ..forge.access.clone()
        };
        self.install(git(), &["access"], serde_json::to_string(&open)?, limit)
            .map_err(hook_stays)?;
        let mains = ask_forge(Step::Mains).map_err(hook_stays)?;
        let access = access::Request {
            step: Step::Undo,
            ..forge.access.clone()
        };
        self.install(git(), &["access"], serde_json::to_string(&access)?, limit)
            .map_err(hook_stays)?;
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
        let copy = self.at(Path::new(STATE)).join(BEFORE);
        // The forge has `health_wait` to answer, besides the step's own time.
        let answers = plan.starting(1)?;
        let works = || {
            let r = access::Request {
                step: Step::Pushes,
                ..forge.access.clone()
            };
            self.ask(git(), &["access"], serde_json::to_string(&r)?, answers)
        };
        if copy.exists() {
            let before = fs::read_to_string(&copy)?;
            let (now, _) = self.settings(&forge)?;
            if now == before && !self.restart_is_due() {
                fs::remove_file(&copy)?;
            } else if now == before || now == crate::forge::with_loopback(&before)? {
                self.change_settings(&forge, &before, limit, &works)?;
                fs::remove_file(&copy)?;
                report!(
                    "{} is as it was before. So the forge sends v3's adaptor nothing any more: \
                     stop hgl-v3-forge.service, as {}",
                    forge.ini,
                    plan.account
                );
            } else {
                report!(
                    "{} has changed since this command added `loopback` to [webhook] \
                     ALLOWED_HOST_LIST, so it stays. The copy from before is {STATE}/{BEFORE}",
                    forge.ini
                );
            }
        }
        same_mains(&mains, &ask_forge(Step::Mains)?)
            .map_err(|e| anyhow::anyhow!("Everything is undone, but {e:#}"))?;
        report!(
            "Done. The v3 lander cannot push main any more. Its users, tokens, webhook and \
             services stay. Run the command without --undo to switch the hook on again."
        );
        Ok(())
    }
}

/// v2's landing lease is on v2's hub, which this command does not read.
const CONDITION: &str = "FIRST CONDITION: v2's landings are stopped, and stay stopped until this \
     command has ended. It compares main of each repository at its start and its end.";

fn same_mains(before: &[String], now: &[String]) -> Result<()> {
    let moved = before.iter().zip(now).find(|(a, b)| a != b);
    if let Some((before, now)) = moved {
        bail!("a landing ran meanwhile: {before} at the start, and {now} now. Stop every landing");
    }
    ensure!(
        before.len() == now.len(),
        "the forge names other repositories now"
    );
    Ok(())
}

fn shown_field(shown: &str, name: &str) -> String {
    let line = |l: &str| Some(l.strip_prefix(name)?.strip_prefix('=')?.to_owned());
    shown.lines().find_map(line).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    const RULES: &str = include_str!(
        "../../../contracts/lander/file.lander.landing.v1.examples/ok/tiers-and-bar.json"
    );
    const KEY: &str = "the receiver's private key";

    /// The host's commands, played. `refuse` names one that fails.
    pub(super) struct Host {
        dir: OwnedDir,
        ran: RefCell<Vec<(String, String)>>,
        /// The seconds that each command of the installer may take.
        waits: RefCell<Vec<(String, u64)>>,
        refuse: RefCell<Option<&'static str>>,
        /// The secret files of the v3 user, and whether the hub is upgraded.
        kept: RefCell<BTreeMap<String, String>>,
        applied: Cell<bool>,
        /// The hub has taken changes by a reload, which left it its name.
        reloaded: Cell<bool>,
        /// What the forge says of the activity that the adaptor cannot see, or no answer.
        unseen: Cell<Option<&'static str>>,
        /// The step on the forge at whose end a signal comes.
        stops: Cell<&'static str>,
        /// What the forge says that the adaptor's stored token lacks.
        lacks: Cell<&'static [&'static str]>,
        /// The same of the workers' token.
        cannot_push: Cell<bool>,
        /// How often the forge started, and starts that fail.
        starts: Cell<u32>,
        failing: Cell<u32>,
        /// The seconds for which a push runs, and the one with a signal.
        busy: Cell<u32>,
        signal: Cell<Option<u32>>,
        /// The forge's processes whose view of the files was used.
        entered: RefCell<Vec<String>>,
        /// How often main was read, and from which time on it has moved.
        mains: Cell<u32>,
        moves: Cell<Option<u32>>,
        /// `refuse` holds for one command alone.
        once: Cell<bool>,
        /// The digest that the v3 user has pinned, and each running reader
        /// with that of the rules it started with.
        pin: RefCell<String>,
        readers: RefCell<BTreeMap<String, String>>,
    }

    thread_local! {
        /// A signal, played for one test alone.
        pub static STOPPED: Cell<bool> = const { Cell::new(false) };
    }

    const LEFT: &str = "The temporary administrator is gone";

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let input = match &cmd.input {
                Input::Secret(b) => String::from_utf8(b.clone()).unwrap(),
                _ => String::new(),
            };
            for secret in [KEY, "tok1", "tok2", "tok3"] {
                assert!(!line.contains(secret), "a secret on a command line");
            }
            if let Some(rest) = line.strip_prefix("nsenter --target ") {
                let pid = rest.split(' ').next().unwrap().to_owned();
                if self.entered.borrow().last() != Some(&pid) {
                    self.entered.borrow_mut().push(pid);
                }
            }
            let last = line.rsplit(' ').next().unwrap();
            let refused = self.refuse.borrow().is_some_and(|r| line.contains(r));
            if refused && self.once.take() {
                self.refuse.replace(None);
            }
            let words = line.split(" --json install ").nth(1).map(str::to_owned);
            if let (Some(words), (Some(limit), _)) = (&words, cmd.limits()) {
                let step = match serde_json::from_str::<serde_json::Value>(&input) {
                    Ok(r) if words == "access" => format!("access {}", r["step"]),
                    _ => words.clone(),
                };
                self.waits.borrow_mut().push((step, limit.as_secs()));
            }
            let out = if let Some(words) = &words {
                let first = words.split(' ').next().unwrap();
                match first {
                    "secret" if !refused => {
                        let path = words.split(' ').nth(1).unwrap();
                        let old = self.kept.borrow_mut().insert(path.into(), input.clone());
                        assert_eq!(old.is_some(), last == "--replace", "{path}");
                        self.lacks.set(&[]);
                    }
                    "backup" => fs::write(Path::new(last).join("manifest.json"), "{}")?,
                    "apply" if !refused => self.applied.set(true),
                    _ => (),
                }
                if !refused && let Some(said) = self.policy_step(words, &input) {
                    self.ran.borrow_mut().push((words.clone(), input));
                    return Ok(Output::success(said.to_string()));
                }
                let asks = |step: &str| {
                    first == "access" && input.contains(&format!(r#""step":"{step}""#))
                };
                if !refused && (asks("close") || asks("mains")) {
                    let said = if asks("close") {
                        LEFT.to_owned()
                    } else {
                        self.mains.set(self.mains.get() + 1);
                        let moved = self.moves.get().is_some_and(|n| self.mains.get() >= n);
                        format!("main of o/x is at {}", if moved { "c2" } else { "c1" })
                    };
                    self.ran.borrow_mut().push((words.clone(), input));
                    let said = serde_json::json!({"ok": true, "messages": [said]});
                    return Ok(Output::success(said.to_string()));
                }
                if !self.stops.get().is_empty() && asks(self.stops.get()) {
                    STOPPED.set(true);
                }
                if !refused && asks("feed") {
                    self.ran.borrow_mut().push((words.clone(), input));
                    let said = match self.unseen.get() {
                        Some(line) => serde_json::json!({"ok": true, "messages": [line]}),
                        None => serde_json::json!({"ok": false, "error": "no feed"}),
                    };
                    return Ok(Output::success(said.to_string()));
                }
                if !refused && first == "git-login" {
                    let login: Login = serde_json::from_str(&input).unwrap();
                    let path = words.split(' ').nth(1).unwrap().to_owned();
                    let mut kept = self.kept.borrow_mut();
                    let mut said = vec![];
                    if last != "--keep" {
                        assert!(login.token.is_none());
                        let old = kept.get(&path).and_then(|l| l.split_once(':'));
                        said.extend(old.map(|(user, _)| user.to_owned()));
                    } else if let Some(token) = login.token {
                        kept.insert(path, format!("{}:{token}", login.user));
                        self.cannot_push.set(false);
                        said.push("kept".into());
                    }
                    drop(kept);
                    let words = words.replace(" /home/svc/s/worker.git", "");
                    self.ran.borrow_mut().push((words, input));
                    let said = serde_json::json!({"ok": true, "messages": said});
                    return Ok(Output::success(said.to_string()));
                }
                if !refused && first == "token-lacks" && last == "--git" {
                    self.ran.borrow_mut().push((words.clone(), input));
                    let said: &[&str] = match self.cannot_push.get() {
                        true => &["write:repository"],
                        false => &[],
                    };
                    let said = serde_json::json!({"ok": true, "messages": said});
                    return Ok(Output::success(said.to_string()));
                }
                if !refused && first == "token-lacks" {
                    self.ran.borrow_mut().push((words.clone(), input));
                    let said = serde_json::json!({"ok": true, "messages": self.lacks.get()});
                    return Ok(Output::success(said.to_string()));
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
                Output::success(format!(
                    "User=git\nMainPID={}\nActiveState=active\nWorkingDirectory=/f\n\
                     ControlGroup=/system.slice/f\nExecStart={{ path=/f/bin ; \
                     argv[]=/f/bin web --config /etc/f/app.ini ; ignore_errors=no }}\n",
                    77 + self.starts.get()
                ))
            } else if line == "systemctl restart -- forgejo.service" {
                self.starts.set(self.starts.get() + 1);
                self.forge_runs();
                if self.failing.get() > 0 {
                    self.failing.set(self.failing.get() - 1);
                    Output::failure(1, "")
                } else {
                    Output::success("")
                }
            } else if line.starts_with("sleep ") {
                let left = self.busy.get() - 1;
                self.busy.set(left);
                STOPPED.set(self.signal.get() == Some(left));
                self.forge_runs();
                Output::success("")
            } else if line.ends_with(" install buckets") {
                Output::success("admin\nstate")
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
                let now = if self.applied.get() { "b" } else { "a" }.repeat(64);
                let generation = match self.reloaded.get() {
                    true => format!("{}\n# now hgl-v3-{now}", "c".repeat(64)),
                    false => now,
                };
                Output::success(format!(
                    "# hgl-v3-{generation}\nmachine = \"m\"\naccount = \"svc\"\nuid = 7\n\
                     home = \"/home/svc\"\n\
                     host = \"one\"\nlisten = \"10.0.0.7\"\nloopback = \"127.0.0.1\"\n\
                     client = 4322\nlocal = 4323\nmonitor = 8323\nmemory_mib = 4096\n\
                     file_mib = 65536\n",
                ))
            } else if line.ends_with(" install receiver-key") {
                Output::success(KEY)
            } else if line.contains(" install token v3-lander ") {
                Output::success("tok1\n")
            } else if line.contains(" install token v3-forge ") {
                Output::success("tok2\n")
            } else if line.contains(" install token v3-worker ") {
                Output::success("tok3\n")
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

    /// hgl-ai#2674: another run of this command is no way round the landing window.
    #[test]
    fn a_second_run_gives_v3_no_right_in_the_window_of_v2() {
        let host = Host::new();
        let allowed = || {
            host.run().unwrap();
            let ran = host.ran.borrow();
            let mut asked = ran.iter().filter(|(words, _)| words == "access");
            asked
                .find_map(|(_, input)| {
                    let r: access::Request = serde_json::from_str(input).unwrap();
                    (r.step == Step::Allow).then_some(r.lander.repositories)
                })
                .unwrap()
        };
        let repos = allowed();
        assert_eq!(repos.len(), 1);
        // Shared from the start, also without a record.
        let share = |on: bool| {
            host.plan(|plan| {
                let receiver = plan["receiver"].as_table_mut().unwrap();
                let shared = if on { repos.clone() } else { vec![] };
                receiver.insert("shared".into(), shared.into());
            });
        };
        share(true);
        assert!(allowed().is_empty());
        share(false);
        let mut record = crate::window::Record::new(&repos[0]);
        record.intent = Some(crate::window::Holder::V2);
        let file = host.file(&format!("base{STATE}/{}", window::record_name(&repos[0])));
        fs::write(&file, serde_json::to_string(&record).unwrap()).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(allowed().is_empty());
        fs::remove_file(&file).unwrap();
        assert_eq!(allowed(), repos);
    }

    /// hgl-ai#4411: a child that another thread starts holds a copy of each descriptor of
    /// this process until it runs its program.
    #[test]
    fn a_refused_file_of_root_is_named_with_what_is_wrong() {
        use crate::refusal::tests::{chmod, file, why};
        let host = Host::new();
        let owner = Owner {
            sys: &host,
            uid: unsafe { libc::geteuid() },
            base: host.file("base"),
            installer: host.file("installer"),
        };
        let path = Path::new("/etc/f/rule");
        let there = || owner.there(path);
        assert!(there().unwrap().is_none());
        file(&host.file("base/etc/f/rule"), "x", 0o664);
        fs::hard_link(host.file("base/etc/f/rule"), host.file("second")).unwrap();
        assert_eq!(
            why(there()),
            "/etc/f/rule is not a plain file that only root can change: its mode 0664 lets \
             others write it, and it has 2 hard links, not 1"
        );
        let dir = host.file("base/etc/f");
        chmod(&dir, 0o775);
        assert_eq!(
            why(there()),
            format!(
                "{} is not a directory that only root can change: its mode 0775 lets others \
                 write it",
                dir.display()
            )
        );
        chmod(&dir, 0o755);
        // What cannot be looked at is not taken for absent.
        let below = Path::new("/etc/f/rule/below/file");
        for said in [why(owner.there(below)), why(owner.protected(below))] {
            assert!(
                said.starts_with("cannot look at ") && said.contains("os error 20"),
                "{said}"
            );
        }
    }

    #[test]
    fn refused_settings_of_the_forge_are_named_with_what_is_wrong() {
        use crate::refusal::tests::{file, place, why};
        let (_dir, root, _) = place();
        let path = root.join("app.ini");
        let read = || forge_settings(&path, "/etc/f/app.ini");
        let gone = why(read());
        assert!(
            gone.starts_with("cannot read /etc/f/app.ini: ") && gone.contains("os error 2"),
            "{gone}"
        );
        file(&path, "[server]", 0o640);
        assert_eq!(read().unwrap().0, "[server]");
        fs::hard_link(&path, root.join("second")).unwrap();
        let large = fs::File::options().write(true).open(&path).unwrap();
        large.set_len((1 << 20) + 1).unwrap();
        assert_eq!(
            why(read()),
            "/etc/f/app.ini is not a plain file that can be its settings: it has 2 hard links, \
             not 1, and it has 1048577 bytes, more than 1048576"
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(why(read()).ends_with(": it is no plain file"));
    }

    #[test]
    fn a_lock_ends_with_its_run_and_not_with_a_copy_of_it() {
        let dir = OwnedDir::new("lock").unwrap();
        let lock = || locked(dir.path(), "busy");
        let first = lock().unwrap();
        let copy = first.try_clone().unwrap();
        assert_eq!(lock().err().unwrap().to_string(), "busy");
        drop(first);
        lock().unwrap();
        drop(copy);
        let none = locked(&dir.path().join("none"), "busy").err().unwrap();
        assert!(none.to_string().starts_with("cannot open "), "{none}");
    }

    impl Host {
        pub(super) fn new() -> Self {
            let dir = OwnedDir::new("owner").unwrap();
            let at = |p: &str| dir.path().join(p);
            fs::create_dir_all(at("base/etc/f")).unwrap();
            fs::create_dir_all(at("base/backup")).unwrap();
            for d in ["", "base", "base/etc", "base/etc/f", "base/backup"] {
                fs::set_permissions(at(d), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let host = Self {
                ran: Default::default(),
                waits: Default::default(),
                refuse: Default::default(),
                kept: Default::default(),
                applied: Default::default(),
                reloaded: Default::default(),
                unseen: Cell::new(Some("all seen")),
                stops: Default::default(),
                lacks: Default::default(),
                cannot_push: Default::default(),
                starts: Default::default(),
                failing: Default::default(),
                busy: Default::default(),
                signal: Default::default(),
                entered: Default::default(),
                mains: Default::default(),
                moves: Default::default(),
                once: Default::default(),
                pin: Default::default(),
                readers: Default::default(),
                dir,
            };
            host.forge_runs();
            host.ini("loopback");
            let rules: serde_json::Value = serde_json::from_str(RULES).unwrap();
            fs::write(host.file("landing.toml"), toml::to_string(&rules).unwrap()).unwrap();
            for name in ["lander", "rules", "forge", "receiver", "installer"] {
                fs::write(host.file(name), name).unwrap();
            }
            host.plan(|_| {});
            host
        }

        fn in_force(&self) -> String {
            digest(&fs::read(self.file("base/etc/hgl-v3/landing.toml")).unwrap())
        }

        /// What the v3 user's half of a replacement answers.
        fn policy_step(&self, words: &str, input: &str) -> Option<serde_json::Value> {
            let mut readers = self.readers.borrow_mut();
            let mut said = vec![];
            match words.split(' ').collect::<Vec<_>>()[..] {
                ["policy-pin"] => {
                    let r: Repin = serde_json::from_str(input).unwrap();
                    let mut pin = self.pin.borrow_mut();
                    if self.in_force() != r.now || *pin != r.now && !r.known.contains(&pin) {
                        return Some(serde_json::json!({"ok": false, "error": "another pin"}));
                    }
                    if r.write {
                        *pin = r.now;
                    }
                }
                ["readers", "running"] => said.extend(readers.keys().cloned()),
                ["readers", "stop"] => readers.clear(),
                ["start", _, ref names @ ..] => {
                    for name in names
                        .iter()
                        .filter(|n| ["lander", "coordinator", "forge"].contains(n))
                    {
                        let own = readers.entry(name.to_string());
                        own.or_insert_with(|| self.in_force());
                    }
                }
                _ => return None,
            }
            Some(serde_json::json!({"ok": true, "messages": said}))
        }

        /// A host after its first landing step, with every reader running, and
        /// the owner's file with other rules. Gives the old digest and the new.
        fn to_replace() -> (Self, String, String) {
            let host = Self::new();
            host.run().unwrap();
            let old = host.in_force();
            host.pin.replace(old.clone());
            for name in ["lander", "coordinator", "forge"] {
                host.readers.borrow_mut().insert(name.into(), old.clone());
            }
            let rules = fs::read_to_string(host.file("landing.toml")).unwrap();
            fs::write(host.file("landing.toml"), format!("# more\n{rules}")).unwrap();
            host.plan(|_| {});
            let new = digest(&fs::read(host.file("landing.toml")).unwrap());
            (host, old, new)
        }

        fn replace(&self) -> std::result::Result<Vec<String>, String> {
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: self.file("installer"),
            };
            let done = owner.replace_policy(&self.file("plan.toml"));
            // None has other rules than the file, whatever happened.
            for (name, rules) in self.readers.borrow().iter() {
                assert_eq!(*rules, self.in_force(), "{name}");
            }
            done.map_err(|e| e.to_string())?;
            let ran = self.ran.borrow();
            Ok(ran.iter().map(|(l, _)| l.clone()).skip(1).collect())
        }

        /// The rules in force and pinned, the readers that run, and whether
        /// the replacement has ended.
        fn policy_state(&self) -> (String, String, usize, bool) {
            (
                self.in_force(),
                self.pin.borrow().clone(),
                self.readers.borrow().len(),
                !self.file(&format!("base{STATE}/{CHANGE}")).exists(),
            )
        }

        fn pushes_for(&self, seconds: u32) {
            self.busy.set(seconds);
            self.forge_runs();
        }

        /// The forge's own process, a fetch, and perhaps a push.
        fn forge_runs(&self) {
            let group = self.file("base/sys/fs/cgroup/system.slice/f");
            fs::create_dir_all(&group).unwrap();
            let main = (77 + self.starts.get()).to_string();
            let mut all = vec![
                (main.as_str(), "/f/bin\0web\0"),
                ("5", "git\0upload-pack\0"),
            ];
            if self.busy.get() > 0 {
                all.push(("6", "git\0receive-pack\0/f/repos/o/one.git\0"));
            }
            let mut procs = String::from("8\n");
            for (pid, line) in all {
                let dir = self.file("base/proc").join(pid);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("cmdline"), line).unwrap();
                procs += &format!("{pid}\n");
            }
            fs::write(group.join("cgroup.procs"), procs).unwrap();
        }

        fn ini(&self, hosts: &str) {
            let ini = format!(
                "[database]\nDB_TYPE = sqlite3\nPATH = /f/data/f.db\n\
                 [repository]\nROOT = /f/repos\n[webhook]\nALLOWED_HOST_LIST = {hosts}\n"
            );
            fs::write(self.file("base/etc/f/app.ini"), ini).unwrap();
        }

        pub(super) fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Write the owner's file, with one change.
        pub(super) fn plan(&self, change: impl Fn(&mut toml::Table)) {
            let program = |name: &str| {
                let path = self.file(name);
                let sha256 = digest(&fs::read(&path).unwrap());
                format!("path = {path:?}\nsha256 = \"{sha256}\"\n")
            };
            let repo = serde_json::from_str::<serde_json::Value>(RULES).unwrap();
            let gates = repo["github"]["gate"].as_object().unwrap();
            let repo = gates.keys().next().unwrap();
            let text = format!(
                "account = \"svc\"\n[landing]\n{}[program.lander]\nmanifest = \"/m\"\n\
                 includes = [\"hgl-ai#2410/evt-made\"]\n{}\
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
                 [snapshot]\ndir = \"/backup/v3\"\n",
                program("landing.toml"),
                program("lander"),
                program("rules"),
                program("forge"),
                program("receiver"),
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
            for dir in ["base/backup/v3", &format!("base{LIBEXEC}")] {
                for entry in fs::read_dir(self.file(dir)).into_iter().flatten() {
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
                    "systemctl" => l.split(' ').take(2).collect::<Vec<_>>().join(" "),
                    "token" => l.split(' ').take(2).collect::<Vec<_>>().join(" "),
                    "secret" => l.replace("/home/svc/s/", ""),
                    "hub" | "start" | "stop" | "git-login" => l.to_owned(),
                    "token-lacks" if l.ends_with(" --git") => "token-lacks --git".into(),
                    "runuser" => "read secret".into(),
                    _ => word.to_owned(),
                }
            })
            .collect()
        }

        fn untouched(&self) -> bool {
            !self.file("base/etc/hgl-v3").exists()
                && !self.file("base/usr").exists()
                && self.starts.get() == 0
                && fs::read_dir(self.file("base/backup")).unwrap().count() == 0
                && self.kept.borrow().is_empty()
        }
    }

    const CHECKS: [&str; 12] = [
        "getent",
        "git-login",
        "profile",
        "prepare",
        "verify",
        "first-event",
        "admission",
        "systemctl show",
        "access Open",
        "access Mains",
        "access Check",
        "receiver check",
    ];
    const COPY: [&str; 6] = [
        "buckets",
        "hub stop",
        "copy store",
        "hub start",
        "copy database",
        "backup",
    ];

    /// hgl-ai#4080
    #[test]
    fn a_snapshot_has_the_name_of_what_the_hub_has_and_not_of_its_start() {
        let host = Host::new();
        host.reloaded.set(true);
        let copy = |name: &str, g: &str| {
            host.file(&format!("base/backup/v3/{name}-{}", g.repeat(12)))
                .join("manifest.json")
        };
        // Those of an earlier run, when the hub started.
        for name in ["before", "after"] {
            let file = copy(name, "c");
            let dir = file.parent().unwrap();
            fs::create_dir_all(dir).unwrap();
            for dir in [dir, dir.parent().unwrap()] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(file, "{}").unwrap();
        }
        let copies = |ran: &[String]| ran.iter().filter(|c| *c == "copy store").count();
        assert_eq!(copies(&host.run().unwrap()), 2);
        assert!(copy("before", "a").exists() && copy("after", "b").exists());
        // Without a change of the hub that of its start is enough, and no service stops.
        fs::remove_dir_all(copy("after", "b").parent().unwrap()).unwrap();
        let ran = host.run().unwrap();
        assert_eq!(copies(&ran), 0);
        assert!(!ran.iter().any(|c| c == "hub free"));
    }

    #[test]
    fn snapshot_accept_uses_the_default_directory_when_dir_is_omitted() {
        let snapshot: Snapshot = toml::from_str("accept = 'dddddddddddd'").unwrap();
        assert_eq!(snapshot.dir, snapshots());
        assert_eq!(snapshot.accept.as_deref(), Some("dddddddddddd"));
    }

    #[test]
    fn an_explicit_snapshot_is_checked_only_without_a_hub_upgrade() {
        let host = Host::new();
        host.reloaded.set(true);
        let accept = |generation: &str| {
            host.plan(|t| {
                t["snapshot"]
                    .as_table_mut()
                    .unwrap()
                    .insert("accept".into(), generation.to_owned().into());
            });
        };

        // An upgrade ignores the field and takes its own snapshots.
        accept("malformed");
        let ran = host.run().unwrap();
        assert!(ran.iter().any(|step| step == "apply"));
        assert_eq!(ran.iter().filter(|step| *step == "copy store").count(), 2);
        let current = host.file("base/backup/v3/after-bbbbbbbbbbbb");
        assert!(current.join("manifest.json").is_file());

        for malformed in ["abcdef12345", "abcdef12345g"] {
            accept(malformed);
            let why = host.run().unwrap_err();
            assert!(why.contains("at least 12 hexadecimal digits"), "{why}");
        }
        accept("eeeeeeeeeeee");
        let why = host.run().unwrap_err();
        assert!(why.contains("/backup/v3/after-eeeeeeeeeeee"), "{why}");

        // Only the earlier snapshot is available after further reloads.
        let earlier = host.file("base/backup/v3/after-dddddddddddd");
        fs::rename(current, &earlier).unwrap();
        accept("dddddddddddd");
        let ran = host.run().unwrap();
        assert!(
            !ran.iter()
                .any(|step| step == "copy store" || step == "hub free")
        );
    }

    #[test]
    fn every_check_comes_first_and_a_second_run_makes_nothing_new() {
        let host = Host::new();
        // Only a run that stops the hub asks whether a service uses it.
        let (before, after) = CHECKS.split_at(7);
        let first: Vec<&str> = before
            .iter()
            .chain(&["hub free"])
            .chain(after)
            .copied()
            .chain(COPY)
            .chain(["apply", "profile"])
            .chain(COPY)
            .chain([
                "access Users",
                "access Feed",
                "token v3-lander",
                "secret lander.auth",
                "token v3-forge",
                "secret forge.token",
                "secret hook.secret",
                "token v3-worker",
                "git-login --keep",
                "token-lacks --git",
                "access Retire",
                "read secret",
                "access Hook",
                "stage",
                "receiver-key",
                "receiver on",
                "access Allow",
                "access Mains",
                "start 60s lander forge rules",
                "access Close",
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
        assert_eq!(mode(&host.file("base/backup/v3")), 0o700);
        for (name, g) in [("before", "a"), ("after", "b")] {
            let dir = host.file(&format!("base/backup/v3/{name}-{}", g.repeat(12)));
            assert_eq!(mode(&dir), 0o700);
            assert!(dir.join("manifest.json").exists());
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
        let hook: access::Request = serde_json::from_str(&input("access", 6)).unwrap();
        let secret = kept["/home/svc/s/hook.secret"].trim_end();
        assert_eq!(hook.hook.secret.as_deref(), Some(secret));
        // Each token has its own user, and only the rights that it needs.
        assert_eq!(hook.lander.scopes, "write:repository");
        assert_eq!(hook.adaptor.scopes, ADAPTOR_READS);
        assert_eq!(hook.worker.scopes, "write:repository");
        assert_eq!(hook.worker.writes, hook.lander.repositories);
        assert_eq!(hook.database, Path::new("/f/data/f.db"));
        assert_eq!(kept["/home/svc/s/worker.git"], "v3-worker:tok3");
        assert_eq!(
            (hook.door.api.as_str(), hook.main.as_str()),
            ("http://127.0.0.1:3/api/v1", "main")
        );
        let on: receiver::Request = serde_json::from_str(&input("receiver", 1)).unwrap();
        assert_eq!(on.credential.as_deref(), Some(KEY));
        assert_eq!(on.state, Path::new("/f/data/hgl-receiver"));
        assert!(on.program.starts_with(LIBEXEC));
        let stage: toml::Table = toml::from_str(&input("stage", 0)).unwrap();
        let landing = stage["landing"]["path"].as_str();
        assert_eq!(landing, Some("/etc/hgl-v3/landing.toml"));
        let worker: Worker = stage["worker"].clone().try_into().unwrap();
        assert_eq!(worker.user, "v3-worker");
        assert_eq!(worker.file, Path::new("/home/svc/s/worker.git"));
        assert_eq!((worker.writes, worker.reads), (hook.worker.writes, vec![]));

        let again: Vec<&str> = CHECKS
            .into_iter()
            .chain([
                "access Users",
                "access Feed",
                "token-lacks",
                "token-lacks --git",
                "git-login --keep",
                "access Retire",
                "read secret",
                "access Hook",
                "stage",
                "receiver-key",
                "receiver on",
                "access Allow",
                "access Mains",
                "start 60s lander forge rules",
                "access Close",
            ])
            .collect();
        assert_eq!(host.run().unwrap(), again);
        assert_eq!(*host.kept.borrow(), kept);

        // The lander loses its right before the hook goes.
        let off = [
            "getent",
            "systemctl show",
            "access Open",
            "access Mains",
            "access Undo",
            "receiver off",
            "access Mains",
            "access Close",
        ];
        assert_eq!(host.go(true).unwrap(), off);
        host.refuse.replace(Some("install access"));
        let why = host.go(true).unwrap_err();
        assert!(why.contains("The hook stays"), "{why}");
        // Also what the forge did not delete is named last.
        let last = why.lines().last().unwrap();
        assert!(last.contains("NOT REMOVED: played refusal"), "{why}");
        assert!(last.contains("delete --username hgl-v3-tmp-"), "{why}");
        assert_eq!(host.steps(), [off[0], off[1], off[2], off[7]]);
        // Nothing to change in the forge's settings, so no restart.
        assert_eq!(host.starts.get(), 0);
        assert!(!host.file(&format!("base{STATE}/{BEFORE}")).exists());
    }

    #[test]
    fn a_second_run_replaces_an_adaptors_token_that_lacks_a_right() {
        let host = Host::new();
        let ready = |rows: &'static str| {
            host.plan(|t| {
                let rows: toml::Table = toml::from_str(rows).unwrap();
                let forge = t["program"]["forge"]["settings"].as_table_mut().unwrap();
                forge.extend(rows);
            });
        };
        host.run().unwrap();
        let access = || -> access::Request {
            let ran = host.ran.borrow();
            let (_, input) = ran.iter().rfind(|(l, _)| l == "access").unwrap();
            serde_json::from_str(input).unwrap()
        };
        assert_eq!(access().adaptor.scopes, ADAPTOR_READS);
        assert_eq!(access().adaptor.writes, Vec::<String>::new());
        let lander = host.kept.borrow()["/home/svc/s/lander.auth"].clone();
        host.kept
            .borrow_mut()
            .insert("/home/svc/s/forge.token".into(), "old\n".into());

        // The rows ask for more than that token may do.
        let repo = access().lander.repositories[0].clone();
        assert_eq!(repo, "o/hgl-ai", "the rows below name it");
        ready("[[ready]]\nrepo = 'hgl-ai'\nissue = 1\n[[ready]]\nrepo = 'hgl-ai'\nissue = 2");
        host.lacks.set(&["write:issue", "write:repository"]);
        let steps = host.run().unwrap();
        let at = |step: &str| steps.iter().position(|s| s == step).unwrap();
        assert!(at("access Users") < at("token-lacks"));
        // Nothing of the change comes between its stop and its start.
        assert_eq!(
            steps[at("access Mains") + 1..]
                .iter()
                .rev()
                .take(5)
                .rev()
                .collect::<Vec<_>>(),
            [
                "stop forge",
                "token v3-forge",
                "secret forge.token --replace",
                "start 60s lander forge rules",
                "access Close",
            ]
        );
        assert_eq!(
            access().adaptor.scopes,
            "read:user,write:issue,write:repository"
        );
        assert_eq!(access().adaptor.writes, [repo]);
        assert_eq!(host.kept.borrow()["/home/svc/s/forge.token"], "tok2\n");
        assert_eq!(host.kept.borrow()["/home/svc/s/lander.auth"], lander);

        // One that has every right stays, and its adaptor runs on.
        let kept = host.kept.borrow().clone();
        let steps = host.run().unwrap();
        assert!(steps.contains(&"token-lacks".into()));
        assert!(
            !steps
                .iter()
                .any(|s| s.starts_with("stop") || s.starts_with("token v3"))
        );
        assert_eq!(*host.kept.borrow(), kept);

        // Stopped after the adaptor's stop: the next run ends the change.
        for step in ["install stop", "install token v3-forge", "install secret"] {
            host.lacks.set(&["write:issue"]);
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(why.contains("run the same command again"), "{why}");
            assert!(why.contains("(hgl-v3-forge.service) was stopped"), "{why}");
            // The one that is in no file is named.
            let label = "the token hgl-v3-";
            assert_eq!(why.contains(label), step == "install secret", "{why}");
            assert!(
                !host.steps().iter().any(|s| s.starts_with("start ")),
                "{step}"
            );
            assert_eq!(*host.kept.borrow(), kept, "{step}");
            host.refuse.replace(None);
            assert!(host.run().unwrap().contains(&"stop forge".into()), "{step}");
        }

        for (rows, reason) in [
            ("[[ready]]\nissue = 1", "names no repository"),
            ("[[ready]]\nrepo = 'other'", "does not watch o/other"),
        ] {
            ready(rows);
            let why = host.run().unwrap_err();
            assert!(
                why.contains(reason) && !why.contains("was stopped"),
                "{why}"
            );
            // An undo needs no such row.
            let undone = host.go(true).unwrap();
            assert!(undone.contains(&"receiver off".into()), "{undone:?}");
        }
    }

    #[test]
    fn the_workers_get_a_user_of_their_own_and_the_earlier_login_goes_last() {
        let host = Host::new();
        let file = "/home/svc/s/worker.git";
        let hold = |login: &str| host.kept.borrow_mut().insert(file.into(), login.into());
        hold("hgl-bot:old");
        let steps = host.run().unwrap();
        let at = |step: &str| steps.iter().position(|s| s == step).unwrap();
        // Its rights, its token, Git's login and the proof of it, then the old token.
        let order = [
            "access Users",
            "token v3-worker",
            "git-login --keep",
            "token-lacks --git",
            "access Retire",
        ];
        assert!(order.windows(2).all(|two| at(two[0]) < at(two[1])));
        assert_eq!(host.kept.borrow()[file], "v3-worker:tok3");

        // A token that the forge takes no longer gives way to a new one.
        hold("v3-worker:lost");
        host.cannot_push.set(true);
        assert!(host.run().unwrap().contains(&"token v3-worker".into()));
        assert_eq!(host.kept.borrow()[file], "v3-worker:tok3");

        // Without a login that works, the earlier token stays.
        hold("hgl-bot:old");
        for step in [
            "install token v3-worker",
            "worker.git --keep",
            "worker.git --git",
        ] {
            host.refuse.replace(Some(step));
            host.run().unwrap_err();
            assert!(!host.steps().contains(&"access Retire".into()), "{step}");
        }
        host.refuse.replace(None);

        // It also writes where v3 does not land yet, and reads what builds need.
        host.plan(|t| {
            let forge = t["program"]["forge"]["settings"].as_table_mut().unwrap();
            forge.insert("repositories".into(), vec!["hgl-ai", "std"].into());
            forge.extend::<toml::Table>(toml::from_str("[[ready]]\nrepo = 'std'").unwrap());
            let reads = "worker_reads = ['o/std', 'p/core']";
            t.insert(
                "forge".into(),
                toml::Value::Table(toml::from_str(reads).unwrap()),
            );
        });
        host.run().unwrap();
        let ran = host.ran.borrow();
        let stage = &ran.iter().find(|(l, _)| l == "stage").unwrap().1;
        let stage: toml::Table = toml::from_str(stage).unwrap();
        let worker: Worker = stage["worker"].clone().try_into().unwrap();
        assert_eq!(worker.writes, ["o/hgl-ai", "o/std"]);
        assert_eq!(worker.reads, ["p/core"]);
    }

    #[test]
    fn pushes_that_the_adaptor_cannot_see_are_named_again_at_the_end_and_stop_nothing() {
        let host = Host::new();
        host.plan(|t| {
            let forge = toml::from_str("feed_rows = 7").unwrap();
            t.insert("forge".into(), toml::Value::Table(forge));
        });
        let go = || {
            crate::MESSAGES.set(Some(vec![]));
            host.run().unwrap();
            let said = crate::MESSAGES.take().unwrap();
            let done = said.iter().position(|l| l.starts_with("Done.")).unwrap();
            (said[..done].join("\n"), said[done + 1..].join("\n"))
        };
        let (before, after) = go();
        assert!(before.contains("all seen") && !after.contains("all seen"));
        let ran = host.ran.borrow();
        let asked = ran
            .iter()
            .find(|(_, input)| input.contains(r#""step":"feed""#));
        let asked: access::Request = serde_json::from_str(&asked.unwrap().1).unwrap();
        assert_eq!(asked.feed_rows, 7);
        drop(ran);
        host.unseen.set(Some("WARNING: v3-forge cannot see bob"));
        let (before, after) = go();
        assert!(before.contains("cannot see bob") && after.contains("cannot see bob"));
        // The step alone fails: that is said, and the run ends well.
        host.unseen.set(None);
        let (before, after) = go();
        for said in [before, after] {
            assert!(
                said.contains("all activity is not known: no feed"),
                "{said}"
            );
        }
        // A signal during the step before does not wait for this one.
        host.stops.set("users");
        let why = host.run().unwrap_err();
        STOPPED.set(false);
        host.stops.set("");
        assert!(why.contains("stopped by a signal"), "{why}");
        let steps = host.steps();
        assert!(steps.contains(&"access Users".into()), "{steps:?}");
        assert!(!steps.contains(&"access Feed".into()), "{steps:?}");
        host.plan(|t| {
            let forge = toml::from_str("feed_rows = 0").unwrap();
            t.insert("forge".into(), toml::Value::Table(forge));
        });
        assert!(host.run().is_err());
    }

    #[test]
    fn the_forge_gets_loopback_with_one_restart_and_undo_puts_the_copy_back() {
        let host = Host::new();
        host.ini("external, 10.0.0.0/8");
        let at = host.file("base/etc/f/app.ini");
        fs::set_permissions(&at, fs::Permissions::from_mode(0o640)).unwrap();
        let ini = || fs::read_to_string(&at).unwrap();
        let state = |name: &str| host.file(&format!("base{STATE}")).join(name);
        let old = ini();
        let new = old.replace("10.0.0.0/8", "10.0.0.0/8, loopback");
        let part = |steps: &[String]| -> Vec<String> {
            let words = [
                "systemctl restart",
                "sleep",
                "access Pushes",
                "access Users",
            ];
            let has = |s: &&String| words.contains(&s.as_str());
            steps.iter().filter(has).cloned().collect()
        };
        // It waits for the push, and not for the fetch.
        host.pushes_for(2);
        let steps = host.run().unwrap();
        let wanted = [
            "sleep",
            "sleep",
            "systemctl restart",
            "access Pushes",
            "access Users",
        ];
        assert_eq!(part(&steps), wanted);
        assert_eq!(ini(), new);
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(&at), 0o640);
        assert_eq!(fs::read_to_string(state(BEFORE)).unwrap(), old);
        assert_eq!(mode(&state(BEFORE)), 0o600);
        // The new process of the forge is the one that is entered from then on.
        assert_eq!(host.entered.take(), ["77", "78"]);
        assert_eq!(part(&host.run().unwrap()), ["access Users"]);

        // Someone changed the settings since: they stay, and the hook is off.
        let other = format!("{new}[log]\nMODE = file\n");
        fs::write(&at, &other).unwrap();
        assert!(host.go(true).unwrap().contains(&"receiver off".into()));
        assert_eq!((ini(), host.starts.get()), (other, 1));
        assert!(state(BEFORE).exists());
        fs::write(&at, &new).unwrap();
        crate::MESSAGES.set(Some(vec![]));
        let steps = host.go(true).unwrap();
        let said = crate::MESSAGES.take().unwrap();
        assert_eq!(part(&steps), ["systemctl restart", "access Pushes"]);
        assert_eq!(said.iter().filter(|l| *l == CONDITION).count(), 1);
        // The adaptor hears nothing from then on.
        let stop = "stop hgl-v3-forge.service, as svc";
        assert!(said.iter().any(|l| l.contains(stop)), "{said:?}");
        assert_eq!((ini(), host.starts.get()), (old, 2));
        assert!(!state(BEFORE).exists() && !state(RESTART).exists());
        assert!(part(&host.go(true).unwrap()).is_empty());
    }

    #[test]
    fn a_forge_that_does_not_come_back_gets_its_settings_back() {
        let host = Host::new();
        host.ini("external");
        let at = host.file("base/etc/f/app.ini");
        let old = fs::read_to_string(&at).unwrap();
        let users = || host.steps().iter().any(|s| s == "access Users");
        // The second restart, with the old settings, works.
        host.failing.set(1);
        let why = host.run().unwrap_err();
        assert!(
            why.contains("runs again with its earlier settings"),
            "{why}"
        );
        assert!(why.ends_with(LEFT) && !users(), "{why}");
        assert_eq!(fs::read_to_string(&at).unwrap(), old);
        host.failing.set(2);
        let why = host.run().unwrap_err();
        assert!(why.contains("THE FORGE MAY BE DOWN") && !users(), "{why}");
        assert_eq!(fs::read_to_string(&at).unwrap(), old);
        // A restart that is still due is not forgotten.
        let due = host.file(&format!("base{STATE}/{RESTART}"));
        assert!(due.exists());
        host.ini("loopback");
        let starts = host.starts.get();
        host.run().unwrap();
        assert_eq!(host.starts.get(), starts + 1);
        assert!(!due.exists());
        host.run().unwrap();
        assert_eq!(host.starts.get(), starts + 1);

        // A forge that is never without a push is not restarted.
        let host = Host::new();
        host.ini("external");
        host.plan(|t| {
            t.insert("step_wait".into(), "3s".into());
        });
        host.pushes_for(9);
        let why = host.run().unwrap_err();
        assert!(
            why.contains("never without a push") && why.ends_with(LEFT),
            "{why}"
        );
        assert_eq!(host.starts.get(), 0);
        // Nor does a link in place of the settings lead root elsewhere.
        fs::rename(host.file("base/etc/f/app.ini"), host.file("real.ini")).unwrap();
        std::os::unix::fs::symlink(host.file("real.ini"), host.file("base/etc/f/app.ini")).unwrap();
        assert!(host.run().unwrap_err().contains("cannot read"));
    }

    #[test]
    fn a_push_over_the_hosts_own_sshd_is_waited_for_too() {
        let host = Host::new();
        host.ini("external");
        host.plan(|t| {
            t.insert("step_wait".into(), "3s".into());
        });
        // It is in the login's own control group, not in the service's.
        let own = host.file("base/proc/9");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join("cmdline"), "/f/bin\0serv\0key-1\0").unwrap();
        host.busy.set(9);
        let why = host.run().unwrap_err();
        assert!(why.contains("never without a push"), "{why}");
        assert_eq!(host.starts.get(), 0);
        host.busy.set(0);
        host.forge_runs();
        fs::write(own.join("cmdline"), "/f/bin\0doctor\0").unwrap();
        host.run().unwrap();
        assert_eq!(host.starts.get(), 1);
    }

    #[test]
    fn the_figures_of_the_owners_file_reach_each_step_and_are_shown() {
        let host = Host::new();
        host.ini("external");
        let text = "command_seconds = 7\ncall_seconds = 8\nretry_seconds = 2\n\
                    lock_seconds = 300\nanswer_mib = 9";
        let own: Limits = toml::from_str(text).unwrap();
        host.plan(|t| {
            let limits = toml::Value::Table(toml::from_str(text).unwrap());
            t.insert("limits".into(), limits);
            t.insert("step_wait".into(), "100s".into());
            t.insert("health_wait".into(), "20s".into());
        });
        host.pushes_for(1);
        crate::MESSAGES.set(Some(vec![]));
        host.run().unwrap();
        let said = crate::MESSAGES.take().unwrap().join("\n");
        assert!(said.contains(&own.shown()), "{said}");
        for (line, input) in host.ran.borrow().iter() {
            if line == "access" {
                let r: access::Request = serde_json::from_str(input).unwrap();
                assert!(r.door.limits == own && r.retires);
            } else if line == "receiver" {
                let r: receiver::Request = serde_json::from_str(input).unwrap();
                assert_eq!(r.limits, own);
            }
        }
        let ran = |end: &str| host.ran.borrow().iter().any(|(l, _)| l.ends_with(end));
        assert!(ran("sleep 2") && ran(" /f/data/f.db /f/data 300000"));
        // What starts something has the time in which that reports, besides its own.
        let wait = |step: &str| {
            let waits = host.waits.borrow();
            waits.iter().rfind(|(l, _)| l.starts_with(step)).unwrap().1
        };
        assert_eq!(wait("start 20s lander forge rules"), 100 + 3 * 20);
        assert_eq!(wait("access \"pushes\""), 100 + 20);
        assert_eq!(wait("access \"users\""), 100);
        host.go(true).unwrap();
        assert_eq!(wait("access \"pushes\""), 100 + 20);
        let ran = host.ran.borrow();
        let (_, input) = ran.iter().find(|(l, _)| l == "access").unwrap();
        let r: access::Request = serde_json::from_str(input).unwrap();
        assert!(!r.retires, "an undo removes no token");
        drop(ran);

        let host = Host::new();
        host.plan(|t| {
            let limits = toml::from_str("lock_seconds = 0").unwrap();
            t.insert("limits".into(), toml::Value::Table(limits));
        });
        let why = host.run().unwrap_err();
        assert!(
            why.contains("limits.lock_seconds") && host.untouched(),
            "{why}"
        );
    }

    #[test]
    fn the_owners_file_is_a_plain_file_of_roots_own() {
        let host = Host::new();
        let file = host.file("plan.toml");
        let me = unsafe { libc::geteuid() };
        let refused = |path: &Path, uid| Plan::read(path, uid).err().unwrap().to_string();
        Plan::read(&file, me).unwrap();
        let why = refused(&file, me + 1);
        assert!(why.contains("must be a plain file of root's"), "{why}");
        assert!(
            why.ends_with(&format!("UID {me} owns it, not {}", me + 1)),
            "{why}"
        );
        let link = host.file("link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(refused(&link, me).contains("or it is a link"));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o620)).unwrap();
        let why = refused(&file, me);
        assert!(
            why.contains("no other user can change: its mode 0620 lets"),
            "{why}"
        );
        assert!(host.replace().unwrap_err().contains("no other user"));
    }

    #[test]
    fn a_landing_meanwhile_stops_the_run_before_the_restart_or_the_start() {
        for hosts in ["external", "loopback"] {
            let host = Host::new();
            host.ini(hosts);
            host.moves.set(Some(2));
            let why = host.run().unwrap_err();
            assert!(why.contains("a landing ran meanwhile"), "{why}");
            assert!(
                why.contains("at c1 at the start") && why.ends_with(LEFT),
                "{why}"
            );
            let started = host.steps().iter().any(|s| s.starts_with("start "));
            assert_eq!((host.starts.get(), started), (0, false), "{hosts}");
        }
        let host = Host::new();
        host.moves.set(Some(2));
        let why = host.go(true).unwrap_err();
        assert!(why.contains("Everything is undone, but a landing"), "{why}");
        assert!(host.steps().contains(&"receiver off".into()));
    }

    #[test]
    fn a_signal_ends_the_run_at_its_next_step_and_still_takes_the_token_back() {
        let host = Host::new();
        host.ini("external");
        host.pushes_for(5);
        host.signal.set(Some(3));
        let why = host.run().unwrap_err();
        STOPPED.set(false);
        assert!(
            why.contains("stopped by a signal") && why.ends_with(LEFT),
            "{why}"
        );
        let steps = host.steps();
        assert_eq!(steps.last().unwrap(), "access Close");
        assert_eq!(steps.iter().filter(|s| *s == "sleep").count(), 2);
        assert_eq!(host.starts.get(), 0);
    }

    #[test]
    fn a_lander_without_its_statement_is_refused_before_anything_and_undone_without_it() {
        let host = Host::new();
        let includes = |value: Option<toml::Value>| {
            host.plan(|t| {
                let lander = t["program"]["lander"].as_table_mut().unwrap();
                lander.remove("includes");
                if let Some(value) = &value {
                    lander.insert("includes".into(), value.clone());
                }
            });
        };
        for (value, reason) in [
            (None, "hgl-ai#2410/evt-made"),
            (Some(vec!["hgl-ai#3270"].into()), "hgl-ai#2410/evt-made"),
            (Some("hgl-ai#2410/evt-made".into()), "is no list of names"),
        ] {
            includes(value);
            let why = host.run().unwrap_err();
            assert!(why.contains(reason), "{why}");
            assert!(host.untouched() && host.steps().is_empty(), "{reason}");
        }
        includes(None);
        let undone = host.go(true).unwrap();
        assert!(undone.contains(&"receiver off".into()), "{undone:?}");
        assert!(!undone.contains(&"admission".into()));

        // The hub is asked about the lander that the plan states.
        host.plan(|_| {});
        host.run().unwrap();
        let ran = host.ran.borrow();
        let (_, input) = ran.iter().find(|(l, _)| l == "admission").unwrap();
        let stated: BTreeMap<String, Vec<String>> = serde_json::from_str(input).unwrap();
        assert_eq!(stated["lander"], ["hgl-ai#2410/evt-made"]);
        assert!(stated["rules"].is_empty());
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
            "install admission",
            "install git-login",
            "install hub free",
            "systemctl",
            "install access",
            "install receiver",
        ] {
            host.refuse.replace(Some(step));
            let why = host.run().unwrap_err();
            assert!(host.untouched() && !why.contains("Stopped."), "{step}");
            assert!(!host.steps().iter().any(|s| s == "apply"), "{step}");
            // Whatever refuses after it was made, the administrator goes, or
            // the last line names it.
            let made = host.steps().iter().any(|s| s == "access Open");
            let named = why.ends_with(LEFT) || why.contains("\nNOT REMOVED: ");
            assert_eq!(named, made, "{step}: {why}");
            let reasons = ["played refusal", "failed", "cannot read"];
            assert!(reasons.iter().any(|r| why.contains(r)), "{step}: {why}");
            if step.contains("mirror") {
                assert!(why.contains("program.lander.settings.mirror"), "{why}");
            }
        }
        host.refuse.replace(None);
        host.ini("`a#b`");
        let why = host.run().unwrap_err();
        assert!(
            why.contains("ALLOWED_HOST_LIST") && host.untouched(),
            "{why}"
        );
        host.ini("loopback");
        type Change = fn(&mut toml::Table);
        let bad: [(&str, Change); 15] = [
            ("not the reviewed file", |t| {
                t["landing"]["sha256"] = "0".into();
            }),
            ("receiver program is not the reviewed file", |t| {
                t["receiver"]["sha256"] = "0".repeat(64).into();
            }),
            ("receiver.sha256 is no SHA-256", |t| {
                t["receiver"]["sha256"] = "0".into();
            }),
            // A cut after 12 bytes would be inside a character.
            ("receiver.sha256 is no SHA-256", |t| {
                t["receiver"]["sha256"] = "0é".repeat(22).into();
            }),
            ("snapshot.dir", |t| {
                t["snapshot"]["dir"] = "none".into();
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
            ("forge.worker_file must be under", |t| {
                let forge = toml::from_str("worker_file = '/etc/x'").unwrap();
                t.insert("forge".into(), toml::Value::Table(forge));
            }),
            ("secret files are the same", |t| {
                let forge = toml::from_str("worker_file = '~/s/hook.secret'").unwrap();
                t.insert("forge".into(), toml::Value::Table(forge));
            }),
            ("is no owner/name", |t| {
                let forge = toml::from_str("worker_reads = ['core']").unwrap();
                t.insert("forge".into(), toml::Value::Table(forge));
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
    fn other_rules_reach_the_file_the_pin_and_every_reader_or_none() {
        let (host, old, new) = Host::to_replace();
        // The full command never takes this step.
        let why = host.run().unwrap_err();
        assert!(why.contains("install landing FILE --policy"), "{why}");
        assert_eq!(host.policy_state(), (old.clone(), old.clone(), 3, true));
        let steps = host.replace().unwrap();
        let wanted = [
            "policy-pin",
            "readers running",
            "start 60s",
            "readers stop",
            "policy-pin",
            "start 60s lander coordinator forge",
        ];
        assert_eq!(steps, wanted);
        assert_eq!(host.policy_state(), (new.clone(), new.clone(), 3, true));
        let policy = host.file("base/etc/hgl-v3/landing.toml");
        assert_eq!(fs::metadata(&policy).unwrap().mode() & 0o777, 0o644);
        // Again, it changes nothing, and the full command goes on.
        assert_eq!(host.replace().unwrap(), ["policy-pin"]);
        host.run().unwrap();

        // Only what ran is started again.
        let (host, _, new) = Host::to_replace();
        host.readers.borrow_mut().clear();
        let steps = host.replace().unwrap();
        assert!(!steps.iter().any(|s| s.starts_with("start")), "{steps:?}");
        assert_eq!(host.policy_state(), (new.clone(), new, 0, true));
    }

    #[test]
    fn a_failed_replacement_leaves_the_old_rules_everywhere() {
        for (step, once) in [
            ("install readers stop", true),
            ("install readers stop", false),
            ("install start 60s lander", true),
        ] {
            let (host, old, new) = Host::to_replace();
            host.refuse.replace(Some(step));
            host.once.set(once);
            let why = host.replace().unwrap_err();
            assert!(why.contains("rules are in force again"), "{step}: {why}");
            assert_eq!(host.policy_state(), (old.clone(), old, 3, true), "{step}");
            host.refuse.replace(None);
            host.replace().unwrap();
            assert_eq!(host.policy_state(), (new.clone(), new, 3, true), "{step}");
        }
        // No reader comes back, so none has other rules. The next run knows
        // which ones to start.
        let (host, old, new) = Host::to_replace();
        host.refuse.replace(Some("install start 60s lander"));
        let why = host.replace().unwrap_err();
        assert!(why.contains("FAILED TOO"), "{why}");
        assert!(why.contains("lander, coordinator, forge"), "{why}");
        assert_eq!(host.policy_state(), (old.clone(), old, 0, false));
        host.refuse.replace(None);
        let why = host.run().unwrap_err();
        assert!(why.contains("has not ended"), "{why}");
        host.replace().unwrap();
        assert_eq!(host.policy_state(), (new.clone(), new, 3, true));
    }

    #[test]
    fn a_replacement_that_was_killed_is_ended_by_the_next_run() {
        // Killed after the readers stopped, after the file, and after the pin.
        for (file, pinned) in [(false, false), (true, false), (true, true)] {
            let (host, old, new) = Host::to_replace();
            let policy = host.file("base/etc/hgl-v3/landing.toml");
            let change = Change {
                readers: vec!["lander".into(), "coordinator".into(), "forge".into()],
                to: new.clone(),
                rules: fs::read_to_string(&policy).unwrap(),
            };
            let note = host.file(&format!("base{STATE}/{CHANGE}"));
            fs::write(&note, toml::to_string(&change).unwrap()).unwrap();
            fs::set_permissions(&note, fs::Permissions::from_mode(0o600)).unwrap();
            host.readers.borrow_mut().clear();
            if file {
                fs::write(&policy, fs::read(host.file("landing.toml")).unwrap()).unwrap();
            }
            if pinned {
                host.pin.replace(new.clone());
            }
            // It still can go back.
            host.refuse.replace(Some("install start 60s lander"));
            host.once.set(true);
            let why = host.replace().unwrap_err();
            assert!(why.contains("in force again"), "{file} {pinned}: {why}");
            assert_eq!(host.policy_state(), (old.clone(), old, 3, true));
            host.replace().unwrap();
            assert_eq!(host.policy_state(), (new.clone(), new, 3, true));
        }
        // Third rules do not cut in between the two.
        let (host, old, new) = Host::to_replace();
        host.refuse.replace(Some("install start 60s lander"));
        host.replace().unwrap_err();
        host.refuse.replace(None);
        let policy = host.file("base/etc/hgl-v3/landing.toml");
        fs::write(&policy, fs::read(host.file("landing.toml")).unwrap()).unwrap();
        let rules = fs::read_to_string(host.file("landing.toml")).unwrap();
        fs::write(host.file("landing.toml"), format!("# third\n{rules}")).unwrap();
        host.plan(|_| {});
        let why = host.replace().unwrap_err();
        assert!(why.contains("End it first") && why.contains(&new), "{why}");
        assert_eq!(host.policy_state(), (new, old, 0, false));
    }

    #[test]
    fn a_replacement_that_a_check_refuses_changes_nothing() {
        let (host, old, _) = Host::to_replace();
        let same = (old.clone(), old.clone(), 3, true);
        for step in [
            "getent",
            "install policy-pin",
            "install readers running",
            "install start 60s",
        ] {
            host.refuse.replace(Some(step));
            host.replace().unwrap_err();
            assert_eq!(host.policy_state(), same, "{step}");
            assert!(!host.steps().iter().any(|s| s.contains("readers stop")));
        }
        host.refuse.replace(None);
        // The host pinned other rules than those in force.
        host.pin.replace("other".into());
        assert!(host.replace().unwrap_err().contains("another pin"));
        host.pin.replace(old);
        let reviewed = fs::read(host.file("landing.toml")).unwrap();
        fs::write(host.file("landing.toml"), "changed since").unwrap();
        let why = host.replace().unwrap_err();
        assert!(why.contains("not the reviewed file"), "{why}");
        host.plan(|_| {});
        let why = host.replace().unwrap_err();
        assert!(why.contains("not valid TOML"), "{why}");
        fs::write(host.file("landing.toml"), reviewed).unwrap();
        host.plan(|t| {
            t["receiver"]["repositories"] = vec!["o/other"].into();
        });
        assert!(host.replace().unwrap_err().contains("no rules for other"));
        host.plan(|_| {});
        assert_eq!(host.policy_state(), same);
        fs::remove_file(host.file("base/etc/hgl-v3/landing.toml")).unwrap();
        host.readers.borrow_mut().clear();
        assert!(host.replace().unwrap_err().contains("is not there"));
    }

    #[test]
    fn a_stop_in_the_middle_says_so_and_the_next_run_finishes() {
        let host = Host::new();
        for step in [
            " tar -cf ",
            "install apply",
            "install token v3-forge",
            "secret /home/svc/s/forge.token",
            "install token v3-worker",
            "worker.git --keep",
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
        assert_eq!((kept.len(), &kept), (4, &*host.kept.borrow()));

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
        let why = host.run().unwrap_err();
        assert!(
            why.contains("only root can change: its mode 0777 lets"),
            "{why}"
        );
        assert!(!policy.exists());
    }
}

crate::integration_items!("src_owner.rs");

//! The settings that roles acts on: `[roles]` of the host file (owner, 2026-12-22). They are
//! read again whenever one is about to act, so a change needs no restart. A bad table is
//! refused whole and the last good one stays in force. Every turn is a process of its own,
//! so that one is kept beside the task locks.
use crate::Env;
use hgl_ai_kit::settings::{self, ConfigError};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::{self, Read as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

const KEPT: &str = "settings.json";
const LOCK: &str = "settings.lock";

/// One wait, in seconds.
#[derive(Debug)]
pub struct Wait {
    name: &'static str,
    default: u64,
    least: u64,
    most: u64,
}

/// Between TERM and KILL for a run that outlived its role. Cap needs up to 10 s of it to
/// end its own tree.
pub const RUN_GRACE: Wait = Wait {
    name: "run_grace",
    default: 15,
    least: 11,
    most: 300,
};
/// For that run to be gone after KILL.
pub const RUN_KILL_WAIT: Wait = Wait {
    name: "run_kill_wait",
    default: 5,
    least: 1,
    most: 60,
};
/// The longest that one git command may wait on the forge. A push stops at the first that
/// does.
pub const FORGE_ANSWER: Wait = Wait {
    name: "forge_answer",
    default: 600,
    least: 10,
    most: 3600,
};
/// Between TERM and KILL for a command that is ended. TERM lets git remove its lock files,
/// which would block the next try.
pub const CHILD_GRACE: Wait = Wait {
    name: "child_grace",
    default: 5,
    least: 1,
    most: 60,
};
/// For that command's process group to be gone after KILL.
pub const CHILD_KILL_WAIT: Wait = Wait {
    name: "child_kill_wait",
    default: 5,
    least: 1,
    most: 60,
};
/// For the bridge's reply to `prepared`. Without one the turn does nothing.
pub const BRIDGE_ANSWER: Wait = Wait {
    name: "bridge_answer",
    default: 60,
    least: 5,
    most: 600,
};
/// For the bridge's answer to what a run asks (hgl-ai#3671). The bridge itself
/// waits 60 s for a unit, and its answer has to come first.
pub const RELAY_ANSWER: Wait = Wait {
    name: "relay_answer",
    default: 75,
    least: 61,
    most: 600,
};
/// The longest a toolchain probe or a single Rust source formatting attempt may take.
pub const FORMAT_ANSWER: Wait = Wait {
    name: "format_answer",
    default: 10,
    least: 1,
    most: 60,
};
/// For another git process in the checkout to end, before the commit of a round end is
/// given up (hgl-ai#4242). 0 tries once.
pub const CHECKOUT_GIT: Wait = Wait {
    name: "checkout_git",
    default: 300,
    least: 0,
    most: 3600,
};
/// Between two tries of that commit.
pub const CHECKOUT_GIT_RETRY: Wait = Wait {
    name: "checkout_git_retry",
    default: 2,
    least: 1,
    most: 60,
};
/// For the forge to give a file that a run asked for. The command waits as long.
pub const RECORD_ANSWER: Wait = Wait {
    name: "record_answer",
    default: 60,
    least: 5,
    most: 600,
};
/// For `hgl-ai help` to list the groups, and for each unit of them to be started. Without it
/// the prompt names less.
pub const HELP_ANSWER: Wait = Wait {
    name: "help_answer",
    default: 10,
    least: 1,
    most: 60,
};
const ALL: [&Wait; 12] = [
    &RUN_GRACE,
    &RUN_KILL_WAIT,
    &FORGE_ANSWER,
    &CHILD_GRACE,
    &CHILD_KILL_WAIT,
    &BRIDGE_ANSWER,
    &RELAY_ANSWER,
    &FORMAT_ANSWER,
    &CHECKOUT_GIT,
    &CHECKOUT_GIT_RETRY,
    &RECORD_ANSWER,
    &HELP_ANSWER,
];

/// A number that is no wait.
pub struct Count {
    name: &'static str,
    default: u64,
    least: u64,
    most: u64,
}

/// The size of a bundle, in issues.
pub const BUNDLE_LEAST: Count = Count {
    name: "bundle_least",
    default: 4,
    least: 2,
    most: 50,
};
pub const BUNDLE_MOST: Count = Count {
    name: "bundle_most",
    default: 8,
    least: 2,
    most: 50,
};
/// The numbers of triage's rule on bundles (hgl-ai#4061).
const BUNDLES: [&Count; 2] = [&BUNDLE_LEAST, &BUNDLE_MOST];
/// The bytes of a task's comments that one prompt has at most (hgl-ai#4107).
pub const COMMENT_BYTES: Count = Count {
    name: "comment_bytes",
    default: 64 << 10,
    least: 1 << 10,
    most: 8 << 20,
};
/// The bytes that the deputy's prompt has at most of what was done since its last turn.
pub const SINCE_BYTES: Count = Count {
    name: "since_bytes",
    default: 32 << 10,
    least: 1 << 10,
    most: 1 << 20,
};
/// Between two looks at whether a run that outlived its role is gone, in milliseconds.
pub const RUN_POLL_MS: Count = Count {
    name: "run_poll_ms",
    default: 50,
    least: 10,
    most: 1000,
};
/// How often a git program that another process has open for writing is started.
pub const GIT_BUSY_TRIES: Count = Count {
    name: "git_busy_tries",
    default: 200,
    least: 1,
    most: 10_000,
};
/// The bytes that a message has at most of what git said of a failure.
pub const DIAGNOSTIC_BYTES: Count = Count {
    name: "diagnostic_bytes",
    default: 300,
    least: 100,
    most: 2048,
};
/// The memory limit of a turn, in GiB. cap counts all of it as held for as long as the
/// turn runs, against what every cap of the host may have together (cap's ADMISSION.md).
pub const TURN_GIB: Count = Count {
    name: "turn_gib",
    default: 16,
    least: 2,
    most: 512,
};
/// Parallelism inside the implementor's existing turn cap (#6517).
pub const CARGO_BUILD_JOBS: Count = Count {
    name: "cargo_build_jobs",
    default: 4,
    least: 1,
    most: 256,
};
pub const RUST_TEST_THREADS: Count = Count {
    name: "rust_test_threads",
    default: 4,
    least: 1,
    most: 256,
};
/// The bytes that `hgl-ai record` prints at most of a file. An agent's tool cuts what a
/// command prints at about 30,000, and the last line has to be seen.
pub const RECORD_BYTES: Count = Count {
    name: "record_bytes",
    default: 24 << 10,
    least: 1 << 10,
    most: 1 << 20,
};
/// The whole skill index in the prompt, including its heading.
pub const SKILL_BYTES: Count = Count {
    name: "skill_bytes",
    default: 4096,
    least: 0,
    most: 65536,
};
/// The words that a question to the owner (`hgl-ai ask`) has at most (hgl-ai#5351).
pub const ASK_WORDS: Count = Count {
    name: "ask_words",
    default: 150,
    least: 10,
    most: 2000,
};
/// Unexpected main lines a merge may remove from one file at Ready.
pub const MERGE_LOST_LINES: Count = Count {
    name: "merge_lost_lines",
    default: 20,
    least: 0,
    most: i64::MAX as u64,
};
const COUNTS: [&Count; 14] = [
    &BUNDLE_LEAST,
    &BUNDLE_MOST,
    &COMMENT_BYTES,
    &SINCE_BYTES,
    &RUN_POLL_MS,
    &GIT_BUSY_TRIES,
    &DIAGNOSTIC_BYTES,
    &TURN_GIB,
    &CARGO_BUILD_JOBS,
    &RUST_TEST_THREADS,
    &RECORD_BYTES,
    &SKILL_BYTES,
    &ASK_WORDS,
    &MERGE_LOST_LINES,
];

/// Counts that a kept file of an earlier version may have. The coordinator acts on them now
/// (hgl-ai#4555), and the rest of the file still holds.
const GONE: [&str; 2] = ["bundle_passes", "bundle_new_issues"];

/// Something that is done unless the host file says no.
pub struct Switch {
    name: &'static str,
}

/// The role's own merge of main into the task's branch (hgl-ai#3793).
pub const MERGE_MAIN: Switch = Switch { name: "merge_main" };

/// Where the forge has a repository. Defaults to the address of [tree].
const CLONE_URL: &str = "clone_url";

/// An address without the repository's place would give one repository's text for every other's.
fn names_repo(value: &Value) -> bool {
    value.as_str().is_some_and(|url| url.contains("{repo}"))
}

/// The repositories that a turn may read beside its own (hgl-ai#5150). The role's login on the
/// forge may see private ones, so each is named.
const RECORD_REPOS: &str = "record_repos";

fn names_repos(value: &Value) -> bool {
    let name = |repo: &Value| {
        repo.as_str()
            .is_some_and(|repo| crate::job::matches(repo, crate::lines::REPO))
    };
    value.as_array().is_some_and(|repos| repos.iter().all(name))
}

/// Whether the authors of a repository compile on this host in their own turns, by its name
/// (hgl-ai#7356). One that is not named does.
const AUTHOR_CARGO: &str = "author_cargo";

fn by_repo(value: &Value) -> bool {
    let row = |(repo, on): (&String, &Value)| {
        crate::job::matches(repo, crate::lines::REPO) && on.is_boolean()
    };
    value.as_object().is_some_and(|rows| rows.iter().all(row))
}

/// Seconds of a wait, a count, a switch's boolean, the forge's address, the repositories, or
/// a boolean for each of some.
type Set = BTreeMap<String, Value>;

/// The settings in force now.
#[derive(Debug, Default)]
pub struct Limits {
    set: Set,
    refused: Option<String>,
    tree_url_error: Option<String>,
}

impl Limits {
    pub fn read(env: &Env) -> Self {
        let kept = crate::turn::state_dir(env)
            .map_err(io::Error::other)
            .and_then(Kept::open)
            .inspect_err(|e| tracing::warn!("the last good [roles] settings: {e}"))
            .ok();
        let limits = match host_path(env) {
            Some(path) => read_host(&path).and_then(|text| match text {
                Some(text) => effective(&text, &path),
                None => Ok(Self::default()),
            }),
            None => Ok(Self::default()),
        };
        match limits {
            Ok(limits) => {
                if let Some(kept) = kept
                    && let Err(e) = kept.keep(&limits.set)
                {
                    tracing::warn!("keeping the [roles] settings: {e}");
                }
                limits
            }
            Err(why) => {
                tracing::warn!("[roles] is refused: {why}");
                Self {
                    set: kept.and_then(|k| k.last()).unwrap_or_default(),
                    refused: Some(why),
                    tree_url_error: None,
                }
            }
        }
    }

    pub fn get(&self, wait: &Wait) -> Duration {
        let set = self.set.get(wait.name).and_then(Value::as_u64);
        Duration::from_secs(set.unwrap_or(wait.default))
    }

    pub fn count(&self, count: &Count) -> u64 {
        count.of(&self.set)
    }

    /// The count on `host`: that of `figures`, the rules' `roles`, else the host file's.
    pub fn count_on(&self, count: &Count, figures: &Value, host: &str) -> u64 {
        let own = self.count(count);
        let figure = &figures[count.name][host];
        if figure.is_null() {
            return own;
        }
        let (name, least, most) = (count.name, count.least, count.most);
        let figure = figure.as_u64().filter(|n| (least..=most).contains(n));
        figure.unwrap_or_else(|| {
            tracing::warn!(
                "roles.{name}.{host} of the rules is no number from {least} to {most}: {own} holds"
            );
            own
        })
    }

    /// The address of `repo` on the forge, or why there is none.
    pub fn clone_url(&self, repo: &str) -> Result<String, String> {
        if let Some(why) = &self.tree_url_error {
            return Err(why.clone());
        }
        self.forge()
            .map(|url| url.replace("{repo}", repo))
            .ok_or_else(|| self.last_good(format!("{CLONE_URL} is not set in [roles] or [tree]")))
    }

    /// The forge's address, with `{repo}` in the place of a repository.
    pub fn forge(&self) -> Option<&str> {
        self.set.get(CLONE_URL).and_then(Value::as_str)
    }

    /// What [`RECORD_REPOS`] names; none by default.
    pub fn record_repos(&self) -> impl Iterator<Item = &str> {
        let repos = self.set.get(RECORD_REPOS).and_then(Value::as_array);
        repos.into_iter().flatten().filter_map(Value::as_str)
    }

    /// Whether an author of `repo` has Cargo directories of its own.
    pub fn author_cargo(&self, repo: &str) -> bool {
        let rows = self.set.get(AUTHOR_CARGO);
        rows.and_then(|rows| rows.get(repo)?.as_bool())
            .unwrap_or(true)
    }

    /// The numbers on bundles in force, for the prompt that has them.
    pub fn counts(&self) -> String {
        self.shown_counts(&BUNDLES)
    }

    pub fn shown_counts(&self, counts: &[&Count]) -> String {
        let each = counts.iter();
        let each: Vec<_> = each
            .map(|c| format!("{} is {}", c.name, self.count(c)))
            .collect();
        self.last_good(format!("[roles] {}", each.join(", ")))
    }

    /// Why the switch is off, if it is.
    pub fn off(&self, switch: &Switch) -> Option<String> {
        (self.set.get(switch.name)? == false)
            .then(|| self.last_good(format!("[roles] {} is false", switch.name)))
    }

    /// The value in force, for the message of what it ended.
    pub fn shown(&self, wait: &Wait) -> String {
        self.last_good(format!(
            "[roles] {} is {}s",
            wait.name,
            self.get(wait).as_secs()
        ))
    }

    fn last_good(&self, mut text: String) -> String {
        if let Some(why) = &self.refused {
            text += &format!(", the last good value; the host file is refused: {why}");
        }
        text
    }

    /// Concise single-line summary of all effective `[roles]` settings without raw `clone_url`.
    pub(crate) fn summary(&self) -> String {
        let mut parts = Vec::with_capacity(ALL.len() + COUNTS.len() + 3);
        for wait in ALL {
            parts.push(format!("{}={}s", wait.name, self.get(wait).as_secs()));
        }
        for count in COUNTS {
            parts.push(format!("{}={}", count.name, self.count(count)));
        }
        parts.push(format!("merge_main={}", self.off(&MERGE_MAIN).is_none()));
        let rows = self.set.get(AUTHOR_CARGO).and_then(Value::as_object);
        let off = rows.into_iter().flatten().filter(|(_, on)| **on == false);
        let off: Vec<_> = off.map(|(repo, _)| repo.as_str()).collect();
        if !off.is_empty() {
            parts.push(format!("author_cargo=off:{}", off.join(",")));
        }
        let clone_url = if self.forge().is_some() {
            "set"
        } else {
            "unset"
        };
        parts.push(format!("clone_url={clone_url}"));
        let repos: Vec<&str> = self.record_repos().collect();
        parts.push(format_record_repos(&repos));
        parts.join(" ")
    }
}

const RECORD_REPOS_MAX_BYTES: usize = 160;

fn format_record_repos(repos: &[&str]) -> String {
    if repos.is_empty() {
        return "record_repos=none".to_owned();
    }
    let joined = repos.join(",");
    if joined.len() <= RECORD_REPOS_MAX_BYTES {
        return format!("record_repos={joined}");
    }
    let total = repos.len();
    let mut shown = String::new();
    let mut count = 0usize;
    for repo in repos {
        let sep = usize::from(!shown.is_empty());
        if count > 0 && shown.len() + sep + repo.len() > RECORD_REPOS_MAX_BYTES {
            break;
        }
        if !shown.is_empty() {
            shown.push(',');
        }
        shown.push_str(repo);
        count += 1;
    }
    let omitted = total - count;
    if omitted == 0 {
        format!("record_repos={shown}")
    } else {
        format!("record_repos={shown} (+{omitted} more, {total} total)")
    }
}

/// Result of read-only inspection of `[roles]` in a host configuration file.
#[derive(Debug)]
pub(crate) enum SettingsInspect {
    /// File existed and `[roles]` validated cleanly.
    Loaded(Limits),
    /// File did not exist; defaults apply.
    Absent(Limits),
    /// File could not be read, is not a regular file, or `[roles]` failed validation.
    Invalid(String),
    /// Roles settings are valid, but the inherited forge address is unusable.
    InvalidTreeUrl(String),
}

/// Read and validate `[roles]` from `path` without touching kept state or blocking on FIFOs.
pub(crate) fn inspect_file(path: &Path) -> SettingsInspect {
    match read_host(path) {
        Ok(Some(text)) => match effective(&text, path) {
            Ok(mut limits) => match limits.tree_url_error.take() {
                Some(why) => SettingsInspect::InvalidTreeUrl(why),
                None => SettingsInspect::Loaded(limits),
            },
            Err(why) => SettingsInspect::Invalid(format!("host file {}: {why}", path.display())),
        },
        Ok(None) => SettingsInspect::Absent(Limits::default()),
        Err(why) => SettingsInspect::Invalid(why),
    }
}

fn effective(text: &str, path: &Path) -> Result<Limits, String> {
    let table = parse_table(text, path, "roles")?;
    let mut limits = Limits {
        set: of(&table)?,
        ..Limits::default()
    };
    if limits.forge().is_none() {
        match tree_url(text, path) {
            Ok(Some(url)) => {
                limits.set.insert(CLONE_URL.to_owned(), url);
            }
            Ok(None) => {}
            Err(why) => limits.tree_url_error = Some(why),
        }
    }
    Ok(limits)
}

fn tree_url(text: &str, path: &Path) -> Result<Option<Value>, String> {
    let mut tree = parse_table(text, path, "tree")?;
    let url = tree.remove(CLONE_URL);
    if url.as_ref().is_some_and(|value| !names_repo(value)) {
        return Err(format!(
            "[tree] {CLONE_URL} is not an address with {{repo}}"
        ));
    }
    Ok(url)
}

impl Count {
    fn of(&self, set: &Set) -> u64 {
        let set = set.get(self.name).and_then(Value::as_u64);
        set.unwrap_or(self.default)
    }
}

/// Each size of a bundle has a range of its own, and together they are one.
fn sizes(set: &Set) -> Result<(), String> {
    if BUNDLE_LEAST.of(set) > BUNDLE_MOST.of(set) {
        let (least, most) = (BUNDLE_LEAST.name, BUNDLE_MOST.name);
        return Err(format!("{least} is more than {most}"));
    }
    Ok(())
}

/// The table `[unit]` of the host file. It is empty where there is none.
pub fn host_table(env: &Env, unit: &str) -> Result<BTreeMap<String, Value>, String> {
    let Some(path) = host_path(env) else {
        return Ok(Set::new());
    };
    match read_host(&path)? {
        Some(text) => parse_table(&text, &path, unit),
        None => Ok(Set::new()),
    }
}

fn host_path(env: &Env) -> Option<PathBuf> {
    settings::host_file_from(|key| env.get(OsStr::new(key)).cloned()).ok()
}

fn read_host(path: &Path) -> Result<Option<String>, String> {
    match read_file(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(config_issue(ConfigError::Read {
            path: path.to_owned(),
            source,
        })),
    }
}

fn parse_table(text: &str, path: &Path, unit: &str) -> Result<Set, String> {
    settings::parse_at(text, path, unit).map_err(config_issue)
}

fn config_issue(error: ConfigError) -> String {
    // Only the first line: the rest of a parse error quotes the file.
    error
        .to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The whole file: a part of it could read as a good table that lacks settings. Nothing at
/// the path may hold a turn up: a FIFO without a writer would.
fn read_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Its refusals name a key that it knows and never a value.
fn of(table: &BTreeMap<String, Value>) -> Result<Set, String> {
    let mut set = Set::new();
    for (key, value) in table {
        if key == MERGE_MAIN.name {
            if !value.is_boolean() {
                return Err(format!("{key} is not true or false"));
            }
            set.insert(key.clone(), value.clone());
            continue;
        }
        if key == CLONE_URL {
            if !names_repo(value) {
                return Err(format!("{key} is not an address with {{repo}}"));
            }
            set.insert(key.clone(), value.clone());
            continue;
        }
        if key == AUTHOR_CARGO {
            if !by_repo(value) {
                return Err(format!(
                    "{key} is not a table with true or false for each repository"
                ));
            }
            set.insert(key.clone(), value.clone());
            continue;
        }
        if key == RECORD_REPOS {
            if !names_repos(value) {
                return Err(format!("{key} is not a list of names of repositories"));
            }
            set.insert(key.clone(), value.clone());
            continue;
        }
        if let Some(Count { least, most, .. }) = COUNTS.iter().find(|c| c.name == key) {
            if !value
                .as_u64()
                .is_some_and(|n| (*least..=*most).contains(&n))
            {
                return Err(format!("{key} is not a number from {least} to {most}"));
            }
            set.insert(key.clone(), value.clone());
            continue;
        }
        let wait = ALL
            .iter()
            .find(|w| w.name == key)
            .ok_or("it has a key that is not known")?;
        let seconds = value
            .as_str()
            .and_then(settings::parse_duration)
            .ok_or_else(|| format!("{key} is not a duration such as 30s or 2m"))?
            .as_secs();
        if !(wait.least..=wait.most).contains(&seconds) {
            let (least, most) = (wait.least, wait.most);
            return Err(format!("{key} is not from {least}s to {most}s"));
        }
        set.insert(key.clone(), seconds.into());
    }
    sizes(&set)?;
    Ok(set)
}

/// The last good table. Its lock is taken before the host file is read, so an older value
/// never replaces a newer one.
struct Kept {
    dir: PathBuf,
    _lock: std::fs::File,
}

impl Kept {
    fn open(dir: PathBuf) -> io::Result<Self> {
        let lock = crate::turn::open_lock(&dir.join(LOCK)).map_err(io::Error::other)?;
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }
    fn last(&self) -> Option<Set> {
        let mut set: Set = serde_json::from_str(&read_file(&self.dir.join(KEPT)).ok()?).ok()?;
        set.retain(|key, _| !GONE.contains(&key.as_str()));
        let fits = |(key, value): (&String, &Value)| match value.as_u64() {
            Some(n) => {
                let waits = ALL.iter().map(|w| (w.name, w.least..=w.most));
                let counts = COUNTS.iter().map(|c| (c.name, c.least..=c.most));
                waits
                    .chain(counts)
                    .any(|(name, range)| name == key && range.contains(&n))
            }
            None => {
                key == MERGE_MAIN.name && value.is_boolean()
                    || key == CLONE_URL && names_repo(value)
                    || key == RECORD_REPOS && names_repos(value)
                    || key == AUTHOR_CARGO && by_repo(value)
            }
        };
        (set.iter().all(fits) && sizes(&set).is_ok()).then_some(set)
    }
    fn keep(&self, set: &Set) -> io::Result<()> {
        // No kept file reads as the defaults.
        if self.last().unwrap_or_default() == *set {
            return Ok(());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        tmp.write_all(&serde_json::to_vec(set)?)?;
        tmp.persist(self.dir.join(KEPT))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_table_holds_at_the_next_read_and_a_bad_one_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let grace = |l: &Limits| l.get(&RUN_GRACE).as_secs();
        // No file and no `[roles]` are the defaults.
        assert_eq!(grace(&Limits::read(&env)), 15);
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(grace(&Limits::read(&env)), 15);
        std::fs::write(
            &file,
            "[roles]\nrun_grace = \"2m\"\nformat_answer = \"7s\"\n",
        )
        .unwrap();
        assert_eq!(Limits::read(&env).get(&FORMAT_ANSWER).as_secs(), 7);
        let shown = "[roles] run_grace is 120s";
        assert_eq!(Limits::read(&env).shown(&RUN_GRACE), shown);
        for bad in [
            "run_grace = \"s3cret\"",
            "run_grace = 30",
            "run_grace = \"10s\"",
            "run_grace = \"1h\"",
            "run_grace = \"30s\"\ns3cret = \"1s\"",
            "run_grace = [\"s3cret",
        ] {
            std::fs::write(&file, format!("[roles]\n{bad}\n")).unwrap();
            // Each read is a new turn's: the kept file alone carries the value over.
            let text = Limits::read(&env).shown(&RUN_GRACE);
            let refused = format!("{shown}, the last good value; the host file is refused: ");
            assert!(text.starts_with(&refused), "{text}");
            assert!(!text.contains('\n') && !text.contains("s3cret"), "{text}");
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            Limits::read(&env).shown(&RUN_GRACE),
            "[roles] run_grace is 15s"
        );
        std::fs::write(&file, "roles = 1\n").unwrap();
        assert_eq!(grace(&Limits::read(&env)), 15);

        // The switch is on unless the file says no, and a bad value keeps the last answer.
        let off = || Limits::read(&env).off(&MERGE_MAIN);
        assert_eq!(off(), None);
        std::fs::write(&file, "[roles]\nmerge_main = false\n").unwrap();
        assert_eq!(off().unwrap(), "[roles] merge_main is false");
        std::fs::write(&file, "[roles]\nmerge_main = \"s3cret\"\n").unwrap();
        let why = off().unwrap();
        assert!(why.starts_with("[roles] merge_main is false, the last good value; "));
        assert!(why.ends_with("merge_main is not true or false"), "{why}");
        std::fs::write(&file, "[roles]\nmerge_main = true\n").unwrap();
        assert_eq!(off(), None);
    }

    #[test]
    fn a_table_behind_a_long_comment_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let long = format!("# {}\n[roles]\n", "x".repeat(1 << 20));
        std::fs::write(&file, format!("{long}run_grace = \"2m\"\n")).unwrap();
        assert_eq!(Limits::read(&env).get(&RUN_GRACE).as_secs(), 120);
        std::fs::write(&file, format!("{long}run_grace = 1\n")).unwrap();
        let text = Limits::read(&env).shown(&RUN_GRACE);
        assert!(text.starts_with("[roles] run_grace is 120s, the last good value"));
    }

    #[test]
    fn the_forge_s_address_has_a_place_for_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let now = |text: &str| {
            std::fs::write(&file, text).unwrap();
            Limits::read(&env).clone_url("demo")
        };
        let unset = "clone_url is not set in [roles] or [tree]";
        assert_eq!(now("").unwrap_err(), unset);
        let fixed = "[roles]\nclone_url = \"https://s3cret.invalid/other\"\n";
        assert!(
            now(fixed)
                .unwrap_err()
                .contains("clone_url is not an address with {repo}")
        );
        let tree = "[tree]\nclone_url = \"https://s3cret.invalid/{repo}\"\n";
        assert_eq!(now(tree).unwrap(), "https://s3cret.invalid/demo");
        assert_eq!(
            now(&format!("{tree}{fixed}")).unwrap(),
            "https://s3cret.invalid/demo"
        );
        let good = "[roles]\nclone_url = \"https://forge.invalid/{repo}.git\"\n";
        assert_eq!(
            now(&format!("{tree}{good}")).unwrap(),
            "https://forge.invalid/demo.git"
        );
        assert_eq!(now(fixed).unwrap(), "https://forge.invalid/demo.git");
    }

    #[test]
    fn an_invalid_tree_address_does_not_keep_an_old_record_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        std::fs::write(
            &file,
            "[tree]\nclone_url = 'https://forge.invalid/{repo}'\n[roles]\nrecord_repos = ['private']\n",
        )
        .unwrap();
        assert_eq!(Limits::read(&env).record_repos().next(), Some("private"));

        std::fs::write(
            &file,
            "[tree]\nclone_url = 'https://forge.invalid/fixed'\n[roles]\nrecord_repos = []\n",
        )
        .unwrap();
        let limits = Limits::read(&env);
        assert_eq!(limits.record_repos().next(), None);
        assert_eq!(
            limits.clone_url("demo").unwrap_err(),
            "[tree] clone_url is not an address with {repo}"
        );
    }

    #[test]
    fn the_repositories_to_read_are_none_or_a_list_of_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let now = |table: &str| {
            std::fs::write(&file, format!("[roles]\n{table}\n")).unwrap();
            let limits = Limits::read(&env);
            limits.record_repos().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(now(""), "");
        assert_eq!(now("record_repos = [\"demo\", \"rules\"]"), "demo rules");
        // The last good list stays in force.
        for bad in [
            "\"demo\"",
            "[1]",
            "[\"../demo\"]",
            "[\"demo\", \"\"]",
            "true",
        ] {
            assert_eq!(now(&format!("record_repos = {bad}")), "demo rules", "{bad}");
        }
        assert_eq!(now("record_repos = []"), "");
    }

    #[test]
    fn an_author_compiles_in_its_turn_unless_its_repository_is_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let now = |table: &str| {
            std::fs::write(&file, format!("[roles]\n{table}\n")).unwrap();
            let limits = Limits::read(&env);
            (limits.author_cargo("demo"), limits.author_cargo("other"))
        };
        assert_eq!(now(""), (true, true));
        assert_eq!(now("author_cargo = { demo = false }"), (false, true));
        assert!(
            Limits::read(&env)
                .summary()
                .contains("author_cargo=off:demo")
        );
        // The last good table stays in force.
        for bad in [
            "false",
            "{ demo = \"no\" }",
            "{ \"../demo\" = false }",
            "[\"demo\"]",
        ] {
            assert_eq!(
                now(&format!("author_cargo = {bad}")),
                (false, true),
                "{bad}"
            );
        }
        assert_eq!(
            now("author_cargo = { demo = true, other = false }"),
            (true, false)
        );
        assert_eq!(now(""), (true, true));
    }

    #[test]
    fn a_kept_file_with_the_counts_that_are_gone_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let good = "[roles]\nmerge_main = false\nbundle_least = 3\nbundle_most = 6\n";
        std::fs::write(&file, good).unwrap();
        Limits::read(&env);
        // As the version before kept it, whose host file still has the two.
        let kept = crate::turn::state_dir(&env).unwrap().join(KEPT);
        let text = std::fs::read_to_string(&kept).unwrap();
        let mut set: Set = serde_json::from_str(&text).unwrap();
        for (key, n) in GONE.into_iter().zip([2, 20]) {
            set.insert(key.into(), n.into());
        }
        std::fs::write(&kept, serde_json::to_vec(&set).unwrap()).unwrap();
        std::fs::write(&file, format!("{good}bundle_passes = 2\n")).unwrap();
        let limits = Limits::read(&env);
        let off = limits.off(&MERGE_MAIN).unwrap();
        assert!(off.starts_with("[roles] merge_main is false, the last good value"));
        assert!(
            limits
                .counts()
                .contains("bundle_least is 3, bundle_most is 6")
        );
    }

    #[test]
    fn a_bad_count_keeps_the_last_good_ones() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let now = |table: &str| {
            std::fs::write(&file, format!("[roles]\n{table}\n")).unwrap();
            Limits::read(&env).counts()
        };
        let text = |least, most| format!("[roles] bundle_least is {least}, bundle_most is {most}");
        assert_eq!(now(""), text(4, 8));
        assert_eq!(now("bundle_least = 9\nbundle_most = 9"), text(9, 9));
        let good = text(3, 6);
        assert_eq!(now("bundle_least = 3\nbundle_most = 6"), good);
        for (bad, why) in [
            // The coordinator acts on these two, by the rules (hgl-ai#4555).
            ("bundle_passes = 1", "it has a key that is not known"),
            ("bundle_new_issues = 10", "it has a key that is not known"),
            (
                "bundle_least = \"s3cret\"",
                "bundle_least is not a number from 2 to 50",
            ),
            (
                "bundle_least = -1",
                "bundle_least is not a number from 2 to 50",
            ),
            (
                "bundle_least = 1",
                "bundle_least is not a number from 2 to 50",
            ),
            (
                "bundle_most = 51",
                "bundle_most is not a number from 2 to 50",
            ),
            (
                "bundle_most = 6.5",
                "bundle_most is not a number from 2 to 50",
            ),
            // Against the default of the other one.
            ("bundle_most = 3", "bundle_least is more than bundle_most"),
            ("bundle_least = 9", "bundle_least is more than bundle_most"),
        ] {
            let refused = format!("{good}, the last good value; the host file is refused: {why}");
            assert_eq!(now(bad), refused, "{bad}");
        }
        assert_eq!(now("bundle_least = 5"), text(5, 8));
        for (set, bytes) in [
            ("", 65536),
            ("comment_bytes = 2048", 2048),
            ("comment_bytes = 1023", 2048),
        ] {
            now(set);
            assert_eq!(Limits::read(&env).count(&COMMENT_BYTES), bytes, "{set}");
        }
        for (count, default, good, bad) in [
            (&SINCE_BYTES, 32768, 2048, 1023),
            (&RUN_POLL_MS, 50, 100, 9),
            (&GIT_BUSY_TRIES, 200, 5, 0),
            (&DIAGNOSTIC_BYTES, 300, 1000, 4096),
            (&TURN_GIB, 16, 96, 1),
            (&RECORD_BYTES, 24576, 2048, 1023),
            (&SKILL_BYTES, 4096, 0, 65537),
            (&ASK_WORDS, 150, 80, 9),
        ] {
            let name = count.name;
            for (set, held) in [
                (String::new(), default),
                (format!("{name} = {good}"), good),
                (format!("{name} = {bad}"), good),
            ] {
                now(&set);
                assert_eq!(Limits::read(&env).count(count), held, "{set}");
            }
        }
        now("ask_words = 2001");
        assert_eq!(Limits::read(&env).count(&ASK_WORDS), 80);
    }
}

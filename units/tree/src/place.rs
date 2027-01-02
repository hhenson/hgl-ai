//! Each command holds the stable place lock from inspection through publication.
//! Each tree's claim survives the command and is cleared only by a matching free.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::ErrorKind;

const PUSHED_HEAD: &str = "pushed-head.json";
/// The [`Place::suffix`] of a reader's own tree. No key has it.
pub(crate) const READ: &str = "read";

/// Whether the tree in `dir` keeps the proof that `head` was on the forge.
pub fn kept_head(dir: &Path, head: &str) -> bool {
    read_regular(&dir.join(PUSHED_HEAD))
        .ok()
        .and_then(|text| serde_json::from_str::<String>(&text).ok())
        .is_some_and(|kept| kept == head)
}

pub(crate) fn invalid(reason: &str) -> TreeError {
    TreeError::Invalid(reason.into())
}
pub(crate) fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T> {
    serde_json::from_value(v.clone()).map_err(|_| invalid("invalid tree request or record"))
}
fn pattern(s: &str, re: &str) -> bool {
    regex::Regex::new(re).unwrap().is_match(s)
}
pub(crate) fn number(s: &str) -> Result<u64> {
    if !pattern(s, "^[1-9][0-9]{0,18}$") {
        return Err(invalid("bad issue number"));
    }
    s.parse().map_err(|_| invalid("bad issue number"))
}
pub(crate) fn build_id(s: &str) -> bool {
    pattern(s, "^[0-9]{8}-[0-9]{6}-[0-9a-f]{6}$")
}
pub(crate) fn turn_id(s: &str) -> bool {
    pattern(s, "^[0-9]{8}T[0-9]{6}Z-[a-zA-Z0-9_-]{1,143}$")
}
pub(crate) fn worker_role(role: &str) -> bool {
    matches!(role, "impl" | "review" | "debug" | "test" | "pin")
        || role.strip_prefix("review-").is_some_and(|stage| {
            (1..=31).contains(&stage.len())
                && stage.as_bytes()[0].is_ascii_lowercase()
                && stage
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum User {
    Turn { seat: Actor, turn: String },
    Build { build: String },
    Run { run: String },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Actor {
    Worker {
        role: String,
        repo: String,
        issue: u64,
    },
    Topic {
        name: String,
        repo: String,
        issue: u64,
    },
    Control {
        name: String,
    },
}

impl Actor {
    /// Human-readable seat name (`seat-parts.v1`).
    pub fn written(&self) -> String {
        match self {
            Self::Worker { role, repo, issue } => format!("{role}-{repo}#{issue}"),
            Self::Topic { name, repo, issue } => format!("{name}-{repo}#{issue}"),
            Self::Control { name } => name.clone(),
        }
    }

    /// Reversible dot-separated seat key (`seat-parts.v1`).
    pub fn key(&self) -> Option<String> {
        match self {
            Self::Worker { role, repo, issue } => {
                let repo = hgl_ai_kit::key_token(repo).ok()?;
                Some(format!("worker.{role}.{repo}.{issue}"))
            }
            Self::Topic { name, repo, issue } => {
                let name = hgl_ai_kit::key_token(name).ok()?;
                let repo = hgl_ai_kit::key_token(repo).ok()?;
                Some(format!("topic.{name}.{repo}.{issue}"))
            }
            Self::Control { name } => {
                let name = hgl_ai_kit::key_token(name).ok()?;
                Some(format!("control.{name}"))
            }
        }
    }

    pub fn matches_seat(&self, seat: &str) -> bool {
        self.written() == seat || self.key().as_deref() == Some(seat)
    }
}
/// The way past a claim that no service will end (`release.rs`).
fn release(key: &str, at: &str) -> String {
    format!(
        "`hgl-ai tree override release {key} --at {at} --reason TEXT` on the host ends the claim"
    )
}

impl User {
    pub fn read(v: &Value) -> Result<Self> {
        let user: Self = parse(v)?;
        let valid = match &user {
            User::Build { build } => build_id(build),
            User::Run { run } => build_id(run),
            User::Turn { seat, turn } => {
                let right_seat = match seat {
                    Actor::Worker { role, repo, issue } => {
                        *issue > 0
                            && check_task_repo(repo).is_ok()
                            && worker_role(role)
                            && v["seat"].get("name").is_none()
                    }
                    Actor::Topic { name, repo, issue } => {
                        *issue > 0
                            && check_task_repo(repo).is_ok()
                            && valid_name(name, true)
                            && v["seat"].get("role").is_none()
                    }
                    Actor::Control { name } => {
                        valid_name(name, true)
                            && ["role", "repo", "issue"]
                                .iter()
                                .all(|k| v["seat"].get(k).is_none())
                    }
                };
                right_seat && turn_id(turn)
            }
        };
        let known = json!(user);
        if !valid
            || ["turn", "seat", "build", "run"]
                .iter()
                .any(|k| v.get(k).is_some() && known.get(k).is_none())
        {
            return Err(invalid("invalid tree user"));
        }
        Ok(user)
    }
    pub fn build(&self) -> bool {
        matches!(self, Self::Build { .. })
    }
    pub fn review(&self) -> bool {
        matches!(self, Self::Turn{seat:Actor::Worker{role,..},..} if role=="review"||role.starts_with("review-"))
    }
    /// Whether both are turns of one seat: its role or name, and the task that it is of.
    pub fn same_seat(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Turn { seat, .. }, Self::Turn { seat: its, .. }) if seat == its)
    }
    /// The end of the name of the tree that this turn reads in, where it has one of its own
    /// (hgl-ai#8146). None: no reader.
    fn reads_in(&self) -> Option<String> {
        match self {
            Self::Turn {
                seat: Actor::Worker { role, .. },
                ..
            } if self.review() => Some(role.clone()),
            // No role of a reviewer starts so.
            Self::Turn {
                seat: Actor::Topic { name, .. },
                ..
            } => Some(format!("topic-{name}")),
            _ => None,
        }
    }
    /// What `tree override release --at` names it by.
    pub fn id(&self) -> &str {
        match self {
            Self::Turn { turn, .. } => turn,
            Self::Build { build } => build,
            Self::Run { run } => run,
        }
    }
    pub fn named(&self) -> String {
        let kind = match self {
            Self::Turn { .. } => "turn",
            Self::Build { .. } => "build",
            Self::Run { .. } => "run",
        };
        format!("{kind} {}", self.id())
    }
    pub fn busy(&self, key: &str) -> TreeError {
        let release = release(key, self.id());
        let end = match self {
            Self::Turn { .. } => {
                format!(
                    "the end of the turn frees it, or the start of the bridge on its host. If the \
                     turn has ended and the claim stays, {release}"
                )
            }
            Self::Build { build } => {
                format!(
                    "`hgl-ai build override end {build} --reason TEXT` ends it. If the build has \
                     ended and the claim stays, {release}"
                )
            }
            Self::Run { run } => {
                format!(
                    "`hgl-ai test override end {run} --reason TEXT` ends it. If the run has ended \
                     and the claim stays, {release}"
                )
            }
        };
        let holder = json!(self);
        TreeError::InUse(format!("{holder} has {key}: {end}"), Box::new(holder))
    }
}

pub(crate) fn real_dir(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(TreeError::Escape(path.into())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(TreeError::io(path, e)),
    }
}
pub(crate) fn user_at(dir: &Path) -> Result<Option<User>> {
    if !real_dir(dir)? {
        return Ok(None);
    }
    let file = dir.join("user.json");
    // Whole: the start of a longer file is no claim.
    match read_record(&file) {
        Ok(s) => Ok(Some(User::read(
            &serde_json::from_str(&s).map_err(|_| invalid("invalid user record"))?,
        )?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(&file, e)),
    }
}
pub(crate) fn publish(path: &Path, v: &impl Serialize) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())
        .map_err(|e| TreeError::io(path, e))?;
    serde_json::to_writer(&mut tmp, v).map_err(|source| TreeError::Json {
        path: path.into(),
        source,
    })?;
    let bytes = tmp
        .as_file()
        .metadata()
        .map_err(|e| TreeError::io(path, e))?;
    if bytes.len() > RECORD_BYTES {
        // Nothing could read it back.
        return Err(invalid("a record of the place is too large"));
    }
    tmp.persist(path)
        .map_err(|e| TreeError::io(path, e.error))?;
    Ok(())
}

pub(crate) struct Place {
    pub root: PathBuf,
    pub dir: PathBuf,
    pub key: String,
    pub repo: String,
    pub task: Option<TaskKey>,
    pub suffix: Option<&'static str>,
    /// Where the host keeps what is saved of any place.
    pub salvage: PathBuf,
}
impl Place {
    pub fn parse(t: &Trees, key: &str) -> Result<Self> {
        let bits: Vec<_> = key.split('=').collect();
        let [host, repo, rest @ ..] = bits.as_slice() else {
            return Err(invalid("invalid key"));
        };
        if *host != t.host {
            return Err(invalid("tree belongs to another host"));
        }
        check_task_repo(repo)?;
        let (task, suffix, root, dir) = match rest {
            [] => {
                let root = t.layout.root().join(".main").join(repo);
                (None, None, root.clone(), root)
            }
            [issue] | [issue, _] => {
                let task = TaskKey {
                    repo: repo.to_string(),
                    issue: number(issue)?,
                };
                let suffix = match rest.get(1).copied() {
                    None => None,
                    Some("test") => Some("test"),
                    Some("debug") => Some("debug"),
                    Some("gate") => Some("gate"),
                    _ => return Err(invalid("invalid tree purpose")),
                };
                let primary = t.layout.task_dir(&Seat::default(), &task, false)?;
                let root = primary.parent().unwrap().to_owned();
                let dir = match suffix {
                    Some(s) => {
                        let mut name = root.file_name().unwrap().to_owned();
                        name.push(format!("-{s}"));
                        root.join(name)
                    }
                    None => primary,
                };
                (Some(task), suffix, root, dir)
            }
            _ => return Err(invalid("invalid key")),
        };
        Ok(Self {
            root,
            dir,
            key: key.into(),
            repo: repo.to_string(),
            task,
            suffix,
            salvage: t.layout.salvage_dir(),
        })
    }
    pub fn primary(&self, t: &Trees) -> Result<Self> {
        Self::parse(t, self.key.rsplit_once('=').unwrap().0)
    }
    /// Whether Git can make the tree again at any time, so that nothing in it is saved: the
    /// builder's gate tree, and a reader's own.
    pub fn scratch(&self) -> bool {
        matches!(self.suffix, Some("gate" | READ))
    }
    fn reading(&self, name: &str) -> Self {
        Self {
            root: self.root.clone(),
            dir: self.root.join(name),
            key: self.key.clone(),
            repo: self.repo.clone(),
            task: self.task.clone(),
            suffix: Some(READ),
            salvage: self.salvage.clone(),
        }
    }
    fn reading_prefix(&self) -> String {
        let name = self.root.file_name().unwrap().to_string_lossy();
        format!("{name}-{READ}-")
    }
    /// The tree of this task's place that `user` alone reads in, whether or not it stands. It
    /// has the key of the task's tree, by which its reader asks for it: only `dir` differs.
    pub fn reader(&self, user: &User) -> Option<Self> {
        if self.task.is_none() || self.suffix.is_some() {
            return None;
        }
        let name = format!("{}{}", self.reading_prefix(), user.reads_in()?);
        Some(self.reading(&name))
    }
    /// The tree whose claim answers the reader `user`, for `make` and `free` alike: this one,
    /// or the reader's `own`. First the one that it has, then the one that another turn of its
    /// seat has, then `own` where anybody else has it or its claim cannot be read. None: no
    /// claim stands in its way.
    pub fn claim_for<'a>(&'a self, own: &'a Self, user: &User) -> Option<&'a Self> {
        let first = self.owner();
        match own.owner() {
            Ok(Some(owner)) if owner == *user => Some(own),
            _ if matches!(&first, Ok(Some(owner)) if owner.same_seat(user)) => Some(self),
            Ok(None) => None,
            _ => Some(own),
        }
    }
    /// The readers' trees that stand in the place, in the order of their names.
    pub fn readers(&self) -> Result<Vec<Self>> {
        let names = self.reader_names(&self.root)?;
        Ok(names.iter().map(|name| self.reading(name)).collect())
    }
    /// The names of the readers' trees in `root`, which is the place or what was retired.
    pub fn reader_names(&self, root: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        if self.task.is_none() || self.suffix.is_some() || !real_dir(root)? {
            return Ok(names);
        }
        let prefix = self.reading_prefix();
        // Whole or an error: a removal trusts that no reader is missing.
        let list = || -> std::io::Result<Vec<_>> { std::fs::read_dir(root)?.collect() };
        for entry in list().map_err(|e| TreeError::io(root, e))? {
            let kind = entry.file_type();
            let kind = kind.map_err(|e| TreeError::io(&entry.path(), e))?;
            let name = entry.file_name().into_string().ok();
            names.extend(name.filter(|name| kind.is_dir() && name.starts_with(&prefix)));
        }
        names.sort();
        Ok(names)
    }
    /// The tree that the claim named `at` is on: this one, or a reader's. Where no tree has
    /// it, the reader's whose release is on record, so that a retry is told of it.
    pub fn claimed(self, at: &str) -> Result<Self> {
        let here = |p: &Self| match p.owner() {
            Ok(user) => user.is_some_and(|user| user.id() == at),
            Err(_) => at == crate::release::UNREADABLE,
        };
        if here(&self) {
            return Ok(self);
        }
        if let Some(own) = self.readers()?.into_iter().find(here) {
            return Ok(own);
        }
        let released = self.released_reader(at);
        let released = released.filter(|name| name.starts_with(&self.reading_prefix()));
        Ok(match released {
            Some(name) => self.reading(&name),
            None => self,
        })
    }
    /// The trees with a key of their own that the place can hold, whatever stands there.
    pub fn every(&self, t: &Trees) -> Result<Vec<Self>> {
        let mut found = Vec::new();
        for tail in ["", "=test", "=debug", "=gate"] {
            if self.task.is_none() && !tail.is_empty() {
                break;
            }
            found.push(Self::parse(t, &format!("{}{tail}", self.key))?);
        }
        Ok(found)
    }
    pub fn trees(&self, t: &Trees) -> Result<Vec<Self>> {
        let mut found = Vec::new();
        for tree in self.every(t)? {
            if real_dir(&tree.dir)? {
                found.push(tree)
            }
        }
        Ok(found)
    }
    /// Task creation commits with task.json. Main has no task record.
    /// A bad record is never treated as a missing one.
    pub fn recorded(&self) -> Result<bool> {
        let record = self.dir.join(if self.task.is_some() {
            TASK_FILE
        } else {
            "src/.git"
        });
        match record.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(TreeError::io(&record, e)),
        }
    }

    /// A missing task record can also leave a previous free's proof behind.
    /// Any nonempty src still needs Git inspection.
    pub fn partial_has_source(&self) -> Result<bool> {
        let mut own = vec![
            ("tmp", true),
            ("build", true),
            ("src", true),
            (PUSHED_HEAD, false),
        ];
        if self.task.is_none() {
            // Its directory is the place, which has the records of releases.
            own.push((crate::release::RELEASED, true));
        }
        clean::only_bridge_entries(&self.dir, &own)
            .map_err(|why| TreeError::Invalid(format!("{}: partial tree holds {why}", self.key)))?;
        let src = self.dir.join("src");
        Ok(real_dir(&src)?
            && std::fs::read_dir(&src)
                .map_err(|e| TreeError::io(&src, e))?
                .next()
                .is_some())
    }

    pub fn kept_head(&self, head: &str) -> bool {
        kept_head(&self.dir, head)
    }

    /// Update the proof before releasing the claim, under the place lock.
    /// Inspection and storage failures must never strand the user.
    pub fn remember_head(&self, trees: &Trees) {
        if let Some(task) = &self.task
            && !self.scratch()
            && let Err(error) = self.record_pushed_head(trees, task)
        {
            if let TreeError::BranchBlocked(reason) = &error {
                tracing::warn!(key = %self.key, reason = %crate::refresh_label(reason), "free without a pushed head proof");
            }
            let _ = std::fs::remove_file(self.dir.join(PUSHED_HEAD));
        }
    }

    fn record_pushed_head(&self, trees: &Trees, task: &TaskKey) -> Result<()> {
        let _guard = trees.lock_clone(&self.repo)?;
        let file = self.file(task)?;
        let head = trees.clean_head(&self.dir, &self.repo)?;
        let src = self.dir.join("src");
        if self.kept_head(&head) && trees.local_tip(&src, &file)?.is_none_or(|tip| tip == head) {
            return Ok(());
        }
        let (_, tips) = trees.pushed_heads(&src, &self.repo, "")?;
        if !trees.proved(&self.dir, &file, &head, &tips)? {
            return Err(crate::checkout::unpushed());
        }
        self.keep_head(&head)
    }

    /// Record a head that the caller proved on the forge. It covers that exact
    /// commit alone, never an edit, a later commit or another local tip.
    pub fn keep_head(&self, head: &str) -> Result<()> {
        clean::write_fresh(&self.dir, PUSHED_HEAD, &head)
    }

    /// The tree's user. One whose record cannot be read may still work there, so nothing
    /// takes the tree, the operator's removal included.
    pub fn owner(&self) -> Result<Option<User>> {
        // Nobody works in a file. A link can lead to where somebody does.
        if matches!(self.dir.symlink_metadata(), Ok(m) if m.is_file()) {
            return Ok(None);
        }
        user_at(&self.dir).map_err(|e| {
            let key = &self.key;
            let why = format!(
                "who uses {key} cannot be read ({e}). If neither its bridge, its builder nor its \
                 tester runs anything in the tree, {}",
                release(key, "unreadable")
            );
            TreeError::Refused("user-unknown", why)
        })
    }

    /// Whether the `expected` user has the tree. An error if another one has. Requires the
    /// place lock: what a release that stopped left is settled first.
    pub fn check_user(&self, expected: Option<&User>) -> Result<bool> {
        self.settle_releases()?;
        self.held_by(expected)
    }

    /// [`Place::check_user`] for a request that can still be refused: the same errors, and
    /// what a release that stopped left stays as it is.
    pub fn look_user(&self, expected: Option<&User>) -> Result<bool> {
        self.stopped_releases()?;
        self.held_by(expected)
    }

    fn held_by(&self, expected: Option<&User>) -> Result<bool> {
        if let Some(owner) = self.owner()? {
            if Some(&owner) != expected {
                return Err(owner.busy(&self.key));
            }
            return Ok(true);
        }
        Ok(false)
    }
    pub fn file(&self, task: &TaskKey) -> Result<TaskFile> {
        let file = read_task(&self.dir)?;
        if !file.seat.absent() || file.task() != *task {
            return Err(invalid("task.json names another tree"));
        }
        Ok(file)
    }
    pub fn retired(&self) -> PathBuf {
        self.root.with_file_name(format!(
            ".retired-{}",
            self.root.file_name().unwrap().to_string_lossy()
        ))
    }
    pub fn mark(&self) -> PathBuf {
        self.root.with_file_name(format!(
            ".removed-{}",
            self.root.file_name().unwrap().to_string_lossy()
        ))
    }
    /// The record that keeps the receipt of the last removal for one that asks again. A
    /// task's mark has it. Main can be made again at once, so its record stands apart from the
    /// journal and refuses nothing.
    pub fn receipt_path(&self) -> PathBuf {
        if self.task.is_some() {
            return self.mark();
        }
        self.root.with_file_name(format!(
            ".gone-{}",
            self.root.file_name().unwrap().to_string_lossy()
        ))
    }
    /// Main's journal is only binding while the retired directory exists.
    /// A stop before rename or after cleanup leaves a stale journal.
    pub fn removed(&self) -> Result<bool> {
        if real_dir(&self.retired())? {
            return Ok(true);
        }
        let marker = self.mark();
        if self.task.is_none() {
            match std::fs::remove_file(&marker) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(TreeError::io(&marker, e)),
            }
            return Ok(false);
        }
        match marker.symlink_metadata() {
            Ok(_) => Ok(!self.opened()?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(TreeError::io(&marker, e)),
        }
    }
}

impl Trees {
    pub(crate) fn inspect_lock(&self, dir: &Path) -> Result<BTreeMap<String, lock::FileLock>> {
        let mut held = BTreeMap::new();
        if !lock::FileLock::guard_turn(self.layout.root(), dir, &mut held)
            .map_err(|e| TreeError::io(dir, e))?
        {
            return Err(TreeError::Refused(
                "in-use",
                "another command holds the place lock".into(),
            ));
        }
        Ok(held)
    }

    pub(crate) fn places(&self) -> Result<Vec<Place>> {
        let mut places = Vec::new();
        for sub in [".tasks", ".main"] {
            let parent = self.layout.root().join(sub);
            if !real_dir(&parent)? {
                continue;
            }
            for entry in read_dir(&parent)? {
                let name = entry.file_name();
                let Some(name) = name.to_str().filter(|n| !n.starts_with('.')) else {
                    continue;
                };
                let key = match layout::parse_task_dir_name(name) {
                    Some((task, false)) if sub == ".tasks" => task.to_string(),
                    _ => name.to_owned(),
                };
                // What tree did not make is no place. It hides no other one.
                match Place::parse(self, &format!("{}={}", self.host, key.replace('#', "="))) {
                    Ok(place) if place.root == entry.path() && place.suffix.is_none() => {
                        places.push(place)
                    }
                    // A place that cannot be looked at is not left out of the list.
                    Err(e @ TreeError::Io { .. }) => return Err(e),
                    _ => tracing::warn!(path = %entry.path().display(), "no place of a task"),
                }
            }
        }
        Ok(places)
    }
}

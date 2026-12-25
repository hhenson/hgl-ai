//! The local v2 tree commands, plus admission and release.
use crate::{
    place::{Place, User},
    release::Ask,
    *,
};
use hgl_ai_kit::{
    command::{Command, Ctx, Done, Usage, WithValue},
    settings,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

pub struct Tree;

const LIST_USAGE: &str = "usage: tree list [--local] [--stale] [--repo REPO] [--seat SEAT] \
                          [--kind task|review|test|debug|gate|main] --json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    Task,
    Review,
    Test,
    Debug,
    Gate,
    Main,
}

impl ListKind {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "task" => Some(Self::Task),
            "review" => Some(Self::Review),
            "test" => Some(Self::Test),
            "debug" => Some(Self::Debug),
            "gate" => Some(Self::Gate),
            "main" => Some(Self::Main),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListFilter<'a> {
    pub repo: Option<&'a str>,
    pub seat: Option<&'a str>,
    pub kind: Option<ListKind>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ListAsk<'a> {
    pub stale: bool,
    pub filter: ListFilter<'a>,
}

fn list_usage(detail: impl std::fmt::Display) -> Usage {
    Usage(format!("{detail}; {LIST_USAGE}"))
}

fn next_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    iter: &mut std::slice::Iter<'_, &'a str>,
) -> std::result::Result<&'a str, Usage> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(list_usage(format!("{flag} needs a value")));
        }
        return Ok(value);
    }
    match iter.next().copied() {
        Some(value) if !value.is_empty() && !value.starts_with('-') => Ok(value),
        _ => Err(list_usage(format!("{flag} needs a value"))),
    }
}

fn valid_written_seat(s: &str) -> bool {
    let Some((left, issue)) = s.rsplit_once('#') else {
        return false;
    };
    if place::number(issue).is_err() {
        return false;
    }
    left.match_indices('-').any(|(i, _)| {
        let head = &left[..i];
        let repo = &left[i + 1..];
        (place::worker_role(head) || valid_name(head, true)) && check_task_repo(repo).is_ok()
    })
}

fn valid_seat_key(seat: &str) -> bool {
    match hgl_ai_kit::Seat::from_key(seat) {
        Ok(hgl_ai_kit::Seat::Worker { repo, .. } | hgl_ai_kit::Seat::Topic { repo, .. }) => {
            check_task_repo(&repo).is_ok()
        }
        Ok(hgl_ai_kit::Seat::Control { .. }) => true,
        Err(_) => false,
    }
}

fn valid_seat_filter(seat: &str) -> bool {
    !seat.starts_with('-')
        && (valid_name(seat, true) || valid_seat_key(seat) || valid_written_seat(seat))
}

impl<'a> ListAsk<'a> {
    /// Parse the words after `tree list`.
    pub fn read(args: &[&'a str]) -> std::result::Result<Self, Usage> {
        let mut ask = Self::default();
        let mut local = false;
        let mut iter = args.iter();
        while let Some(&arg) = iter.next() {
            if !arg.starts_with('-') {
                return Err(list_usage(format!("unexpected argument {arg:?}")));
            }
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            match flag {
                "--local" => {
                    if inline.is_some() {
                        return Err(list_usage("--local takes no value"));
                    }
                    if local {
                        return Err(list_usage("duplicate --local"));
                    }
                    local = true;
                }
                "--stale" => {
                    if inline.is_some() {
                        return Err(list_usage("--stale takes no value"));
                    }
                    if ask.stale {
                        return Err(list_usage("duplicate --stale"));
                    }
                    ask.stale = true;
                }
                "--repo" => {
                    if ask.filter.repo.is_some() {
                        return Err(list_usage("duplicate --repo"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    if check_task_repo(value).is_err() {
                        return Err(list_usage(format!("invalid --repo {value:?}")));
                    }
                    ask.filter.repo = Some(value);
                }
                "--seat" => {
                    if ask.filter.seat.is_some() {
                        return Err(list_usage("duplicate --seat"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    if !valid_seat_filter(value) {
                        return Err(list_usage(format!("invalid --seat {value:?}")));
                    }
                    ask.filter.seat = Some(value);
                }
                "--kind" => {
                    if ask.filter.kind.is_some() {
                        return Err(list_usage("duplicate --kind"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    let Some(kind) = ListKind::parse(value) else {
                        return Err(list_usage(format!("invalid --kind {value:?}")));
                    };
                    ask.filter.kind = Some(kind);
                }
                _ => return Err(list_usage(format!("unknown option {flag:?}"))),
            }
        }
        Ok(ask)
    }
}

#[derive(Deserialize)]
struct Settings {
    host: String,
    work_root: String,
    #[serde(flatten)]
    remote: Remote,
    stale_after: Option<String>,
}

impl Command for Tree {
    fn unit(&self) -> &str {
        "tree"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn words(&self, id: &str) -> Vec<String> {
        id.split('.').skip(1).take(2).map(str::to_owned).collect()
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        self.run_with_clock(ctx, chrono::Utc::now)
    }
}

impl Tree {
    fn run_with_clock(
        &self,
        ctx: &Ctx,
        clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Done> {
        let words: Vec<_> = ctx.args.iter().map(String::as_str).collect();
        let usage = || {
            Usage(
                "usage: tree make|copy|free|remove|reopen|set-branch [arguments] --json, \
                 tree list [--local] [--stale] [--repo REPO] [--seat SEAT] \
                 [--kind task|review|test|debug|gate|main] --json, or \
                 tree override release KEY --at ID --reason TEXT --json"
                    .into(),
            )
        };
        let ["tree", cmd, args @ ..] = words.as_slice() else {
            return Err(usage().into());
        };
        let legacy_remove = |args: &[&str]| {
            matches!(
                args,
                [a, b, c] | [a, b, c, "--review"]
                    if ![a, b, c].iter().any(|w| w.starts_with("--"))
            )
        };
        let list_ask = match *cmd {
            "list" => Some(ListAsk::read(args)?),
            "free" | "make" | "copy" if args.is_empty() => None,
            "remove" if crate::retire::RemoveAsk::read(args).is_some() || legacy_remove(args) => {
                None
            }
            "set-branch" if args.len() == 2 => None,
            "reopen" if matches!(args, [_, "--reason", _]) => None,
            "override" if Ask::read(args).is_some() => None,
            _ => return Err(usage().into()),
        };
        let config: Settings = settings::load_from(&ctx.host_file()?, "tree")?;
        anyhow::ensure!(
            valid_name(&config.host, false) && config.remote.clone_url.contains("{repo}"),
            "invalid tree host or clone_url"
        );
        let trees = Trees::with(
            Layout::new(settings::expand(&config.work_root)?)?,
            &config.host,
            &config.remote,
            Git::default(),
        );
        let request = ctx.request.as_ref().unwrap_or(&Value::Null);
        let result = match (*cmd, args) {
            ("list", _) => {
                let ask = list_ask.expect("list arguments parsed");
                let after = settings::parse_duration(config.stale_after.as_deref().unwrap_or("3d"))
                    .ok_or_else(|| anyhow::anyhow!("invalid stale_after"))?;
                let stale = ask.stale.then_some(after);
                let filter = ask.filter;
                trees.rows_with_clock(clock, stale, filter, tree_sizes)
            }
            ("make" | "copy", _) => trees.take(request, *cmd == "copy"),
            ("free", _) => trees.free(request),
            ("set-branch", [key, branch]) => trees.change_branch(key, branch),
            ("reopen", [key, _, reason]) => trees.reopen(key, reason),
            ("override", args) => trees.release(&Ask::read(args).ok_or_else(usage)?),
            ("remove", args) => {
                if let Some(ask) = crate::retire::RemoveAsk::read(args) {
                    trees.remove_asked(&ask)
                } else if let [seat, repo, issue, ..] = args {
                    trees.legacy_remove(seat, repo, issue, args.len() == 4)
                } else {
                    return Err(usage().into());
                }
            }
            _ => return Err(usage().into()),
        };
        match result {
            Ok(value) => {
                let text = value.to_string();
                Ok(Done::new(value, text))
            }
            Err(e) => {
                let (e, way) = match e {
                    TreeError::Stalled(e, way) => (*e, Some(way)),
                    e => (e, None),
                };
                let code = match &e {
                    TreeError::Refused(c, _) => *c,
                    TreeError::InUse(..) => "in-use",
                    TreeError::Gone(..) => "gone",
                    TreeError::BranchBlocked(_) | TreeError::RefreshBlocked { .. } => "not-clean",
                    TreeError::Invalid(_) => "bad-request",
                    _ => "tree",
                };
                let mut message = single_line(&e.to_string(), 1024);
                if let Some(way) = way {
                    message = format!("{message}. {way}");
                }
                let mut value = match e {
                    TreeError::Gone(_, receipt) => *receipt,
                    TreeError::InUse(_, holder) if *cmd == "free" => json!({"holder": *holder}),
                    _ => json!({}),
                };
                value["code"] = code.into();
                value["error"] = message.as_str().into();
                Err(WithValue::new(anyhow::anyhow!("{message}"), value).into())
            }
        }
    }
}

impl Trees {
    pub(crate) fn legacy_remove(
        &self,
        seat: &str,
        repo: &str,
        issue: &str,
        review: bool,
    ) -> Result<Value> {
        let seat = Seat::new(seat)?;
        let task = TaskKey {
            repo: repo.into(),
            issue: place::number(issue)?,
        };
        let dir = self.layout.task_dir(&seat, &task, review)?;
        let _held = self.inspect_lock(&dir)?;
        let begun = || -> Result<bool> { Ok(place::real_dir(&dir)? && keep::legacy_saved(&dir)) };
        let again = begun()?;
        let mut out = if let Some(journal) = self.legacy_journal(&dir) {
            self.finish_legacy(&task, &dir, &journal)?
        } else {
            match self.remove(&seat, &task, review) {
                Ok(None) => self.gone_legacy(&seat, &task, review)?,
                Ok(Some(removed)) => json!(removed),
                Err(why) if !place::real_dir(&dir)? => return Err(why),
                // Its record in place says that nothing was removed yet. This command is the
                // operator's, so the tree goes to salvage whole.
                Err(why) if !begun()? => self.keep_legacy(&seat, &task, review, &why)?,
                // Its work is saved, and only the rest does not go.
                Err(why) if again || matches!(why, TreeError::Remove { .. }) => {
                    tracing::warn!("the rest of a removed tree stands aside: {why}");
                    self.leave_legacy(&seat, &task, review)?
                }
                Err(why) => {
                    let way = "Its work is saved. The same command again sets the rest aside";
                    return Err(TreeError::Stalled(Box::new(why), way.into()));
                }
            }
        };
        out["deregistered"] = false.into();
        Ok(out)
    }

    pub(crate) fn free(&self, request: &Value) -> Result<Value> {
        let key = request["key"]
            .as_str()
            .ok_or_else(|| TreeError::Invalid("missing key".into()))?;
        let place = Place::parse(self, key)?;
        let user = User::read(&request["user"])?;
        let _held = self.inspect_lock(&place.root)?;
        let freed = place.check_user(Some(&user))?;
        if freed {
            place.remember_head(self);
            let name = place.dir.join("user.json");
            std::fs::remove_file(&name).map_err(|e| TreeError::io(&name, e))?;
        }
        Ok(json!({"key":key,"freed":freed}))
    }

    fn change_branch(&self, key: &str, branch: &str) -> Result<Value> {
        let (dir, lock, place) = if key.contains('=') {
            let p = Place::parse(self, key)?;
            if p.suffix.is_some() || p.task.is_none() {
                return Err(TreeError::Invalid("expected a task tree".into()));
            }
            (p.dir.clone(), self.inspect_lock(&p.root)?, Some(p))
        } else {
            let row = self
                .list()?
                .into_iter()
                .find(|r| r.record.key() == key)
                .ok_or_else(|| TreeError::Invalid("no such local tree".into()))?;
            let held = self.inspect_lock(&row.dir)?;
            (row.dir, held, None)
        };
        let changed = self.change_branch_at(&dir, key, branch, place.as_ref());
        drop(lock);
        match &place {
            Some(p) => self.past(p, changed),
            None => changed,
        }
    }

    fn change_branch_at(
        &self,
        dir: &Path,
        key: &str,
        branch: &str,
        place: Option<&Place>,
    ) -> Result<Value> {
        if let Some(p) = place {
            p.check_user(None)?;
        }
        let mut file = read_task(dir)?;
        if self.record(dir, &file, 0).key() != key {
            return Err(TreeError::Invalid("task.json names another tree".into()));
        }
        self.clean_head(dir, &file.repo)?;
        self.set_branch(dir, &mut file, branch)?;
        Ok(json!({"key":key,"branch":branch}))
    }

    /// Rows and users are read under each place's lock. The trees are measured
    /// after its release, so no command waits for a walk (#3892).
    #[cfg(test)]
    pub(crate) fn rows_measured(
        &self,
        stale: Option<std::time::Duration>,
        measure: impl FnMut(&Path) -> (u64, Option<u64>),
    ) -> Result<Value> {
        let now = chrono::Utc::now;
        let filter = ListFilter::default();
        self.rows_with_clock(now, stale, filter, measure)
    }

    /// Rows and users are read under each place's lock. Filtered-out rows are
    /// dropped before measurement, `clock` is sampled once after row collection,
    /// and remaining trees are measured after the lock's release, so no command
    /// waits for a walk (#3892).
    pub(crate) fn rows_with_clock(
        &self,
        clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
        stale: Option<std::time::Duration>,
        filter: ListFilter<'_>,
        mut measure: impl FnMut(&Path) -> (u64, Option<u64>),
    ) -> Result<Value> {
        let mut found = Vec::new();
        let include_legacy = matches!(filter.kind, None | Some(ListKind::Task | ListKind::Review));
        if include_legacy {
            for t in self.unmeasured()? {
                if filter.repo.is_some_and(|r| t.record.task.repo != r) {
                    continue;
                }
                if filter.seat.is_some_and(|s| t.record.seat.as_str() != s) {
                    continue;
                }
                match filter.kind {
                    Some(ListKind::Task) if t.record.review => continue,
                    Some(ListKind::Review) if !t.record.review => continue,
                    _ => {}
                }
                let mut row = json!(t.record);
                row["key"] = t.record.key().into();
                row["kind"] = "task".into();
                found.push((t.dir, row));
            }
        }
        for p in self.places()? {
            if filter.repo.is_some_and(|r| p.repo != r) {
                continue;
            }
            match (filter.kind, p.task.is_some()) {
                (Some(ListKind::Main), true) => continue,
                (Some(kind), false) if kind != ListKind::Main => continue,
                _ => {}
            }
            let _held = self.inspect_lock(&p.root)?;
            let life = if p.task.is_some() {
                match p.life() {
                    Ok(life) if !life.unknown => Some(life.life),
                    Ok(_) => None,
                    Err(e) => {
                        tracing::warn!(key = %p.key, "the life of a place: {e}");
                        None
                    }
                }
            } else {
                None
            };
            for tree in self.past(&p, p.trees(self))? {
                let kind_matches_layout = match filter.kind {
                    None => true,
                    Some(ListKind::Main) => tree.task.is_none(),
                    Some(ListKind::Test) => tree.suffix == Some("test"),
                    Some(ListKind::Debug) => tree.suffix == Some("debug"),
                    Some(ListKind::Gate) => tree.suffix == Some("gate"),
                    Some(ListKind::Task | ListKind::Review) => {
                        tree.task.is_some() && tree.suffix.is_none()
                    }
                };
                if !kind_matches_layout {
                    continue;
                }
                let user = match place::user_at(&tree.dir) {
                    Ok(user) => user,
                    // One bad record hides no other tree. The commands on this one name it.
                    Err(e) => {
                        tracing::warn!(key = %tree.key, "the user of a tree: {e}");
                        None
                    }
                };
                if let Some(seat) = filter.seat
                    && !matches!(
                        &user,
                        Some(User::Turn { seat: actor, .. }) if actor.matches_seat(seat)
                    )
                {
                    continue;
                }
                let (mut row, is_review) = if let Some(task) = &tree.task {
                    // As in v2, keep partial trees visible with the identity
                    // from the layout when no usable record was published.
                    match tree.file(task) {
                        Ok(f) => (json!(self.record(&tree.dir, &f, 0)), f.review),
                        Err(_) => (
                            json!({"host":self.host,"task":task,"path":tree.dir,
                                "created_at":mtime_stamp(&tree.dir)}),
                            false,
                        ),
                    }
                } else {
                    (
                        json!({"host":self.host,"repo":tree.repo,"path":tree.dir,"branch":"main","created_at":mtime_stamp(&tree.dir)}),
                        false,
                    )
                };
                match filter.kind {
                    Some(ListKind::Task) if is_review => continue,
                    Some(ListKind::Review) if !is_review => continue,
                    _ => {}
                }
                row["key"] = tree.key.into();
                row["kind"] = tree
                    .suffix
                    .unwrap_or(if tree.task.is_some() { "task" } else { "main" })
                    .into();
                if let Some(life) = life {
                    row["life"] = life.into();
                }
                if let Some(user) = user {
                    row["user"] = json!(user);
                }
                found.push((tree.dir, row));
            }
        }
        let now = clock();
        let mut rows = Vec::new();
        for (dir, mut row) in found {
            let age = row["created_at"]
                .as_str()
                .and_then(parse_stamp)
                .and_then(|t| (now - t).to_std().ok());
            row["age_secs"] = age.map(|d| d.as_secs()).into();
            if let Some(after) = stale {
                if !age.is_some_and(|a| a > after) {
                    continue;
                }
                row["stale"] = "old".into();
            }
            let (size, build) = measure(&dir);
            // Asked after the walk: one that a removal cut short is no figure.
            if matches!(dir.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            row["size_bytes"] = size.into();
            row["build_bytes"] = build.into();
            rows.push(row);
        }
        rows.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
        Ok(Value::Array(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_file(root: &Path) -> PathBuf {
        let path = root.join("host.toml");
        std::fs::write(
            &path,
            format!(
                "[tree]\nhost='host-a'\nwork_root='{0}/work'\nclone_url='{0}/{{repo}}.git'\n",
                root.display()
            ),
        )
        .unwrap();
        path
    }

    fn run_err(host: &Path, args: &[&str], request: Option<Value>) -> Value {
        let ctx = Ctx {
            host_file: Some(host.to_path_buf()),
            json: true,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            request,
            ..Ctx::default()
        };
        let err = Tree.run(&ctx).unwrap_err();
        err.downcast_ref::<WithValue>().unwrap().value.clone()
    }

    #[test]
    fn free_in_use_names_the_holder_without_redaction() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");
        let repo = format!("AKIA{}", "0".repeat(16));
        let key = format!("host-a={repo}=12");
        let dir = work.join(format!(".tasks/{repo}#12/{repo}#12"));
        std::fs::create_dir_all(&dir).unwrap();

        let holder = json!({
            "kind": "turn",
            "seat": {
                "kind": "worker",
                "role": "impl",
                "repo": repo,
                "issue": 12
            },
            "turn": format!("20261219T090000Z-host-a-impl-{repo}-12-1-1")
        });
        std::fs::write(dir.join("user.json"), holder.to_string()).unwrap();

        let caller = json!({"kind": "build", "build": "20261219-085000-4c2a19"});
        let refused = run_err(
            &host,
            &["tree", "free"],
            Some(json!({"key": key, "user": caller})),
        );
        assert_eq!(refused["code"], "in-use");
        assert_eq!(refused["holder"], holder);
        let error = refused["error"].as_str().unwrap();
        assert!(!error.contains(&repo), "{error}");
        assert!(error.contains("[redacted]"), "{error}");

        // Other commands keep `in-use` without adding an undocumented `holder`.
        let remove = run_err(&host, &["tree", "remove", &key], None);
        assert_eq!(remove["code"], "in-use");
        assert!(remove.get("holder").is_none(), "{remove}");

        // Build, run, topic-turn and control-turn holders are all returned as structured JSON.
        let cases = [
            (
                work.join(".tasks/demo#12/demo#12"),
                "host-a=demo=12",
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
                json!({"kind": "run", "run": "20261219-085100-c0ffee"}),
            ),
            (
                work.join(".tasks/demo#12/demo#12-test"),
                "host-a=demo=12=test",
                json!({"kind": "run", "run": "20261219-085100-c0ffee"}),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
            (
                work.join(".main/demo"),
                "host-a=demo",
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
                json!({"kind": "build", "build": "20261219-090500-ab12cd"}),
            ),
            (
                work.join(".tasks/demo#13/demo#13"),
                "host-a=demo=13",
                json!({
                    "kind": "turn",
                    "seat": {"kind": "topic", "name": "triage", "repo": "demo", "issue": 13},
                    "turn": "20261219T090000Z-triage"
                }),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
            (
                work.join(".tasks/demo#14/demo#14"),
                "host-a=demo=14",
                json!({
                    "kind": "turn",
                    "seat": {"kind": "control", "name": "controller"},
                    "turn": "20261219T090000Z-controller"
                }),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
        ];
        for (tree_dir, tree_key, held_by, asked_by) in cases {
            std::fs::create_dir_all(&tree_dir).unwrap();
            std::fs::write(tree_dir.join("user.json"), held_by.to_string()).unwrap();
            let refused = run_err(
                &host,
                &["tree", "free"],
                Some(json!({"key": tree_key, "user": asked_by})),
            );
            assert_eq!(refused["code"], "in-use", "{tree_key}");
            assert_eq!(refused["holder"], held_by, "{tree_key}");
        }

        // When the place lock itself is held, tree does not state a holder.
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let layout = Layout::new(work.clone()).unwrap();
        let trees = Trees::with(layout, "host-a", &remote, Git::default());
        let place = Place::parse(&trees, "host-a=demo=12").unwrap();
        let lock_path = lock::FileLock::try_turn(&work, &place.root)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock_file.try_lock().unwrap();
        let locked = run_err(
            &host,
            &["tree", "free"],
            Some(json!({"key": "host-a=demo=12", "user": caller})),
        );
        assert_eq!(locked["code"], "in-use");
        assert!(locked.get("holder").is_none(), "{locked}");
        drop(lock_file);
    }

    fn run_list(host: &Path, now: chrono::DateTime<chrono::Utc>, args: &[&str]) -> Value {
        let mut full = vec!["tree".to_owned(), "list".to_owned()];
        full.extend(args.iter().map(|a| (*a).to_owned()));
        let ctx = Ctx {
            host_file: Some(host.to_path_buf()),
            json: true,
            args: full,
            ..Ctx::default()
        };
        Tree.run_with_clock(&ctx, || now).unwrap().value
    }

    fn row_keys(rows: &Value) -> Vec<&str> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["key"].as_str().unwrap())
            .collect()
    }

    fn write_v3_tree(
        dir: &Path,
        repo: &str,
        issue: u64,
        review: bool,
        created_at: &str,
        user: Option<Value>,
    ) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file: TaskFile = serde_json::from_value(json!({
            "repo": repo,
            "issue": issue,
            "review": review,
            "base": "main",
            "start": "a".repeat(40),
            "created_at": created_at,
        }))
        .unwrap();
        write_task(dir, &file).unwrap();
        if let Some(user) = user {
            std::fs::write(dir.join("user.json"), user.to_string()).unwrap();
        }
    }

    fn write_legacy_tree(
        work: &Path,
        seat: &str,
        repo: &str,
        issue: u64,
        review: bool,
        created_at: &str,
    ) -> PathBuf {
        let suffix = if review { "-review" } else { "" };
        let dir = work.join(seat).join(format!("{repo}-{issue}{suffix}"));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file: TaskFile = serde_json::from_value(json!({
            "seat": seat,
            "repo": repo,
            "issue": issue,
            "review": review,
            "base": "main",
            "start": "a".repeat(40),
            "created_at": created_at,
        }))
        .unwrap();
        write_task(&dir, &file).unwrap();
        dir
    }

    #[test]
    fn list_args_parse_and_validate() {
        assert_eq!(ListAsk::read(&[]).unwrap(), ListAsk::default());
        assert_eq!(ListAsk::read(&["--local"]).unwrap(), ListAsk::default());
        assert_eq!(
            ListAsk::read(&[
                "--local", "--stale", "--repo", "demo", "--seat", "w1", "--kind", "review",
            ])
            .unwrap(),
            ListAsk {
                stale: true,
                filter: ListFilter {
                    repo: Some("demo"),
                    seat: Some("w1"),
                    kind: Some(ListKind::Review),
                },
            }
        );
        for (arg, kind) in [
            ("task", ListKind::Task),
            ("review", ListKind::Review),
            ("test", ListKind::Test),
            ("debug", ListKind::Debug),
            ("gate", ListKind::Gate),
            ("main", ListKind::Main),
        ] {
            let flag = format!("--kind={arg}");
            let parsed = ListAsk::read(&[flag.as_str()]).unwrap();
            assert_eq!(parsed.filter.kind, Some(kind), "{arg}");
        }
        for seat in [
            "w1",
            "seat_1",
            "controller",
            "impl-demo#12",
            "impl--demo#12",
            "review-final-demo#12",
            "triage-my.repo#5",
            "worker.impl.demo.12",
            "worker.impl.-demo.12",
            "topic.triage.demo.5",
            "control.controller",
        ] {
            let parsed = ListAsk::read(&["--seat", seat]).unwrap();
            assert_eq!(parsed.filter.seat, Some(seat), "{seat}");
        }
        for repo in ["my_repo.v2", "-demo"] {
            let flag = format!("--repo={repo}");
            let parsed = ListAsk::read(&[flag.as_str()]).unwrap();
            assert_eq!(parsed.filter.repo, Some(repo), "{repo}");
        }

        let invalid: &[&[&str]] = &[
            &["--unknown"],
            &["-r", "demo"],
            &["--"],
            &["extra"],
            &["--local=true"],
            &["--stale=1"],
            &["--local", "--local"],
            &["--stale", "--stale"],
            &["--repo"],
            &["--repo="],
            &["--repo", ""],
            &["--repo", "--stale"],
            &["--repo", "-x"],
            &["--repo", "-demo"],
            &["--repo", ".bad"],
            &["--repo=.bad"],
            &["--repo=demo."],
            &["--repo", "a/b"],
            &["--repo", "a", "--repo", "b"],
            &["--repo=a", "--repo", "b"],
            &["--seat"],
            &["--seat="],
            &["--seat", ""],
            &["--seat", "--kind", "task"],
            &["--seat", "-x"],
            &["--seat=-w1"],
            &["--seat", "BAD SEAT"],
            &["--seat", "impl-demo#0"],
            &["--seat", "worker.bad"],
            &["--seat", "worker.impl.demo_2e.1"],
            &["--seat", "worker.impl.a_2e_2eb.1"],
            &["--seat", "topic.triage.demo_2e.1"],
            &["--seat", "w1", "--seat", "w2"],
            &["--kind"],
            &["--kind="],
            &["--kind", ""],
            &["--kind", "--local"],
            &["--kind", "bogus"],
            &["--kind", "TASK"],
            &["--kind", "worker"],
            &["--kind", "task", "--kind", "main"],
        ];
        for args in invalid {
            let err = ListAsk::read(args).unwrap_err();
            assert!(
                err.to_string().contains("usage: tree list"),
                "{args:?}: {err}"
            );
            let mut full = vec!["tree".to_owned(), "list".to_owned()];
            full.extend(args.iter().map(|a| (*a).to_owned()));
            let ctx = Ctx {
                json: true,
                args: full,
                ..Ctx::default()
            };
            let run_err = Tree.run(&ctx).unwrap_err();
            assert_eq!(
                hgl_ai_kit::command::exit_code_for(&run_err),
                hgl_ai_kit::command::EXIT_USAGE,
                "{args:?}: {run_err}"
            );
        }
    }

    #[test]
    fn list_filters_across_v3_and_legacy_and_skips_unmatched_measurement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let trees = Trees::with(
            Layout::new(work.clone()).unwrap(),
            "host-a",
            &remote,
            Git::default(),
        );

        let old = "20261220T000000Z";
        let fresh = "20261225T113000Z";
        let now = parse_stamp("20261225T120000Z").unwrap();

        let alpha_task = work.join(".tasks/alpha#1/alpha#1");
        write_v3_tree(
            &alpha_task,
            "alpha",
            1,
            false,
            old,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "impl", "repo": "alpha", "issue": 1},
                "turn": "20261225T100000Z-impl"
            })),
        );
        let alpha_test = work.join(".tasks/alpha#1/alpha#1-test");
        write_v3_tree(
            &alpha_test,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({"kind": "run", "run": "20261225-110000-abcdef"})),
        );
        let alpha_debug = work.join(".tasks/alpha#1/alpha#1-debug");
        write_v3_tree(
            &alpha_debug,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "topic", "name": "triage", "repo": "alpha", "issue": 1},
                "turn": "20261225T110000Z-triage"
            })),
        );
        let alpha_gate = work.join(".tasks/alpha#1/alpha#1-gate");
        write_v3_tree(
            &alpha_gate,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({"kind": "build", "build": "20261225-110500-123456"})),
        );
        let alpha_review = work.join(".tasks/alpha#2/alpha#2");
        write_v3_tree(
            &alpha_review,
            "alpha",
            2,
            true,
            fresh,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "review-final", "repo": "alpha", "issue": 2},
                "turn": "20261225T111500Z-review"
            })),
        );
        // A partial v3 primary tree with no task.json counts as task, not review.
        let alpha_partial = work.join(".tasks/alpha#3/alpha#3");
        std::fs::create_dir_all(alpha_partial.join("src")).unwrap();

        let beta_task = work.join(".tasks/beta#4/beta#4");
        write_v3_tree(
            &beta_task,
            "beta",
            4,
            false,
            old,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "control", "name": "controller"},
                "turn": "20261225T103000Z-ctl"
            })),
        );

        let alpha_main = work.join(".main/alpha");
        std::fs::create_dir_all(alpha_main.join("src")).unwrap();
        std::fs::write(
            alpha_main.join("user.json"),
            json!({"kind": "build", "build": "20261225-111000-654321"}).to_string(),
        )
        .unwrap();
        let beta_main = work.join(".main/beta");
        std::fs::create_dir_all(beta_main.join("src")).unwrap();

        let legacy_alpha = write_legacy_tree(&work, "w1", "alpha", 10, false, old);
        let legacy_review = write_legacy_tree(&work, "r1", "alpha", 11, true, old);
        let legacy_beta = write_legacy_tree(&work, "w1", "beta", 12, false, fresh);

        let query = |stale: Option<std::time::Duration>, filter: ListFilter<'_>| {
            let mut measured = Vec::new();
            let rows = trees
                .rows_with_clock(
                    || now,
                    stale,
                    filter,
                    |dir| {
                        measured.push(dir.to_path_buf());
                        (100, None)
                    },
                )
                .unwrap();
            (rows, measured)
        };

        let (all, measured_all) = query(None, ListFilter::default());
        assert_eq!(all.as_array().unwrap().len(), 12);
        assert_eq!(measured_all.len(), 12);

        // --repo filters v3 task, review, copy, main and legacy records without measuring others.
        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("beta"),
                ..ListFilter::default()
            },
        );
        assert_eq!(
            row_keys(&rows),
            ["host-a.w1.beta-12", "host-a=beta", "host-a=beta=4"]
        );
        assert_eq!(measured.len(), 3);
        assert!(measured.contains(&beta_task));
        assert!(measured.contains(&beta_main));
        assert!(measured.contains(&legacy_beta));

        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("missing"),
                ..ListFilter::default()
            },
        );
        assert!(row_keys(&rows).is_empty());
        assert!(measured.is_empty());

        // --kind partitions task, review, test, debug, gate and main cleanly.
        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Task),
                ..ListFilter::default()
            },
        );
        assert_eq!(
            row_keys(&rows),
            [
                "host-a.w1.alpha-10",
                "host-a.w1.beta-12",
                "host-a=alpha=1",
                "host-a=alpha=3",
                "host-a=beta=4",
            ]
        );
        assert_eq!(measured.len(), 5);
        assert!(!measured.contains(&alpha_review));
        assert!(!measured.contains(&legacy_review));
        assert!(!measured.contains(&alpha_test));
        assert!(!measured.contains(&alpha_main));

        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Review),
                ..ListFilter::default()
            },
        );
        assert_eq!(
            row_keys(&rows),
            ["host-a.r1.alpha-11-review", "host-a=alpha=2"]
        );
        assert_eq!(measured.len(), 2);
        assert!(measured.contains(&alpha_review));
        assert!(measured.contains(&legacy_review));

        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Main),
                ..ListFilter::default()
            },
        );
        assert_eq!(row_keys(&rows), ["host-a=alpha", "host-a=beta"]);
        assert_eq!(measured.len(), 2);

        for (kind, expected_key, expected_dir) in [
            (ListKind::Test, "host-a=alpha=1=test", &alpha_test),
            (ListKind::Debug, "host-a=alpha=1=debug", &alpha_debug),
            (ListKind::Gate, "host-a=alpha=1=gate", &alpha_gate),
        ] {
            let (rows, measured) = query(
                None,
                ListFilter {
                    kind: Some(kind),
                    ..ListFilter::default()
                },
            );
            assert_eq!(row_keys(&rows), [expected_key]);
            assert_eq!(measured, std::slice::from_ref(expected_dir));
        }

        // --seat matches legacy seats and v3 turn holders (written name or seat key).
        let (rows, measured) = query(
            None,
            ListFilter {
                seat: Some("w1"),
                ..ListFilter::default()
            },
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10", "host-a.w1.beta-12"]);
        assert_eq!(measured.len(), 2);
        assert!(measured.contains(&legacy_alpha));
        assert!(measured.contains(&legacy_beta));

        for (seat, expected_key, expected_dir) in [
            ("impl-alpha#1", "host-a=alpha=1", &alpha_task),
            ("worker.impl.alpha.1", "host-a=alpha=1", &alpha_task),
            ("review-final-alpha#2", "host-a=alpha=2", &alpha_review),
            (
                "worker.review-final.alpha.2",
                "host-a=alpha=2",
                &alpha_review,
            ),
            ("triage-alpha#1", "host-a=alpha=1=debug", &alpha_debug),
            ("topic.triage.alpha.1", "host-a=alpha=1=debug", &alpha_debug),
            ("controller", "host-a=beta=4", &beta_task),
            ("control.controller", "host-a=beta=4", &beta_task),
        ] {
            let (rows, measured) = query(
                None,
                ListFilter {
                    seat: Some(seat),
                    ..ListFilter::default()
                },
            );
            assert_eq!(row_keys(&rows), [expected_key], "{seat}");
            assert_eq!(measured, std::slice::from_ref(expected_dir), "{seat}");
        }

        // Combined filters, including with --stale.
        let one_hour = Some(std::time::Duration::from_secs(3600));
        let (rows, measured) = query(
            one_hour,
            ListFilter {
                repo: Some("alpha"),
                seat: None,
                kind: Some(ListKind::Review),
            },
        );
        assert_eq!(row_keys(&rows), ["host-a.r1.alpha-11-review"]);
        assert_eq!(rows[0]["stale"], "old");
        assert_eq!(measured, std::slice::from_ref(&legacy_review));

        let (rows, measured) = query(
            one_hour,
            ListFilter {
                repo: None,
                seat: Some("w1"),
                kind: Some(ListKind::Task),
            },
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10"]);
        assert_eq!(rows[0]["stale"], "old");
        assert_eq!(measured, std::slice::from_ref(&legacy_alpha));

        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("alpha"),
                seat: Some("r1"),
                kind: Some(ListKind::Task),
            },
        );
        assert!(row_keys(&rows).is_empty());
        assert!(measured.is_empty());
    }

    #[test]
    fn list_samples_clock_after_collection_and_place_lock_release() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let trees = Trees::with(
            Layout::new(work.clone()).unwrap(),
            "host-a",
            &remote,
            Git::default(),
        );
        let stamp = "20261225T120000Z";
        let now = parse_stamp(stamp).unwrap();
        let dir = work.join(".tasks/alpha#1/alpha#1");
        write_v3_tree(&dir, "alpha", 1, false, stamp, None);

        let place_root = dir.parent().unwrap().to_path_buf();
        let clock_calls = std::cell::Cell::new(0usize);
        let rows = trees
            .rows_with_clock(
                || {
                    clock_calls.set(clock_calls.get() + 1);
                    let free = lock::FileLock::try_turn(&work, &place_root).unwrap();
                    assert!(free.is_some(), "place lock held");
                    now
                },
                None,
                ListFilter::default(),
                |_| {
                    assert_eq!(clock_calls.get(), 1);
                    (10, None)
                },
            )
            .unwrap();
        assert_eq!(clock_calls.get(), 1);
        assert_eq!(rows[0]["age_secs"], 0);
    }

    #[test]
    fn list_cli_executes_filters_and_stale_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");

        let now = parse_stamp("20261225T120000Z").unwrap();
        let old = "20261220T000000Z";
        let fresh = "20261225T110000Z";
        let alpha_task = work.join(".tasks/alpha#1/alpha#1");
        let alpha_review = work.join(".tasks/alpha#2/alpha#2");
        write_v3_tree(&alpha_task, "alpha", 1, false, old, None);
        write_v3_tree(&alpha_review, "alpha", 2, true, fresh, None);
        std::fs::create_dir_all(work.join(".main/beta/src")).unwrap();
        std::fs::create_dir_all(work.join(".main/-demo/src")).unwrap();
        write_legacy_tree(&work, "w1", "alpha", 10, false, old);
        write_legacy_tree(&work, "w1", "alpha", 11, false, fresh);

        let all = run_list(&host, now, &[]);
        assert_eq!(all.as_array().unwrap().len(), 6);

        let args = ["--local", "--repo", "alpha", "--kind", "review"];
        let alpha_reviews = run_list(&host, now, &args);
        assert_eq!(row_keys(&alpha_reviews), ["host-a=alpha=2"]);

        let beta_main = run_list(&host, now, &["--repo=beta", "--kind=main"]);
        assert_eq!(row_keys(&beta_main), ["host-a=beta"]);

        let dash_main = run_list(&host, now, &["--repo=-demo", "--kind=main"]);
        assert_eq!(row_keys(&dash_main), ["host-a=-demo"]);

        let args = ["--stale", "--repo", "alpha", "--seat", "w1"];
        let stale_w1 = run_list(&host, now, &args);
        assert_eq!(row_keys(&stale_w1), ["host-a.w1.alpha-10"]);
        assert_eq!(stale_w1[0]["stale"], "old");
    }
}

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
        let words: Vec<_> = ctx.args.iter().map(String::as_str).collect();
        let usage = || {
            Usage(
                "usage: tree make|copy|list|free|remove|reopen|set-branch [arguments] --json, or \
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
        let valid = match *cmd {
            "list" => args.iter().all(|a| matches!(*a, "--local" | "--stale")),
            "free" | "make" | "copy" => args.is_empty(),
            "remove" => crate::retire::RemoveAsk::read(args).is_some() || legacy_remove(args),
            "set-branch" => args.len() == 2,
            "reopen" => matches!(args, [_, "--reason", _]),
            "override" => Ask::read(args).is_some(),
            _ => false,
        };
        if !valid {
            return Err(usage().into());
        }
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
                let after = settings::parse_duration(config.stale_after.as_deref().unwrap_or("3d"))
                    .ok_or_else(|| anyhow::anyhow!("invalid stale_after"))?;
                trees.rows(args.contains(&"--stale").then_some(after))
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

    fn rows(&self, stale: Option<std::time::Duration>) -> Result<Value> {
        self.rows_measured(stale, tree_sizes)
    }

    /// Rows and users are read under each place's lock. The trees are measured
    /// after its release, so no command waits for a walk (#3892).
    pub(crate) fn rows_measured(
        &self,
        stale: Option<std::time::Duration>,
        mut measure: impl FnMut(&Path) -> (u64, Option<u64>),
    ) -> Result<Value> {
        let mut found = Vec::new();
        for t in self.unmeasured()? {
            let mut row = json!(t.record);
            row["key"] = t.record.key().into();
            row["kind"] = "task".into();
            found.push((t.dir, row));
        }
        for p in self.places()? {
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
                let mut row = if let Some(task) = &tree.task {
                    // As in v2, keep partial trees visible with the identity
                    // from the layout when no usable record was published.
                    match tree.file(task) {
                        Ok(f) => json!(self.record(&tree.dir, &f, 0)),
                        Err(_) => json!({"host":self.host,"task":task,"path":tree.dir,
                            "created_at":mtime_stamp(&tree.dir)}),
                    }
                } else {
                    json!({"host":self.host,"repo":tree.repo,"path":tree.dir,"branch":"main","created_at":mtime_stamp(&tree.dir)})
                };
                row["key"] = tree.key.into();
                row["kind"] = tree
                    .suffix
                    .unwrap_or(if tree.task.is_some() { "task" } else { "main" })
                    .into();
                if let Some(life) = life {
                    row["life"] = life.into();
                }
                match place::user_at(&tree.dir) {
                    Ok(Some(user)) => row["user"] = json!(user),
                    Ok(None) => {}
                    // One bad record hides no other tree. The commands on this one name it.
                    Err(e) => tracing::warn!(key = %row["key"], "the user of a tree: {e}"),
                }
                found.push((tree.dir, row));
            }
        }
        let now = chrono::Utc::now();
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
}

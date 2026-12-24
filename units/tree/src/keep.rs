//! The way past a place that tree can neither judge nor save as patches (hgl-ai#4780): the
//! operator's `remove --salvage` moves it whole to `salvage/`. Its checkouts stay worktrees
//! of the shared clone there, so Git still reads each one, its index and its submodules.
//! Only build output and the gate tree go.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

/// The reason in Git's `locked` file: no `worktree prune` takes the metadata of a checkout
/// while it is moved.
const PINNED: &str = "hgl-ai tree moves this checkout to salvage\n";

impl Place {
    /// `<host>=<repo>=<issue>`, or a main tree's `<host>=<repo>`: what `remove` takes.
    fn place_key(&self) -> String {
        self.key.split('=').take(3).collect::<Vec<_>>().join("=")
    }

    /// The operator's command that saves and removes this place.
    pub(crate) fn removal(&self) -> String {
        let key = self.place_key();
        let builder = format!("`hgl-ai build override tree-remove {key} --reason TEXT`");
        if self.task.is_none() {
            return builder;
        }
        format!(
            "`hgl-ai bridge override tree remove {key} --reason TEXT` (on a builder's host {builder})"
        )
    }

    fn way(&self, e: &TreeError) -> Option<String> {
        let key = self.place_key();
        let stands = || {
            [&self.root, &self.retired()]
                .iter()
                .any(|dir| dir.symlink_metadata().is_ok())
                || self.life().is_err()
        };
        match e {
            // Not to a late request of a life that is over: a later one has the place.
            TreeError::Refused("removed", _) if self.removed().unwrap_or(false) => Some(format!(
                "To work on the task again, close its issue and open it again, or run \
                 `hgl-ai tree reopen {key} --reason TEXT` on this host"
            )),
            TreeError::Refused("not-on-forge", _) if stands() => Some(format!(
                "Push it, or let {} save it and remove the place",
                self.removal()
            )),
            TreeError::Refused("not-at-head", _)
            | TreeError::BranchBlocked(_)
            | TreeError::Invalid(_)
            | TreeError::Escape(_)
            | TreeError::Io { .. }
            | TreeError::Json { .. }
            | TreeError::Remove { .. }
            | TreeError::Submodule { .. }
                if stands() =>
            {
                Some(format!(
                    "If the forge answers and asking again does not help, {} saves what the \
                     place holds and removes it",
                    self.removal()
                ))
            }
            _ => None,
        }
    }

    /// The trees that are kept, below the place's root. The gate tree is scratch.
    fn kept_trees(&self, t: &Trees) -> Result<Vec<PathBuf>> {
        Ok(self
            .every(t)?
            .into_iter()
            .filter(|tree| tree.suffix != Some("gate"))
            .filter_map(|tree| Some(tree.dir.strip_prefix(&self.root).ok()?.to_owned()))
            .collect())
    }
}

impl Trees {
    /// Name the way past `p`'s state beside the error that reports it.
    pub(crate) fn past<T>(&self, p: &Place, result: Result<T>) -> Result<T> {
        result.map_err(|e| match p.way(&e) {
            Some(way) => TreeError::Stalled(Box::new(e), way),
            None => e,
        })
    }

    /// Remove the place by keeping it whole, because `why` stops every other salvage. As in
    /// each removal, one rename commits it. Requires the place and clone locks.
    pub(crate) fn keep_place(&self, p: &Place, clone: &Path, why: &TreeError) -> Result<Value> {
        let kept = self.kept_dir(&p.root)?;
        let trees = p.every(self)?;
        let life = p.life_left();
        let branch = p
            .task
            .as_ref()
            .and_then(|task| p.file(task).ok())
            .and_then(|file| file.branch)
            .or(life.branch);
        let mut copies = Vec::new();
        let mut freed = 0;
        for tree in trees {
            if !real_dir(&tree.dir).unwrap_or(false) {
                continue;
            }
            freed += match tree.suffix {
                Some("gate") => dir_size(&tree.dir),
                _ => dir_size(&tree.dir.join("build")),
            };
            if tree.suffix.is_some() {
                copies.push(tree.key);
            }
        }
        note(&p.root, &p.key, branch.as_deref(), why)?;
        let receipt = json!({"key":p.key,"dir":p.root,"branch":branch,"local_branch":null,
            "freed_bytes":freed,"trees":copies,"salvage":kept.path(),
            "deregistered":false,"marked":p.task.is_some()});
        // No local branch goes: `old` is null.
        let journal = json!({"result":receipt,"old":null,"life":life.life,
            "opened":life.opened,"kept":kept.path()});
        publish(&p.journal_path(&p.root), &journal)?;
        self.pin(clone, &p.root, &p.kept_trees(self)?)?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))?;
        let _ = kept.keep();
        self.finish_place(p)
    }

    /// [`Trees::finish_place`] for the operator: where the removal's record cannot be read,
    /// or a file in the retired place cannot be deleted, keep what is left of it.
    pub(crate) fn finish_or_keep(&self, p: &Place) -> Result<Value> {
        let known = self.journal(p).map(|(_, journal)| journal);
        let why = match (self.finish_place(p), &known) {
            (Err(why), Err(_)) => why,
            (Err(why @ TreeError::Remove { .. }), Ok(_)) => why,
            (done, _) => return done,
        };
        self.keep_rest(p, known.ok(), &why)
    }

    pub(crate) fn keep_rest(
        &self,
        p: &Place,
        known: Option<Value>,
        why: &TreeError,
    ) -> Result<Value> {
        let clone = self.layout.clone_dir(&p.repo)?;
        let kept = self.kept_dir(&p.root)?;
        let mut journal = known.unwrap_or_else(|| {
            let life = p.life_left();
            json!({"result":{"key":p.key,"dir":p.root,"branch":life.branch,"local_branch":null,
                    "freed_bytes":0,"trees":[],"salvage":null,"deregistered":false,
                    "marked":p.task.is_some()},
                "old":null,"life":life.life,"opened":life.opened})
        });
        // A patch that was saved before stays the receipt's.
        if journal["result"]["salvage"].is_null() {
            journal["result"]["salvage"] = json!(kept.path());
        }
        journal["kept"] = json!(kept.path());
        let branch = journal["result"]["branch"].as_str().map(str::to_owned);
        note(&p.retired(), &p.key, branch.as_deref(), why)?;
        self.pin(&clone, &p.root, &p.kept_trees(self)?)?;
        publish(&p.journal_path(&p.retired()), &journal)?;
        let _ = kept.keep();
        self.finish_place(p)
    }

    /// The last step of a removal that keeps the place. Until its rename, a retry repeats it.
    pub(crate) fn set_aside(&self, p: &Place, clone: &Path, kept: &Path) -> Result<()> {
        if kept.parent() != Some(self.layout.salvage_dir().as_path()) {
            return Err(invalid("the removal journal names no kept place"));
        }
        let now = p.retired();
        for tree in p.every(self)? {
            if tree.suffix == Some("gate")
                && let Some(name) = tree.dir.file_name()
                && real_dir(&now.join(name)).unwrap_or(false)
                && let Err(e) = self.remove_dir(&now.join(name))
            {
                tracing::warn!(key = %tree.key, "a gate tree goes to salvage: {e}");
            }
        }
        self.move_kept(clone, &p.root, &now, kept, &p.kept_trees(self)?)
    }

    /// A tree that v2 made, where its own salvage refuses for good.
    pub(crate) fn keep_legacy(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
        why: &TreeError,
    ) -> Result<Removed> {
        let _guard = self.lock_clone(&task.repo)?;
        let dir = self.layout.task_dir(seat, task, review)?;
        let clone = self.layout.clone_dir(&task.repo)?;
        let key = tree_key(&self.host, seat, task, review);
        let branch = read_task(&dir).ok().and_then(|file| file.branch);
        let freed_bytes = dir_size(&dir.join("build"));
        let kept = self.kept_dir(&dir)?;
        note(&dir, &key, branch.as_deref(), why)?;
        let whole = [PathBuf::new()];
        self.pin(&clone, &dir, &whole)?;
        // Before the move: a guard that is dropped would delete what it then holds.
        let kept = kept.keep();
        self.move_kept(&clone, &dir, &dir, &kept, &whole)?;
        Ok(Removed {
            key,
            dir,
            branch,
            local_branch: None,
            freed_bytes,
            salvage: Some(kept),
        })
    }

    /// A new, empty directory in `salvage/`. It is as deep below the work root as a place,
    /// so the relative paths between a submodule and its repository stay true.
    fn kept_dir(&self, root: &Path) -> Result<tempfile::TempDir> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        tempfile::Builder::new()
            .prefix(&format!("kept-{name}-"))
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))
    }

    fn pin(&self, clone: &Path, was: &Path, trees: &[PathBuf]) -> Result<()> {
        for tree in trees {
            let src = was.join(tree).join("src");
            if let Some(meta) = self.metadata(clone, &[src.join(".git")], &src)? {
                let lock = meta.join("locked");
                if lock.symlink_metadata().is_err() {
                    replace(&lock, PINNED)?;
                }
            }
        }
        Ok(())
    }

    /// Move `now`, a directory that was made as `was`, to `kept` with the checkouts in it.
    fn move_kept(
        &self,
        clone: &Path,
        was: &Path,
        now: &Path,
        kept: &Path,
        trees: &[PathBuf],
    ) -> Result<()> {
        let mut moved = Vec::new();
        for tree in trees {
            let at = now.join(tree);
            if !real_dir(&at).unwrap_or(false) {
                continue;
            }
            let build = at.join("build");
            if real_dir(&build).unwrap_or(false)
                && let Err(e) = self.remove_dir(&build)
            {
                tracing::warn!(dir = %build.display(), "build output goes to salvage: {e}");
            }
            let (old, new) = (was.join(tree).join("src"), kept.join(tree).join("src"));
            let links = [old.join(".git"), new.join(".git")];
            if let Some(meta) = self.metadata(clone, &links, &at.join("src"))? {
                replace(&meta.join("gitdir"), &format!("{}\n", links[1].display()))?;
                self.leave_branch(clone, &meta)?;
                self.repoint_modules(&meta, was, kept)?;
                moved.push((meta, new.join(".git")));
            }
        }
        mkdir(&self.layout.salvage_dir())?;
        std::fs::rename(now, kept).map_err(|e| TreeError::io(now, e))?;
        for (meta, link) in moved {
            let lock = meta.join("locked");
            // Without its link Git would prune the metadata: then the lock stays.
            if link.symlink_metadata().is_ok()
                && read_regular(&lock).is_ok_and(|text| text == PINNED)
            {
                let _ = std::fs::remove_file(&lock);
            }
        }
        Ok(())
    }

    /// Git's own directory of the checkout whose `.git` is one of `links`. The pointer in
    /// `src` counts only where no other checkout has that directory.
    fn metadata(&self, clone: &Path, links: &[PathBuf], src: &Path) -> Result<Option<PathBuf>> {
        let own = git_dir(src);
        let mut pointed = None;
        for entry in read_dir(&clone.join("worktrees"))? {
            let meta = entry.path();
            let link = read_regular(&meta.join("gitdir")).unwrap_or_default();
            let link = Path::new(link.trim_end_matches(['\n', '\r']));
            if links.iter().any(|l| l == link) {
                return Ok(Some(meta));
            }
            if own.as_deref() == Some(meta.as_path()) && link.symlink_metadata().is_err() {
                pointed = Some(meta);
            }
        }
        Ok(pointed)
    }

    /// Git gives a branch to one worktree: a kept one stands at its commit alone, so that
    /// the task can have its branch again. The branch itself stays in the clone.
    fn leave_branch(&self, clone: &Path, meta: &Path) -> Result<()> {
        let head = meta.join("HEAD");
        if let Ok(text) = read_regular(&head)
            && let Some(name) = text.trim_end().strip_prefix("ref: ")
            && let Ok(oid) = self.rev(clone, name)
        {
            replace(&head, &format!("{oid}\n"))?;
        }
        for name in ["rebase-merge/head-name", "rebase-apply/head-name"] {
            let path = meta.join(name);
            if read_regular(&path).is_ok_and(|text| text.starts_with("refs/")) {
                // What Git writes for a rebase of a detached HEAD.
                replace(&path, "detached HEAD\n")?;
            }
        }
        let bisect = meta.join("BISECT_START");
        if let Ok(text) = read_regular(&bisect)
            && let Ok(oid) = self.rev(clone, format!("refs/heads/{}", text.trim_end()))
        {
            replace(&bisect, &format!("{oid}\n"))?;
        }
        Ok(())
    }

    /// A submodule's repository names its checkout by a relative path.
    fn repoint_modules(&self, meta: &Path, was: &Path, kept: &Path) -> Result<()> {
        let root = self.layout.root();
        let part = |dir: &Path| {
            let below = dir.strip_prefix(root).unwrap_or(dir);
            format!("/{}/", below.display())
        };
        let (from, to) = (part(was), part(kept));
        let git = &self.git.git;
        let mut left = vec![meta.join("modules")];
        while let Some(dir) = left.pop() {
            for entry in read_dir(&dir)? {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let module = entry.path();
                let config = module.join("config");
                if !config.is_file() || !module.join("objects").is_dir() {
                    left.push(module);
                    continue;
                }
                left.push(module.join("modules"));
                let config = config.as_os_str();
                let base: [&OsStr; 3] = ["config".as_ref(), "--file".as_ref(), config];
                let name: &OsStr = "core.worktree".as_ref();
                let at = git.output(root, base.into_iter().chain(["--get".as_ref(), name]))?;
                let at = at.stdout.trim_end_matches('\n');
                if !at.contains(&from) {
                    continue;
                }
                let at = at.replacen(&from, &to, 1);
                let set = git.output(root, base.into_iter().chain([name, at.as_ref()]))?;
                if !set.ok {
                    tracing::warn!(module = %module.display(), "its checkout moved: {}", set.stderr.trim());
                }
            }
        }
        Ok(())
    }
}

/// For the person who reads the kept directory.
fn note(dir: &Path, key: &str, branch: Option<&str>, why: &TreeError) -> Result<()> {
    let why = single_line(&why.to_string(), 1024);
    publish(
        &dir.join("kept.json"),
        &json!({"key":key,"at":utc_now_stamp(),"branch":branch,"why":why}),
    )
}

fn replace(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().unwrap_or(path);
    let io = |e| TreeError::io(path, e);
    let mut fresh = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
    std::io::Write::write_all(&mut fresh, text.as_bytes()).map_err(io)?;
    fresh.persist(path).map_err(|e| io(e.error))?;
    Ok(())
}

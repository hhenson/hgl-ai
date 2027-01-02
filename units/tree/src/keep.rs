//! The way past a place that tree can neither judge nor save as patches (hgl-ai#4780): the
//! operator's `remove --salvage` moves it whole to `salvage/`. Its checkouts stay worktrees
//! of the shared clone there, so Git still reads each one, its index and its submodules.
//! Only build output and the gate tree go. What cannot be deleted of them, or of a place
//! whose work is saved, stands aside as `.left-<name>-*` and never in `salvage/`.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

/// The reason in Git's `locked` file: no `worktree prune` takes the metadata of a checkout
/// while it is moved.
const PINNED: &str = "hgl-ai tree moves this checkout to salvage\n";

impl Place {
    /// `<host>=<repo>=<issue>`, or a main tree's `<host>=<repo>`: what `remove` takes.
    pub(crate) fn place_key(&self) -> String {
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
        let still = || {
            format!(
                "If the forge answers and asking again does not help, {} saves what the place \
                 holds and removes it",
                self.removal()
            )
        };
        match e {
            // The first life may be over, or the last: no request can tell.
            TreeError::Refused("removed", _) if self.life().is_ok_and(|life| life.unknown) => {
                Some(format!(
                    "No record says which life of the task ended here, so only \
                     `hgl-ai tree reopen {key} --reason TEXT` on this host opens it"
                ))
            }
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
            | TreeError::RefreshBlocked { .. }
            | TreeError::Invalid(_)
            | TreeError::Escape(_)
            | TreeError::Io { .. }
            | TreeError::Json { .. }
            | TreeError::Remove { .. }
            | TreeError::Submodule { .. }
            // Such as a lock that a killed Git left.
            | TreeError::Git { .. }
                if stands() =>
            {
                Some(still())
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

    /// Name the files of the salvage beside the error `e` that leaves the place where it was,
    /// with the way past it. A retired place has a journal that lists them. Only a root that
    /// is surely gone is retired: one that cannot be looked at may still be there.
    pub(crate) fn name_written(&self, p: &Place, e: TreeError, written: &[PathBuf]) -> TreeError {
        let root = p.root.symlink_metadata();
        if written.is_empty() || root.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return e;
        }
        // From the work root: a home path is masked in an error.
        let names: Vec<_> = written
            .iter()
            .map(|path| path.strip_prefix(self.layout.root()).unwrap_or(path))
            .map(|path| path.display().to_string())
            .collect();
        let mut way = format!(
            "The place was not removed, and part of its work is also in {}",
            names.join(" and ")
        );
        if let Some(past) = p.way(&e) {
            way = format!("{way}. {past}");
        }
        TreeError::Stalled(Box::new(e), way)
    }

    /// Remove the place by keeping it whole, because `why` stops every other salvage. As in
    /// each removal, one rename commits it. Requires the place and clone locks.
    /// The mark and the note list what the salvage that stopped had `written` by then: the
    /// place holds the same work.
    pub(crate) fn keep_place(
        &self,
        p: &Place,
        clone: &Path,
        why: &TreeError,
        written: &[PathBuf],
        ask: crate::retire::Remove<'_>,
    ) -> Result<Value> {
        let files = list(written)?;
        let kept = self.kept_dir(&p.root)?;
        let life = p.life_left();
        let ended_life = if p.task.is_some() && !life.unknown {
            ask.life.map_or(life.life, |req| req.max(life.life))
        } else {
            life.life
        };
        let branch = p
            .task
            .as_ref()
            .and_then(|task| p.file(task).ok())
            .and_then(|file| file.branch)
            .or(life.branch);
        let copies: Vec<_> = p
            .every(self)?
            .into_iter()
            .filter(|tree| tree.suffix.is_some() && real_dir(&tree.dir).unwrap_or(false))
            .map(|tree| tree.key)
            .collect();
        let mut receipt = json!({"key":p.key,"dir":p.root,"branch":branch,"local_branch":null,
            "freed_bytes":0,"trees":copies,"salvage":kept.path(),
            "deregistered":false,"marked":p.task.is_some()});
        if p.task.is_some() && !life.unknown {
            receipt["life"] = ended_life.into();
        }
        if let Some(opening) = p.opening().ok().flatten() {
            receipt["opening"] = opening.into();
        }
        if let Some(id) = ask.id {
            receipt["id"] = id.into();
        }
        // No local branch goes: `old` is null.
        let mut journal = json!({"result":receipt,"old":null,"life":ended_life,
            "unknown":life.unknown,"opened":life.opened,"disposal":"keep",
            "kept":kept.path(),"saved":[kept.path()],"files":files,"why":reason(why)});
        if p.task.is_none() {
            let earlier = self.earlier_main(p)?;
            if !earlier.is_empty() {
                journal["earlier"] = json!(earlier);
            }
        }
        self.pin(clone, &p.root, &p.root, &p.kept_trees(self)?)?;
        self.commit_removal(p, &journal)?;
        let _ = kept.keep();
        self.finish_place(p)
    }

    /// [`Trees::finish_place`] for the operator. `again` says that an earlier command has
    /// already tried it: then what still stops it is left out, and never the work.
    pub(crate) fn finish_or_keep(
        &self,
        p: &Place,
        again: bool,
        ask: crate::retire::Remove<'_>,
    ) -> Result<Value> {
        let known = self.journal(p).map(|(_, journal)| journal);
        if again
            && let Ok(journal) = &known
            && let Some(branch) = journal["result"]["local_branch"].as_str()
            && check_branch(branch).is_ok()
        {
            let clone = self.layout.clone_dir(&p.repo)?;
            clear_stale_lock(&clone.join(format!("refs/heads/{branch}.lock")));
        }
        let mut why = match self.finish_place(p) {
            Ok(done) => return self.attach_id(p, done, ask.id),
            Err(why) => why,
        };
        // As it is now: the try may have added to it.
        let mut journal = match self.journal(p) {
            Ok((_, journal)) => journal,
            Err(_) => return self.keep_rest(p, None, &why, ask),
        };
        let undeletable = matches!(why, TreeError::Remove { .. });
        if !again && !undeletable {
            return Err(why);
        }
        if journal["disposal"] == "keep" {
            return self.keep_rest(p, Some(journal), &why, ask);
        }
        if !undeletable && !journal["result"]["local_branch"].is_null() {
            // The branch stays in the clone. `old` still guards a reopening by hand.
            journal["result"]["local_branch"] = Value::Null;
            publish(&p.journal_path(&p.retired()), &journal)?;
            why = match self.finish_place(p) {
                Ok(done) => return self.attach_id(p, done, ask.id),
                Err(why) => why,
            };
            // The second prune can also outlive a saved file. Only the
            // current journal may authorize put_away to delete the originals.
            journal = match self.journal(p) {
                Ok((_, current)) => current,
                Err(_) => return self.keep_rest(p, None, &why, ask),
            };
        }
        let done = self.leave_rest(p, journal, &why)?;
        self.attach_id(p, done, ask.id)
    }

    /// The journal says that the work is saved or on the forge, and `why` stops the
    /// deletion: what is left stands aside, and the removal is done.
    pub(crate) fn leave_rest(
        &self,
        p: &Place,
        mut journal: Value,
        why: &TreeError,
    ) -> Result<Value> {
        tracing::warn!(key = %p.key, "a removed place is not deleted whole: {why}");
        publish(&p.receipt_path(), &journal)?;
        let (_, left) = self.put_away(&p.retired(), &p.root)?;
        if p.task.is_none() {
            let _ = std::fs::remove_file(p.mark());
        }
        let mut receipt = journal["result"].clone();
        if let Some(left) = left {
            let freed = receipt["freed_bytes"].as_u64().unwrap_or_default();
            receipt["freed_bytes"] = freed.saturating_sub(dir_size(&left)).into();
            receipt["left"] = json!(left);
        }
        self.keep_receipt(p, &mut journal, &receipt);
        Ok(receipt)
    }

    /// Keep what a retired place still holds, in a new directory. `known` is its journal,
    /// where that can be read. Nothing here needs a branch to be deleted.
    pub(crate) fn keep_rest(
        &self,
        p: &Place,
        known: Option<Value>,
        why: &TreeError,
        ask: crate::retire::Remove<'_>,
    ) -> Result<Value> {
        let clone = self.layout.clone_dir(&p.repo)?;
        let path = p.journal_path(&p.retired());
        let kept = self.kept_dir(&p.root)?;
        let mut saved = match &known {
            Some(journal) => saved_paths(journal),
            None => Vec::new(),
        };
        let mut journal = match known {
            Some(mut journal) => {
                if p.task.is_some()
                    && journal["unknown"] == false
                    && journal["result"].get("life").is_none()
                    && let Some(life) = journal["life"].as_u64()
                {
                    journal["result"]["life"] = life.into();
                }
                journal
            }
            None => {
                let life = p.life_left();
                let ended_life = if p.task.is_some() && !life.unknown {
                    ask.life.map_or(life.life, |req| req.max(life.life))
                } else {
                    life.life
                };
                let old;
                let files;
                (saved, files, old) = self.saved_before(p)?;
                let copies = [&path, &p.mark()].into_iter().find_map(|path| {
                    let journal: Value = serde_json::from_str(&read_record(path).ok()?).ok()?;
                    let ours = journal["result"]["key"] == p.key && journal["superseded"] != true;
                    let copies = &journal["result"]["kept"];
                    if !ours || !copies.is_object() {
                        return None;
                    }
                    // A damaged copy list cannot promise individual files. The
                    // originals go with the place, and any remaining copies
                    // can still be found by directory, as in a long receipt.
                    if journal["disposal"] == "delete" && !evidence::intact(p, &journal) {
                        let dir = Path::new(copies["dir"].as_str()?);
                        return (dir.parent() == Some(p.salvage.as_path())
                            && real_dir(dir).unwrap_or(false))
                        .then(|| json!({"dir":dir}));
                    }
                    Some(copies.clone())
                });
                let earlier_id = [&path, &p.mark()].into_iter().find_map(|path| {
                    let journal: Value = serde_json::from_str(&read_record(path).ok()?).ok()?;
                    let ours = journal["result"]["key"] == p.key && journal["superseded"] != true;
                    let id = journal["result"]["id"].as_str()?;
                    (ours && crate::retire::removal_id(id)).then(|| id.to_owned())
                });
                let opening = p.retired_opening();
                keep_unread(&path, &p.retired())?;
                let mut result = json!({"key":p.key,"dir":p.root,"branch":life.branch,
                    "local_branch":null,"freed_bytes":0,"trees":[],"salvage":null,
                    "deregistered":false,"marked":p.task.is_some()});
                if p.task.is_some() && !life.unknown {
                    result["life"] = ended_life.into();
                }
                if let Some(opening) = opening {
                    result["opening"] = opening.into();
                }
                if let Some(id) = ask.id {
                    result["id"] = id.into();
                } else if let Some(id) = &earlier_id {
                    result["id"] = id.as_str().into();
                }
                let mut journal = json!({"result":result,
                    "old":old,"files":files,"life":ended_life,"unknown":life.unknown,"opened":life.opened});
                if let Some(prev) = earlier_id
                    && ask.id.is_some_and(|id| id != prev.as_str())
                {
                    journal["ids"] = json!([prev]);
                }
                if let Some(copies) = copies {
                    // Of the files beside the checkouts (`evidence.rs`).
                    journal["result"]["kept"] = copies;
                }
                if p.task.is_none() {
                    let earlier = self.earlier_main(p)?;
                    if !earlier.is_empty() {
                        journal["earlier"] = json!(earlier);
                    }
                }
                journal
            }
        };
        // What was saved before stays the receipt's salvage, with the rest beside it.
        saved.retain(|path| journal["kept"] != **path && journal["result"]["mark"] != **path);
        journal["result"]["rest"] = match saved.is_empty() {
            true => Value::Null,
            false => json!(kept.path()),
        };
        saved.push(kept.path().display().to_string());
        journal["result"]["salvage"] = json!(saved[0]);
        journal["saved"] = json!(saved);
        journal["disposal"] = "keep".into();
        journal["kept"] = json!(kept.path());
        journal["why"] = reason(why).into();
        journal["result"]["local_branch"] = Value::Null;
        self.pin(&clone, &p.root, &p.retired(), &p.kept_trees(self)?)?;
        publish(&path, &journal)?;
        let kept = kept.keep();
        let done = self.finish_place(p).inspect_err(|_| {
            // Only where it is still empty.
            if std::fs::remove_dir(&kept).is_ok() {
                let _ = std::fs::remove_file(note_path(&kept));
            }
        })?;
        self.attach_id(p, done, ask.id)
    }

    /// What a removal whose journal is not whole still says of work that it saved, and of the
    /// branch tip that it was to delete. An earlier version's says nothing of the place
    /// itself. The mark has the same once the journal is deleted. Returns what the receipt is
    /// to name, each file as a journal lists it, and the tip.
    #[allow(clippy::type_complexity)]
    fn saved_before(&self, p: &Place) -> Result<(Vec<String>, Vec<Value>, Option<String>)> {
        let salvage = self.layout.salvage_dir();
        let (mut saved, mut old) = (Vec::new(), None);
        // What is there, but not as it was written.
        let mut damaged = Vec::new();
        for path in [p.journal_path(&p.retired()), p.mark()] {
            let text = read_record(&path).unwrap_or_default();
            let journal: Value = serde_json::from_str(&text).unwrap_or_default();
            if journal["result"]["key"] != p.key || journal["superseded"] == true {
                continue;
            }
            // An empty directory is one that an earlier try did not come to fill.
            let there = |path: &String| {
                let path = Path::new(path);
                path.starts_with(&salvage)
                    && path.symlink_metadata().is_ok_and(|m| {
                        m.is_file() || m.is_dir() && !read_dir(path).is_ok_and(|d| d.is_empty())
                    })
            };
            let listed: Vec<_> = journal["files"].as_array().into_iter().flatten().collect();
            let whole = |path: &String| {
                there(path)
                    && listed
                        .iter()
                        .filter(|file| file["path"] == **path && file["bytes"].is_u64())
                        .all(|file| is_listed(file))
            };
            let mut named = saved_paths(&journal);
            let files: Vec<_> = listed
                .iter()
                .filter_map(|file| Some(file["path"].as_str()?.to_owned()))
                .collect();
            if !named.iter().chain(&files).all(whole) {
                // An index, or a patch that names a staged one or a bundle, may be lost.
                named.extend(files);
            }
            for path in named {
                if !there(&path) || saved.contains(&path) {
                    continue;
                }
                if !whole(&path) {
                    damaged.push(path.clone());
                }
                saved.push(path);
            }
            let tip = journal["old"]
                .as_str()
                .filter(|tip| check_head(tip).is_ok());
            old = old.or(tip.map(str::to_owned));
        }
        let files = saved
            .iter()
            .map(|path| {
                let file = Path::new(path).symlink_metadata().ok();
                let file = file.filter(|m| m.is_file());
                json!({"path":path,"bytes":file.map(|m| m.len())})
            })
            .collect();
        if saved.len() > 1 || !damaged.is_empty() {
            // The receipt names one path: a new index of all that is still there.
            let named = saved.iter().map(|text| {
                let path = PathBuf::from(text);
                let name = path.strip_prefix(&salvage).unwrap_or(&path).display();
                let name = if damaged.contains(text) {
                    format!("damaged: {name}")
                } else {
                    name.to_string()
                };
                (name, path)
            });
            let index = self.write_index(&named.collect())?;
            saved = vec![index.display().to_string()];
        }
        Ok((saved, files, old))
    }

    /// Where a mark that cannot be read goes: a new name, in a directory of its own.
    pub(crate) fn mark_dir(&self, p: &Place) -> Result<PathBuf> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let name = p.root.file_name().unwrap_or_default().to_string_lossy();
        let dir = tempfile::Builder::new()
            .prefix(&format!("mark-{name}-"))
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))?;
        Ok(dir.keep().join("mark.json"))
    }

    /// Whether `dir` is a name that [`Trees::kept_dir`] gives.
    pub(crate) fn is_kept(&self, dir: &Path) -> bool {
        dir.parent() == Some(self.layout.salvage_dir().as_path())
            && dir
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"kept-"))
    }

    /// The last step of a removal that keeps the place, and the bytes that it freed. Until
    /// its rename, a retry repeats it.
    pub(crate) fn set_aside(&self, p: &Place, clone: &Path, journal: &Value) -> Result<u64> {
        let kept = journal["kept"].as_str().map(Path::new);
        let kept = kept
            .filter(|dir| self.is_kept(dir))
            .ok_or_else(|| invalid("the removal journal names no kept place"))?;
        note(kept, &journal["result"], journal)?;
        let now = p.retired();
        let mut freed = 0;
        for tree in p.every(self)? {
            if tree.suffix == Some("gate")
                && let Some(name) = tree.dir.file_name()
            {
                freed += self.discard(&now.join(name), &p.root)?;
            }
        }
        for name in p.reader_names(&now)? {
            freed += self.discard(&now.join(name), &p.root)?;
        }
        Ok(freed + self.move_kept(clone, &p.root, &now, kept, &p.kept_trees(self)?)?)
    }

    /// Delete `dir`, which nobody misses. What cannot go stands aside. An error leaves it, and
    /// then its parent must stay too: nothing of it goes to `salvage/`. Returns the bytes
    /// that are really free.
    fn discard(&self, dir: &Path, beside: &Path) -> Result<u64> {
        if !real_dir(dir).unwrap_or(false) {
            return Ok(0);
        }
        let size = dir_size(dir);
        let Err(why) = self.remove_dir(dir) else {
            return Ok(size);
        };
        tracing::warn!(dir = %dir.display(), "not deleted: {why}");
        let (_, left) = self.put_away(dir, beside)?;
        Ok(size.saturating_sub(left.map_or(0, |left| dir_size(&left))))
    }

    /// Take `dir` out of the way in one rename, to `.left-<name>-*` next to `beside`, and
    /// delete what goes. Returns the bytes freed, and the directory where something is left.
    pub(crate) fn put_away(&self, dir: &Path, beside: &Path) -> Result<(u64, Option<PathBuf>)> {
        let size = dir_size(dir);
        let name = beside.file_name().unwrap_or_default().to_string_lossy();
        let parent = beside.parent().unwrap_or(beside);
        let left = tempfile::Builder::new()
            .prefix(&format!(".left-{name}-"))
            .tempdir_in(parent)
            .map_err(|e| TreeError::io(parent, e))?;
        std::fs::rename(dir, left.path()).map_err(|e| TreeError::io(dir, e))?;
        let left = left.keep();
        match self.remove_dir(&left) {
            Ok(()) => Ok((size, None)),
            Err(e) => {
                tracing::warn!(dir = %left.display(), "left behind: {e}");
                Ok((size.saturating_sub(dir_size(&left)), Some(left)))
            }
        }
    }

    /// A tree that v2 made, where its own salvage refuses for good. The journal beside it
    /// holds the move until it is done: a retry goes on with the same one.
    pub(crate) fn keep_legacy(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
        why: &TreeError,
    ) -> Result<Value> {
        let dir = self.layout.task_dir(seat, task, review)?;
        let kept = self.kept_dir(&dir)?;
        // An earlier try may have saved work and lost the record in the tree since.
        let noted = saved_legacy(&dir);
        let file = read_task(&dir).ok();
        let file = file.or(noted.as_ref().map(|noted| noted.file.clone()));
        let earlier = noted.and_then(|noted| noted.salvage);
        let mut receipt = json!(Removed {
            key: tree_key(&self.host, seat, task, review),
            branch: file.and_then(|file| file.branch),
            dir: dir.clone(),
            local_branch: None,
            freed_bytes: 0,
            salvage: Some(earlier.clone().unwrap_or_else(|| kept.path().to_owned())),
        });
        if earlier.is_some() {
            receipt["rest"] = json!(kept.path());
        }
        let journal = json!({"result":receipt,"kept":kept.path(),"why":reason(why)});
        publish(&beside(&dir, KEEPING), &journal)?;
        let _ = kept.keep();
        self.finish_legacy(task, &dir, &journal)
    }

    /// The journal of a [`Trees::keep_legacy`] of `dir` that stopped.
    pub(crate) fn legacy_journal(&self, dir: &Path) -> Option<Value> {
        let text = read_regular(&beside(dir, KEEPING)).ok()?;
        let journal: Value = serde_json::from_str(&text).ok()?;
        let ours = journal["result"]["dir"] == json!(dir)
            && self.is_kept(Path::new(journal["kept"].as_str()?));
        ours.then_some(journal)
    }

    pub(crate) fn finish_legacy(
        &self,
        task: &TaskKey,
        dir: &Path,
        journal: &Value,
    ) -> Result<Value> {
        let _guard = self.lock_clone(&task.repo)?;
        let clone = self.layout.clone_dir(&task.repo)?;
        let kept = Path::new(journal["kept"].as_str().unwrap_or_default());
        let mut receipt = journal["result"].clone();
        // With the tree in `kept` only the end is missing. What is at `dir` then is newer.
        if real_dir(dir)? && read_dir(kept)?.is_empty() {
            note(kept, &receipt, journal)?;
            let whole = [PathBuf::new()];
            self.pin(&clone, dir, dir, &whole)?;
            receipt["freed_bytes"] = self.move_kept(&clone, dir, dir, kept, &whole)?.into();
        } else {
            self.unpin_kept(&clone)?;
        }
        forget_salvage(dir);
        let path = beside(dir, KEEPING);
        std::fs::remove_file(&path).map_err(|e| TreeError::io(&path, e))?;
        Ok(receipt)
    }

    /// A tree of v2 whose work is saved, and whose removal stops at each retry: the rest of
    /// it stands aside. The receipt names the salvage that was written then.
    pub(crate) fn leave_legacy(&self, seat: &Seat, task: &TaskKey, review: bool) -> Result<Value> {
        let _guard = self.lock_clone(&task.repo)?;
        let dir = self.layout.task_dir(seat, task, review)?;
        let (salvage, file) = saved_legacy(&dir)
            .map(|noted| (noted.salvage, noted.file))
            .unzip();
        let salvage = salvage.flatten();
        let file = read_task(&dir).ok().or(set_aside_record(&dir)).or(file);
        let branch = file.and_then(|file| file.branch);
        let (freed_bytes, left) = self.put_away(&dir, &dir)?;
        let _ = std::fs::remove_file(beside(&dir, REMOVING));
        let mut receipt = json!(Removed {
            key: tree_key(&self.host, seat, task, review),
            dir,
            branch,
            local_branch: None,
            freed_bytes,
            salvage,
        });
        if let Some(left) = left {
            receipt["left"] = json!(left);
        }
        Ok(receipt)
    }

    /// The receipt of a removal that stopped when the tree was gone already.
    pub(crate) fn gone_legacy(&self, seat: &Seat, task: &TaskKey, review: bool) -> Result<Value> {
        let dir = self.layout.task_dir(seat, task, review)?;
        let noted =
            saved_legacy(&dir).ok_or_else(|| TreeError::Refused("gone", "no such tree".into()))?;
        forget_salvage(&dir);
        Ok(json!(Removed {
            key: tree_key(&self.host, seat, task, review),
            dir,
            branch: noted.file.branch,
            local_branch: None,
            freed_bytes: 0,
            salvage: noted.salvage,
        }))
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

    /// Lock the metadata of each checkout that was made below `was` and is now below `now`.
    fn pin(&self, clone: &Path, was: &Path, now: &Path, trees: &[PathBuf]) -> Result<()> {
        for tree in trees {
            let link = was.join(tree).join("src/.git");
            if let Some(meta) = self.metadata(clone, &[link], &now.join(tree).join("src"))? {
                let lock = meta.join("locked");
                if lock.symlink_metadata().is_err() {
                    replace(&lock, PINNED)?;
                }
            }
        }
        Ok(())
    }

    /// Take our lock from each checkout that `free` picks by its registered link.
    fn unpin(&self, clone: &Path, free: impl Fn(&Path) -> bool) -> Result<()> {
        for entry in read_dir(&clone.join("worktrees"))? {
            let meta = entry.path();
            let lock = meta.join("locked");
            if read_regular(&lock).is_ok_and(|text| text == PINNED) && free(&registered(&meta)) {
                std::fs::remove_file(&lock).map_err(|e| TreeError::io(&lock, e))?;
            }
        }
        Ok(())
    }

    /// Unlock what stands in `salvage/`, also after a stop just behind the rename. Without
    /// its link Git would prune the metadata: then the lock stays.
    fn unpin_kept(&self, clone: &Path) -> Result<()> {
        let salvage = self.layout.salvage_dir();
        self.unpin(clone, |link| {
            link.starts_with(&salvage) && link.symlink_metadata().is_ok()
        })
    }

    /// Before the checkouts of `root` are deleted: a move that stopped may have locked them.
    pub(crate) fn unpin_below(&self, clone: &Path, root: &Path) -> Result<()> {
        self.unpin(clone, |link| link.starts_with(root))
    }

    /// Move `now`, a directory that was made as `was`, to `kept` with the checkouts in it.
    /// Every step before the rename can be repeated. Returns the bytes freed.
    fn move_kept(
        &self,
        clone: &Path,
        was: &Path,
        now: &Path,
        kept: &Path,
        trees: &[PathBuf],
    ) -> Result<u64> {
        let mut freed = 0;
        for tree in trees {
            let at = now.join(tree);
            if !real_dir(&at).unwrap_or(false) {
                continue;
            }
            freed += self.discard(&at.join("build"), was)?;
            let links = [was, kept].map(|root| root.join(tree).join("src/.git"));
            if let Some(meta) = self.metadata(clone, &links, &at.join("src"))? {
                replace(&meta.join("gitdir"), &format!("{}\n", links[1].display()))?;
                self.leave_branch(clone, &meta)?;
                self.free_modules(&meta)?;
            }
        }
        std::fs::rename(now, kept).map_err(|e| TreeError::io(now, e))?;
        if let Err(e) = self.unpin_kept(clone) {
            tracing::warn!("a kept checkout stays locked: {e}");
        }
        Ok(freed)
    }

    /// Git's own directory of the checkout whose `.git` is one of `links`. The pointer in
    /// `src` counts only where no other checkout has that directory.
    fn metadata(&self, clone: &Path, links: &[PathBuf], src: &Path) -> Result<Option<PathBuf>> {
        let known: Vec<_> = read_dir(&clone.join("worktrees"))?
            .iter()
            .map(|entry| (registered(&entry.path()), entry.path()))
            .collect();
        if let Some((_, meta)) = known.iter().find(|(link, _)| links.contains(link)) {
            return Ok(Some(meta.clone()));
        }
        let own = git_dir(src);
        Ok(known
            .into_iter()
            .find(|(link, meta)| own.as_ref() == Some(meta) && link.symlink_metadata().is_err())
            .map(|(_, meta)| meta))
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

    /// A submodule's repository names its checkout by a path, which would still lead to the
    /// place. Without it Git takes the directory whose `.git` led to the repository.
    fn free_modules(&self, meta: &Path) -> Result<()> {
        let mut left = vec![meta.join("modules")];
        while let Some(dir) = left.pop() {
            for entry in read_dir(&dir)? {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let module = entry.path();
                let config = module.join("config");
                if !config.is_file()
                    && !(module.join("HEAD").is_file() && module.join("objects").is_dir())
                {
                    // A name with a slash.
                    left.push(module);
                    continue;
                }
                left.push(module.join("modules"));
                for config in [config, module.join("config.worktree")] {
                    if config.symlink_metadata().is_ok() {
                        self.free_module(&module, &config)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn free_module(&self, module: &Path, config: &Path) -> Result<()> {
        let mut lock = config.as_os_str().to_owned();
        lock.push(".lock");
        clear_stale_lock(Path::new(&lock));
        let ask = |args: &[&str]| {
            let file: [&OsStr; 3] = ["config".as_ref(), "--file".as_ref(), config.as_os_str()];
            let args = file.into_iter().chain(args.iter().map(OsStr::new));
            self.git.git.output(self.layout.root(), args)
        };
        let unset = |name: &str| -> Result<()> {
            let set = ask(&["--unset-all", name])?;
            if set.ok {
                return Ok(());
            }
            Err(TreeError::Git {
                args: format!("config --file {} --unset-all {name}", config.display()),
                code: set.code,
                stderr: set.stderr.trim().to_owned(),
            })
        };
        const WORKTREE: [&str; 2] = ["--get", "core.worktree"];
        // Another file can name the place too, and a condition can hide that from us.
        const INCLUDES: [&str; 4] = [
            "-z",
            "--name-only",
            "--get-regexp",
            r"^include(if\..*)?\.path$",
        ];
        let includes = ask(&INCLUDES)?;
        match (ask(&WORKTREE)?.code, includes.code) {
            (Some(1), Some(1)) => return Ok(()),
            (Some(0 | 1), Some(0 | 1)) => {}
            // Git works with no such file either. Its text stays beside it.
            _ => return set_unread(config, module, "config.unread-"),
        }
        if includes.ok {
            // The included files stay where they are, and the directives in this copy.
            let copy = tempfile::Builder::new()
                .prefix("config.includes-")
                .tempfile_in(module)
                .map_err(|e| TreeError::io(module, e))?;
            std::fs::copy(config, copy.path()).map_err(|e| TreeError::io(config, e))?;
            let _ = copy.into_temp_path().keep();
            let names: std::collections::BTreeSet<_> = includes
                .stdout
                .split('\0')
                .filter(|n| !n.is_empty())
                .collect();
            for name in names {
                unset(name)?;
            }
        }
        if ask(&WORKTREE)?.ok {
            unset("core.worktree")?;
        }
        if ask(&WORKTREE)?.code == Some(1) && ask(&INCLUDES)?.code == Some(1) {
            return Ok(());
        }
        Err(invalid("a submodule still names its old checkout"))
    }
}

/// Each place where a removal's journal or mark says that work is saved, the receipt's
/// salvage first.
pub(crate) fn saved_paths(journal: &Value) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    // The rest of the place is named three times, so that a damaged mark still guards it.
    let more = journal["saved"].as_array().into_iter().flatten();
    let more = more.chain([
        &journal["result"]["rest"],
        &journal["kept"],
        &journal["result"]["mark"],
    ]);
    for path in std::iter::once(&journal["result"]["salvage"]).chain(more) {
        if let Some(path) = path.as_str()
            && !paths.iter().any(|known| known == path)
        {
            paths.push(path.to_owned());
        }
    }
    paths
}

/// The files of a salvage as a journal lists them.
pub(crate) fn list(files: &[PathBuf]) -> Result<Vec<Value>> {
    files
        .iter()
        .map(|path| {
            let file = path
                .symlink_metadata()
                .map_err(|e| TreeError::io(path, e))?;
            Ok(json!({"path":path,"bytes":file.len()}))
        })
        .collect()
}

/// Whether a file that a journal lists is still there as it was written.
pub(crate) fn is_listed(file: &Value) -> bool {
    file["path"].as_str().is_some_and(|path| {
        Path::new(path)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && file["bytes"].as_u64() == Some(m.len()))
    })
}

const KEEPING: &str = "keeping";
const REMOVING: &str = "removing";

/// A record of tree's own next to a tree of v2, which no listing takes for one.
fn beside(dir: &Path, what: &str) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!(".{what}.{name}.json"))
}

/// Before a removal of a tree of v2 takes away its record: where its work is saved, and the
/// record, because the one in the tree can go before the rest does. `committed` once the
/// record has left `task.json`: until then the tree is live, and its work can go on.
pub(crate) fn note_salvage(
    dir: &Path,
    salvage: Option<&Path>,
    file: &TaskFile,
    committed: bool,
) -> Result<()> {
    publish(
        &beside(dir, REMOVING),
        &json!({"salvage":salvage,"task":file,"committed":committed}),
    )
}

pub(crate) struct Noted {
    pub salvage: Option<PathBuf>,
    pub file: TaskFile,
}

/// What [`note_salvage`] noted of the removal that stopped in `dir`. It is of this tree by
/// the record that the removal set aside, or where that is gone by its own word.
pub(crate) fn saved_legacy(dir: &Path) -> Option<Noted> {
    if dir.join(TASK_FILE).symlink_metadata().is_ok() {
        return None;
    }
    let text = read_regular(&beside(dir, REMOVING)).ok()?;
    let noted: Value = serde_json::from_str(&text).ok()?;
    let salvage = noted.get("salvage")?.as_str().map(PathBuf::from);
    let file: TaskFile = serde_json::from_value(noted["task"].clone()).ok()?;
    let ours = is_record_of(&file, dir)
        && match read_task_file(&dir.join(REMOVING_FILE)) {
            Ok(own) => own == file,
            Err(_) => noted["committed"] == true,
        };
    ours.then_some(Noted { salvage, file })
}

fn is_record_of(file: &TaskFile, dir: &Path) -> bool {
    let name = layout::task_dir_name(&file.task(), file.review);
    dir.file_name() == Some(OsStr::new(&name))
        && dir.parent().and_then(Path::file_name) == Some(OsStr::new(file.seat.as_str()))
}

/// The record that a removal of the tree in `dir` set aside once its work was saved. One that
/// is damaged, or of another tree, says nothing.
pub(crate) fn set_aside_record(dir: &Path) -> Option<TaskFile> {
    let file = read_task_file(&dir.join(REMOVING_FILE)).ok()?;
    is_record_of(&file, dir).then_some(file)
}

/// Whether the work of the tree in `dir` is saved, so that the rest may go. With the note
/// alone, also beside a damaged record, nothing may be left in `src`: that would be work which the note does not know.
pub(crate) fn legacy_saved(dir: &Path) -> bool {
    dir.join(TASK_FILE).symlink_metadata().is_err()
        && (set_aside_record(dir).is_some() || saved_legacy(dir).is_some() && no_source(dir))
}

pub(crate) fn no_source(dir: &Path) -> bool {
    let src = dir.join("src");
    match src.symlink_metadata() {
        Ok(m) => m.is_dir() && read_dir(&src).is_ok_and(|held| held.is_empty()),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

pub(crate) fn forget_salvage(dir: &Path) {
    let _ = std::fs::remove_file(beside(dir, REMOVING));
}

/// The `.git` that a worktree's metadata names. Empty where that cannot be read.
fn registered(meta: &Path) -> PathBuf {
    let link = read_regular(&meta.join("gitdir")).unwrap_or_default();
    link.trim_end_matches(['\n', '\r']).into()
}

/// Copy a journal that is not whole into `dir`, for whoever reads the kept place. It keeps
/// its name until the next one replaces it: only it may name what was saved before.
fn keep_unread(path: &Path, dir: &Path) -> Result<()> {
    const PREFIX: &str = ".removal.unread-";
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => {
            let copy = tempfile::Builder::new()
                .prefix(PREFIX)
                .tempdir_in(dir)
                .map_err(|e| TreeError::io(dir, e))?;
            std::fs::hard_link(path, copy.path().join("removal.json"))
                .map_err(|e| TreeError::io(path, e))?;
            let _ = copy.keep();
            Ok(())
        }
        // No file replaces a directory, and it says nothing.
        Ok(_) => set_unread(path, dir, PREFIX),
        Err(_) => Ok(()),
    }
}

/// Move what cannot be read, a file or a directory, into a new directory in `dir`.
fn set_unread(path: &Path, dir: &Path, prefix: &str) -> Result<()> {
    let aside = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(dir)
        .map_err(|e| TreeError::io(dir, e))?;
    let name = path.file_name().unwrap_or_default();
    std::fs::rename(path, aside.path().join(name)).map_err(|e| TreeError::io(path, e))?;
    let _ = aside.keep();
    Ok(())
}

fn reason(why: &TreeError) -> String {
    single_line(&why.to_string(), 1024)
}

/// For the person who reads the kept directory: `<kept>.json` beside it, so that no file of
/// the place has to give way.
fn note(kept: &Path, receipt: &Value, journal: &Value) -> Result<()> {
    publish(
        &note_path(kept),
        &json!({"key":receipt["key"],"at":utc_now_stamp(),"branch":receipt["branch"],"why":journal["why"],
            "files":journal["files"]}),
    )
}

fn note_path(kept: &Path) -> PathBuf {
    // `with_extension` would cut a repository's name at its dot.
    let mut path = kept.as_os_str().to_owned();
    path.push(".json");
    path.into()
}

fn replace(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().unwrap_or(path);
    let io = |e| TreeError::io(path, e);
    let mut fresh = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
    std::io::Write::write_all(&mut fresh, text.as_bytes()).map_err(io)?;
    fresh.persist(path).map_err(|e| io(e.error))?;
    Ok(())
}

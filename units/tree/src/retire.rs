//! One preflight and one rename for the entire place. A retired directory is
//! already a tombstone. Retrying remove finishes pruning even after a stop.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

const JOURNAL: &str = ".removal.json";
/// The longest list of files that an answer has. The bridge reads 1 MiB of an answer, and the
/// names alone can be more than that.
const TOLD_BYTES: usize = 64 << 10;

/// The receipt as an answer has it: of a long `kept` only the directory. The removal's record
/// on the disk has the whole list.
fn told(mut receipt: Value) -> Value {
    if let Some(copies) = receipt.get_mut("kept").and_then(Value::as_object_mut)
        && json!(copies).to_string().len() > TOLD_BYTES
    {
        copies.retain(|name, _| name == "dir");
    }
    receipt
}

impl Place {
    /// Where a removal's journal is, with the place at `root`. A task's moves with the
    /// whole place so its permanent mark cannot precede the rename. Main has no tombstone
    /// and its root is the checkout itself, which must stay retryable until the rename.
    pub(crate) fn journal_path(&self, root: &Path) -> PathBuf {
        if self.task.is_some() {
            root.join(JOURNAL)
        } else {
            self.mark()
        }
    }
}

impl Trees {
    /// `remove`: a whole place. With `salvage`, for the operator, each state of the place has
    /// an end: what tree cannot save as patches it keeps whole (`keep.rs`).
    pub(crate) fn remove_place(&self, key: &str, salvage: bool) -> Result<Value> {
        let p = Place::parse(self, key)?;
        if p.suffix.is_some() {
            return Err(invalid("remove takes a whole place"));
        }
        self.past(&p, self.retire(&p, salvage).map(told))
    }

    fn retire(&self, p: &Place, salvage: bool) -> Result<Value> {
        let key = &p.key;
        let _held = self.inspect_lock(&p.root)?;
        if real_dir(&p.retired())? {
            let _guard = self.lock_clone(&p.repo)?;
            if salvage {
                return self.finish_or_keep(p, true);
            }
            let receipt = self.finish_plain(p)?;
            // A plain request may finish an earlier salvage's cleanup, but
            // only the salvage command can return that saved work's path.
            if !receipt["salvage"].is_null() {
                return Err(TreeError::Refused("gone", format!("{key} is gone")));
            }
            return Ok(receipt);
        }
        let removed = p.removed()?;
        if removed {
            // An opening that stopped before its record left the directory empty.
            let _ = std::fs::remove_dir(&p.root);
        }
        if !real_dir(&p.root)? {
            let moved = !p.moving().is_empty();
            if p.task.is_some()
                && (moved && !removed || salvage && (moved || removed && p.life().is_err()))
            {
                // A mark that cannot be read, or a renewal of it that stopped halfway, also
                // after the new mark was there. It is over once the operator hears where the
                // old one is.
                let receipt = match p.renewed() {
                    Some(receipt) => receipt,
                    None => self.renew_mark(p)?,
                };
                if salvage {
                    p.end_renewal()?;
                    return Ok(receipt);
                }
            } else if p.task.is_some() && !removed {
                mkdir(p.root.parent().unwrap())?;
                // With the number of a life left behind, the mark was lost.
                let lost = p.numbered().symlink_metadata().is_ok();
                publish(&p.mark(), &json!({"key":key,"life":0,"unknown":lost}))?;
                if !lost {
                    p.keep_number(0)?;
                }
            }
            return Err(self.gone(p, salvage));
        }
        for tree in p.every(self)? {
            tree.check_user(None)?;
        }
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.layout.clone_dir(&p.repo)?;
        let mut written = Vec::new();
        let surveyed = self.survey(p, &clone, salvage, &mut written);
        if salvage {
            // Whatever the survey needed: without the forge the caller asks again.
            self.forge_answers(p)?;
        }
        let journal = match surveyed {
            Ok(journal) => journal,
            Err(why) if salvage => return self.keep_place(p, &clone, &why, &written),
            Err(why) => return Err(why),
        };
        self.commit_removal(p, &journal)?;
        if salvage {
            return self.finish_or_keep(p, false);
        }
        self.finish_plain(p)
    }

    /// Why there is nothing to remove. A plain request comes at a task's end, where it is
    /// enough that no place is there. The operator's can be one whose first answer was lost:
    /// it hears what that removal did, or that none is known.
    fn gone(&self, p: &Place, salvage: bool) -> TreeError {
        let key = &p.key;
        let gone = || TreeError::Refused("gone", format!("{key} is gone"));
        if !salvage {
            return gone();
        }
        let record: Value = read_record(&p.receipt_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let receipt = &record["result"];
        if receipt["key"] == *key && record["superseded"] != true {
            // From the work root: a home path is masked in an error.
            let kept = &receipt["kept"]["dir"];
            let saved: Vec<_> = [&receipt["salvage"], &receipt["rest"], kept]
                .into_iter()
                .filter_map(|path| path.as_str().map(Path::new))
                .map(|path| path.strip_prefix(self.layout.root()).unwrap_or(path))
                .map(|path| path.display().to_string())
                .collect();
            let what = if saved.is_empty() {
                "saved no work".to_owned()
            } else {
                format!("saved its work in {}", saved.join(" and "))
            };
            let why = format!("{key} is gone: an earlier removal took it and {what}");
            return TreeError::Gone(why, Box::new(told(receipt.clone())));
        }
        // A removal of a place that was never made marks the task too, with no receipt.
        if receipt.is_object() || p.life().map_or(true, |life| life.unknown) {
            return gone();
        }
        TreeError::Refused(
            "no-place",
            format!("there is no place {key}, and no record that one was removed"),
        )
    }

    /// Keep what the finished removal answers, as `receipt` has it now.
    pub(crate) fn keep_receipt(&self, p: &Place, journal: &mut Value, receipt: &Value) {
        if journal["result"] == *receipt {
            return;
        }
        journal["result"] = receipt.clone();
        // The place is gone, and the record from before the cleanup names the saved work.
        if let Err(e) = publish(&p.receipt_path(), journal) {
            tracing::warn!(key = %p.key, "the receipt of a removal is not up to date: {e}");
        }
    }

    /// [`Trees::finish_place`] for a plain request, which hears of no saved mark. The mark
    /// of this removal names it, for `reopen`.
    fn finish_plain(&self, p: &Place) -> Result<Value> {
        let mut receipt = self.finish_place(p)?;
        if let Some(receipt) = receipt.as_object_mut() {
            receipt.remove("mark");
        }
        Ok(receipt)
    }

    /// Whether the forge has the place's repository now. Asked apart from the clone, which
    /// can be what is broken, and whatever step failed.
    fn forge_answers(&self, p: &Place) -> Result<()> {
        let url = self.remote.clone_url_for(&p.repo);
        let args = ["ls-remote", "--heads", "--", &url];
        if self.git.git.output(self.layout.root(), args)?.ok {
            return Ok(());
        }
        Err(TreeError::BranchBlocked(
            "the forge does not answer for the repository; the place is kept".into(),
        ))
    }

    /// The one step of each removal: its journal, then the rename of the whole place.
    pub(crate) fn commit_removal(&self, p: &Place, journal: &Value) -> Result<()> {
        let mark = p.mark();
        // The mark of an earlier removal never stands in for this one's journal.
        if p.task.is_some()
            && let Ok(text) = read_record(&mark)
            && let Ok(mut old) = serde_json::from_str::<Value>(&text)
            && old.is_object()
        {
            old["superseded"] = true.into();
            publish(&mark, &old)?;
        }
        publish(&p.journal_path(&p.root), journal)?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))
    }

    /// Judge each tree of the place, and save its work where `salvage` asks for it. Returns
    /// the removal's journal. `files` gets each file of the salvage, also where a later step
    /// fails.
    fn survey(
        &self,
        p: &Place,
        clone: &Path,
        salvage: bool,
        files: &mut Vec<PathBuf>,
    ) -> Result<Value> {
        let key = &p.key;
        let life = if p.task.is_some() {
            p.life()?
        } else {
            Default::default()
        };
        let trees = p.trees(self)?;
        // A gate tree is scratch: what it holds is never saved.
        let kept_of: Vec<_> = trees
            .iter()
            .filter(|tree| tree.suffix != Some("gate"))
            .map(|tree| tree.dir.clone())
            .collect();
        let mut work = Vec::new();
        let mut tips = None;
        let mut branch = None;
        let mut local = None;
        let mut old = None;
        let mut copies = Vec::new();
        let mut unpublished = Vec::new();
        let mut patches = BTreeMap::new();
        let mut loose = None;
        for tree in trees {
            if tree.suffix.is_some() {
                copies.push(tree.key.clone())
            }
            if tree.suffix == Some("gate") {
                continue;
            }
            let recorded = tree.recorded()?;
            if !recorded && !tree.partial_has_source()? {
                continue;
            }
            let Some(task) = &tree.task else {
                self.clean_head(&tree.dir, &tree.repo)?;
                self.keep_submodule_work(&tree.dir.join("src"))?;
                continue;
            };
            let file = recorded.then(|| tree.file(task)).transpose()?;
            self.verify_checkout(&tree.dir, &tree.repo)?;
            let tip = match &file {
                Some(file) => self.local_tip(clone, file)?,
                None => None,
            };
            if tree.suffix.is_none()
                && let Some(file) = &file
            {
                branch = file.branch.clone();
                if let (Some(b), Some(oid)) = (file.local(), &tip)
                    && self
                        .live_tree_of(clone, &p.repo, b, Some(&tree.dir))?
                        .is_none()
                {
                    old = Some(oid.clone());
                    local = Some(b.to_owned());
                }
            }
            let src = tree.dir.join("src");
            let head = self
                .head_and_state(&src)
                .map_err(TreeError::BranchBlocked)?;
            if tree.suffix.is_none()
                && let Some(file) = &file
            {
                // The unchanged merge of a review stands for the head that it reviews.
                work.push(match &file.head {
                    Some(topic) if file.review && head == file.start => topic.clone(),
                    _ => head.clone(),
                });
                work.extend(tip.clone());
            }
            // The proof covers exactly HEAD. A detached checkout can also
            // own a different local branch tip, which still needs live proof.
            let kept = !salvage && recorded && tree.kept_head(&head);
            let other_tip = tip.as_deref().filter(|oid| *oid != head);
            if (!kept || other_tip.is_some()) && tips.is_none() {
                // Callers retry a failed lookup but park work reported as not-on-forge.
                tips = Some(self.pushed_heads(clone, &tree.repo, "")?.1);
            }
            let tips = tips.as_deref().unwrap_or_default();
            let commits = match (&file, kept, other_tip) {
                (_, true, None) => false,
                (_, true, Some(oid)) => !self.is_pushed(&src, oid, tips)?,
                (Some(file), false, _) => !self.published(&tree.dir, file, &head, tips)?,
                (None, false, _) => !self.partial_pushed(&src, &tree.repo, &head, tips)?,
            };
            if !salvage {
                let mut what = Vec::new();
                if commits {
                    what.push("commit".to_owned());
                }
                let inside = self.submodule_work(&src)?;
                if let Err(why) = self.checkout_is_clean(&src, &head) {
                    if !why.starts_with("submodule ") {
                        what.push("edit".into());
                    } else if inside.is_empty() {
                        what.push(why);
                    }
                }
                what.extend(inside);
                if !what.is_empty() {
                    unpublished.push(format!("{} ({})", tree.key, what.join(" and ")));
                }
                continue;
            }
            self.keep_submodule_work(&src)?;
            // A pristine replay merge needs no bundle. With edits, keep the
            // merge too so the patch has a recoverable base.
            let edits = self
                .check_changes(&src, &head, true)
                .map_err(TreeError::BranchBlocked)?;
            if commits || edits {
                let refs = file
                    .as_ref()
                    .and_then(TaskFile::local)
                    .map(|b| format!("refs/heads/{b}"))
                    .into_iter()
                    .collect::<Vec<_>>();
                if loose.is_none() {
                    // It can refuse the place, so it comes before the first file of the
                    // salvage. The task's own tree is the first: `work` is complete.
                    loose = Some(self.loose_files(p, &kept_of, clone, &work)?);
                }
                let who = Seat::new(tree.suffix.unwrap_or("task"))?;
                let (patch, staged) = self
                    .salvage_tree(
                        &src,
                        &who,
                        task,
                        &tree.dir,
                        &refs,
                        SalvageOrigin::Advertised(tips),
                    )?
                    .ok_or_else(|| invalid("could not save unpublished work"))?;
                let bundle = patch.with_extension("bundle");
                files.push(patch.clone());
                files.extend(staged);
                files.extend(bundle.symlink_metadata().is_ok().then_some(bundle));
                patches.insert(tree.key, patch);
            }
        }
        if !unpublished.is_empty() {
            return Err(TreeError::Refused(
                "not-on-forge",
                format!("work not on forge in {}", unpublished.join(", ")),
            ));
        }
        let saved = self.salvage_path(patches)?;
        // The mark names each file of the salvage: the first can be moved away alone.
        files.extend(saved.clone());
        files.sort();
        files.dedup();
        let files = keep::list(files)?;
        let branch = branch.or(life.branch);
        let mut receipt = json!({"key":key,"dir":p.root,"branch":branch,"local_branch":local,
            "freed_bytes":dir_size(&p.root),"trees":copies,"salvage":saved,
            "deregistered":false,"marked":p.task.is_some()});
        // Last: a place that is kept whole needs no copy of its files.
        if p.task.is_some() {
            let loose = match loose {
                Some(loose) => loose,
                None => self.loose_files(p, &kept_of, clone, &work)?,
            };
            if !loose.is_empty() {
                receipt["kept"] = self.keep_evidence(p, loose)?;
            }
        }
        Ok(
            json!({"result":receipt,"old":old,"life":life.life,"unknown":life.unknown,
            "opened":life.opened,"disposal":"delete",
            "saved":saved.iter().collect::<Vec<_>>(),"files":files}),
        )
    }

    /// Keep v2's patch path for a single tree. For multiple trees return
    /// one index of all the patches, each beside its optional Git bundle.
    fn salvage_path(&self, mut patches: BTreeMap<String, PathBuf>) -> Result<Option<PathBuf>> {
        if patches.len() <= 1 {
            return Ok(patches.pop_first().map(|(_, path)| path));
        }
        self.write_index(&patches).map(Some)
    }

    pub(crate) fn write_index(&self, patches: &BTreeMap<String, PathBuf>) -> Result<PathBuf> {
        let dir = self.layout.salvage_dir();
        let mut index = tempfile::Builder::new()
            .prefix("trees-")
            .suffix(".json")
            .tempfile_in(&dir)
            .map_err(|e| TreeError::io(&dir, e))?;
        serde_json::to_writer_pretty(&mut index, patches).map_err(|source| TreeError::Json {
            path: index.path().to_owned(),
            source,
        })?;
        let (_, path) = index.keep().map_err(|e| TreeError::io(&dir, e.error))?;
        Ok(path)
    }

    /// The record of the removal that retired the place, and where it is.
    pub(crate) fn journal(&self, p: &Place) -> Result<(PathBuf, Value)> {
        // The journal in the directory is always this removal's. Once it is gone the mark has
        // it too, unless that is still the one of an earlier removal.
        let moved = p.journal_path(&p.retired());
        let path = if moved.symlink_metadata().is_ok() {
            moved
        } else {
            p.mark()
        };
        let journal: Value =
            serde_json::from_str(&read_record(&path).map_err(|e| TreeError::io(&path, e))?)
                .map_err(|_| invalid("invalid removal journal"))?;
        if journal["result"]["key"] != p.key {
            return Err(invalid("removal journal names another place"));
        }
        if journal["superseded"] == true || !self.is_whole(p, &journal) {
            return Err(invalid(
                "the removal journal does not say what becomes of the place",
            ));
        }
        Ok((path, journal))
    }

    /// Only its own word deletes or moves the place: what becomes of it, where the work is
    /// and which life ended must agree. What misses a part, as from an earlier version, is
    /// not believed.
    fn is_whole(&self, p: &Place, journal: &Value) -> bool {
        let named = &journal["result"]["salvage"];
        let Some(saved) = journal["saved"].as_array() else {
            return false;
        };
        let disposed = match (journal["disposal"].as_str(), journal["kept"].as_str()) {
            // The files may be the only copy once the place is gone: each patch that an
            // index names, each staged patch and each bundle.
            (Some("delete"), None) => {
                let files = journal["files"].as_array();
                files.is_some_and(|files| {
                    files.iter().all(keep::is_listed)
                        && saved
                            .iter()
                            .all(|path| files.iter().any(|file| file["path"] == *path))
                })
            }
            (Some("keep"), Some(kept)) => {
                // The receipt names the rest apart from what was saved before.
                let rest = &journal["result"]["rest"];
                let told = if saved.len() > 1 {
                    *rest == journal["kept"]
                } else {
                    rest.is_null()
                };
                told && self.is_kept(Path::new(kept)) && saved.last() == Some(&journal["kept"])
            }
            _ => false,
        };
        disposed
            && journal["result"].get("salvage").is_some()
            && saved.first().unwrap_or(&Value::Null) == named
            && journal["unknown"].is_boolean()
            && p.life_agrees(journal)
    }

    /// Requires both the place and clone locks.
    pub(crate) fn finish_place(&self, p: &Place) -> Result<Value> {
        let retired = p.retired();
        let marker = p.mark();
        let (path, mut journal) = self.journal(p)?;
        let keep = journal["disposal"] == "keep";
        // Keep the journal outside the directory before clearing it.
        if path != marker {
            if marker.is_dir() {
                // No file replaces it. The journal names its new place before it moves.
                let to = match journal["result"]["mark"].as_str().map(PathBuf::from) {
                    Some(to) if to.parent().is_some_and(Path::is_dir) && !to.exists() => to,
                    _ => self.mark_dir(p)?,
                };
                journal["result"]["mark"] = json!(to);
                publish(&path, &journal)?;
                std::fs::rename(&marker, &to).map_err(|e| TreeError::io(&marker, e))?;
            }
            publish(&marker, &journal)?;
        }
        let mut receipt = journal["result"].clone();
        if p.task.is_some() {
            // Without the mark this still tells that the place was removed.
            p.keep_number(journal["life"].as_u64().unwrap_or_default())?;
        }
        let clone = self.layout.clone_dir(&p.repo)?;
        if real_dir(&clone)? {
            if !keep {
                self.unpin_below(&clone, &p.root)?;
            }
            let pruned = self
                .git
                .run(&clone, ["worktree", "prune", "--expire", "now"]);
            match pruned {
                // What is kept is locked, and the next tree prunes too.
                Err(e) if keep => tracing::warn!(key = %p.key, "pruning worktrees: {e}"),
                pruned => drop(pruned?),
            }
            if let (Some(branch), Some(old)) =
                (receipt["local_branch"].as_str(), journal["old"].as_str())
            {
                check_branch(branch)?;
                check_head(old)?;
                let name = format!("refs/heads/{branch}");
                if self.has_ref(&clone, &name)?
                    && self.rev(&clone, &name)? == old
                    && self.live_tree_of(&clone, &p.repo, branch, None)?.is_none()
                {
                    self.git
                        .run(&clone, ["update-ref", "--no-deref", "-d", &name, old])?;
                }
            }
        }
        if p.task.is_none() {
            // Main's journal goes with the cleanup.
            publish(&p.receipt_path(), &journal)?;
        }
        if keep {
            receipt["freed_bytes"] = self.set_aside(p, &clone, &journal)?.into();
        } else {
            self.remove_dir(&retired)?;
        }
        self.keep_receipt(p, &mut journal, &receipt);
        if p.task.is_none() {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
        }
        Ok(receipt)
    }
}

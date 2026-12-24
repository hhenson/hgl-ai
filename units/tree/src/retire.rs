//! One preflight and one rename for the entire place. A retired directory is
//! already a tombstone. Retrying remove finishes pruning even after a stop.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

const JOURNAL: &str = ".removal.json";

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
        self.past(&p, self.retire(&p, salvage))
    }

    fn retire(&self, p: &Place, salvage: bool) -> Result<Value> {
        let key = &p.key;
        let _held = self.inspect_lock(&p.root)?;
        if real_dir(&p.retired())? {
            let _guard = self.lock_clone(&p.repo)?;
            if salvage {
                return self.finish_or_keep(p);
            }
            let receipt = self.finish_place(p)?;
            // A plain request may finish an earlier salvage's cleanup, but
            // only the salvage command can return that saved work's path.
            if !receipt["salvage"].is_null() {
                return Err(TreeError::Refused("gone", format!("{key} is gone")));
            }
            return Ok(receipt);
        }
        let removed = p.removed()?;
        if !real_dir(&p.root)? {
            if p.task.is_some() && !removed {
                mkdir(p.root.parent().unwrap())?;
                publish(&p.mark(), &json!({"key":key}))?;
            } else if salvage && p.task.is_some() && p.life().is_err() {
                return self.renew_mark(p);
            }
            return Err(TreeError::Refused("gone", format!("{key} is gone")));
        }
        let mut unread = None;
        for tree in p.every(self)? {
            match tree.check_user(None) {
                Ok(_) => {}
                Err(e) if salvage && !matches!(e, TreeError::Refused(..)) => unread = Some(e),
                Err(e) => return Err(e),
            }
        }
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.layout.clone_dir(&p.repo)?;
        let mut forge_away = false;
        let journal = match unread {
            Some(e) => Err(e),
            None => self.survey(p, &clone, salvage, &mut forge_away),
        };
        let journal = match journal {
            Ok(journal) => journal,
            // Without the forge nothing is known yet: the caller asks again.
            Err(why) if salvage && !forge_away => return self.keep_place(p, &clone, &why),
            Err(why) => return Err(why),
        };
        publish(&p.journal_path(&p.root), &journal)?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))?;
        if salvage {
            return self.finish_or_keep(p);
        }
        self.finish_place(p)
    }

    /// Judge each tree of the place, and save its work where `salvage` asks for it. Returns
    /// the removal's journal. `forge_away` says that an error is only a failed lookup.
    fn survey(
        &self,
        p: &Place,
        clone: &Path,
        salvage: bool,
        forge_away: &mut bool,
    ) -> Result<Value> {
        let key = &p.key;
        let trees = p.trees(self)?;
        let mut tips = None;
        let mut branch = None;
        let mut local = None;
        let mut old = None;
        let mut copies = Vec::new();
        let mut unpublished = Vec::new();
        let mut patches = BTreeMap::new();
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
            // The proof covers exactly HEAD. A detached checkout can also
            // own a different local branch tip, which still needs live proof.
            let kept = !salvage && recorded && tree.kept_head(&head);
            let other_tip = tip.as_deref().filter(|oid| *oid != head);
            if (!kept || other_tip.is_some()) && tips.is_none() {
                // Callers retry a failed lookup but park work reported as not-on-forge.
                let listed = self.pushed_heads(clone, &tree.repo, "");
                *forge_away = listed.is_err();
                tips = Some(listed?.1);
            }
            let tips = tips.as_deref().unwrap_or_default();
            let commits = match (&file, kept, other_tip) {
                (_, true, None) => false,
                (_, true, Some(oid)) => !self.is_pushed(&src, oid, tips)?,
                (Some(file), false, _) => !self.published(&tree.dir, file, &head, tips)?,
                (None, false, _) => !self.partial_pushed(&src, &head, tips)?,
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
                let who = Seat::new(tree.suffix.unwrap_or("task"))?;
                let patch = self
                    .salvage_tree(
                        &src,
                        &who,
                        task,
                        &tree.dir,
                        &refs,
                        SalvageOrigin::Advertised(tips),
                    )?
                    .ok_or_else(|| invalid("could not save unpublished work"))?;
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
        let life = if p.task.is_some() {
            p.life()?
        } else {
            Default::default()
        };
        let branch = branch.or(life.branch);
        let receipt = json!({"key":key,"dir":p.root,"branch":branch,"local_branch":local,
            "freed_bytes":dir_size(&p.root),"trees":copies,"salvage":saved,
            "deregistered":false,"marked":p.task.is_some()});
        Ok(json!({"result":receipt,"old":old,"life":life.life,"opened":life.opened}))
    }

    /// Keep v2's patch path for a single tree. For multiple trees return
    /// one index of all the patches, each beside its optional Git bundle.
    fn salvage_path(&self, mut patches: BTreeMap<String, PathBuf>) -> Result<Option<PathBuf>> {
        if patches.len() <= 1 {
            return Ok(patches.pop_first().map(|(_, path)| path));
        }
        let dir = self.layout.salvage_dir();
        let mut index = tempfile::Builder::new()
            .prefix("trees-")
            .suffix(".json")
            .tempfile_in(&dir)
            .map_err(|e| TreeError::io(&dir, e))?;
        serde_json::to_writer_pretty(&mut index, &patches).map_err(|source| TreeError::Json {
            path: index.path().to_owned(),
            source,
        })?;
        let (_, path) = index.keep().map_err(|e| TreeError::io(&dir, e.error))?;
        Ok(Some(path))
    }

    /// The record of the removal that retired the place, and where it is.
    pub(crate) fn journal(&self, p: &Place) -> Result<(PathBuf, Value)> {
        // A mark can be that of an earlier removal, after which the place was opened
        // again. The journal in the directory is always this one's.
        let moved = p.journal_path(&p.retired());
        let path = if moved.symlink_metadata().is_ok() {
            moved
        } else {
            p.mark()
        };
        let journal: Value =
            serde_json::from_str(&read_regular(&path).map_err(|e| TreeError::io(&path, e))?)
                .map_err(|_| invalid("invalid removal journal"))?;
        if journal["result"]["key"] != p.key {
            return Err(invalid("removal journal names another place"));
        }
        Ok((path, journal))
    }

    /// Requires both the place and clone locks.
    pub(crate) fn finish_place(&self, p: &Place) -> Result<Value> {
        let retired = p.retired();
        let marker = p.mark();
        let (path, journal) = self.journal(p)?;
        let receipt = &journal["result"];
        // Keep the journal outside the directory before clearing it.
        if path != marker {
            publish(&marker, &journal)?;
        }
        let clone = self.layout.clone_dir(&p.repo)?;
        if real_dir(&clone)? {
            self.git
                .run(&clone, ["worktree", "prune", "--expire", "now"])?;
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
        match journal["kept"].as_str() {
            Some(kept) => self.set_aside(p, &clone, Path::new(kept))?,
            None => self.remove_dir(&retired)?,
        }
        if p.task.is_none() {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
        }
        Ok(receipt.clone())
    }
}

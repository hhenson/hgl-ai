//! One preflight and one rename for the entire place. A retired directory is
//! already a tombstone. Retrying remove finishes pruning even after a stop.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

const JOURNAL: &str = ".removal.json";

impl Trees {
    /// `by`: the request that a caller may ask again, and when it was first asked. The
    /// removal keeps its id, so the same request finds its own result and removes no
    /// place of a later life.
    pub(crate) fn retire(
        &self,
        key: &str,
        salvage: bool,
        by: Option<(&str, &str)>,
    ) -> Result<Value> {
        let asked = match by {
            Some((id, at)) => Some((
                Some(id)
                    .filter(|id| hgl_ai_kit::hub::is_id(id))
                    .ok_or_else(|| invalid("--for takes a request's id"))?,
                parse_stamp(at).ok_or_else(|| invalid("--asked takes YYYYMMDDTHHMMSSZ"))?,
            )),
            None => None,
        };
        let p = Place::parse(self, key)?;
        if p.suffix.is_some() {
            return Err(invalid("remove takes a whole place"));
        }
        let _held = self.inspect_lock(&p.root)?;
        if real_dir(&p.retired())? {
            let _guard = self.lock_clone(&p.repo)?;
            let receipt = self.finish_place(&p)?;
            if let Some((id, _)) = asked
                && let Some(own) = p.removed_for(id)?
            {
                return Ok(own);
            }
            // A plain request may finish an earlier salvage's cleanup, but
            // only the salvage command can return that saved work's path.
            if !salvage && !receipt["salvage"].is_null() {
                return Err(TreeError::Refused("gone", format!("{key} is gone")));
            }
            return Ok(receipt);
        }
        if let Some((id, _)) = asked
            && let Some(own) = p.removed_for(id)?
        {
            return Ok(own);
        }
        let removed = p.removed()?;
        if !real_dir(&p.root)? {
            // The way out is for a place that is there. Only a task's end marks one that
            // never was, so that a late request does not make it.
            if salvage && p.task.is_some() && !removed {
                return Err(TreeError::Refused(
                    "gone",
                    format!("{key} is not on this host"),
                ));
            }
            if p.task.is_some() && !removed {
                mkdir(p.root.parent().unwrap())?;
                publish(&p.mark(), &json!({"key":key}))?;
            }
            return Err(TreeError::Refused("gone", format!("{key} is gone")));
        }
        if let Some((_, at)) = asked
            && let Some(opened) = p.opened_since(at)?
        {
            return Err(TreeError::Refused(
                "reopened",
                format!("{key} was opened again at {opened}, after the request"),
            ));
        }
        let trees = p.trees(self)?;
        for tree in &trees {
            tree.check_user(None)?;
        }
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.layout.clone_dir(&p.repo)?;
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
        // The mark names each file of the salvage: the first can be moved away alone.
        let mut files = Vec::new();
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
                Some(file) => self.local_tip(&clone, file)?,
                None => None,
            };
            if tree.suffix.is_none()
                && let Some(file) = &file
            {
                branch = file.branch.clone();
                if let (Some(b), Some(oid)) = (file.local(), &tip)
                    && self
                        .live_tree_of(&clone, &p.repo, b, Some(&tree.dir))?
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
                tips = Some(self.pushed_heads(&clone, &tree.repo, "")?.1);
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
                files.extend(bundle.is_file().then_some(bundle));
                files.extend(staged);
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
        let kept = if p.task.is_some() {
            self.keep_evidence(&p, &kept_of, &clone, &work)?
        } else {
            None
        };
        let life = if p.task.is_some() {
            p.life()?
        } else {
            Default::default()
        };
        let branch = branch.or(life.branch);
        let mut receipt = json!({"key":key,"dir":p.root,"branch":branch,"local_branch":local,
            "freed_bytes":dir_size(&p.root),"trees":copies,"salvage":saved,
            "deregistered":false,"marked":p.task.is_some()});
        if let Some(kept) = kept {
            receipt["kept"] = kept;
        }
        // A task's journal moves with the whole place so its permanent mark
        // cannot precede the rename. Main has no tombstone and its root is
        // the checkout itself, which must stay retryable until the rename.
        let journal = if p.task.is_some() {
            p.root.join(JOURNAL)
        } else {
            p.mark()
        };
        publish(
            &journal,
            &json!({"result":receipt,"old":old,"saved":files,"life":life.life,
                "opened":life.opened,"request":asked.map(|(id, _)| id)}),
        )?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))?;
        self.finish_place(&p)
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

    /// Requires both the place and clone locks.
    pub(crate) fn finish_place(&self, p: &Place) -> Result<Value> {
        let retired = p.retired();
        let marker = p.mark();
        // A mark can be that of an earlier removal, after which the place was opened
        // again. The journal in the directory is always this one's.
        let moved = retired.join(JOURNAL);
        let path = if p.task.is_some() && moved.symlink_metadata().is_ok() {
            moved
        } else {
            marker.clone()
        };
        let journal: Value =
            serde_json::from_str(&read_regular(&path).map_err(|e| TreeError::io(&path, e))?)
                .map_err(|_| invalid("invalid removal journal"))?;
        let receipt = &journal["result"];
        if receipt["key"] != p.key {
            return Err(invalid("removal journal names another place"));
        }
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
        self.remove_dir(&retired)?;
        if p.task.is_none() {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
        }
        Ok(receipt.clone())
    }
}

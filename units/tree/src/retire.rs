//! One preflight and one rename for the entire place. A retired directory is
//! already a tombstone. Retrying remove finishes pruning even after a stop.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

const JOURNAL: &str = ".removal.json";

impl Trees {
    pub(crate) fn retire(&self, key: &str, force: bool) -> Result<Value> {
        let p = Place::parse(self, key)?;
        if p.suffix.is_some() {
            return Err(invalid("remove takes a whole place"));
        }
        let _held = self.inspect_lock(&p.root)?;
        if real_dir(&p.retired())? {
            let _guard = self.lock_clone(&p.repo)?;
            return self.finish_place(&p);
        }
        if !real_dir(&p.root)? {
            if p.task.is_some() && !p.removed()? {
                mkdir(p.root.parent().unwrap())?;
                publish(&p.mark(), &json!({"key":key}))?;
            }
            return Err(TreeError::Refused("gone", format!("{key} is gone")));
        }
        let trees = p.trees(self)?;
        for tree in &trees {
            tree.check_user(None)?;
        }
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.layout.clone_dir(&p.repo)?;
        let mut tips = None;
        let mut branch = None;
        let mut local = None;
        let mut old = None;
        let mut saved = Vec::new();
        let mut copies = Vec::new();
        for tree in trees {
            if tree.suffix.is_some() {
                copies.push(tree.key.clone())
            }
            if tree.suffix == Some("gate") {
                continue;
            }
            let Some(task) = &tree.task else {
                self.clean_head(&tree.dir, &tree.repo)?;
                continue;
            };
            let file = tree.file(task)?;
            self.verify_checkout(&tree.dir, &tree.repo)?;
            if tree.suffix.is_none() {
                branch = file.branch.clone();
                if let Some(b) = file.local() {
                    check_branch(b)?;
                    let name = format!("refs/heads/{b}");
                    if self.has_ref(&clone, &name)?
                        && self
                            .live_tree_of(&clone, &p.repo, b, Some(&tree.dir))?
                            .is_none()
                    {
                        old = Some(self.rev(&clone, &name)?);
                        local = Some(b.to_owned());
                    }
                }
            }
            if force {
                let src = tree.dir.join("src");
                let head = self
                    .head_and_state(&src)
                    .map_err(TreeError::BranchBlocked)?;
                self.check_changes(&src, &head, true)
                    .map_err(TreeError::BranchBlocked)?;
                let refs = file
                    .local()
                    .map(|b| format!("refs/heads/{b}"))
                    .into_iter()
                    .collect::<Vec<_>>();
                let who = Seat::new(tree.suffix.unwrap_or("task"))?;
                if let Some(patch) = self.salvage_tree(&src, &who, task, &tree.dir, &refs, None)? {
                    saved.push(patch);
                }
            } else {
                if tips.is_none() {
                    tips = Some(self.pushed_heads(&clone, &tree.repo, "")?.1)
                }
                self.safe_to_move(&tree.dir, &file, tips.as_ref().unwrap())?;
            }
        }
        let receipt = json!({"key":key,"dir":p.root,"branch":branch,"local_branch":local,
            "freed_bytes":dir_size(&p.root),"trees":copies,"salvage":saved.first(),"salvages":saved,
            "deregistered":false,"marked":p.task.is_some()});
        publish(&p.root.join(JOURNAL), &json!({"result":receipt,"old":old}))?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))?;
        self.finish_place(&p)
    }

    fn finish_place(&self, p: &Place) -> Result<Value> {
        let retired = p.retired();
        let marker = p.mark();
        let path = if marker.exists() {
            marker.clone()
        } else {
            retired.join(JOURNAL)
        };
        let journal: Value =
            serde_json::from_str(&read_regular(&path).map_err(|e| TreeError::io(&path, e))?)
                .map_err(|_| invalid("invalid removal journal"))?;
        let receipt = &journal["result"];
        if receipt["key"] != p.key {
            return Err(invalid("removal journal names another place"));
        }
        // Publish before clearing the directory, including its copy of the journal.
        publish(&marker, &journal)?;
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

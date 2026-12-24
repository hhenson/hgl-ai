//! The submodules of a checkout (hgl-ai#4597). Git keeps each one's repository in the
//! worktree's own directory (`clones/<repo>/worktrees/<name>/modules`), so it goes with the
//! tree. `placed` in it names the last commit that was the pin and that its forge gave or
//! still has: while the submodule stands there without an edit, nobody works in it and it
//! follows the pin. An object that is only in the tree proves nothing.
use super::*;
use crate::place::{invalid, publish, real_dir};
use serde::{Deserialize, Serialize};
use std::path::Component;

const PLACED: &str = "refs/hgl-ai/placed";
/// Every commit that was `placed`, under its own name: a forge can drop a branch since.
const FORGE: &str = "refs/hgl-ai/forge/";
/// To `git rev-list`, what the forge gave.
const PROVED: &str = "--glob=refs/hgl-ai/*";
/// Beside `modules`: the submodule whose first fill has not ended. Nobody had the tree since.
const FILLING: &str = "hgl-ai-filling.json";

/// What to do with a submodule that its user changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fill {
    /// Leave it.
    Worker,
    /// Refuse the tree.
    Copy,
    /// Discard it: a gate tree is the builder's scratch.
    Gate,
}

struct Link {
    path: String,
    pin: String,
}

#[derive(PartialEq, Eq)]
enum Found {
    Empty,
    /// Its repository is one of the worktree's `modules`.
    Own,
    Foreign,
}

#[derive(Serialize, Deserialize)]
struct Filling {
    path: String,
    name: String,
}

/// `text` as a path that stays below the directory it is joined to.
fn below(text: &str) -> Result<&str> {
    let mut parts = Path::new(text).components().peekable();
    if parts.peek().is_some() && parts.all(|c| matches!(c, Component::Normal(_))) {
        Ok(text)
    } else {
        Err(invalid("invalid submodule name or path"))
    }
}

fn named(path: &str, e: TreeError) -> TreeError {
    match e {
        TreeError::BranchBlocked(why) => {
            TreeError::BranchBlocked(format!("submodule {path}: {why}"))
        }
        e => TreeError::Submodule {
            path: path.into(),
            why: e.to_string(),
        },
    }
}

impl Trees {
    /// Put every submodule of `src`, nested ones too, at the commit its index names. A stop
    /// or a failed fetch leaves what the next call finishes. The caller holds the clone lock:
    /// Git keeps the submodules' addresses in the shared clone's configuration.
    pub(crate) fn fill_submodules(&self, src: &Path, how: Fill) -> Result<()> {
        self.fill(src, "", how)
    }

    fn fill(&self, src: &Path, within: &str, how: Fill) -> Result<()> {
        self.drop_unfinished(src)?;
        self.drop_leftovers(src, how)?;
        for link in self.gitlinks(src)? {
            let label = format!("{within}{}", link.path);
            if self.settle(src, &link, how).map_err(|e| named(&label, e))? {
                self.fill(&src.join(&link.path), &format!("{label}/"), how)?;
            }
        }
        Ok(())
    }

    /// Before the checkout moves: a submodule at the present pin, on the forge, may follow
    /// the next one. Its user could have moved it there.
    pub(crate) fn note_submodules(&self, src: &Path) -> Result<()> {
        for link in self.gitlinks(src)? {
            let at = src.join(&link.path);
            if self.found(src, &link.path)? == Found::Own && self.rev(&at, "HEAD")? == link.pin {
                self.sync_address(src, &link)?;
                self.note_placed(&at, &link.pin)?;
                self.note_submodules(&at)?;
            }
        }
        Ok(())
    }

    /// Whether `link` is at its pin now. `false`: its user's change was left.
    fn settle(&self, src: &Path, link: &Link, how: Fill) -> Result<bool> {
        let at = src.join(&link.path);
        let mut found = self.found(src, &link.path)?;
        if found == Found::Foreign && how == Fill::Gate {
            self.clear(src, &link.path)?;
            found = Found::Empty;
        }
        match found {
            Found::Empty => return self.attach(src, link, how),
            Found::Foreign => return left(link, how, "holds files that are not its own"),
            Found::Own => {}
        }
        clear_stale_index_lock(&at);
        self.sync_address(src, link)?;
        if how == Fill::Gate {
            self.git.run(&at, ["reset", "--quiet", "--hard", "HEAD"])?;
            self.git.run(&at, ["clean", "--quiet", "-ffdx"])?;
        }
        let head = self.rev(&at, "HEAD")?;
        if head == link.pin {
            self.note_placed(&at, &head)?;
            return Ok(true);
        }
        if how != Fill::Gate && self.placed(&at)?.as_deref() != Some(&head) {
            return left(link, how, "stands at another commit");
        }
        // Its own paths are still those of a stopped fill in it.
        self.drop_unfinished(&at)?;
        let held = self.has_commit(&at, &link.pin)?;
        if !held {
            let fetch = ["fetch", "--quiet", "--no-recurse-submodules", "origin"];
            self.git.run(&at, fetch)?;
            if !self.has_commit(&at, &link.pin)? {
                self.git
                    .run(&at, fetch.into_iter().chain([link.pin.as_str()]))?;
            }
        }
        self.vacate_submodules(&at, &link.pin, how)?;
        let args = [
            "checkout",
            "--quiet",
            "--no-overwrite-ignore",
            "--detach",
            &link.pin,
        ];
        if let Err(e) = self.git.run(&at, args) {
            // Git moves nothing when an edit is in the way.
            let status = ["status", "--porcelain", "--ignored", "-uall"];
            if how == Fill::Worker && !self.git.run(&at, status)?.is_empty() {
                return left(link, how, "has edits in files that the pin changes");
            }
            return Err(e);
        }
        self.arrived(&at, &link.pin, held)?;
        Ok(true)
    }

    /// Fill an empty directory, from a new clone or from the repository that is still there.
    fn attach(&self, src: &Path, link: &Link, how: Fill) -> Result<bool> {
        let at = src.join(&link.path);
        let name = self
            .module_name(src, &link.path)?
            .ok_or_else(|| invalid("no entry in .gitmodules"))?;
        let module = self.modules(src)?.join(&name);
        let marker = self.filling_file(src)?;
        let fresh = !real_dir(&module)?;
        let mut held = false;
        if fresh {
            let path = link.path.clone();
            publish(&marker, &Filling { path, name })?;
        } else {
            if how != Fill::Gate && self.retained(&module)? {
                return left(link, how, "has staged changes and no directory");
            }
            self.keep_detached(&module, &link.pin)?;
            held = self.has_commit(&module, &link.pin)?;
        }
        self.sync_address(src, link)?;
        self.git.run(
            src,
            [
                "submodule",
                "--quiet",
                "update",
                "--init",
                "--checkout",
                "--no-recommend-shallow",
                "--",
                &format!(":(literal){}", link.path),
            ],
        )?;
        if self.found(src, &link.path)? != Found::Own || self.rev(&at, "HEAD")? != link.pin {
            return Err(invalid("Git did not put it at its commit"));
        }
        if fresh {
            // The clone's own branch, which no one worked on.
            for name in self
                .git
                .run(&at, ["for-each-ref", "--format=%(refname)", "refs/heads"])?
                .lines()
            {
                self.git
                    .run(&at, ["update-ref", "--no-deref", "-d", name])?;
            }
        }
        self.arrived(&at, &link.pin, held)?;
        if fresh {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
        }
        Ok(true)
    }

    /// The checkout moves to `next`. Git would write that commit's files among those of a
    /// submodule whose path they take. Its repository stays.
    pub(crate) fn vacate_submodules(&self, src: &Path, next: &str, how: Fill) -> Result<()> {
        if !self.has_modules(src)? {
            return Ok(());
        }
        for link in self.gitlinks(src)? {
            let args = ["ls-tree", "-z", next, "--", &link.path];
            let there = self.git.run_bytes_env(src, args, &[])?;
            let clean = || {
                self.found(src, &link.path)
                    .is_ok_and(|found| found == Found::Own)
                    && self
                        .submodule_clean(src, &link.path, Some(&link.pin))
                        .is_ok()
            };
            if !there.starts_with(b"160000 ") && (how == Fill::Gate || clean()) {
                self.clear(src, &link.path)?;
            }
        }
        Ok(())
    }

    /// The directory of a submodule was deleted, its repository not: name a commit that only
    /// its detached `HEAD` holds, before `HEAD` moves.
    fn keep_detached(&self, module: &Path, pin: &str) -> Result<()> {
        let on = self
            .git
            .output(module, ["symbolic-ref", "--quiet", "HEAD"])?;
        let Some(head) = self.commit_at(module, "HEAD")? else {
            return Ok(());
        };
        if on.ok || head == pin || self.placed(module)?.as_deref() == Some(&head) {
            return Ok(());
        }
        let name = format!("refs/heads/hgl-ai-kept-{}", &head[..12]);
        self.git
            .run(module, ["update-ref", "--no-deref", &name, &head])?;
        Ok(())
    }

    /// A first fill that stopped left a clone of any state, and nothing of a user's. Only
    /// that clone goes: the path can belong to another commit's files since.
    pub(crate) fn drop_unfinished(&self, src: &Path) -> Result<()> {
        let home = self.home(src)?;
        let Some(Filling { path, name }) = filling(&home)? else {
            return Ok(());
        };
        let module = home.join("modules").join(below(&name)?);
        let at = src.join(below(&path)?);
        let link = at.join(".git");
        if in_place(src, &path)?
            && link.symlink_metadata().is_ok_and(|m| m.is_file())
            && git_dir(&at).map(|dir| lexical(&dir)) == Some(module.clone())
        {
            let tracked =
                self.git
                    .run_bytes_env(src, ["ls-files", "--stage", "-z", "--", &path], &[])?;
            if tracked.is_empty() || tracked.starts_with(b"160000 ") {
                self.clear(src, &path)?;
            } else {
                std::fs::remove_file(&link).map_err(|e| TreeError::io(&link, e))?;
            }
        }
        self.remove_dir(&module)?;
        let marker = home.join(FILLING);
        std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))
    }

    /// Git leaves the directory of a submodule that the new commit no longer has.
    fn drop_leftovers(&self, src: &Path, how: Fill) -> Result<()> {
        if !real_dir(&self.modules(src)?)? {
            return Ok(());
        }
        let args = [
            "status",
            "--porcelain",
            "--no-renames",
            "-uall",
            "-z",
            "--ignore-submodules=all",
        ];
        let status = self.git.run_bytes_env(src, args, &[])?;
        for entry in nul_paths(&status) {
            let Some(path) = entry
                .strip_prefix(b"?? ")
                .and_then(|p| p.strip_suffix(b"/"))
                .and_then(|p| std::str::from_utf8(p).ok())
            else {
                continue;
            };
            if self.found(src, path)? != Found::Own {
                continue;
            }
            if how == Fill::Gate || self.untouched(src, path) {
                self.clear(src, path)?;
            } else if how == Fill::Copy {
                return Err(TreeError::BranchBlocked(format!(
                    "submodule {path}: the commit does not have it, and it has changes"
                )));
            }
        }
        Ok(())
    }

    /// Why a submodule of `src` is not clean. One that has not followed the pin yet is.
    pub(crate) fn submodules_clean(&self, src: &Path) -> std::result::Result<(), String> {
        let text = |e: TreeError| e.to_string();
        if !self.has_modules(src).map_err(text)? && self.gitlinks(src).map_err(text)?.is_empty() {
            return Ok(());
        }
        let stopped = self
            .home(src)
            .and_then(|home| filling(&home))
            .map_err(text)?;
        for link in self.gitlinks(src).map_err(text)? {
            if stopped.as_ref().is_some_and(|f| f.path == link.path) {
                continue;
            }
            self.submodule_clean(src, &link.path, Some(&link.pin))
                .map_err(|why| format!("submodule {}: {why}", link.path))?;
        }
        // Staged work outlives the directory of its submodule.
        for (label, dir) in self.module_dirs(src).map_err(text)? {
            if self.retained(&dir).map_err(text)? {
                return Err(format!("submodule {label}: staged changes"));
            }
        }
        Ok(())
    }

    fn submodule_clean(
        &self,
        src: &Path,
        path: &str,
        pin: Option<&str>,
    ) -> std::result::Result<(), String> {
        let text = |e: TreeError| e.to_string();
        match self.found(src, path).map_err(text)? {
            Found::Empty => return Ok(()),
            Found::Foreign => return Err("holds files that are not its own".into()),
            Found::Own => {}
        }
        let at = src.join(path);
        let head = self.head_and_state(&at)?;
        if pin != Some(&head) && self.placed(&at).map_err(text)?.as_deref() != Some(&head) {
            return Err("stands at another commit".into());
        }
        self.checkout_is_clean(&at, &head)
    }

    /// A submodule where tree left it, with no edit.
    pub(crate) fn untouched(&self, src: &Path, path: &str) -> bool {
        self.found(src, path).is_ok_and(|f| f == Found::Own)
            && self.submodule_clean(src, path, None).is_ok()
    }

    /// Whether a submodule's repository has work that its forge lacks. All its own refs
    /// count, and the forge is asked only about commits that tree did not place.
    fn unpublished(&self, dir: &Path) -> Result<bool> {
        let mut commits = std::collections::BTreeSet::new();
        let mut others = Vec::new();
        let args = [
            "for-each-ref",
            "--format=%(objecttype) %(objectname) %(refname)",
        ];
        for line in self.git.run(dir, args)?.lines() {
            let mut fields = line.splitn(3, ' ');
            let (Some(kind), Some(oid), Some(name)) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(invalid("unreadable list of refs"));
            };
            if name.starts_with("refs/remotes/") || name.starts_with("refs/hgl-ai/") {
                continue;
            }
            match kind {
                "commit" => drop(commits.insert(oid.to_owned())),
                // An annotated tag, perhaps of another tag, counts by its commit.
                "tag" => match self.peeled(dir, oid)? {
                    Some(commit) => drop(commits.insert(commit)),
                    None => others.push(oid.to_owned()),
                },
                _ => others.push(oid.to_owned()),
            }
        }
        commits.extend(self.commit_at(dir, "HEAD")?);
        let mut own = Vec::new();
        for oid in commits {
            if !self.is_pushed(dir, &oid, &[PROVED.into()])? {
                own.push(oid);
            }
        }
        let commits = own;
        if commits.is_empty() && others.is_empty() {
            return Ok(false);
        }
        let (_, tips) = self.advertised(dir, "origin", None)?;
        if others.iter().any(|oid| !tips.contains(oid)) {
            return Ok(true);
        }
        for oid in commits {
            if !self.is_pushed(dir, &oid, &tips)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// All work in the submodules of `src` that would go with it, also in one that the
    /// present commit does not have or whose directory is gone.
    pub(crate) fn submodule_work(&self, src: &Path) -> Result<Vec<String>> {
        let mut work = std::collections::BTreeSet::new();
        self.foreign_files(src, "", &mut work)?;
        if !self.has_modules(src)? {
            return Ok(work.into_iter().collect());
        }
        let dirs = self.module_dirs(src)?;
        for (label, dir) in &dirs {
            if self.retained(dir).map_err(|e| named(label, e))? {
                work.insert(format!("edit in submodule {label}"));
            }
            if self.unpublished(dir).map_err(|e| named(label, e))? {
                work.insert(format!("commit in submodule {label}"));
            }
        }
        for (at, dir) in self.module_checkouts(src)? {
            let label = at.strip_prefix(src).unwrap_or(&at).display().to_string();
            let status = [
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=all",
            ];
            // A state that Git cannot tell keeps the tree.
            let clean = dirs.iter().any(|(_, known)| *known == dir)
                && self.no_hidden_edits(&at).is_ok()
                && self.pinned(&at, &status).is_ok_and(|s| s.is_empty());
            if !clean {
                work.insert(format!("edit in submodule {label}"));
            }
        }
        Ok(work.into_iter().collect())
    }

    /// Refuse to delete a checkout whose submodules hold work: salvage reads only the
    /// repository itself.
    pub(crate) fn keep_submodule_work(&self, src: &Path) -> Result<()> {
        let work = self.submodule_work(src)?;
        if work.is_empty() {
            return Ok(());
        }
        Err(TreeError::BranchBlocked(format!(
            "{} cannot be salvaged; the tree is kept",
            work.join(" and ")
        )))
    }

    /// What stands where a submodule belongs, and is no checkout of it.
    fn foreign_files(
        &self,
        src: &Path,
        within: &str,
        work: &mut std::collections::BTreeSet<String>,
    ) -> Result<()> {
        for link in self.gitlinks(src)? {
            let label = format!("{within}{}", link.path);
            match self.found(src, &link.path)? {
                Found::Empty => {}
                Found::Foreign => {
                    let stopped = filling(&self.home(src)?)?;
                    if stopped.is_none_or(|f| f.path != link.path) {
                        work.insert(format!("files in the place of submodule {label}"));
                    }
                }
                Found::Own => {
                    // Its forge is the one that .gitmodules names, whatever was set since.
                    self.sync_address(src, &link)?;
                    self.foreign_files(&src.join(&link.path), &format!("{label}/"), work)?;
                }
            }
        }
        Ok(())
    }

    /// Every directory below `src` that is a checkout of one of its submodules, found by its
    /// `.git` file: Git may ignore it, or no longer know its path.
    fn module_checkouts(&self, src: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
        let modules = self.modules(src)?;
        let stopped = self.unfinished(&self.home(src)?)?;
        let mut found = Vec::new();
        let mut left = vec![src.to_path_buf()];
        while let Some(dir) = left.pop() {
            for entry in std::fs::read_dir(&dir).map_err(|e| TreeError::io(&dir, e))? {
                let entry = entry.map_err(|e| TreeError::io(&dir, e))?;
                let path = entry.path();
                let kind = entry.file_type().map_err(|e| TreeError::io(&path, e))?;
                if entry.file_name() != ".git" {
                    if kind.is_dir() {
                        left.push(path);
                    }
                } else if kind.is_file()
                    && let Some(repository) = git_dir(&dir).map(|dir| lexical(&dir))
                    && repository.starts_with(&modules)
                    && !stopped.contains(&repository)
                {
                    found.push((dir.clone(), repository));
                }
            }
        }
        Ok(found)
    }

    /// An index that differs from `HEAD`, or an operation that has not ended. Neither needs
    /// the submodule's directory.
    fn retained(&self, dir: &Path) -> Result<bool> {
        if clean::IN_PROGRESS
            .iter()
            .any(|name| dir.join(name).exists())
        {
            return Ok(true);
        }
        if !dir.join("index").exists() {
            return Ok(false);
        }
        if self.commit_at(dir, "HEAD")?.is_none() {
            return Ok(!self.git.run(dir, ["ls-files"])?.is_empty());
        }
        let args = [
            "diff-index",
            "--cached",
            "--quiet",
            "--ignore-submodules=none",
            "HEAD",
            "--",
        ];
        let out = self.git.output(dir, args)?;
        match out.code {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            code => Err(TreeError::Git {
                args: "diff-index --cached HEAD".into(),
                code,
                stderr: out.stderr.trim().to_owned(),
            }),
        }
    }

    pub(crate) fn has_modules(&self, src: &Path) -> Result<bool> {
        real_dir(&self.modules(src)?)
    }

    fn modules(&self, src: &Path) -> Result<PathBuf> {
        Ok(self.home(src)?.join("modules"))
    }

    fn filling_file(&self, src: &Path) -> Result<PathBuf> {
        Ok(self.home(src)?.join(FILLING))
    }

    fn home(&self, src: &Path) -> Result<PathBuf> {
        self.git
            .checkout_git_dir(src)?
            .ok_or_else(|| invalid("missing checkout"))
    }

    /// The repositories of stopped first fills below `home`.
    fn unfinished(&self, home: &Path) -> Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut left = vec![home.to_path_buf()];
        while let Some(home) = left.pop() {
            if let Some(f) = filling(&home)? {
                found.push(home.join("modules").join(below(&f.name)?));
            }
            let mut dirs = vec![home.join("modules")];
            while let Some(dir) = dirs.pop() {
                for path in sub_dirs(&dir)? {
                    if path.join("HEAD").is_file() {
                        left.push(path);
                    } else {
                        dirs.push(path);
                    }
                }
            }
        }
        Ok(found)
    }

    /// Every submodule repository of the worktree with its path of names, and each further
    /// worktree of one. A stopped first fill is none.
    fn module_dirs(&self, src: &Path) -> Result<Vec<(String, PathBuf)>> {
        let home = self.home(src)?;
        let stopped = self.unfinished(&home)?;
        let mut found = Vec::new();
        let mut left = vec![(String::new(), home.join("modules"))];
        while let Some((within, dir)) = left.pop() {
            for path in sub_dirs(&dir)? {
                if stopped.contains(&path) {
                    continue;
                }
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let label = format!("{within}{name}");
                if path.join("HEAD").is_file() {
                    for inner in ["modules", "worktrees"] {
                        left.push((format!("{label}/"), path.join(inner)));
                    }
                    found.push((label, path));
                } else {
                    left.push((format!("{label}/"), path));
                }
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    fn gitlinks(&self, src: &Path) -> Result<Vec<Link>> {
        let listed = self
            .git
            .run_bytes_env(src, ["ls-files", "--stage", "-z"], &[])?;
        // An unmerged entry has no one commit; its stage is not 0.
        nul_paths(&listed)
            .filter_map(|entry| entry.strip_prefix(b"160000 "))
            .filter_map(|entry| {
                let text = std::str::from_utf8(entry)
                    .map_err(|_| invalid("a submodule's path is not UTF-8"));
                match text {
                    Ok(text) => text.split_once(" 0\t").map(|(pin, path)| {
                        check_head(pin)?;
                        Ok(Link {
                            path: below(path)?.into(),
                            pin: pin.into(),
                        })
                    }),
                    Err(e) => Some(Err(e)),
                }
            })
            .collect()
    }

    fn module_name(&self, src: &Path, path: &str) -> Result<Option<String>> {
        let args = [
            "config",
            "--file",
            ".gitmodules",
            "-z",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ];
        let out = self.git.output(src, args)?;
        out.stdout
            .split('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .filter(|(_, value)| value.trim_end_matches('/') == path)
            .find_map(|(key, _)| key.strip_prefix("submodule.")?.strip_suffix(".path"))
            .map(|name| below(name).map(str::to_owned))
            .transpose()
    }

    /// Follow the address in `.gitmodules`. Git does nothing for one not yet known.
    fn sync_address(&self, src: &Path, link: &Link) -> Result<()> {
        if self.module_name(src, &link.path)?.is_some() {
            let path = format!(":(literal){}", link.path);
            self.git
                .run(src, ["submodule", "--quiet", "sync", "--", &path])?;
        }
        Ok(())
    }

    /// What is at `path` in `src`, before any Git command runs in it.
    fn found(&self, src: &Path, path: &str) -> Result<Found> {
        let at = src.join(path);
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(Found::Foreign),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Empty),
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Ok(Found::Foreign),
            Err(e) => return Err(TreeError::io(&at, e)),
        }
        if !in_place(src, path)? {
            return Ok(Found::Foreign);
        }
        let link = at.join(".git");
        match link.symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Ok(Found::Foreign),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut held = std::fs::read_dir(&at).map_err(|e| TreeError::io(&at, e))?;
                return Ok(match held.next() {
                    None => Found::Empty,
                    Some(_) => Found::Foreign,
                });
            }
            Err(e) => return Err(TreeError::io(&link, e)),
        }
        let modules = self.modules(src)?;
        Ok(match self.git.checkout_git_dir(&at)? {
            Some(dir) if dir != modules && dir.starts_with(&modules) => Found::Own,
            _ => Found::Foreign,
        })
    }

    /// Remove what is at `path`. It leaves by one rename, so a stop leaves no half of it.
    fn clear(&self, src: &Path, path: &str) -> Result<()> {
        let at = src.join(path);
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => {
                let aside = self.home(src)?.join("hgl-ai-dropped");
                self.remove_dir(&aside)?;
                std::fs::rename(&at, &aside).map_err(|e| TreeError::io(&at, e))?;
                self.remove_dir(&aside)
            }
            Ok(_) => std::fs::remove_file(&at).map_err(|e| TreeError::io(&at, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(TreeError::io(&at, e)),
        }
    }

    fn placed(&self, at: &Path) -> Result<Option<String>> {
        self.commit_at(at, PLACED)
    }

    fn set_placed(&self, at: &Path, commit: &str) -> Result<()> {
        for name in [&format!("{FORGE}{commit}"), PLACED] {
            self.git
                .run(at, ["update-ref", "--no-deref", name, commit])?;
        }
        Ok(())
    }

    /// `held`: the commit was in the repository before the forge was asked for it.
    fn arrived(&self, at: &Path, commit: &str, held: bool) -> Result<()> {
        if held {
            self.note_placed(at, commit)
        } else {
            self.set_placed(at, commit)
        }
    }

    /// Record `commit` only on the forge's word. Without it the submodule still stands at
    /// its pin, and its commits count as its user's.
    fn note_placed(&self, at: &Path, commit: &str) -> Result<()> {
        if self.placed(at)?.as_deref() == Some(commit) {
            return Ok(());
        }
        let proved = || -> Result<bool> {
            if self.is_pushed(at, commit, &[PROVED.into()])? {
                return Ok(true);
            }
            let (_, tips) = self.advertised(at, "origin", None)?;
            self.is_pushed(at, commit, &tips)
        };
        match proved() {
            Ok(true) => self.set_placed(at, commit),
            Ok(false) => Ok(()),
            Err(e) => {
                tracing::warn!(at = %at.display(), "no proof of a submodule's commit: {e}");
                Ok(())
            }
        }
    }

    /// The commit that the tag object `oid` names in the end.
    fn peeled(&self, at: &Path, oid: &str) -> Result<Option<String>> {
        let object = self
            .git
            .run(at, ["rev-parse", "--verify", &format!("{oid}^{{}}")])?;
        let object = object.trim();
        let kind = self.git.run(at, ["cat-file", "-t", object])?;
        Ok((kind.trim() == "commit").then(|| object.to_owned()))
    }

    /// `None` where `name` is absent or unborn.
    fn commit_at(&self, at: &Path, name: &str) -> Result<Option<String>> {
        let name = format!("{name}^{{commit}}");
        let out = self
            .git
            .output(at, ["rev-parse", "--verify", "--quiet", &name])?;
        match out.code {
            Some(0) => Ok(Some(out.stdout.trim().to_owned())),
            Some(1) => Ok(None),
            code => Err(TreeError::Git {
                args: format!("rev-parse --verify {name}"),
                code,
                stderr: out.stderr.trim().to_owned(),
            }),
        }
    }
}

fn left(link: &Link, how: Fill, why: &str) -> Result<bool> {
    if how == Fill::Worker {
        tracing::info!(path = %link.path, %why, "left a submodule to its user");
        return Ok(false);
    }
    Err(TreeError::BranchBlocked(why.into()))
}

fn filling(home: &Path) -> Result<Option<Filling>> {
    let path = home.join(FILLING);
    match read_regular(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|source| TreeError::Json { path, source }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(&path, e)),
    }
}

/// Whether no part of `path` below `src` is a link. `false` where nothing is there.
fn in_place(src: &Path, path: &str) -> Result<bool> {
    let real = src.canonicalize().map_err(|e| TreeError::io(src, e))?;
    Ok(src
        .join(path)
        .canonicalize()
        .is_ok_and(|at| at == real.join(path)))
}

/// `path` without `.` and `..`, which a broken repository's address can still have.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => drop(out.pop()),
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}

fn sub_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    if real_dir(dir)? {
        for entry in std::fs::read_dir(dir).map_err(|e| TreeError::io(dir, e))? {
            let entry = entry.map_err(|e| TreeError::io(dir, e))?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|e| TreeError::io(&path, e))?
                .is_dir()
            {
                found.push(path);
            }
        }
    }
    Ok(found)
}

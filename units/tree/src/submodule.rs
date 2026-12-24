//! The submodules of a checkout (hgl-ai#4597). Git keeps each one's repository in the
//! worktree's own directory (`clones/<repo>/worktrees/<name>/modules`), so it goes with the
//! tree. `placed` in it names the last commit that was both the pin and on the forge: while
//! the submodule stands there without an edit, nobody works in it and it follows the pin.
use super::*;
use crate::place::{invalid, publish, real_dir};
use serde::{Deserialize, Serialize};
use std::path::Component;

const PLACED: &str = "refs/hgl-ai/placed";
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
            self.clear(&at)?;
            found = Found::Empty;
        }
        match found {
            Found::Empty => return self.first_fill(src, link).map(|()| true),
            Found::Foreign => return left(link, how, "holds files that are not its own"),
            Found::Own => {}
        }
        clear_stale_index_lock(&at);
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
        if !self.has_commit(&at, &link.pin)? {
            self.sync_address(src, link)?;
            let fetch = ["fetch", "--quiet", "--no-recurse-submodules", "origin"];
            self.git.run(&at, fetch)?;
            if !self.has_commit(&at, &link.pin)? {
                self.git
                    .run(&at, fetch.into_iter().chain([link.pin.as_str()]))?;
            }
        }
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
        self.set_placed(&at, &link.pin)?;
        Ok(true)
    }

    fn first_fill(&self, src: &Path, link: &Link) -> Result<()> {
        let at = src.join(&link.path);
        let name = self
            .module_name(src, &link.path)?
            .ok_or_else(|| invalid("no entry in .gitmodules"))?;
        let module = self.modules(src)?.join(&name);
        let marker = self.filling_file(src)?;
        let fresh = !real_dir(&module)?;
        if fresh {
            let path = link.path.clone();
            publish(&marker, &Filling { path, name })?;
        } else {
            self.keep_detached(&module, &link.pin)?;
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
        self.set_placed(&at, &link.pin)?;
        if fresh {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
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

    /// A first fill that stopped left a clone of any state, and nothing of a user's.
    fn drop_unfinished(&self, src: &Path) -> Result<()> {
        let Some(Filling { path, name }) = self.filling(src)? else {
            return Ok(());
        };
        self.clear(&src.join(below(&path)?))?;
        self.remove_dir(&self.modules(src)?.join(below(&name)?))?;
        let marker = self.filling_file(src)?;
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
                self.remove_dir(&src.join(path))?;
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
        let links = self.gitlinks(src).map_err(|e| e.to_string())?;
        if links.is_empty() {
            return Ok(());
        }
        let filling = self.filling(src).map_err(|e| e.to_string())?;
        for link in links {
            if filling.as_ref().is_some_and(|f| f.path == link.path) {
                continue;
            }
            self.submodule_clean(src, &link.path, Some(&link.pin))
                .map_err(|why| format!("submodule {}: {why}", link.path))?;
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

    /// The submodules that hold a commit which is not on their forge, also those whose
    /// directory is gone. The forge is asked only about commits that tree did not place.
    pub(crate) fn submodule_commits(&self, src: &Path) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for (label, dir) in self.module_dirs(src)? {
            let work = || -> Result<bool> {
                let args = [
                    "for-each-ref",
                    "--format=%(objectname)",
                    "refs/heads",
                    "refs/stash",
                ];
                let mut commits: Vec<String> = self
                    .git
                    .run(&dir, args)?
                    .lines()
                    .map(str::to_owned)
                    .collect();
                commits.extend(self.commit_at(&dir, "HEAD")?);
                let placed: Vec<_> = self.placed(&dir)?.into_iter().collect();
                let mut own = Vec::new();
                for oid in commits {
                    if !self.is_pushed(&dir, &oid, &placed)? {
                        own.push(oid);
                    }
                }
                if own.is_empty() {
                    return Ok(false);
                }
                let (_, tips) = self.advertised(&dir, "origin", "")?;
                for oid in own {
                    if !self.is_pushed(&dir, &oid, &tips)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if work().map_err(|e| named(&label, e))? {
                found.push(label);
            }
        }
        Ok(found)
    }

    /// Refuse to delete a checkout whose submodules hold work: salvage reads only the
    /// repository itself.
    pub(crate) fn keep_submodule_work(&self, src: &Path) -> Result<()> {
        let mut held = self.submodule_commits(src)?;
        self.submodule_edits(src, "", &mut held)?;
        if held.is_empty() {
            return Ok(());
        }
        held.sort_unstable();
        held.dedup();
        Err(TreeError::BranchBlocked(format!(
            "work in submodule {} is not on its forge and cannot be salvaged; the tree is kept",
            held.join(", ")
        )))
    }

    fn submodule_edits(&self, src: &Path, within: &str, held: &mut Vec<String>) -> Result<()> {
        for link in self.gitlinks(src)? {
            let label = format!("{within}{}", link.path);
            let at = src.join(&link.path);
            match self.found(src, &link.path)? {
                Found::Empty => continue,
                Found::Foreign => {
                    held.push(label);
                    continue;
                }
                Found::Own => {}
            }
            let args = [
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=all",
            ];
            if !self.git.run(&at, args)?.is_empty() {
                held.push(label.clone());
            }
            self.submodule_edits(&at, &format!("{label}/"), held)?;
        }
        Ok(())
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

    fn filling(&self, src: &Path) -> Result<Option<Filling>> {
        let path = self.filling_file(src)?;
        match read_regular(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|source| TreeError::Json { path, source }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(TreeError::io(&path, e)),
        }
    }

    /// Every submodule repository of the worktree, with its path of names.
    fn module_dirs(&self, src: &Path) -> Result<Vec<(String, PathBuf)>> {
        let mut found = Vec::new();
        let mut left = vec![(String::new(), self.modules(src)?)];
        while let Some((within, dir)) = left.pop() {
            for entry in read_dir(&dir)? {
                let path = entry.path();
                if !entry
                    .file_type()
                    .map_err(|e| TreeError::io(&path, e))?
                    .is_dir()
                {
                    continue;
                }
                let label = format!("{within}{}", entry.file_name().to_string_lossy());
                if path.join("HEAD").is_file() {
                    left.push((format!("{label}/"), path.join("modules")));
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

    /// Follow a changed address in `.gitmodules`. Git does nothing for one not yet known.
    fn sync_address(&self, src: &Path, link: &Link) -> Result<()> {
        let path = format!(":(literal){}", link.path);
        self.git
            .run(src, ["submodule", "--quiet", "sync", "--", &path])?;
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
        let real = |p: &Path| p.canonicalize().map_err(|e| TreeError::io(p, e));
        if real(&at)? != real(src)?.join(path) {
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

    fn clear(&self, at: &Path) -> Result<()> {
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => self.remove_dir(at),
            Ok(_) => std::fs::remove_file(at).map_err(|e| TreeError::io(at, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(TreeError::io(at, e)),
        }
    }

    fn placed(&self, at: &Path) -> Result<Option<String>> {
        self.commit_at(at, PLACED)
    }

    fn set_placed(&self, at: &Path, commit: &str) -> Result<()> {
        self.git
            .run(at, ["update-ref", "--no-deref", PLACED, commit])
            .map(|_| ())
    }

    fn note_placed(&self, at: &Path, commit: &str) -> Result<()> {
        if self.placed(at)?.as_deref() == Some(commit) {
            return Ok(());
        }
        let args = [
            "rev-list",
            "--max-count=1",
            commit,
            "--not",
            "--remotes=origin",
        ];
        if self.git.run(at, args)?.is_empty() {
            self.set_placed(at, commit)?;
        }
        Ok(())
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

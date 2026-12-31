//! The submodules of a checkout (hgl-ai#4597). Git keeps each one's repository in the
//! worktree's own directory (`clones/<repo>/worktrees/<name>/modules`), so it goes with the
//! tree. `placed` in it names the last commit that was the pin and that its forge gave or
//! still has: while the submodule stands there without an edit, nobody works in it and it
//! follows the pin. An object that is only in the tree proves nothing.
use super::*;
use crate::clean::{Judged, Unclean};
use crate::place::{invalid, publish, real_dir};
use crate::restore::TIPS_PER_COMMAND;
use serde::{Deserialize, Serialize};
use std::path::Component;

const PLACED: &str = "refs/hgl-ai/placed";
/// Every commit that was `placed`, under its own name: a forge can drop a branch since. No
/// other ref here is a proof, whatever its name.
const FORGE: &str = "refs/hgl-ai/forge/";
/// Beside `modules`: the submodule whose first fill has not ended. Nobody had the tree since.
const FILLING: &str = "hgl-ai-filling.json";
/// Beside `modules`: the directories that a move of the checkout replaces, until it ends.
const ASIDE: &str = "hgl-ai-aside";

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

const NO_ENTRY: &str = "no entry in .gitmodules";
const NO_ADDRESS: &str = "no address in .gitmodules";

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

struct Ref {
    kind: String,
    oid: String,
    name: String,
}

impl Ref {
    /// Tree writes such a ref only on the forge's word, and names it by its commit.
    fn recorded(&self) -> bool {
        self.kind == "commit" && self.name.strip_prefix(FORGE) == Some(&self.oid)
    }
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
                if self.unnamed(src, &link)?.is_some() {
                    // Nor can the addresses of those in it be resolved.
                    continue;
                }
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
        let unnamed = self.unnamed(src, link)?;
        if unnamed.is_none() {
            self.sync_address(src, link)?;
        }
        if how == Fill::Gate {
            self.git.run(&at, ["reset", "--quiet", "--hard", "HEAD"])?;
            self.git.run(&at, ["clean", "--quiet", "-ffdx"])?;
        }
        let head = self.rev(&at, "HEAD")?;
        if head == link.pin {
            return match unnamed {
                None => self.note_placed(&at, &head).map(|()| true),
                // The worker can have to repair .gitmodules. Nothing is fetched or proved,
                // here or in those below, whose addresses can be relative to this one.
                Some(why) if how == Fill::Worker => left(link, how, why),
                Some(why) => Err(invalid(why)),
            };
        }
        if how != Fill::Gate && self.placed(&at)?.as_deref() != Some(&head) {
            return left(link, how, "stands at another commit");
        }
        if let Some(why) = unnamed {
            return Err(invalid(why));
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
        let args = [
            "checkout",
            "--quiet",
            "--no-overwrite-ignore",
            "--detach",
            &link.pin,
        ];
        let moved = self.vacating(&at, &[&link.pin], how, || self.git.run(&at, args));
        if let Err(e) = moved {
            // Git moves nothing when an edit is in the way.
            let status = ["status", "--porcelain", "-z", "--ignored", "-uall"];
            if how == Fill::Worker && !self.git.run_bytes_env(&at, status, &[])?.is_empty() {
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
            .ok_or_else(|| invalid(NO_ENTRY))?;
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
                &literal(&link.path),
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

    /// Run `go`, which moves the checkout to each of `nexts` in turn. Git would write their
    /// files among those of a submodule whose path they take, also of one that the present
    /// commit does not have: such a directory stands aside, and comes back as it was if `go`
    /// fails. Its repository stays.
    pub(crate) fn vacating<T>(
        &self,
        src: &Path,
        nexts: &[&str],
        how: Fill,
        go: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if !self.has_modules(src)? {
            return go();
        }
        self.drop_unfinished(src)?;
        let aside = self.home(src)?.join(ASIDE);
        self.remove_dir(&aside)?;
        let mut moved = Vec::new();
        let done = self
            .vacate(src, nexts, how, &aside, &mut moved)
            .and_then(|()| go());
        let mut settled = true;
        if done.is_err() {
            for (path, kept) in &moved {
                if let Err(e) = put_back(src, path, kept) {
                    settled = false;
                    tracing::warn!(%path, kept = %kept.display(), "putting a submodule back: {e}");
                }
            }
        }
        if settled && let Err(e) = self.remove_dir(&aside) {
            // The next move clears it.
            tracing::warn!(aside = %aside.display(), "clearing replaced submodules: {e}");
        }
        done
    }

    /// Move each directory that must go to `aside`, and name it in `moved`.
    fn vacate(
        &self,
        src: &Path,
        nexts: &[&str],
        how: Fill,
        aside: &Path,
        moved: &mut Vec<(String, PathBuf)>,
    ) -> Result<()> {
        let mut paths = self.leftovers(src, how)?;
        for link in self.gitlinks(src)? {
            let mut stays = true;
            for next in nexts {
                stays = stays && self.has_link(src, next, &link.path)?;
            }
            let clean = || {
                self.found(src, &link.path)
                    .is_ok_and(|found| found == Found::Own)
                    && self
                        .submodule_clean(src, &link.path, Some(&link.pin))
                        .is_ok()
            };
            if !stays && (how == Fill::Gate || clean()) {
                paths.push(link.path);
            }
        }
        for path in paths {
            let at = src.join(&path);
            match at.symlink_metadata() {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(TreeError::io(&at, e)),
            }
            mkdir(aside)?;
            let kept = aside.join(moved.len().to_string());
            std::fs::rename(&at, &kept).map_err(|e| TreeError::io(&at, e))?;
            moved.push((path, kept));
        }
        Ok(())
    }

    /// Whether `commit` has a submodule at exactly `path`.
    fn has_link(&self, src: &Path, commit: &str, path: &str) -> Result<bool> {
        let only = literal(path);
        let args = ["ls-tree", "-z", commit, "--", &only];
        let there = self.git.run_bytes_env(src, args, &[])?;
        Ok(nul_paths(&there).any(|entry| {
            entry.starts_with(b"160000 ")
                && entry.splitn(2, |&b| b == b'\t').nth(1) == Some(path.as_bytes())
        }))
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
            let tracked = self.git.run_bytes_env(
                src,
                ["ls-files", "--stage", "-z", "--", &literal(&path)],
                &[],
            )?;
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
        for path in self.leftovers(src, how)? {
            self.clear(src, &path)?;
        }
        Ok(())
    }

    /// The directories of such submodules that nobody works in.
    fn leftovers(&self, src: &Path, how: Fill) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        if !self.has_modules(src)? {
            return Ok(paths);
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
                paths.push(path.to_owned());
            } else if how == Fill::Copy {
                return Err(TreeError::BranchBlocked(format!(
                    "submodule {path}: the commit does not have it, and it has changes"
                )));
            }
        }
        Ok(paths)
    }

    /// Why a submodule of `src` is not clean. One that has not followed the pin yet is.
    pub(crate) fn submodules_clean(&self, src: &Path) -> Judged<()> {
        if !self.has_modules(src)? && self.gitlinks(src)?.is_empty() {
            return Ok(());
        }
        let stopped = filling(&self.home(src)?)?;
        for link in self.gitlinks(src)? {
            if stopped.as_ref().is_some_and(|f| f.path == link.path) {
                continue;
            }
            self.submodule_clean(src, &link.path, Some(&link.pin))
                .map_err(|e| e.within(&link.path))?;
        }
        // Staged work outlives the directory of its submodule.
        for (label, dir) in self.module_dirs(src)? {
            if self.retained(&dir)? {
                return Err(Unclean::Found("staged changes".into()).within(&label));
            }
        }
        Ok(())
    }

    fn submodule_clean(&self, src: &Path, path: &str, pin: Option<&str>) -> Judged<()> {
        match self.found(src, path)? {
            Found::Empty => return Ok(()),
            Found::Foreign => {
                return Err(Unclean::Found("holds files that are not its own".into()));
            }
            Found::Own => {}
        }
        let at = src.join(path);
        let head = self.head_and_state(&at)?;
        if pin != Some(&head) && self.placed(&at)?.as_deref() != Some(&head) {
            return Err(Unclean::Found("stands at another commit".into()));
        }
        self.checkout_is_clean(&at, &head)
    }

    /// A submodule where tree left it, with no edit.
    pub(crate) fn untouched(&self, src: &Path, path: &str) -> bool {
        self.left_alone(src, path).unwrap_or(false)
    }

    /// [`Trees::untouched`], where a failed read is no answer.
    pub(crate) fn left_alone(&self, src: &Path, path: &str) -> Judged<bool> {
        if self.found(src, path)? != Found::Own {
            return Ok(false);
        }
        match self.submodule_clean(src, path, None) {
            Ok(()) => Ok(true),
            Err(Unclean::Found(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the submodule's repository `dir` has work that its forge lacks. Every ref
    /// counts but tree's own records, whatever its name, and every reflog: an older stash is
    /// only there. The forge is asked only about commits that no record covers.
    fn unpublished(&self, src: &Path, dir: &Path) -> Result<bool> {
        let mut commits = std::collections::BTreeSet::new();
        let mut others = Vec::new();
        for r in self.refs(dir, &[])? {
            if r.recorded() {
                continue;
            }
            match r.kind.as_str() {
                "commit" => drop(commits.insert(r.oid)),
                // An annotated tag, perhaps of another tag, counts by its commit.
                "tag" => match self.peeled(dir, &r.oid)? {
                    Some(commit) => drop(commits.insert(commit)),
                    None => others.push(r.oid),
                },
                _ => others.push(r.oid),
            }
        }
        commits.extend(self.commit_at(dir, "HEAD")?);
        commits.extend(self.logged(dir)?);
        let own = self.beyond(dir, commits.into_iter().collect(), &self.records(dir)?)?;
        if own.is_empty() && others.is_empty() {
            return Ok(false);
        }
        let (_, tips) = self.advertised(dir, "origin", None)?;
        if others.iter().any(|oid| !tips.contains(oid)) {
            return Ok(true);
        }
        let asked = self.beyond(dir, own, &tips)?;
        if asked.is_empty() {
            return Ok(false);
        }
        let address = self
            .git
            .run(dir, ["config", "-z", "--get", "remote.origin.url"])?;
        let task = src.parent().ok_or_else(|| invalid("missing checkout"))?;
        Ok(!self.served(task, address.trim_end_matches('\0'), &asked)?)
    }

    /// The commits that a reflog of `dir` names, among others that a ref names.
    fn logged(&self, dir: &Path) -> Result<Vec<String>> {
        // Without `--all` Git fails where there is no reflog.
        let args = ["rev-list", "--no-walk", "--all", "--reflog"];
        let out = self.git.output(dir, args)?;
        // Git passes over an entry whose commit it cannot read, with a warning.
        if !out.ok || !out.stderr.trim().is_empty() {
            return Err(TreeError::Git {
                args: args.join(" "),
                code: out.code,
                stderr: out.stderr.trim().to_owned(),
            });
        }
        Ok(out.stdout.lines().map(str::to_owned).collect())
    }

    /// Those of `commits` that none of `tips` reaches: [`Trees::is_pushed`] of many at once.
    fn beyond(&self, dir: &Path, commits: Vec<String>, tips: &[String]) -> Result<Vec<String>> {
        let mut left = commits;
        for batch in tips.chunks(TIPS_PER_COMMAND) {
            if left.is_empty() {
                break;
            }
            let args = ["--no-replace-objects", "rev-list"].into_iter();
            let args = args.chain(left.iter().map(String::as_str));
            let args = args
                .chain(["--not"])
                .chain(batch.iter().map(String::as_str));
            let out = self.git.run(dir, args)?;
            let private: std::collections::HashSet<_> = out.lines().collect();
            left.retain(|oid| private.contains(oid.as_str()));
        }
        Ok(left)
    }

    /// Whether the forge at `address` hands over every one of `commits` by its id: it can
    /// have one that no branch has now. The question comes from a new, empty repository in
    /// the scratch of the tree `task`: where the commit is, Git can find it itself and
    /// report success. Only the refusal of one of these ids is a no: a lookup that failed
    /// is an error, which the caller can retry.
    pub(crate) fn served(&self, task: &Path, address: &str, commits: &[String]) -> Result<bool> {
        let tmp = clean::scratch_dir(task)?;
        self.served_in(&tmp, address, commits)
    }

    /// Probe origin from an empty repository in the caller's scratch directory.
    pub(crate) fn served_in(
        &self,
        scratch: &Path,
        address: &str,
        commits: &[String],
    ) -> Result<bool> {
        let empty = tempfile::tempdir_in(scratch).map_err(|e| TreeError::io(scratch, e))?;
        let at = empty.path();
        let objects = at.join("objects");
        let env = [
            ("GIT_DIR", at.as_os_str()),
            ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", std::ffi::OsStr::new("")),
        ];
        let git = &self.git.git;
        git.run_env(at, ["init", "--quiet", "--bare", "--template="], &env)?;
        let fetch = [
            "fetch",
            "--quiet",
            "--depth=1",
            "--filter=tree:0",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            address,
        ];
        let ids = commits.iter().map(String::as_str);
        let failure = |e| {
            crate::restore::probe_failure(
                "could not ask the forge for a commit by its id",
                "fetch",
                e,
            )
        };
        let out = git
            .output_env(at, fetch.into_iter().chain(ids), &env)
            .map_err(failure)?;
        if out.ok || refused(&out.stderr, commits) {
            return Ok(out.ok);
        }
        Err(failure(TreeError::Git {
            args: "fetch".into(),
            code: out.code,
            stderr: out.stderr,
        }))
    }

    /// The refs of `dir` below `within`, without the names that only stand for another ref.
    fn refs(&self, dir: &Path, within: &[&str]) -> Result<Vec<Ref>> {
        let args = [
            "for-each-ref",
            "--format=%(objecttype) %(objectname) %(refname) %(symref)",
        ];
        let out = self
            .git
            .output(dir, args.into_iter().chain(within.iter().copied()))?;
        // Git passes over a ref that it cannot read, with a warning.
        if !out.ok || !out.stderr.trim().is_empty() {
            return Err(TreeError::Git {
                args: "for-each-ref".into(),
                code: out.code,
                stderr: out.stderr.trim().to_owned(),
            });
        }
        let mut refs = Vec::new();
        for line in out.stdout.lines() {
            let [kind, oid, name, to] = line.split(' ').collect::<Vec<_>>()[..] else {
                return Err(invalid("unreadable list of refs"));
            };
            if !to.starts_with("refs/") {
                refs.push(Ref {
                    kind: kind.into(),
                    oid: oid.into(),
                    name: name.into(),
                });
            }
        }
        Ok(refs)
    }

    /// The commits that tree itself recorded as given by the forge.
    fn records(&self, dir: &Path) -> Result<Vec<String>> {
        Ok(self
            .refs(dir, &[FORGE])?
            .into_iter()
            .filter(Ref::recorded)
            .map(|r| r.oid)
            .collect())
    }

    /// The work in the submodules' repositories that would go with `src`, also in one that
    /// the present commit does not have or whose directory is gone. The files in a checkout
    /// are for `check_changes` to judge.
    pub(crate) fn submodule_work(&self, src: &Path) -> Result<Vec<String>> {
        let mut work = std::collections::BTreeSet::new();
        let task = src.parent().ok_or_else(|| invalid("missing checkout"))?;
        self.foreign_files(src, task, "", &mut work)?;
        for (label, dir) in self.module_dirs(src)? {
            if self.retained(&dir).map_err(|e| named(&label, e))? {
                work.insert(format!("edit in submodule {label}"));
            }
            let own = self.unpublished(src, &dir);
            if own.map_err(|e| named(&label, e))? {
                work.insert(format!("commit in submodule {label}"));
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

    /// What stands where a submodule belongs, and is no checkout of it. Each repository gets
    /// the address that .gitmodules names, whatever was set since: that forge is asked.
    fn foreign_files(
        &self,
        src: &Path,
        task: &Path,
        within: &str,
        work: &mut std::collections::BTreeSet<String>,
    ) -> Result<()> {
        let stopped = filling(&self.home(src)?)?;
        for link in self.gitlinks(src)? {
            if stopped.as_ref().is_some_and(|f| f.path == link.path) {
                continue;
            }
            let label = format!("{within}{}", link.path);
            let inner = format!("{label}/");
            let found = self.found(src, &link.path)?;
            if found == Found::Foreign {
                work.insert(format!("files in the place of submodule {label}"));
                continue;
            }
            let entry = self.module_name(src, &link.path);
            if entry.map_err(|e| named(&label, e))?.is_none()
                && (found == Found::Own || !self.module_dirs(src)?.is_empty())
            {
                // One of the repositories can be its own, and nothing names its forge.
                return Err(named(&label, invalid(NO_ENTRY)));
            }
            let Some(module) = self.repository(src, &link)? else {
                continue;
            };
            self.sync_address(src, &link)
                .map_err(|e| named(&label, e))?;
            if found == Found::Own {
                self.foreign_files(&module, task, &inner, work)?;
            } else if real_dir(&module.join("modules"))? {
                // Those in it are retained too. Their addresses can be relative to its own.
                let stand = self.stand_in(task, &module).map_err(|e| named(&label, e))?;
                self.foreign_files(stand.path(), task, &inner, work)?;
            }
        }
        Ok(())
    }

    /// A checkout of the repository `module` with no file but the `.gitmodules` of its
    /// `HEAD`: Git reads the addresses of its submodules only in a checkout.
    fn stand_in(&self, task: &Path, module: &Path) -> Result<tempfile::TempDir> {
        let tmp = clean::scratch_dir(task)?;
        let stand = tempfile::tempdir_in(&tmp).map_err(|e| TreeError::io(&tmp, e))?;
        let write = |name: &str, bytes: &[u8]| {
            let path = stand.path().join(name);
            std::fs::write(&path, bytes).map_err(|e| TreeError::io(&path, e))
        };
        let mut link = b"gitdir: ".to_vec();
        link.extend(module.as_os_str().as_encoded_bytes());
        link.push(b'\n');
        write(".git", &link)?;
        if self.commit_at(module, "HEAD")?.is_some() {
            let args = ["ls-tree", "-z", "HEAD", "--", ".gitmodules"];
            if !self.git.run_bytes_env(module, args, &[])?.is_empty() {
                let args = ["cat-file", "blob", "HEAD:.gitmodules"];
                write(".gitmodules", &self.git.run_bytes_env(module, args, &[])?)?;
            }
        }
        Ok(stand)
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
            let args = ["ls-files", "-z"];
            return Ok(!self.git.run_bytes_env(dir, args, &[])?.is_empty());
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
                for (path, is_dir) in entries(&dir)? {
                    if !is_dir {
                        continue;
                    }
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
    /// worktree of one. A stopped first fill is none. Anything else that is in no repository
    /// can be what is left of one, and is an error.
    fn module_dirs(&self, src: &Path) -> Result<Vec<(String, PathBuf)>> {
        let home = self.home(src)?;
        let stopped = self.unfinished(&home)?;
        let mut found = Vec::new();
        let mut left = vec![(String::new(), home.join("modules"))];
        while let Some((within, dir)) = left.pop() {
            for (path, is_dir) in entries(&dir)? {
                if stopped.contains(&path) {
                    continue;
                }
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let label = format!("{within}{name}");
                if !is_dir {
                    let why = "a file in no repository that Git can read";
                    return Err(named(&label, invalid(why)));
                }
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

    /// `None`: `.gitmodules` has no entry for `path`. One that Git cannot read is an error.
    fn module_name(&self, src: &Path, path: &str) -> Result<Option<String>> {
        let file = src.join(".gitmodules");
        match file.symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(TreeError::io(&file, e)),
        }
        let args = [
            "config",
            "--file",
            ".gitmodules",
            "-z",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ];
        let out = self.git.output(src, args)?;
        if !matches!(out.code, Some(0 | 1)) {
            return Err(TreeError::Git {
                args: "config --file .gitmodules".into(),
                code: out.code,
                stderr: out.stderr.trim().to_owned(),
            });
        }
        out.stdout
            .split('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .filter(|(_, value)| value.trim_end_matches('/') == path)
            .find_map(|(key, _)| key.strip_prefix("submodule.")?.strip_suffix(".path"))
            .map(|name| below(name).map(str::to_owned))
            .transpose()
    }

    /// Where Git runs in the repository of `link`: its checkout, or the repository itself
    /// where the directory is gone. `None`: there is none yet.
    fn repository(&self, src: &Path, link: &Link) -> Result<Option<PathBuf>> {
        if self.found(src, &link.path)? == Found::Own {
            return Ok(Some(src.join(&link.path)));
        }
        let Some(name) = self.module_name(src, &link.path)? else {
            return Ok(None);
        };
        let module = self.modules(src)?.join(name);
        Ok(module.join("HEAD").is_file().then_some(module))
    }

    /// Why `.gitmodules` names no address for `link`, a fault that its user can repair.
    fn unnamed(&self, src: &Path, link: &Link) -> Result<Option<&'static str>> {
        let name = match self.module_name(src, &link.path) {
            Ok(Some(name)) => name,
            Ok(None) => return Ok(Some(NO_ENTRY)),
            // As in a merge with conflicts.
            Err(TreeError::Git { .. }) => return Ok(Some("Git cannot read .gitmodules")),
            Err(e) => return Err(e),
        };
        let key = format!("submodule.{name}.url");
        let url = self.value(src, &["--file", ".gitmodules"], &key)?;
        Ok(url.is_none().then_some(NO_ADDRESS))
    }

    /// Follow the address in `.gitmodules`; an error where it names none. Git does nothing
    /// for a submodule not yet known, and passes over the repository of one whose directory
    /// is gone.
    fn sync_address(&self, src: &Path, link: &Link) -> Result<()> {
        let name = self
            .module_name(src, &link.path)?
            .ok_or_else(|| invalid(NO_ENTRY))?;
        let key = format!("submodule.{name}.url");
        if self.value(src, &["--file", ".gitmodules"], &key)?.is_none() {
            return Err(invalid(NO_ADDRESS));
        }
        let path = literal(&link.path);
        let repository = self.repository(src, link)?;
        if repository.is_some() {
            // After a `deinit` Git knows it no more, and `sync` would pass over it.
            self.git
                .run(src, ["submodule", "--quiet", "init", "--", &path])?;
        }
        self.git
            .run(src, ["submodule", "--quiet", "sync", "--", &path])?;
        if let Some(at) = repository {
            let url = self
                .value(src, &[], &key)?
                .ok_or_else(|| invalid("Git did not take its address"))?;
            let set = ["config", "--replace-all", "remote.origin.url", &url];
            self.git.run(&at, set)?;
        }
        Ok(())
    }

    /// The value of `key` in Git's configuration. `None` where it is absent or empty.
    fn value(&self, src: &Path, from: &[&str], key: &str) -> Result<Option<String>> {
        let args = ["config"].into_iter().chain(from.iter().copied());
        let out = self.git.output(src, args.chain(["-z", "--get", key]))?;
        match out.code {
            Some(0) => {
                let value = out.stdout.trim_end_matches('\0');
                Ok((!value.is_empty()).then(|| value.to_owned()))
            }
            Some(1) => Ok(None),
            code => Err(TreeError::Git {
                args: format!("config --get {key}"),
                code,
                stderr: out.stderr.trim().to_owned(),
            }),
        }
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
        let Some(placed) = self.commit_at(at, PLACED)? else {
            return Ok(None);
        };
        Ok(self.records(at)?.contains(&placed).then_some(placed))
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
            if self.is_pushed(at, commit, &self.records(at)?)? {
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

/// Whether Git's `stderr` says that the forge does not hand over one of `commits`: the
/// server's own words, or the client's where the server takes no such request.
fn refused(stderr: &str, commits: &[String]) -> bool {
    commits.iter().any(|oid| {
        ["not our ref", "request for unadvertised object"]
            .iter()
            .any(|why| stderr.contains(&format!("{why} {oid}")))
    })
}

/// The pathspec of `path` and nothing else, whatever characters it has.
fn literal(path: &str) -> String {
    format!(":(literal){path}")
}

/// Bring a directory back from `kept`. What stands at `path` since, unless empty, stays.
fn put_back(src: &Path, path: &str, kept: &Path) -> Result<()> {
    let at = src.join(path);
    match std::fs::remove_dir(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(TreeError::io(&at, e)),
    }
    if let Some(parent) = at.parent() {
        mkdir(parent)?;
    }
    std::fs::rename(kept, &at).map_err(|e| TreeError::io(&at, e))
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

/// What `dir` holds, each with whether it is a directory. Nothing where it is absent.
fn entries(dir: &Path) -> Result<Vec<(PathBuf, bool)>> {
    if !real_dir(dir)? {
        return Ok(Vec::new());
    }
    std::fs::read_dir(dir)
        .map_err(|e| TreeError::io(dir, e))?
        .map(|entry| {
            let entry = entry.map_err(|e| TreeError::io(dir, e))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| TreeError::io(&path, e))?;
            Ok((path, kind.is_dir()))
        })
        .collect()
}

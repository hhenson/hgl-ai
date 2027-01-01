//! Restore a registered implementor checkout under its turn and clone locks.

use std::path::Path;

use crate::clean::Unclean;
use crate::submodule::Fill;
use crate::{check_branch, check_head};

use crate::{Result, TaskFile, TreeError, Trees};

// Bound Git's argument list even for repositories with many published branches.
pub(crate) const TIPS_PER_COMMAND: usize = 1024;

/// Git and remote helpers can echo credentials, URLs and arbitrary server text.
/// Report only recognized diagnostics, never the command arguments or free text.
pub(crate) fn probe_failure(what: &str, op: &str, error: TreeError) -> TreeError {
    let detail = match error {
        TreeError::Git { code, stderr, .. } => {
            let lower = stderr.to_ascii_lowercase();
            let cause = [
                "Could not resolve host",
                "Could not resolve hostname",
                "Name or service not known",
                "Temporary failure in name resolution",
                "Authentication failed",
                "Permission denied",
                "could not read Username",
                "could not read Password",
                "Host key verification failed",
                "No space left on device",
                "Read-only file system",
                "Input/output error",
                "unable to write",
                "insufficient permission",
                "repository not found",
                "Connection refused",
                "Connection timed out",
                "Failed to connect",
                "SSL certificate problem",
                "Network is unreachable",
                "early EOF",
                "not our ref",
                "could not read from remote repository",
            ]
            .into_iter()
            .find(|cause| lower.contains(&cause.to_ascii_lowercase()))
            .unwrap_or("unrecognized Git error");
            let status = code.map_or_else(|| "signal".to_owned(), |c| format!("exit {c}"));
            format!("{status}, {cause}")
        }
        TreeError::Io { source, .. } if source.kind() == std::io::ErrorKind::TimedOut => {
            "deadline expired".into()
        }
        TreeError::Io { source, .. } => format!("{:?}", source.kind()),
        _ => "could not run Git".into(),
    };
    TreeError::BranchBlocked(format!("{what} (git {op}, {detail})"))
}

fn blocked(why: &str) -> TreeError {
    TreeError::BranchBlocked(format!("detached checkout: {why}"))
}

/// The checkout's own state is in the way, and it is as it was. [`blocked`] is every other
/// failure, such as a lookup without an answer.
fn stuck(why: &str) -> TreeError {
    TreeError::refresh_blocked(format!("detached checkout: {why}"))
}

impl Trees {
    /// Only the origin's advertised branch heads count. Local tracking refs can outlive
    /// their branches, and refs under origin/pr can be review-only fetches.
    pub(crate) fn pushed_heads(
        &self,
        src: &Path,
        repo: &str,
        branch: &str,
    ) -> Result<(String, Vec<String>)> {
        self.advertised(src, &self.remote.clone_url_for(repo), Some(branch))
    }

    /// A tag that peels to a commit does not name the requested commit itself.
    pub(crate) fn commit_object(&self, clone: &Path, id: &str) -> Result<bool> {
        let kind = self
            .git
            .output(clone, ["--no-replace-objects", "cat-file", "-t", id])?;
        Ok(kind.ok && kind.stdout.trim() == "commit")
    }

    /// A train tip has no branch. Take both names from one advertisement and
    /// fetch those object ids without creating refs in the shared clone.
    pub(crate) fn take_staged_head(
        &self,
        clone: &Path,
        repo: &str,
        head: &str,
        base: &str,
    ) -> Result<()> {
        let url = self.remote.clone_url_for(repo);
        let staged = format!("refs/landing/ahead/{head}");
        let main = "refs/heads/main";
        let listed = self
            .git
            .run(clone, ["ls-remote", "--refs", "--", &url, main, &staged])
            .map_err(|e| {
                probe_failure(
                    "detached checkout: could not list the staged head on the forge",
                    "ls-remote",
                    e,
                )
            })?;
        // ls-remote also matches the tail of a longer name.
        let advertised = |name: &str| {
            listed.lines().find_map(|line| {
                let (id, full) = line.split_once('\t')?;
                (full == name && check_head(id).is_ok()).then_some(id)
            })
        };
        if advertised(&staged) != Some(head) {
            return Err(blocked("requested head is neither pushed nor staged"));
        }
        let main = advertised(main).ok_or_else(|| blocked("main is missing on the forge"))?;
        self.fetch_commits(clone, &url, &[head.to_owned(), main.to_owned()])
            .map_err(|e| {
                probe_failure(
                    "detached checkout: could not fetch the staged head and main",
                    "fetch",
                    e,
                )
            })?;
        if !self.commit_object(clone, head)? || !self.commit_object(clone, base)? {
            return Err(blocked("expected a staged commit and a base commit"));
        }
        for tip in [main, head] {
            if !self.git.check(
                clone,
                [
                    "--no-replace-objects",
                    "merge-base",
                    "--is-ancestor",
                    base,
                    tip,
                ],
            )? {
                return Err(blocked(
                    "gate base must be on main and ancestral to the staged head",
                ));
            }
        }
        Ok(())
    }

    /// [`Trees::pushed_heads`] of the repository at `url`, an address or a remote's name.
    /// Without a `branch`, its tags too.
    pub(crate) fn advertised(
        &self,
        src: &Path,
        url: &str,
        branch: Option<&str>,
    ) -> Result<(String, Vec<String>)> {
        let listed = self
            .git
            .run_bytes_env(
                src,
                ["ls-remote", "--heads"]
                    .into_iter()
                    .chain(branch.is_none().then_some("--tags"))
                    .chain(["--", url]),
                &[],
            )
            .map_err(|e| {
                probe_failure(
                    "detached checkout: could not list branches on origin",
                    "ls-remote",
                    e,
                )
            })?;
        let tags = branch.is_none();
        let branch = branch.unwrap_or_default();
        let wanted = format!("refs/heads/{branch}");
        let mut target = None;
        let mut tips = Vec::new();
        for line in listed
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let mut fields = line.splitn(2, |&b| b == b'\t');
            let oid = fields
                .next()
                .and_then(|b| std::str::from_utf8(b).ok())
                .filter(|oid| check_head(oid).is_ok())
                .ok_or_else(|| blocked("unreadable origin branch listing"))?;
            let name = fields
                .next()
                .filter(|name| {
                    name.starts_with(b"refs/heads/") || tags && name.starts_with(b"refs/tags/")
                })
                .ok_or_else(|| blocked("unreadable origin branch listing"))?;
            if name.ends_with(b"^{}") {
                // What the annotated tag of the line before names.
                continue;
            }
            if name == wanted.as_bytes() {
                target = Some(oid.to_string());
            }
            tips.push(oid.to_string());
        }
        let target = if branch.is_empty() {
            String::new()
        } else {
            target.ok_or_else(|| stuck("registered branch is missing on origin"))?
        };
        tips.sort_unstable();
        tips.dedup();
        // The proof and checkout use this same snapshot of origin.
        self.fetch_commits(src, url, &tips).map_err(|e| {
            probe_failure(
                "detached checkout: could not fetch the advertised origin commits",
                "fetch",
                e,
            )
        })?;
        Ok((target, tips))
    }

    /// Fetch objects only, without applying any configured fetch refspec or pruning the
    /// shared clone.
    pub(crate) fn fetch_commits(&self, src: &Path, url: &str, commits: &[String]) -> Result<()> {
        let fetch = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-prune",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
            "--",
            url,
        ];
        for batch in commits.chunks(TIPS_PER_COMMAND) {
            self.git.run(
                src,
                fetch.into_iter().chain(batch.iter().map(String::as_str)),
            )?;
        }
        Ok(())
    }

    pub(crate) fn prove_pushed(
        &self,
        src: &Path,
        head: &str,
        tips: &[String],
        why: &str,
    ) -> Result<()> {
        if self.is_pushed(src, head, tips)? {
            Ok(())
        } else {
            Err(blocked(why))
        }
    }

    pub(crate) fn is_pushed(&self, src: &Path, head: &str, tips: &[String]) -> Result<bool> {
        let args = [
            "--no-replace-objects",
            "rev-list",
            "--max-count=1",
            head,
            "--not",
        ];
        for batch in tips.chunks(TIPS_PER_COMMAND) {
            let private = self
                .git
                .run(
                    src,
                    args.into_iter().chain(batch.iter().map(String::as_str)),
                )
                .map_err(|_| blocked("could not verify pushed ancestry"))?;
            if private.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The caller observed a detached HEAD. A PR verdict also pins the already verified
    /// origin tip, so a changed or different verdict never moves the checkout.
    pub(super) fn restore_detached(
        &self,
        dir: &Path,
        f: &TaskFile,
        expected: Option<&str>,
    ) -> Result<()> {
        let src = dir.join("src");
        let (Some(branch), Some(local)) = (f.branch.as_deref(), f.local()) else {
            return Err(blocked("missing registered branch"));
        };
        for name in [branch, local] {
            check_branch(name).map_err(|_| blocked("invalid registered branch"))?;
        }
        let clone = self.layout.clone_dir(&f.repo)?;
        let common = self
            .git
            .run(
                &src,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .map_err(|_| blocked("could not identify the checkout's clone"))?;
        let canonical = |p: &Path| {
            p.canonicalize()
                .map_err(|_| blocked("could not locate the registered clone"))
        };
        if self.layout.task_dir(&f.seat, &f.task(), f.review)? != dir
            || canonical(Path::new(common.trim()))? != canonical(&clone)?
        {
            return Err(blocked("checkout does not belong to the registered tree"));
        }
        // First: without the forge's answer nothing here says that the branch is blocked.
        let (target, tips) = self.pushed_heads(&src, &f.repo, branch)?;
        if expected.is_some_and(|oid| oid != target) {
            return Err(blocked("origin changed since the PR head was verified"));
        }
        if self
            .live_tree_of(&clone, &f.repo, local, Some(dir))
            .map_err(|_| blocked("could not verify branch ownership"))?
            .is_some()
        {
            return Err(stuck("another tree holds the local branch"));
        }
        let head = self.head_and_state(&src).map_err(|e| match e {
            Unclean::Found(why) => stuck(&why),
            Unclean::Unread(why) => blocked(&why),
        })?;
        if !self.is_pushed(&src, &head, &tips)? {
            return Err(stuck("HEAD has unpushed work"));
        }
        let local_ref = format!("refs/heads/{local}");
        let old = self.direct_branch_tip(&src, &local_ref)?;
        if let Some(oid) = &old
            && !self.is_pushed(&src, oid, &tips)?
        {
            return Err(stuck("local branch has unpushed work"));
        }
        if let Err(e) = self.checkout_is_clean(&src, &head) {
            let unread = |why: String| blocked(&crate::refresh_label(&why));
            let why = match e {
                Unclean::Found(why) => crate::refresh_label(&why),
                Unclean::Unread(why) => return Err(unread(why)),
            };
            let (files, omitted_files) = match self.edits(&src) {
                Ok(edits) => edits,
                // Names that are not UTF-8, for one.
                Err(Unclean::Found(_)) => (Vec::new(), 0),
                Err(Unclean::Unread(why)) => return Err(unread(why)),
            };
            return Err(TreeError::RefreshBlocked {
                why: format!("detached checkout: {why}"),
                files,
                omitted_files,
            });
        }
        if self.git.output(&src, ["symbolic-ref", "-q", "HEAD"])?.code != Some(1) {
            return Err(blocked("HEAD is no longer detached"));
        }
        self.restore_tip(&src, &local_ref, old.as_deref(), &head, &target)?;
        tracing::info!(seat = %f.seat, task = %f.task(), %local, %branch, detached = %head, head = %target, "restored detached task checkout");
        Ok(())
    }

    pub(super) fn direct_branch_tip(&self, src: &Path, local_ref: &str) -> Result<Option<String>> {
        Ok(
            if self
                .has_ref(src, local_ref)
                .map_err(|_| blocked("cannot read the local branch"))?
            {
                match self
                    .git
                    .output(src, ["symbolic-ref", "-q", local_ref])?
                    .code
                {
                    Some(1) => {}
                    Some(0) => return Err(stuck("local branch is not a direct ref")),
                    _ => return Err(blocked("cannot read the local branch")),
                }
                let oid = self
                    .rev(src, local_ref)
                    .map_err(|_| blocked("cannot read the local branch tip"))?;
                Some(oid)
            } else {
                None
            },
        )
    }

    pub(super) fn restore_tip(
        &self,
        src: &Path,
        local_ref: &str,
        old: Option<&str>,
        head: &str,
        target: &str,
    ) -> Result<()> {
        // Keep HEAD on its original ref (or detached) until the two-tree read succeeds.
        // The read refuses to overwrite local changes. Undo it on a ref failure.
        let checkout = |from: &str, to: &str| {
            self.git.run(
                src,
                ["--no-replace-objects", "read-tree", "-m", "-u", from, to],
            )
        };
        self.vacating(src, &[target], Fill::Worker, || {
            checkout(head, target).map_err(|_| stuck("could not check out the origin tip"))?;
            if let Err(e) = self.attach_restored_branch(src, local_ref, old, target) {
                checkout(target, head)
                    .map_err(|_| blocked("could not roll back checkout after ref update failed"))?;
                return Err(e);
            }
            Ok(())
        })
        .map_err(|e| match e {
            e @ (TreeError::BranchBlocked(_) | TreeError::RefreshBlocked { .. }) => e,
            _ => blocked("could not clear the directories of replaced submodules"),
        })
    }

    fn attach_restored_branch(
        &self,
        src: &Path,
        local_ref: &str,
        old: Option<&str>,
        target: &str,
    ) -> Result<()> {
        let update = |args: &[&str]| {
            self.git.run(
                src,
                ["-c", "core.hooksPath=/dev/null", "update-ref", "--no-deref"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        update(&[local_ref, target, old.unwrap_or("")])
            .map_err(|_| stuck("could not update the verified local branch"))?;
        if self
            .git
            .run(
                src,
                [
                    "-c",
                    "core.hooksPath=/dev/null",
                    "symbolic-ref",
                    "HEAD",
                    local_ref,
                ],
            )
            .is_ok()
        {
            return Ok(());
        }
        let undo = match old {
            Some(old) => update(&[local_ref, old, target]),
            None => update(&["-d", local_ref, target]),
        };
        undo.map_err(|_| {
            blocked("could not roll back the local branch after HEAD refused attachment")
        })?;
        Err(stuck("could not attach HEAD to the local branch"))
    }
}

#[test]
fn failed_attachment_rolls_back_the_branch_then_the_detached_tree() {
    for (old, undo) in [
        (Some("old"), "refs/heads/topic old new"),
        (None, "-d refs/heads/topic new"),
    ] {
        let f = crate::scripted::fixture();
        f.script.expect(&[
            ("read-tree -m -u detached new", 0, ""),
            ("update-ref --no-deref refs/heads/topic new", 0, ""),
            ("symbolic-ref HEAD refs/heads/topic", 1, ""),
            (undo, 0, ""),
            ("read-tree -m -u new detached", 0, ""),
        ]);
        let err = f
            .trees
            .restore_tip(
                &f.dir.join("src"),
                "refs/heads/topic",
                old,
                "detached",
                "new",
            )
            .unwrap_err();
        assert!(err.to_string().contains("could not attach HEAD"));
        f.script.done();
    }
}

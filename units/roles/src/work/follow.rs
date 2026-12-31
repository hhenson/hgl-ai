//! Follow a bridge reservation without creating a turn or an owed push.
use super::{
    LOCK_WAIT, MergeFor, Merged, Stamp, WorkLock, WorkRecord, args, message, read_work, write_work,
};
use crate::{TaskFile, Trees, check_head, job::matches, nul_paths};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Offer {
    pub repo: String,
    pub issue: u64,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) main: String,
    #[serde(default)]
    offer_revision: u64,
}

fn valid_sha(s: &str) -> Result<()> {
    check_head(s)?;
    ensure!(s.bytes().any(|b| b != b'0'), "zero commit");
    Ok(())
}

impl Offer {
    pub(crate) fn parse(request: &Value) -> Result<Self> {
        let offer = Self::parse_target(request)?;
        ensure!(offer.offer_revision > 0, "missing follow offer revision");
        Ok(offer)
    }

    pub(crate) fn parse_target(request: &Value) -> Result<Self> {
        let o: Self = serde_json::from_value(request.clone())?;
        ensure!(
            matches(&o.repo, r"^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}$") && o.issue > 0 && o.pr > 0,
            "invalid follow target"
        );
        valid_sha(&o.head)?;
        valid_sha(&o.main)?;
        Ok(o)
    }

    // A renewed offer for the same target must find the original push.
    fn target(&self, branch: &str) -> String {
        format!(
            "{}:{}:{}:{}:{}:{branch}",
            self.repo, self.issue, self.pr, self.head, self.main
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Attempt {
    offer: Offer,
    branch: String,
    merge: Option<String>,
}

struct Remote {
    head: String,
    main: String,
}

impl Remote {
    fn stale(&self, o: &Offer) -> Option<Value> {
        if self.head != o.head {
            Some(json!({"outcome":"stale_head","head":self.head}))
        } else if self.main != o.main {
            Some(json!({"outcome":"stale_main","main":self.main}))
        } else {
            None
        }
    }
}

enum Prepared {
    Merge(String),
    Conflict(Vec<String>),
}

impl Trees {
    async fn follow_refs(&self, branch: &str) -> Result<Remote> {
        let task = format!("refs/heads/{branch}");
        let main = "refs/heads/main";
        let list = args(&["ls-remote", "origin", &task, main]);
        let text = self.git.remote(&self.checkout, list).await?;
        let read = |name: &str| -> Result<String> {
            let mut ids = text
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .filter(|(_, r)| *r == name)
                .map(|(id, _)| id);
            let id = ids.next().context("missing remote branch")?;
            ensure!(ids.next().is_none(), "ambiguous remote branch");
            valid_sha(id)?;
            Ok(id.into())
        };
        Ok(Remote {
            head: read(&task)?,
            main: read(main)?,
        })
    }

    async fn fetch_follow(&self, branch: &str) -> Result<()> {
        let task = format!("refs/heads/{branch}");
        self.fetch_objects(&[&task, "refs/heads/main"]).await?;
        Ok(())
    }

    /// A lease by itself would allow a rewrite. Verify the exact two parents
    /// independently, including when reading a previous attempt from disk.
    fn check_merge_parents(&self, o: &Offer, merge: &str) -> Result<()> {
        valid_sha(merge)?;
        let show = args(&["--no-replace-objects", "show", "-s", "--format=%P", merge]);
        let parents = self.git.run(&self.checkout, show)?;
        ensure!(
            parents.trim() == format!("{} {}", o.head, o.main),
            "wrong follow parents"
        );
        Ok(())
    }

    /// A pruned attempt need not exist locally. Walk from the observed tip
    /// alone and drain the output so a later traversal error still counts.
    fn contains_attempt(&self, tip: &str, merge: &str) -> Result<bool> {
        valid_sha(merge)?;
        if tip == merge {
            return Ok(true);
        }
        let found = self.walk_follow_history(tip, false, |id, _| id == merge)?;
        if !found {
            self.complete_follow_history()?;
        }
        Ok(found)
    }

    fn walk_follow_history(
        &self,
        tip: &str,
        with_parents: bool,
        matches: impl Fn(&str, std::str::SplitAsciiWhitespace<'_>) -> bool,
    ) -> Result<bool> {
        let mut walk = args(&["--no-replace-objects", "rev-list"]);
        if with_parents {
            walk.push("--parents".into());
        }
        walk.extend([tip.to_owned(), "--".into()]);
        let found = self.git.read(&self.checkout, walk, |history| {
            let mut line = String::new();
            let mut found = false;
            let mut first = true;
            while history.read_line(&mut line)? != 0 {
                let mut parents = line.split_ascii_whitespace();
                let id = parents.next().unwrap_or_default();
                if (first && id != tip) || valid_sha(id).is_err() {
                    return Err(std::io::Error::other("invalid follow history"));
                }
                if parents.clone().any(|id| valid_sha(id).is_err())
                    || (!with_parents && parents.clone().next().is_some())
                {
                    return Err(std::io::Error::other("invalid follow parents"));
                }
                first = false;
                found |= matches(id, parents);
                line.clear();
            }
            if first {
                return Err(std::io::Error::other("empty follow history"));
            }
            Ok(found)
        })?;
        Ok(found)
    }

    fn complete_follow_history(&self) -> Result<()> {
        let shallow = args(&["rev-parse", "--is-shallow-repository"]);
        let answer = self.git.run(&self.checkout, shallow)?;
        ensure!(answer.trim() == "false", "incomplete follow history");
        Ok(())
    }

    async fn observed(
        &self,
        branch: &str,
        o: &Offer,
        merge: Option<&str>,
    ) -> Result<Option<Value>> {
        let remote = self.follow_refs(branch).await?;
        if remote.head != o.head
            && let Some(merge) = merge
        {
            self.fetch_follow(branch).await?;
            if self.contains_attempt(&remote.head, merge)? {
                self.check_merge_parents(o, merge)?;
                return Ok(Some(json!({"outcome":"pushed","head":merge})));
            }
        }
        Ok(remote.stale(o))
    }

    pub(crate) async fn follow_check(
        &self,
        dir: Option<&Path>,
        branch: &str,
        o: &Offer,
        intact: bool,
    ) -> Result<Value> {
        let _lock = dir
            .map(|dir| WorkLock::take(dir, std::time::Duration::ZERO))
            .transpose()?;
        let record = dir.map(read_work).transpose()?;
        let target = o.target(branch);
        let merge = record.as_ref().and_then(|rec| {
            rec.follow
                .as_ref()
                .filter(|a| a.offer.target(&a.branch) == target)
                .and_then(|a| a.merge.as_deref())
                .or_else(|| rec.follow_merges.get(&target).map(String::as_str))
        });
        let mut raw = self.clone();
        raw.git.git.env.extend([
            ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
            ("GIT_GRAFT_FILE".into(), "/dev/null".into()),
        ]);
        raw.check_remote(branch, o, merge, intact && dir.is_some())
            .await
    }

    async fn check_remote(
        &self,
        branch: &str,
        o: &Offer,
        merge: Option<&str>,
        intact: bool,
    ) -> Result<Value> {
        let src = &self.checkout;
        let reference = format!("refs/heads/{branch}");
        let list = args(&["ls-remote", "origin", &reference]);
        let listing = self.git.remote(src, list).await?;
        let mut ids = listing.lines().filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            (name == reference).then_some(id)
        });
        let head = ids.next().context("missing remote branch")?;
        ensure!(ids.next().is_none(), "ambiguous remote branch");
        valid_sha(head)?;
        let not_pushed = json!({"outcome":"not_pushed","head":head});
        if head == o.head || (merge.is_none() && intact) {
            return Ok(not_pushed);
        }
        self.fetch_objects(&[&reference]).await?;
        // A replacement journal can prove a later exact push. Its absence
        // from history still leaves an earlier, lost attempt to account for.
        if let Some(merge) = merge
            && self.contains_attempt(head, merge)?
        {
            self.check_merge_parents(o, merge)?;
            return Ok(json!({"outcome":"pushed","head":merge}));
        }
        if !intact {
            self.check_missing_record(head, o)?;
        }
        Ok(not_pushed)
    }

    fn check_missing_record(&self, head: &str, o: &Offer) -> Result<()> {
        let found = self.walk_follow_history(head, true, |_, parents| {
            parents.eq([o.head.as_str(), o.main.as_str()])
        })?;
        ensure!(
            !found,
            "a matching merge exists and the attempt record is unavailable"
        );
        self.complete_follow_history()
    }

    pub(crate) async fn follow(&self, dir: &Path, file: &TaskFile, o: &Offer) -> Result<Value> {
        // Use actual objects throughout, including the ancestry checks in
        // merge_locked, the merge itself and recovery of an uncertain push.
        let mut raw = self.clone();
        let setting = ("GIT_NO_REPLACE_OBJECTS".into(), "1".into());
        raw.git.git.env.push(setting);
        raw.follow_task(dir, file, o).await
    }

    async fn follow_task(&self, dir: &Path, file: &TaskFile, o: &Offer) -> Result<Value> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        let branch = file.branch.as_deref().context("missing branch")?;
        ensure!(
            rec.active.is_none()
                && rec.successor.is_none()
                && rec.pending.is_none()
                && rec.committing.is_none()
                && rec.formatting.is_none()
                && rec.pr.is_none_or(|pr| pr == o.pr),
            "task is not idle or belongs to another PR"
        );
        if let Some(m) = &rec.merging {
            let ours = rec.follow.as_ref().is_some_and(|a| {
                a.branch == branch
                    && a.offer.main == m.base
                    && m.head.as_ref() == Some(&a.offer.head)
            });
            ensure!(!m.shown && ours, "another merge is waiting");
            self.undo_merge(dir, &mut rec, true)?;
        }
        // Move the previous proof and select this target in one journal
        // write. Even a stale offer can intervene before a lost reply retries.
        if let Some(previous) = rec.follow.take()
            && let Some(id) = previous.merge
        {
            let target = previous.offer.target(&previous.branch);
            rec.follow_merges.insert(target, id);
        }
        let mut saved = rec.follow_merges.remove(&o.target(branch));
        rec.follow = Some(Attempt {
            offer: o.clone(),
            branch: branch.into(),
            merge: saved.clone(),
        });
        write_work(dir, &rec)?;
        if let Some(result) = self.observed(branch, o, saved.as_deref()).await? {
            return Ok(result);
        }
        self.fetch_follow(branch).await?;
        if let Some(result) = self.observed(branch, o, saved.as_deref()).await? {
            return Ok(result);
        }
        let src = &self.checkout;
        let local = file.local().context("missing local branch")?;
        ensure!(
            self.off_branch(src, local)?.is_none() && self.head()? == o.head,
            "checkout is not at the offered head"
        );
        if self.holds(src, &o.head, &o.main)? {
            return Ok(json!({"outcome":"current","head":o.head}));
        }
        // An unpublished commit-tree object can be pruned. Only rebuild
        // after observing both original refs and the matching local head.
        if let Some(id) = &saved {
            valid_sha(id)?;
            let exists = self.git.output(src, args(&["cat-file", "-e", id]))?;
            match exists.code {
                Some(0) => {}
                Some(1) => saved = None,
                _ => bail!("cannot check saved follow commit"),
            }
        }
        let merge = match saved {
            Some(merge) => merge,
            None => {
                let prepared = self.prepare_follow(dir, file, &mut rec, o);
                // Restore before publishing anything. A crash here leaves only
                // the usual unshown merge, never a local commit a turn could push.
                if rec.merging.is_some() {
                    self.undo_merge(dir, &mut rec, true)?;
                }
                match prepared? {
                    Prepared::Conflict(paths) => {
                        let causes = self.follow_causes(o, &paths)?;
                        if let Some(stale) = self.follow_refs(branch).await?.stale(o) {
                            return Ok(stale);
                        }
                        return Ok(json!({"outcome":"conflict","paths":paths,"causes":causes}));
                    }
                    Prepared::Merge(id) => id,
                }
            }
        };
        self.check_merge_parents(o, &merge)?;
        let attempt = rec.follow.as_mut().context("missing follow journal")?;
        attempt.merge = Some(merge.clone());
        write_work(dir, &rec)?;
        self.push_follow(branch, o, &merge).await
    }

    async fn push_follow(&self, branch: &str, o: &Offer, merge: &str) -> Result<Value> {
        if let Some(result) = self.observed(branch, o, Some(merge)).await? {
            return Ok(result);
        }
        let push = args(&[
            "push",
            "--porcelain",
            "--no-verify",
            "--no-follow-tags",
            &format!("--force-with-lease=refs/heads/{branch}:{}", o.head),
            "origin",
            &format!("{merge}:refs/heads/{branch}"),
        ]);
        match self.git.remote(&self.checkout, push).await {
            Ok(_) => Ok(json!({"outcome":"pushed","head":merge})),
            Err(e) => match self.observed(branch, o, Some(merge)).await? {
                Some(result) => Ok(result),
                None => Err(e.into()),
            },
        }
    }

    fn prepare_follow(
        &self,
        dir: &Path,
        file: &TaskFile,
        rec: &mut WorkRecord,
        o: &Offer,
    ) -> Result<Prepared> {
        let stale = |head: &str| (head != o.head).then(|| "local branch moved".into());
        match self.merge_locked(dir, rec, &o.main, MergeFor::Follow, &stale)? {
            Merged::No(why) | Merged::Stale(why) => bail!("{why}"),
            Merged::Yes => ensure!(rec.merging.is_some(), "local branch moved"),
        }
        let src = &self.checkout;
        let paths = self.unmerged(src)?;
        if !paths.is_empty() {
            let paths = paths
                .into_iter()
                .map(String::from_utf8)
                .collect::<Result<_, _>>()?;
            return Ok(Prepared::Conflict(paths));
        }
        let tree = self.git.run(src, args(&["write-tree"]))?;
        let config = ["--no-replace-objects"];
        let (clean, expected) = self.merge_tree(src, &config, &o.head, &o.main)?;
        ensure!(
            clean && tree.trim() == expected,
            "index differs from the offered merge"
        );
        let stamp = Stamp {
            seat: format!("impl-{}#{}", o.repo, o.issue),
            family: String::new(),
            model: String::new(),
        };
        let msg = message("Merge main into task branch", &stamp, file)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let commit = args(&[
            "commit-tree",
            tree.trim(),
            "-p",
            &o.head,
            "-p",
            &o.main,
            "-m",
            &msg,
        ]);
        let id = self.git.run(src, commit)?;
        Ok(Prepared::Merge(id.trim().into()))
    }

    fn follow_causes(&self, o: &Offer, paths: &[String]) -> Result<Vec<String>> {
        let src = &self.checkout;
        let base = self.git.run(src, args(&["merge-base", &o.head, &o.main]))?;
        let base = base.trim();
        valid_sha(base)?;
        // Git may report the branch name, the base name, or the new
        // name on main. Connect both rename maps through the base.
        let mut renames = vec![];
        for tip in [&o.head, &o.main] {
            let diff = args(&[
                "diff",
                "--name-status",
                "--find-renames",
                "--diff-filter=R",
                "-z",
                base,
                tip,
                "--",
            ]);
            let bytes = self.git.run_bytes_env(src, diff, &[])?;
            let mut fields = nul_paths(&bytes);
            while let Some(status) = fields.next() {
                ensure!(status.starts_with(b"R"), "unexpected rename status");
                let old = fields.next().context("missing old path")?;
                let new = fields.next().context("missing new path")?;
                renames.push((old.to_vec(), new.to_vec()));
            }
        }
        let mut names: BTreeSet<_> = paths.iter().map(|p| p.as_bytes().to_vec()).collect();
        loop {
            let before = names.len();
            for (old, new) in &renames {
                if names.contains(old) || names.contains(new) {
                    names.insert(old.clone());
                    names.insert(new.clone());
                }
            }
            if names.len() == before {
                break;
            }
        }
        let range = format!("{base}..{}", o.main);
        // With -z each raw record has a colon header and exactly one path.
        // Read paths separately so even an object ID or a newline is a literal name.
        let list = args(&[
            "log",
            "--first-parent",
            "--diff-merges=first-parent",
            "--raw",
            "--no-renames",
            "--no-show-signature",
            "--ignore-submodules=none",
            "--format=%H",
            "--no-color",
            "--no-notes",
            "-z",
            &range,
            "--",
        ]);
        let (all, hits) = self.git.read(src, list, |history| {
            let mut all = Vec::<String>::new();
            let mut hits = Vec::new();
            let mut field = Vec::new();
            while history.read_until(0, &mut field)? != 0 {
                let header = field.strip_suffix(&[0]).unwrap_or(&field).trim_ascii();
                if header.starts_with(b":") {
                    let commit = all
                        .last()
                        .ok_or_else(|| std::io::Error::other("missing commit"))?;
                    field.clear();
                    history.read_until(0, &mut field)?;
                    if field.pop() != Some(0) || field.is_empty() {
                        return Err(std::io::Error::other("missing changed path"));
                    }
                    if names.contains(&field) && hits.last() != Some(commit) {
                        hits.push(commit.clone());
                    }
                } else if !header.is_empty() {
                    let id = std::str::from_utf8(header).map_err(std::io::Error::other)?;
                    valid_sha(id).map_err(std::io::Error::other)?;
                    all.push(id.to_owned());
                }
                field.clear();
            }
            Ok((all, hits))
        })?;
        ensure!(!all.is_empty(), "no main history for conflict");
        Ok(if hits.is_empty() { all } else { hits })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripted::{Fixture, fixture};

    fn offer() -> Offer {
        Offer::parse(&json!({
            "repo":"demo","issue":7,"pr":9,"offer_revision":31,
            "head":"a".repeat(40),"main":"b".repeat(40)
        }))
        .unwrap()
    }

    fn refs(head: &str, main: &str) -> String {
        format!("{head}\trefs/heads/topic\n{main}\trefs/heads/main\n")
    }

    fn interrupted(f: &Fixture, o: &Offer, merge: &str) {
        let rec = WorkRecord {
            follow: Some(Attempt {
                branch: "topic".into(),
                offer: o.clone(),
                merge: Some(merge.into()),
            }),
            ..WorkRecord::default()
        };
        write_work(&f.dir, &rec).unwrap();
    }

    #[tokio::test]
    async fn follow_check_only_reads_the_attempt_and_observed_branch() {
        let o = offer();
        let merge = "c".repeat(40);
        let moved = "d".repeat(40);
        let parents = format!("{} {}", o.head, o.main);
        let walk = format!("--no-replace-objects rev-list {moved} --");
        let hit = format!("{moved}\n{merge}\n");
        let miss = format!("{moved}\n{}\n", o.head);
        for (recorded, tip, pushed) in [
            (false, o.head.as_str(), false),
            (false, moved.as_str(), false),
            (true, o.head.as_str(), false),
            (true, merge.as_str(), true),
            (true, moved.as_str(), true),
            (true, moved.as_str(), false),
        ] {
            let f = fixture();
            if recorded {
                interrupted(&f, &o, &merge);
            }
            let journal = read_work(&f.dir).unwrap();
            let checkout = f.dir.join("src/.git");
            let branch = checkout.join("refs/heads/topic");
            std::fs::create_dir_all(branch.parent().unwrap()).unwrap();
            std::fs::write(&branch, &o.head).unwrap();
            let head = std::fs::read(checkout.join("HEAD")).unwrap();
            f.script
                .expect(&[("ls-remote origin refs/heads/topic", 0, &refs(tip, &o.main))]);
            if recorded && tip != o.head {
                f.script
                    .expect(&[("--refmap= origin refs/heads/topic", 0, "")]);
                if tip != merge {
                    f.script
                        .expect(&[(&walk, 0, if pushed { &hit } else { &miss })]);
                }
                if pushed {
                    f.script.expect(&[("show -s --format=%P", 0, &parents)]);
                } else {
                    f.script.expect(&[("--is-shallow-repository", 0, "false")]);
                }
            }
            let checked = f.trees.follow_check(Some(&f.dir), "topic", &o, true).await;
            let expected = if pushed {
                json!({"outcome":"pushed","head":merge})
            } else {
                json!({"outcome":"not_pushed","head":tip})
            };
            assert_eq!(checked.unwrap(), expected);
            assert_eq!(read_work(&f.dir).unwrap(), journal);
            assert_eq!(std::fs::read(checkout.join("HEAD")).unwrap(), head);
            assert_eq!(std::fs::read_to_string(&branch).unwrap(), o.head);
            f.script.done();
        }
    }

    #[tokio::test]
    async fn follow_check_needs_the_journal_to_attribute_a_matching_merge() {
        let o = offer();
        let author_merge = "c".repeat(40);
        let author_parents = format!("{author_merge} {} {}\n", o.head, o.main);
        let other_parents = format!("{author_merge} {}\n", o.head);
        for (journal, intact, matching, shallow, failed) in [
            (true, true, true, false, false),
            (true, false, true, false, true),
            (true, false, false, false, false),
            (true, false, false, true, true),
            (false, true, true, false, true),
            (false, true, false, false, false),
        ] {
            let f = fixture();
            f.script
                .expect(&[("ls-remote", 0, &refs(&author_merge, &o.main))]);
            if !journal || !intact {
                let history = if matching {
                    &author_parents
                } else {
                    &other_parents
                };
                f.script.expect(&[
                    ("--refmap= origin refs/heads/topic", 0, ""),
                    ("rev-list --parents", 0, history),
                ]);
                if !matching {
                    let shallow = shallow.to_string();
                    f.script.expect(&[("--is-shallow-repository", 0, &shallow)]);
                }
            }
            let checked = f
                .trees
                .follow_check(journal.then_some(f.dir.as_path()), "topic", &o, intact)
                .await;
            if failed {
                assert!(checked.is_err());
            } else {
                assert_eq!(
                    checked.unwrap(),
                    json!({"outcome":"not_pushed","head":author_merge})
                );
            }
            f.script.done();
        }
    }

    #[tokio::test]
    async fn follow_check_refuses_a_held_work_lock_before_asking_the_forge() {
        let f = fixture();
        let _held = WorkLock::take(&f.dir, std::time::Duration::ZERO).unwrap();
        let checked = f
            .trees
            .follow_check(Some(&f.dir), "topic", &offer(), true)
            .await;
        assert!(
            checked
                .unwrap_err()
                .to_string()
                .contains("work lock is held")
        );
        f.script.done();
    }

    #[test]
    fn rejects_unpinned_requests() {
        for (field, bad) in [
            ("offer_revision", json!(0)),
            ("main", json!("0".repeat(40))),
            ("head", json!("HEAD")),
            ("pr", json!(0)),
            ("repo", json!("../other")),
        ] {
            let mut request = json!(offer());
            request[field] = bad;
            assert!(Offer::parse(&request).is_err());
        }
    }

    #[tokio::test]
    async fn current_keeps_the_head_and_records_the_offer_without_a_push() {
        let f = fixture();
        let o = offer();
        let listing = refs(&o.head, &o.main);
        f.script.expect(&[
            ("ls-remote", 0, &listing),
            ("--refmap= origin refs/heads/topic refs/heads/main", 0, ""),
            ("ls-remote", 0, &listing),
            ("symbolic-ref", 0, "refs/heads/topic"),
            ("rev-parse", 0, &o.head),
            ("merge-base --is-ancestor", 0, ""),
        ]);
        let result = f.trees.follow(&f.dir, &f.file, &o).await.unwrap();
        assert_eq!(result, json!({"outcome":"current","head":o.head}));
        assert_eq!(read_work(&f.dir).unwrap().follow.unwrap().offer, o);
        f.script.done();
    }

    #[tokio::test]
    async fn a_stale_offer_cannot_erase_an_earlier_push_with_a_lost_reply() {
        let f = fixture();
        let first = offer();
        let merge = "c".repeat(40);
        interrupted(&f, &first, &merge);
        let mut later = first.clone();
        later.main = "d".repeat(40);
        later.offer_revision += 1;
        let listing = refs(&merge, &later.main);
        let parents = format!("{} {}", first.head, first.main);
        f.script.expect(&[
            ("ls-remote", 0, &listing),
            ("ls-remote", 0, &listing),
            ("--refmap= origin refs/heads/topic refs/heads/main", 0, ""),
            ("show -s --format=%P", 0, &parents),
        ]);
        let stale = f.trees.follow(&f.dir, &f.file, &later).await.unwrap();
        assert_eq!(stale, json!({"outcome":"stale_head","head":merge}));
        let retry = f.trees.follow(&f.dir, &f.file, &first).await.unwrap();
        assert_eq!(retry, json!({"outcome":"pushed","head":merge}));
        f.script.done();
    }

    #[tokio::test]
    async fn a_matching_remote_id_with_other_parents_is_no_proof() {
        let f = fixture();
        let o = offer();
        let merge = "c".repeat(40);
        interrupted(&f, &o, &merge);
        f.script.expect(&[
            ("ls-remote", 0, &refs(&merge, &o.main)),
            ("fetch", 0, ""),
            ("show -s --format=%P", 0, &format!("{} {}", o.main, o.head)),
        ]);
        assert!(f.trees.follow(&f.dir, &f.file, &o).await.is_err());
        f.script.done();
    }

    #[tokio::test]
    async fn before_push_retry_uses_the_same_commit_and_rechecks_both_refs() {
        let f = fixture();
        let mut o = offer();
        let merge = "c".repeat(40);
        interrupted(&f, &o, &merge);
        o.offer_revision += 1;
        let listing = refs(&o.head, &o.main);
        let parents = format!("{} {}", o.head, o.main);
        let lease = format!(
            "--force-with-lease=refs/heads/topic:{} origin {merge}:refs/heads/topic",
            o.head
        );
        f.script.expect(&[
            ("ls-remote", 0, &listing),
            ("fetch", 0, ""),
            ("ls-remote", 0, &listing),
            ("symbolic-ref", 0, "refs/heads/topic"),
            ("rev-parse", 0, &o.head),
            ("merge-base --is-ancestor", 1, ""),
            ("cat-file -e", 0, ""),
            ("show -s --format=%P", 0, &parents),
            ("ls-remote", 0, &listing),
            (&lease, 0, ""),
        ]);
        let result = f.trees.follow(&f.dir, &f.file, &o).await.unwrap();
        assert_eq!(result, json!({"outcome":"pushed","head":merge}));
        let rec = read_work(&f.dir).unwrap();
        assert_eq!(rec.follow.as_ref().unwrap().offer, o);
        assert!(rec.pending.is_none() && rec.active.is_none() && rec.ready.is_none());
        f.script.done();
    }

    #[tokio::test]
    async fn after_push_only_the_actual_merge_in_remote_history_proves_success() {
        let o = offer();
        let merge = "c".repeat(40);
        let other = "d".repeat(40);
        let walk = format!("--no-replace-objects rev-list {other} --");
        let hit = format!("{other}\n{merge}\n");
        let miss = format!("{other}\n{}\n", o.head);
        for (status, contains, shallow) in [
            (0, true, false),
            (0, false, false),
            (0, false, true),
            (128, false, false),
            (128, true, false),
        ] {
            let f = fixture();
            interrupted(&f, &o, &merge);
            let history = if contains { &hit } else { &miss };
            f.script.expect(&[
                ("ls-remote", 0, &refs(&other, &o.main)),
                ("fetch", 0, ""),
                (&walk, status, history),
            ]);
            if status == 0 {
                if contains {
                    let parents = format!("{} {}", o.head, o.main);
                    f.script.expect(&[("show -s --format=%P", 0, &parents)]);
                } else {
                    let answer = shallow.to_string();
                    f.script.expect(&[("--is-shallow-repository", 0, &answer)]);
                }
            }
            let result = f.trees.follow(&f.dir, &f.file, &o).await;
            let pushed = json!({"outcome":"pushed","head":merge});
            let stale = json!({"outcome":"stale_head","head":other});
            if status != 0 || shallow {
                assert!(result.is_err());
            } else if contains {
                assert_eq!(result.unwrap(), pushed);
            } else {
                assert_eq!(result.unwrap(), stale);
            }
            f.script.done();
        }
    }

    #[tokio::test]
    async fn a_new_main_stops_the_push_and_a_lost_reply_needs_proof() {
        let o = offer();
        let merge = "c".repeat(40);
        let main = "d".repeat(40);
        let f = fixture();
        f.script.expect(&[("ls-remote", 0, &refs(&o.head, &main))]);
        let push = || f.trees.push_follow("topic", &o, &merge);
        let stale = json!({"outcome":"stale_main","main":main});
        assert_eq!(push().await.unwrap(), stale);
        let listing = refs(&o.head, &o.main);
        for landed in [false, true] {
            let after = refs(if landed { &merge } else { &o.head }, &o.main);
            f.script.expect(&[
                ("ls-remote", 0, &listing),
                ("push", 128, ""),
                ("ls-remote", 0, &after),
            ]);
            if landed {
                f.script.expect(&[
                    ("fetch", 0, ""),
                    ("show -s --format=%P", 0, &format!("{} {}", o.head, o.main)),
                ]);
                let pushed = json!({"outcome":"pushed","head":merge});
                assert_eq!(push().await.unwrap(), pushed);
            } else {
                assert!(push().await.is_err());
            }
        }
        f.script.done();
    }

    #[test]
    fn causes_follow_both_rename_maps_or_fall_back_to_the_full_range() {
        let o = offer();
        let base = "c".repeat(40);
        let older = "d".repeat(40);
        let history = format!("{}\0\n:meta\0unrelated\0{older}\0\n:meta\0theirs\0", o.main);
        for (name, want) in [
            ("ours", vec![older.clone()]),
            ("elsewhere", vec![o.main.clone(), older.clone()]),
        ] {
            let f = fixture();
            f.script.expect(&[
                ("merge-base", 0, &base),
                ("--find-renames", 0, "R100\0base\0ours\0"),
                ("--find-renames", 0, "R100\0base\0theirs\0"),
                (
                    "log --first-parent --diff-merges=first-parent --raw --no-renames --no-show-signature",
                    0,
                    &history,
                ),
            ]);
            assert_eq!(f.trees.follow_causes(&o, &[name.into()]).unwrap(), want);
            f.script.done();
        }
    }
}

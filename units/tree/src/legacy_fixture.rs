//! Supply the branches assumed by the old multi-seat Git fixtures.
//! In production the role supplies the branch. No forge lookup in tree.
use super::*;
/// What names a new implementor branch: the issue's title, asked for only then, else the
/// note's first line.
pub(super) struct Naming<'a> {
    note_line: &'a str,
    issue_title: &'a dyn Fn() -> Option<String>,
    branch_ok: &'a dyn Fn(&str) -> Result<bool>,
}

impl Trees {
    /// Create the task's tree (PROTO-12). An implementor tree that exists is kept;
    /// a review tree that exists is an error (the caller removes it first).
    pub fn create(&self, seat: &Seat, task: &TaskKey, what: &Create) -> Result<Created> {
        self.make(seat, task, what, None, &|| None, &|_| Ok(true))
    }

    /// [`Trees::create`] for the note at stream sequence `seq`, recorded in a new tree's
    /// `task.json` ([`TaskFile::seq`]); a kept tree keeps its own. `title` is asked for
    /// the issue's title only when a new branch is made (WORK §2 step 3); `None` names it
    /// from the note's line.
    pub fn create_for(
        &self,
        seat: &Seat,
        task: &TaskKey,
        what: &Create,
        seq: u64,
        title: &dyn Fn() -> Option<String>,
    ) -> Result<Created> {
        self.make(seat, task, what, Some((None, seq)), title, &|_| Ok(true))
    }

    /// Create with a fallible check on each candidate branch.
    pub fn create_with_candidates(
        &self,
        seat: &Seat,
        task: &TaskKey,
        what: &Create,
        seq: (Option<i128>, u64),
        title: &dyn Fn() -> Option<String>,
        branch_ok: &dyn Fn(&str) -> Result<bool>,
    ) -> Result<Created> {
        self.make(seat, task, what, Some(seq), title, branch_ok)
    }

    fn make(
        &self,
        seat: &Seat,
        task: &TaskKey,
        what: &Create,
        seq: Option<(Option<i128>, u64)>,
        issue_title: &dyn Fn() -> Option<String>,
        branch_ok: &dyn Fn(&str) -> Result<bool>,
    ) -> Result<Created> {
        let note_line = match what {
            Create::Implement { title, .. } => title.as_str(),
            _ => "",
        };
        self.create_for_checked(
            seat,
            task,
            what,
            seq,
            ImplementBranch::Fixture(Naming {
                note_line,
                issue_title,
                branch_ok,
            }),
        )
    }
    pub(super) fn fixture_branch(
        &self,
        clone: &Path,
        task: &TaskKey,
        naming: &Naming<'_>,
    ) -> Result<(String, bool)> {
        let prefix = &self.remote.branch_prefix;
        let from_note = slug::branch_name(prefix, task.issue, &slug::note_slug(naming.note_line));
        let starts = slug::branch_starts(prefix, task.issue);
        let remote = self.remote_heads(clone)?;
        let local = self.local_heads(clone)?;
        let mut candidates = Vec::new();
        for heads in [&remote, &local] {
            let mut group: Vec<_> = heads
                .iter()
                .filter(|h| !h.contains('@') && starts.iter().any(|p| h.starts_with(p)))
                .cloned()
                .collect();
            group.sort();
            if let Some(i) = group.iter().position(|b| b == &from_note) {
                group.swap(0, i);
            }
            for branch in group {
                if !candidates.contains(&branch) {
                    candidates.push(branch);
                }
            }
        }
        for branch in &candidates {
            if (naming.branch_ok)(branch)? {
                return Ok((branch.clone(), remote.contains(branch)));
            }
        }
        let preferred = match (naming.issue_title)() {
            Some(title) => slug::branch_name(prefix, task.issue, &slug::slug(&title)),
            None => from_note,
        };
        let mut branch = preferred.clone();
        let mut suffix = 2u64;
        while candidates.contains(&branch) || !(naming.branch_ok)(&branch)? {
            branch = format!("{preferred}-{suffix}");
            suffix += 1;
        }
        Ok((branch, false))
    }

    /// The clone's local branches.
    pub(super) fn local_heads(&self, clone: &Path) -> Result<Vec<String>> {
        // Full names: a short one is `heads/<name>` when a tag shares the name (hgl-ai#89).
        let out = self.git.run(
            clone,
            ["for-each-ref", "--format=%(refname)", "refs/heads/"],
        )?;
        Ok(out
            .lines()
            .filter_map(|l| l.strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect())
    }
}

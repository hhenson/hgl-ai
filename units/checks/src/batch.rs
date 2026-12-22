//! The members of a batch change (hgl-ai#3075): several pull requests, each merged at its
//! own head onto one branch, that land as one. Nothing of v2 is carried: the merge
//! commits that it reads are those of v2's `crates/gh/src/batch/git.rs` (`Batch ID: merge
//! #PR`) and of a batch made by hand (`Batch: merge #PR at HEAD`).
//!
//! A batch proves itself from git alone. From its tip back to the base, each commit on the
//! first-parent chain is the merge of one member, and each merge holds what git's own
//! merge of its two parents holds, but for the paths that conflicted. So the members'
//! diffs add up to the change, and an edit that no member has makes the change no batch.
//! What git cannot tell is whether a merged head is the head of the pull request that the
//! merge names: that is the batch review's part (docs/roles.md, Batch landing).

use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, bail};

use crate::{
    diff::{self, Diff},
    source::{git, git_output, nul_fields},
};

/// One member: its pull request, its head and the change that it makes alone.
#[derive(Debug, PartialEq, Eq)]
pub struct Member {
    pub pr: u64,
    pub head: String,
    pub diff: Diff,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Batch {
    /// The change does not say that it is a batch.
    No,
    /// It says so, and its commits do not prove it: why.
    Unproven(String),
    Of(Vec<Member>),
}

/// The pull request that a merge's subject names, and the head where it states one.
fn claim(subject: &str) -> Option<(u64, Option<&str>)> {
    let (batch, member) = subject.split_once(": merge #")?;
    let id = batch.strip_prefix("Batch")?;
    if !id.is_empty() && !id.starts_with(' ') {
        return None;
    }
    let (pr, head) = match member.split_once(" at ") {
        Some((pr, head)) => (pr, Some(head)),
        None => (member, None),
    };
    Some((pr.parse().ok()?, head))
}

struct Commit {
    id: String,
    parents: Vec<String>,
    subject: String,
}

fn commit(root: &Path, id: &str) -> Result<Commit> {
    let out = git(root, &["show", "-s", "--format=%H%x00%P%x00%s", id, "--"])?;
    let mut fields = out.trim_end_matches('\n').splitn(3, '\0');
    let mut next = || fields.next().context("unreadable commit in git show");
    Ok(Commit {
        id: next()?.to_owned(),
        parents: next()?.split_whitespace().map(str::to_owned).collect(),
        subject: next()?.to_owned(),
    })
}

fn is_ancestor(root: &Path, commit: &str, of: &str) -> Result<bool> {
    let out = git_output(root, &["merge-base", "--is-ancestor", commit, of])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor {commit} {of}: {}",
            String::from_utf8_lossy(&out.stderr).trim_end()
        ),
    }
}

/// The first path that a merge holds otherwise than git's own merge of its parents, and
/// that did not conflict there: an edit that neither parent has.
fn edited(root: &Path, merge: &str, ours: &str, theirs: &str) -> Result<Option<String>> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        ours,
        theirs,
    ];
    let out = git_output(root, &args)?;
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = nul_fields(&text);
    let tree = fields.next().context("no tree from git merge-tree")?;
    let conflicts: BTreeSet<&str> = fields.collect();
    let changed = git(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            tree,
            merge,
            "--",
        ],
    )?;
    Ok(nul_fields(&changed)
        .find(|path| !conflicts.contains(path))
        .map(str::to_owned))
}

/// Whether the change from `base` to the checkout is a batch, and its members in order.
pub fn read(root: &Path, base: &str) -> Result<Batch> {
    let mut tip = commit(root, "HEAD")?;
    // Each merge to prove, with its name: a gate build's own merge of the change onto the
    // base is one, over the batch's tip.
    let mut merges = Vec::new();
    if claim(&tip.subject).is_none()
        && let [ours, theirs] = tip.parents.as_slice()
        && ours == base
    {
        let theirs = theirs.clone();
        merges.push(("the merge onto the base".to_owned(), tip));
        tip = commit(root, &theirs)?;
    }
    let mut members = Vec::new();
    while !is_ancestor(root, &tip.id, base)? {
        let short = tip.id[..12].to_owned();
        let Some((pr, stated)) = claim(&tip.subject) else {
            if members.is_empty() {
                return Ok(Batch::No);
            }
            return Ok(Batch::Unproven(format!(
                "commit {short} is not the merge of a member"
            )));
        };
        let [ours, head] = tip.parents.as_slice() else {
            return Ok(Batch::Unproven(format!(
                "commit {short} names #{pr} and merges no head"
            )));
        };
        if stated.is_some_and(|stated| stated != head) {
            return Ok(Batch::Unproven(format!(
                "commit {short} names another head of #{pr} than the {} it merges",
                &head[..12]
            )));
        }
        let ours = ours.clone();
        members.push(Member {
            pr,
            head: head.clone(),
            diff: diff::own(root, &ours, head)?,
        });
        merges.push((format!("the merge of #{pr}"), tip));
        tip = commit(root, &ours)?;
    }
    if members.is_empty() {
        return Ok(Batch::No);
    }
    let dirty = git(root, &["diff", "--name-only", "-z", "HEAD", "--"])?;
    if let Some(path) = nul_fields(&dirty).next() {
        return Ok(Batch::Unproven(format!(
            "the checkout changes {path}, which is in no commit"
        )));
    }
    for (name, merge) in &merges {
        if let Some(path) = edited(root, &merge.id, &merge.parents[0], &merge.parents[1])? {
            return Ok(Batch::Unproven(format!(
                "{name} changes {path} by itself, in no member's diff"
            )));
        }
    }
    members.reverse();
    Ok(Batch::Of(members))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subject_names_a_member_as_the_tool_or_a_hand_writes_it() {
        for (subject, want) in [
            ("Batch: merge #12 at abc", Some((12, Some("abc")))),
            ("Batch 7: merge #12", Some((12, None))),
            ("Batch: merge #12", Some((12, None))),
            ("Batch: merge #", None),
            ("Batch: merge #x at abc", None),
            ("Batches: merge #12", None),
            ("A Batch: merge #12", None),
            ("Merge pull request #12", None),
            ("Batch: v3 contracts", None),
        ] {
            assert_eq!(claim(subject), want, "{subject}");
        }
    }
}

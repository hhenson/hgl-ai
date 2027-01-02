//! The members of a batch change (hgl-ai#3075): several pull requests, each merged at its
//! own head onto one branch, that land as one. Nothing of v2 is carried: the merge
//! commits that it reads are those of v2's `crates/gh/src/batch/git.rs` (`Batch ID: merge
//! #PR`) and of a batch made by hand (`Batch: merge #PR at HEAD`).
//!
//! A batch proves itself from git alone. From its tip back to the base, each commit on the
//! first-parent chain is the merge of one member, and each merge holds what git's own
//! merge of its two parents holds. So the members' diffs add up to the change, and an edit
//! that no member has makes the change no batch. A member that git does not merge cleanly
//! makes it none too: no batch lands with a resolved conflict. One such merge is a claim to
//! be a batch, and a claim that is not proved is refused.
//! What git cannot tell is whether a merged head is the head of the pull request that the
//! merge names: that is the batch review's part (docs/roles.md, Batch landing).
//!
//! Each member is read twice: as its pull request was reviewed, from where it left the
//! base, and as it lands, merged onto the base that the change is judged against, where a
//! file may have moved since. What the base holds already is no member's own: a member that
//! left it at several commits, as one stacked on a pull request that has landed since, is
//! read from all of them. A member whose head holds an earlier member's whole head is
//! stacked on it, and both readings then start from that member. A commit that two members
//! share is each one's own where neither holds the other.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, bail};

use crate::{
    diff::{self, Diff},
    source::{COUNT_PINS, Replay, nul_fields},
};

/// One reading of a member's change.
#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub diff: Diff,
    /// The names of the directories under `units/` in the tree that it ends at.
    pub units: BTreeSet<String>,
    /// The names of the directories under `libs/` in the tree that it ends at.
    pub libs: BTreeSet<String>,
    /// Modified `libs/<name>/lib.toml` contents before and after this change.
    pub before_lib_tomls: BTreeMap<String, String>,
    pub after_lib_tomls: BTreeMap<String, String>,
}

impl Change {
    fn read(repo: &Replay, from: &str, to: &str) -> Result<Self> {
        let list_dirs = |prefix: &str| -> Result<BTreeSet<String>> {
            let args = [
                "ls-tree",
                "--full-tree",
                "-d",
                "-z",
                "--name-only",
                to,
                "--",
                prefix,
            ];
            Ok(nul_fields(&repo.git(&args)?)
                .filter_map(|path| path.strip_prefix(prefix))
                .map(str::to_owned)
                .collect())
        };
        let units = list_dirs("units/")?;
        let libs = list_dirs("libs/")?;
        let diff = diff::commits(repo, from, to)?;
        let mut before_lib_tomls = BTreeMap::new();
        let mut after_lib_tomls = BTreeMap::new();
        for path in &diff.modified {
            if !diff.irregular.contains(path) && crate::change::is_lib_toml(path) {
                if let Some(before) = repo.at(from, path)? {
                    before_lib_tomls.insert(path.clone(), before);
                }
                if let Some(after) = repo.at(to, path)? {
                    after_lib_tomls.insert(path.clone(), after);
                }
            }
        }
        Ok(Self {
            diff,
            units,
            libs,
            before_lib_tomls,
            after_lib_tomls,
        })
    }
}

/// One member: its pull request, its head and the change that it makes alone.
#[derive(Debug, PartialEq, Eq)]
pub struct Member {
    pub pr: u64,
    pub head: String,
    /// Its pull request's own diff.
    pub own: Change,
    /// What it changes once it is merged onto the base.
    pub landed: Change,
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
    tree: String,
    parents: Vec<String>,
    subject: String,
}

/// The commits from `tip` back along the first parents to those that `base` holds.
fn commits(repo: &Replay, tip: &str, base: &str) -> Result<Vec<Commit>> {
    let without = format!("^{base}");
    let args = [
        "rev-list",
        "--first-parent",
        "--no-commit-header",
        "--format=%H%x00%T%x00%P%x00%s",
        tip,
        &without,
        "--",
    ];
    repo.git(&args)?
        .lines()
        .map(|line| {
            let mut fields = line.splitn(4, '\0');
            let mut next = || fields.next().context("unreadable commit in git rev-list");
            Ok(Commit {
                id: next()?.to_owned(),
                tree: next()?.to_owned(),
                parents: next()?.split_whitespace().map(str::to_owned).collect(),
                subject: next()?.to_owned(),
            })
        })
        .collect()
}

fn is_ancestor(repo: &Replay, commit: &str, of: &str) -> Result<bool> {
    let out = repo.output(&["merge-base", "--is-ancestor", commit, of])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor {commit} {of}: {}",
            String::from_utf8_lossy(&out.stderr).trim_end()
        ),
    }
}

/// The tree of git's own merge of two commits, and whether it is clean: where they conflict
/// the tree holds the conflict markers. It goes by the attributes of the first, as the batch
/// tool makes it: a merge attribute in the checkout says nothing about an earlier merge.
fn merge_tree(repo: &Replay, ours: &str, theirs: &str) -> Result<(String, bool)> {
    let attributes = format!("--attr-source={ours}");
    let args = [
        &attributes,
        "merge-tree",
        "--write-tree",
        "--no-messages",
        ours,
        theirs,
    ];
    let out = repo.output(&args)?;
    let clean = match out.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim_end()
        ),
    };
    // The tree's line comes first; the conflicted paths follow it.
    let tree = str::from_utf8(&out.stdout)?.lines().next();
    let tree = tree.context("no tree from git merge-tree")?;
    Ok((tree.to_owned(), clean))
}

/// The tree of git's own merge of two commits, or `None` where they conflict.
fn merge(repo: &Replay, ours: &str, theirs: &str) -> Result<Option<String>> {
    let (tree, clean) = merge_tree(repo, ours, theirs)?;
    Ok(clean.then_some(tree))
}

/// A commit of `tree` with two parents, on no branch.
fn commit(repo: &Replay, tree: &str, ours: &str, theirs: &str) -> Result<String> {
    let args = [
        "-c",
        "user.name=checks",
        "-c",
        "user.email=checks@localhost",
        "commit-tree",
        tree,
        "-p",
        ours,
        "-p",
        theirs,
        "-m",
        "checks: members before",
    ];
    Ok(repo.git(&args)?.trim().to_owned())
}

/// A commit that holds `onto` and each of `heads`: the last of them where it holds the
/// others already, else git's merges, on no branch. `None` where they conflict.
fn join(repo: &Replay, onto: &str, heads: &[&str]) -> Result<Option<String>> {
    let mut tip = onto.to_owned();
    for head in heads {
        if is_ancestor(repo, head, &tip)? {
            continue;
        }
        if is_ancestor(repo, &tip, head)? {
            tip = (*head).to_owned();
            continue;
        }
        let Some(tree) = merge(repo, &tip, head)? else {
            return Ok(None);
        };
        tip = commit(repo, &tree, &tip, head)?;
    }
    Ok(Some(tip))
}

/// Where a member's own change starts: a commit that holds every commit at which `head` left
/// the base, and the earlier members in `stack`. Several are merged as git merges the bases
/// of a merge, conflict markers and all: `head` holds each of them, so what it has in the
/// place of a conflict is its own.
fn start(repo: &Replay, base: &str, head: &str, stack: &[&str]) -> Result<String> {
    let left = repo.git(&["merge-base", "--all", base, head])?;
    // Without those that another holds: it has resolved their conflicts already.
    let mut args = vec!["merge-base", "--independent"];
    args.extend(left.lines());
    args.extend(stack);
    let heads = repo.git(&args)?;
    let mut heads = heads.lines();
    let mut tip = heads.next().context("no merge base")?.to_owned();
    for head in heads {
        let (tree, _) = merge_tree(repo, &tip, head)?;
        tip = commit(repo, &tree, &tip, head)?;
    }
    Ok(tip)
}

/// A member by its head, after the heads merged `before` it. Only an earlier head that
/// this one holds whole is a base of it. `None` where it does not merge cleanly.
fn member(
    repo: &Replay,
    base: &str,
    before: &[(u64, String)],
    pr: u64,
    head: &str,
) -> Result<Option<Member>> {
    let mut stack = Vec::new();
    for (_, earlier) in before {
        if is_ancestor(repo, earlier, head)? {
            stack.push(earlier.as_str());
        }
    }
    let Some(onto) = join(repo, base, &stack)? else {
        return Ok(None);
    };
    let Some(tree) = merge(repo, &onto, head)? else {
        return Ok(None);
    };
    Ok(Some(Member {
        pr,
        head: head.to_owned(),
        own: Change::read(repo, &start(repo, base, head, &stack)?, head)?,
        landed: Change::read(repo, &onto, &tree)?,
    }))
}

fn unclean(name: &str) -> Batch {
    Batch::Unproven(format!("{name} does not merge cleanly; rebase it"))
}

/// Whether the change from `base` to the checkout is a batch, and its members in order.
pub fn read(root: &Path, base: &str) -> Result<Batch> {
    let repo = &Replay::new(root)?;
    let mut chain = commits(repo, "HEAD", base)?;
    // Each merge to prove, with the name of what it merges: a gate build's own merge of the
    // change onto the base is one, over the batch's tip.
    let mut merges = Vec::new();
    if let [tip] = chain.as_slice()
        && claim(&tip.subject).is_none()
        && let [ours, theirs] = tip.parents.as_slice()
        && ours == base
    {
        let below = commits(repo, theirs, base)?;
        let tip = std::mem::replace(&mut chain, below).remove(0);
        merges.push(("the batch".to_owned(), tip));
    }
    // One member's merge anywhere in the change claims a batch, so a commit beside it does
    // not take the claim back.
    if !chain.iter().any(|commit| claim(&commit.subject).is_some()) {
        return Ok(Batch::No);
    }
    let mut heads = Vec::new();
    for commit in chain {
        let short = &commit.id[..12];
        let Some((pr, stated)) = claim(&commit.subject) else {
            return Ok(Batch::Unproven(format!(
                "commit {short} is not the merge of a member"
            )));
        };
        let [_, head] = commit.parents.as_slice() else {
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
        heads.push((pr, head.clone()));
        merges.push((format!("member #{pr}"), commit));
    }
    let dirty = repo.git(&["diff", COUNT_PINS, "--name-only", "-z", "HEAD", "--"])?;
    if let Some(path) = nul_fields(&dirty).next() {
        return Ok(Batch::Unproven(format!(
            "the checkout changes {path}, which is in no commit"
        )));
    }
    for (name, commit) in &merges {
        let Some(tree) = merge(repo, &commit.parents[0], &commit.parents[1])? else {
            return Ok(unclean(name));
        };
        if tree != commit.tree {
            return Ok(Batch::Unproven(format!(
                "the merge of {name} has tree {}, and git's own merge of its parents {}",
                &commit.tree[..12],
                &tree[..12]
            )));
        }
    }
    heads.reverse();
    let mut members = Vec::new();
    for (i, (pr, head)) in heads.iter().enumerate() {
        match member(repo, base, &heads[..i], *pr, head)? {
            Some(member) => members.push(member),
            None => return Ok(unclean(&format!("member #{pr}"))),
        }
    }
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

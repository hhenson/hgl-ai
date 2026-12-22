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
//!
//! Each member is read twice: as its pull request was reviewed, from where it left the
//! base, and as it lands, merged onto the base that the change is judged against, where a
//! file may have moved since. A member whose head holds an earlier member's whole head is
//! stacked on it, and both readings then start from that member. A commit that two members
//! share is each one's own where neither holds the other.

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
    /// Its pull request's own diff.
    pub own: Diff,
    /// What it changes once it is merged onto the base.
    pub landed: Diff,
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

/// Where git's merge of two commits conflicted. Paths are bytes, as git has them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Conflicts {
    paths: BTreeSet<Vec<u8>>,
    /// The paths that are a file on one side and a directory on the other.
    directories: BTreeSet<Vec<u8>>,
}

impl Conflicts {
    /// Whether resolving them accounts for a path that differs from git's own merge. A
    /// file that takes the place of a directory removes the files under it.
    fn explain(&self, status: &[u8], path: &[u8]) -> bool {
        self.paths.contains(path)
            || status == b"D"
                && self.directories.iter().any(|dir| {
                    path.strip_prefix(dir.as_slice())
                        .is_some_and(|rest| rest.starts_with(b"/"))
                })
    }
}

/// `git merge-tree --name-only --messages -z`: the merge's tree and, where it is not
/// clean, its conflicts. The list of unmerged paths has a file that a directory displaced
/// by a temporary name only; the conflict's message has its own name too.
fn parse_merge(out: &[u8], clean: bool) -> Result<(String, Conflicts)> {
    let mut fields = out.split(|b| *b == 0);
    let tree = fields.next().filter(|tree| !tree.is_empty());
    let tree = str::from_utf8(tree.context("no tree from git merge-tree")?)?.to_owned();
    let mut conflicts = Conflicts::default();
    if clean {
        return Ok((tree, conflicts));
    }
    let mut next = || fields.next().context("git merge-tree's output is cut");
    loop {
        match next()? {
            b"" => break,
            path => conflicts.paths.insert(path.to_vec()),
        };
    }
    // Each message: the count of its paths, the paths, its type and its text.
    loop {
        let count = next()?;
        if count.is_empty() {
            return Ok((tree, conflicts));
        }
        let count: usize = str::from_utf8(count)?
            .parse()
            .context("unreadable message in git merge-tree")?;
        let paths = (0..count).map(|_| next()).collect::<Result<Vec<_>>>()?;
        let (kind, _text) = (next()?, next()?);
        if kind.starts_with(b"CONFLICT") {
            conflicts.paths.extend(paths.iter().map(|p| p.to_vec()));
        }
        if kind == b"CONFLICT (file/directory)" {
            conflicts
                .directories
                .extend(paths.iter().map(|p| p.to_vec()));
        }
    }
}

/// Git's own merge of two commits, by the attributes of the first, as the batch tool makes
/// it: a merge attribute in the checkout says nothing about an earlier merge.
fn merge(root: &Path, ours: &str, theirs: &str) -> Result<(String, Conflicts)> {
    let attributes = format!("--attr-source={ours}");
    let args = [
        &attributes,
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--messages",
        "-z",
        ours,
        theirs,
    ];
    let out = git_output(root, &args)?;
    let clean = match out.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim_end()
        ),
    };
    parse_merge(&out.stdout, clean)
}

/// The first path that a merge holds otherwise than git's own merge of its parents, and
/// that no conflict there explains: an edit that neither parent has.
fn edited(root: &Path, merged: &str, ours: &str, theirs: &str) -> Result<Option<String>> {
    let (tree, conflicts) = merge(root, ours, theirs)?;
    let args = [
        "diff",
        "--name-status",
        "--no-renames",
        "-z",
        &tree,
        merged,
        "--",
    ];
    let out = git_output(root, &args)?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    let mut fields = out.stdout.split(|b| *b == 0);
    while let Some(status) = fields.next().filter(|status| !status.is_empty()) {
        let path = fields.next().context("missing path in git diff")?;
        if !conflicts.explain(status, path) {
            return Ok(Some(String::from_utf8_lossy(path).into_owned()));
        }
    }
    Ok(None)
}

/// A commit that holds `onto` and each of `heads`: the last of them where it holds the
/// others already, else git's merges, on no branch.
fn join(root: &Path, onto: &str, heads: &[&str]) -> Result<String> {
    let mut tip = onto.to_owned();
    for head in heads {
        if is_ancestor(root, head, &tip)? {
            continue;
        }
        if is_ancestor(root, &tip, head)? {
            tip = (*head).to_owned();
            continue;
        }
        let (tree, _) = merge(root, &tip, head)?;
        let args = [
            "-c",
            "user.name=checks",
            "-c",
            "user.email=checks@localhost",
            "commit-tree",
            &tree,
            "-p",
            &tip,
            "-p",
            head,
            "-m",
            "checks: members before",
        ];
        tip = git(root, &args)?.trim().to_owned();
    }
    Ok(tip)
}

/// A member by its head, after the heads merged `before` it. Only an earlier head that
/// this one holds whole is a base of it.
fn member(
    root: &Path,
    base: &str,
    before: &[(u64, String)],
    pr: u64,
    head: &str,
) -> Result<Member> {
    let mut stack = Vec::new();
    for (_, earlier) in before {
        if is_ancestor(root, earlier, head)? {
            stack.push(earlier.as_str());
        }
    }
    let left = git(root, &["merge-base", base, head])?;
    let reviewed = join(root, left.trim(), &stack)?;
    let onto = join(root, base, &stack)?;
    let (landed, _) = merge(root, &onto, head)?;
    Ok(Member {
        pr,
        head: head.to_owned(),
        own: diff::commits(root, &reviewed, head)?,
        landed: diff::commits(root, &onto, &landed)?,
    })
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
    let mut heads = Vec::new();
    while !is_ancestor(root, &tip.id, base)? {
        let short = tip.id[..12].to_owned();
        let Some((pr, stated)) = claim(&tip.subject) else {
            if heads.is_empty() {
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
        heads.push((pr, head.clone()));
        merges.push((format!("the merge of #{pr}"), tip));
        tip = commit(root, &ours)?;
    }
    if heads.is_empty() {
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
    heads.reverse();
    let members = heads
        .iter()
        .enumerate()
        .map(|(i, (pr, head))| member(root, base, &heads[..i], *pr, head))
        .collect::<Result<_>>()?;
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

    #[test]
    fn a_merge_names_its_conflicts_by_every_path_and_in_bytes() {
        let out = b"tree\0f~one\0k\xff\0\x001\0k\xff\0Auto-merging\0text\n\0\
            2\0f~one\0f\0CONFLICT (file/directory)\0text\n\0\
            1\0other\0Auto-merging\0text\n\0";
        let (tree, conflicts) = parse_merge(out, false).unwrap();
        assert_eq!(tree, "tree");
        for (status, path, want) in [
            (b"M", &b"k\xff"[..], true),
            // Both read as the same text.
            (b"M", b"k\xfe", false),
            (b"A", b"f", true),
            (b"D", b"f~one", true),
            (b"D", b"f/x", true),
            (b"M", b"f/x", false),
            (b"D", b"fx", false),
            // Merged without a conflict.
            (b"M", b"other", false),
        ] {
            let path_ = String::from_utf8_lossy(path);
            assert_eq!(conflicts.explain(status, path), want, "{path_}");
        }
        assert_eq!(
            parse_merge(b"tree\0", true).unwrap(),
            ("tree".to_owned(), Conflicts::default())
        );
        assert!(parse_merge(b"tree\0k\0", false).is_err());
        assert!(parse_merge(b"", true).is_err());
    }
}

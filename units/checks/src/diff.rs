//! A change's paths against the base. v2's `crates/ci/src/structure.rs`: `merge_base`,
//! `renames` and `Diff`, moved; `scan`, `compare`, `judge` and `GROUPS` are not carried
//! (v2's crate groups do not exist in v3).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, bail};

use crate::source::{Source, git, git_output, nul_fields};

/// The merge base of `HEAD` and `reference`, or of `origin/main` and then `main`; and the
/// reference that gave it.
pub fn merge_base(root: &Path, reference: Option<&str>) -> Result<(String, String)> {
    let refs = reference.map_or_else(|| vec!["origin/main", "main"], |r| vec![r]);
    for candidate in refs {
        let found = git_output(root, &["merge-base", "HEAD", candidate])?;
        if found.status.success() {
            let commit = String::from_utf8_lossy(&found.stdout).trim().to_owned();
            if !commit.is_empty() {
                return Ok((commit, candidate.to_owned()));
            }
        }
    }
    bail!(
        "no merge base with {}; the check needs one",
        reference.unwrap_or("origin/main or main")
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// A renamed path, with the path it was.
    pub moved: BTreeMap<String, String>,
    pub added: BTreeSet<String>,
    pub removed: BTreeSet<String>,
    pub modified: BTreeSet<String>,
}

impl Diff {
    /// Every path the change touches, a renamed one by its new path and its old: sorted.
    pub fn touched(&self) -> BTreeSet<&str> {
        self.moved
            .keys()
            .chain(&self.added)
            .chain(&self.removed)
            .chain(&self.modified)
            .map(String::as_str)
            .collect()
    }
}

/// The checkout against a commit, with git's renames.
pub fn renames(root: &Path, commit: &str) -> Result<Diff> {
    let output = git(
        root,
        &[
            "diff",
            "--find-renames",
            "--name-status",
            "-z",
            commit,
            "--",
        ],
    )?;
    let mut fields = nul_fields(&output);
    let mut diff = Diff::default();
    while let Some(status) = fields.next() {
        let old = fields
            .next()
            .context("missing path in git diff")?
            .to_owned();
        match status.as_bytes().first() {
            Some(b'R') => {
                let new = fields.next().context("missing renamed path in git diff")?;
                diff.moved.insert(new.to_owned(), old.clone());
                diff.removed.insert(old);
            }
            Some(b'A') => {
                diff.added.insert(old);
            }
            Some(b'D') => {
                diff.removed.insert(old);
            }
            Some(b'M') => {
                diff.modified.insert(old);
            }
            _ => {}
        }
    }
    Ok(diff)
}

/// Two trees compared file by file, with no renames: a request's head and base.
pub fn between(head: &dyn Source, base: &dyn Source) -> Result<Diff> {
    let (now, then) = (head.paths()?, base.paths()?);
    let mut diff = Diff::default();
    for path in &now {
        match (head.read(path)?, base.read(path)?) {
            (_, None) => {
                diff.added.insert(path.clone());
            }
            (a, b) if a != b => {
                diff.modified.insert(path.clone());
            }
            _ => {}
        }
    }
    for path in then {
        if now.binary_search(&path).is_err() {
            diff.removed.insert(path);
        }
    }
    Ok(diff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn two_trees_compare_file_by_file() {
        let base = Mem::new([("a", "1"), ("b", "1"), ("c", "1")]);
        let head = Mem::new([("a", "1"), ("b", "2"), ("d", "1")]);
        let diff = between(&head, &base).unwrap();
        assert_eq!(diff.added, set(&["d"]));
        assert_eq!(diff.removed, set(&["c"]));
        assert_eq!(diff.modified, set(&["b"]));
        assert!(diff.moved.is_empty());
        assert_eq!(
            diff.touched().into_iter().collect::<Vec<_>>(),
            ["b", "c", "d"]
        );
        assert_eq!(between(&base, &base).unwrap(), Diff::default());
    }

    #[test]
    fn a_renamed_path_is_touched_by_both_names() {
        let diff = Diff {
            moved: BTreeMap::from([("new".to_owned(), "old".to_owned())]),
            removed: set(&["old"]),
            ..Diff::default()
        };
        assert_eq!(
            diff.touched().into_iter().collect::<Vec<_>>(),
            ["new", "old"]
        );
    }
}

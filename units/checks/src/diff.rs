//! A change's paths against the base. v2's `crates/ci/src/structure.rs`: `merge_base`,
//! `renames` and `Diff`, moved; `scan`, `compare`, `judge` and `GROUPS` are not carried
//! (v2's crate groups do not exist in v3).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, bail};

use crate::source::{COUNT_PINS, Replay, Source, git, git_output, nul_fields};

/// The merge base of `HEAD` and `reference`, or of `origin/main` and then `main`; and the
/// reference that gave it.
pub fn merge_base(root: &Path, reference: Option<&str>) -> Result<(String, String)> {
    // A reference that starts with `-` is an option to git, not a revision.
    if reference.is_some_and(|r| r.starts_with('-')) {
        bail!("--base {}: not a revision", reference.unwrap_or_default());
    }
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
    /// The modified paths that are no regular file before or after: a link or a submodule.
    pub irregular: BTreeSet<String>,
    /// The modified paths whose Git file mode changed (for example `100644` to `100755`).
    pub mode_changed: BTreeSet<String>,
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
    let args = [
        "diff",
        COUNT_PINS,
        "--find-renames",
        "--raw",
        "-z",
        commit,
        "--",
    ];
    let output = git(root, &args)?;
    parse_raw(&output)
}

/// One commit or tree against another, with git's renames. A replay may have written either.
pub fn commits(repo: &Replay, from: &str, to: &str) -> Result<Diff> {
    let args = [
        "diff",
        COUNT_PINS,
        "--find-renames",
        "--raw",
        "-z",
        from,
        to,
        "--",
    ];
    let output = repo.git(&args)?;
    parse_raw(&output)
}

/// Git's `--raw -z` output: `:<mode> <mode> <object> <object> <status>`, the old side first,
/// then one path, or two for a rename or a copy.
pub fn parse_raw(output: &str) -> Result<Diff> {
    let mut fields = nul_fields(output);
    let mut diff = Diff::default();
    while let Some(entry) = fields.next() {
        let meta: Vec<&str> = entry.split(' ').collect();
        let [then, now, _, _, status] = meta.as_slice() else {
            bail!("unreadable entry in git diff: {entry}");
        };
        let regular = then.starts_with(":100") && now.starts_with("100");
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
            // A typechange (a file that became a link, or the reverse) changes the path.
            Some(b'M' | b'T') => {
                if !regular {
                    diff.irregular.insert(old.clone());
                }
                if then.strip_prefix(':') != Some(now) {
                    diff.mode_changed.insert(old.clone());
                }
                diff.modified.insert(old);
            }
            // A copy names a second path, which is new; the first stays as it was.
            Some(b'C') => {
                let new = fields.next().context("missing copied path in git diff")?;
                diff.added.insert(new.to_owned());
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

    #[test]
    fn every_status_of_git_is_read_and_a_copy_consumes_both_paths() {
        // A rename over a kept path, a typechange, a copy (two paths), then an addition:
        // had the copy's second path stayed unread, `new.txt` would be a status.
        let out = [
            ":100644 100644 1 2 R100\0old\0kept\0",
            ":100644 120000 1 2 T\0link\0",
            ":100644 100644 1 2 C75\0from\0to\0",
            ":000000 100644 0 2 A\0new.txt\0",
            ":100644 100755 1 2 M\0m\0",
            ":100644 000000 1 0 D\0gone\0",
        ]
        .concat();
        let diff = parse_raw(&out).unwrap();
        assert_eq!(
            diff.moved,
            BTreeMap::from([("kept".to_owned(), "old".to_owned())])
        );
        assert_eq!(diff.removed, set(&["old", "gone"]));
        assert_eq!(diff.modified, set(&["link", "m"]));
        assert_eq!(diff.added, set(&["to", "new.txt"]));
        assert_eq!(diff.irregular, set(&["link"]));
        assert_eq!(diff.mode_changed, set(&["link", "m"]));
        assert!(parse_raw(":100644 100644 1 2 C75\0from\0").is_err());
        assert!(parse_raw("M\0m\0").is_err());
    }

    #[test]
    fn a_modified_path_is_regular_only_where_both_sides_are() {
        for (modes, irregular) in [
            (":100644 100644 1 2 M", false),
            (":100755 100644 1 2 M", false),
            (":100644 120000 1 2 T", true),
            (":120000 100644 1 2 T", true),
            (":120000 120000 1 2 M", true),
            (":160000 160000 1 2 M", true),
        ] {
            let diff = parse_raw(&format!("{modes}\0a\0")).unwrap();
            assert_eq!(diff.modified, set(&["a"]), "{modes}");
            assert_eq!(diff.irregular.contains("a"), irregular, "{modes}");
        }
    }
}

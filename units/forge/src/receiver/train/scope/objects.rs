//! Git in the hook's object quarantine. Read each file by the object ID
//! returned with its mode and size, never from a worktree.
use super::{Change, Member, Names, Source, unit_name};
use crate::receiver::Config;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::command::read_bounded;
use hgl_ai_kit::hub::is_head;
use std::process::{Command, Stdio};

pub(in crate::receiver::train) struct Objects<'a>(pub(in crate::receiver::train) &'a Config);

fn read_git_output(stdout: impl std::io::Read, limit: usize) -> Result<String> {
    // Leave room for the shared reader's extra byte when detecting overflow.
    let max_limit = usize::try_from(u64::MAX - 1).unwrap_or(usize::MAX);
    read_bounded(stdout, "gate input", limit.min(max_limit))
}

fn git(args: &[&str], limit: usize) -> Result<String> {
    let mut child = Command::new("git")
        .args(["--no-replace-objects", "--literal-pathspecs"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped output");
    let result = read_git_output(stdout, limit);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let text = result?;
    ensure!(status.success(), "git {} failed", args[0]);
    Ok(text)
}

fn fields(text: &str) -> Result<impl Iterator<Item = &str>> {
    ensure!(
        text.is_empty() || text.ends_with('\0'),
        "incomplete Git list"
    );
    Ok(text.split_terminator('\0'))
}

fn entry(line: &str) -> Result<(&str, &str, &str, &str, &str)> {
    let (meta, path) = line.split_once('\t').context("invalid Git entry")?;
    let mut parts = meta.split_ascii_whitespace();
    let (Some(mode), Some(kind), Some(id), Some(size), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        anyhow::bail!("invalid Git metadata")
    };
    ensure!(is_head(id), "invalid Git object");
    Ok((mode, kind, id, size, path))
}

impl Objects<'_> {
    fn files(&self, at: &str, paths: &[&str], read: &str) -> Result<Option<String>> {
        let mut args = vec!["ls-tree", "--full-tree", "-lz", at, "--"];
        args.extend_from_slice(paths);
        let listing = git(&args, self.0.max_gate_tree_bytes)?;
        let mut need: std::collections::BTreeSet<_> = paths.iter().copied().collect();
        let mut blob = None;
        for line in fields(&listing)? {
            let (mode, kind, id, size, path) = entry(line)?;
            ensure!(
                need.remove(path) && kind == "blob" && matches!(mode, "100644" | "100755"),
                "invalid gate file"
            );
            if path == read {
                let size: usize = size.parse()?;
                ensure!(size <= self.0.max_gate_file_bytes, "gate file too large");
                let text = git(&["cat-file", "blob", id], size)?;
                ensure!(text.len() == size, "incomplete gate file");
                blob = Some(text);
            }
        }
        ensure!(
            paths.len() == 1 || need.is_empty(),
            "incomplete unit in kit inventory"
        );
        Ok(blob)
    }
}
fn change(text: &str) -> Result<Change> {
    let mut paths = Names::new();
    let mut regular_edits = true;
    let mut entries = fields(text)?;
    while let Some(line) = entries.next() {
        let meta = line.strip_prefix(':').context("invalid raw diff")?;
        let fields: Vec<_> = meta.split(' ').collect();
        let [before, after, old, new, status] = fields.as_slice() else {
            anyhow::bail!("invalid diff fields")
        };
        ensure!(
            is_head(old) && is_head(new) && matches!(*status, "A" | "D" | "M" | "T"),
            "invalid diff entry"
        );
        let regular = |mode: &str| matches!(mode, "100644" | "100755");
        regular_edits &= *status == "M" && regular(before) && regular(after);
        let path = entries.next().context("missing diff path")?;
        ensure!(
            !path.is_empty() && paths.insert(path.to_owned()),
            "invalid diff path"
        );
    }
    Ok(Change {
        paths,
        regular_edits,
    })
}

impl Source for Objects<'_> {
    fn merge(&self, member: &Member, parent: &str) -> Result<String> {
        member.verify(parent)
    }
    fn fork(&self, parent: &str, head: &str) -> Result<String> {
        let result = git(
            &["merge-base", "--all", parent, head],
            self.0.max_gate_diff_bytes,
        )?;
        let fork = result.trim_end();
        ensure!(is_head(fork), "missing or ambiguous merge base");
        Ok(fork.to_owned())
    }

    fn paths(&self, from: &str, to: &str) -> Result<Change> {
        let text = git(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--ignore-submodules=none",
                "--no-ext-diff",
                from,
                to,
                "--",
            ],
            self.0.max_gate_diff_bytes,
        )?;
        change(&text)
    }

    fn inventory(&self, at: &str) -> Result<Names> {
        let listing = git(
            &["ls-tree", "--full-tree", "-lz", at, "--", "units/"],
            self.0.max_gate_tree_bytes,
        )?;
        let mut units = Names::new();
        for line in fields(&listing)? {
            let (_, kind, _, _, path) = entry(line)?;
            if kind == "tree" {
                let unit = path
                    .strip_prefix("units/")
                    .context("unexpected directory")?;
                ensure!(unit_name(unit), "invalid unit directory");
                units.insert(unit.to_owned());
            }
        }
        Ok(units)
    }

    fn manifest(&self, at: &str, unit: &str, whole: bool) -> Result<Option<String>> {
        let manifest = format!("units/{unit}/unit.toml");
        if !whole {
            return self.files(at, &[&manifest], &manifest);
        }
        self.files(
            at,
            &[
                &manifest,
                &format!("units/{unit}/recipe.toml"),
                &format!("units/{unit}/tests.toml"),
            ],
            &manifest,
        )
    }

    fn files_below(&self, at: &str, dir: &str) -> Result<super::Files> {
        let listing = git(
            &["ls-tree", "--full-tree", "-rlz", at, "--", dir],
            self.0.max_gate_tree_bytes,
        )?;
        let mut files = super::Files::new();
        for line in fields(&listing)? {
            let (mode, _, id, _, path) = entry(line)?;
            let name = path.strip_prefix(dir).context("unexpected gate file")?;
            ensure!(
                !name.is_empty()
                    && files
                        .insert(name.into(), (mode.into(), id.into()))
                        .is_none(),
                "invalid gate file list"
            );
        }
        Ok(files)
    }

    fn file(&self, at: &str, path: &str) -> Result<String> {
        self.files(at, &[path], path)?
            .context("missing gate recipe")
    }

    fn release(&self, at: &str) -> Result<String> {
        const LIST: &str = "units/release/release.toml";
        self.files(at, &[LIST], LIST)?
            .context("missing release list")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stop_at_one_byte_over_the_configured_ceiling() {
        assert_eq!(read_git_output("éa".as_bytes(), 3).unwrap(), "éa");
        assert!(read_git_output(&b"\xff"[..], 1).is_err());
        let mut bytes = &b"abcde"[..];
        assert!(read_git_output(&mut bytes, 3).is_err());
        assert_eq!(bytes, b"e");
    }

    #[test]
    fn reads_git_output_with_the_largest_byte_limit() {
        let text = "abc";
        let output = read_git_output(text.as_bytes(), usize::MAX).unwrap();
        assert_eq!(output, text);
    }

    #[test]
    fn raw_diff_keeps_the_status_and_both_modes_for_the_kit_exception() {
        let hash = "a".repeat(40);
        let raw = |before: &str, after: &str, status: &str| {
            format!(
                ":100644 100644 {hash} {hash} M\0kit/Cargo.toml\0:{before} {after} {hash} {hash} {status}\0units/alpha/Cargo.lock\0"
            )
        };
        let changed = change(&raw("100644", "100755", "M")).unwrap();
        assert!(changed.regular_edits);
        assert_eq!(changed.paths.len(), 2);
        for (before, after, status) in [
            ("100644", "000000", "D"),
            ("000000", "100644", "A"),
            ("100644", "120000", "T"),
            ("120000", "120000", "M"),
            ("120000", "100644", "M"),
            ("100644", "160000", "M"),
            ("100644", "100644", "D"),
        ] {
            assert!(!change(&raw(before, after, status)).unwrap().regular_edits);
        }
    }

    #[test]
    fn tree_entries_and_paths_are_nul_delimited() {
        let hash = "a".repeat(40);
        let listing = format!(
            "040000 tree {hash}       -\tunits/alpha\x00100644 blob {hash}     123\tunits/a\nb\tfile\0"
        );
        let rows = fields(&listing)
            .unwrap()
            .map(entry)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows[0].4, "units/alpha");
        assert_eq!(rows[1].3, "123");
        assert_eq!(rows[1].4, "units/a\nb\tfile");
        assert!(fields("partial").is_err());
        assert!(entry("100644 blob -\tfile").is_err());
    }
}

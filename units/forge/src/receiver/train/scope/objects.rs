//! Git in the hook's object quarantine. Read each file by the object ID
//! returned with its mode and size, never from a worktree.
use super::{Names, Source, unit_name};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::hub::is_head;

pub(in crate::receiver::train) struct Objects;

fn git(args: &[&str]) -> Result<String> {
    let mut command = vec!["--no-replace-objects", "--literal-pathspecs"];
    command.extend_from_slice(args);
    super::super::git(&command)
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

fn files(at: &str, paths: &[&str], read: &str) -> Result<Option<String>> {
    let mut args = vec!["ls-tree", "--full-tree", "-lz", at, "--"];
    args.extend_from_slice(paths);
    let listing = git(&args)?;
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
            ensure!(size <= 1 << 20, "gate file too large");
            let text = git(&["cat-file", "blob", id])?;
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

impl Source for Objects {
    fn fork(&self, parent: &str, head: &str) -> Result<String> {
        let result = git(&["merge-base", "--all", parent, head])?;
        let fork = result.trim_end();
        ensure!(is_head(fork), "missing or ambiguous merge base");
        Ok(fork.to_owned())
    }

    fn paths(&self, from: &str, to: &str) -> Result<Names> {
        let text = git(&[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "--no-ext-diff",
            from,
            to,
            "--",
        ])?;
        Ok(fields(&text)?.map(String::from).collect())
    }

    fn inventory(&self, at: &str) -> Result<Names> {
        let listing = git(&["ls-tree", "--full-tree", "-lz", at, "--", "units/"])?;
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
            return files(at, &[&manifest], &manifest);
        }
        files(
            at,
            &[
                &manifest,
                &format!("units/{unit}/recipe.toml"),
                &format!("units/{unit}/tests.toml"),
            ],
            &manifest,
        )
    }

    fn release(&self, at: &str) -> Result<String> {
        const LIST: &str = "units/release/release.toml";
        files(at, &[LIST], LIST)?.context("missing release list")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

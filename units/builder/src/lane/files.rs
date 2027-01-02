//! The files of a landed commit that deploy and the hub's rights need, for the record of
//! its artifact build (hgl-ai#4085): the unit's `unit.toml`, each `hub.toml` and, for the
//! release unit, its `release.toml` (`doc.builder.build.v2`, `files`).
use super::Lane;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

/// Whether `path` is `contracts/<owner>/hub.toml`.
fn hub_toml(path: &str) -> bool {
    let mut parts = path.split('/');
    parts.next() == Some("contracts")
        && parts.next().is_some()
        && parts.next() == Some("hub.toml")
        && parts.next().is_none()
}

impl Lane {
    /// Each file that commit `head` has of these, by its path, with its whole text.
    pub(super) fn landed_files(
        &self,
        src: &str,
        unit: &str,
        dir: &str,
        head: &str,
    ) -> Result<BTreeMap<String, String>> {
        let mut own = vec![crate::unit::path_in(dir, crate::unit::manifest_name(dir))];
        if unit == "release" {
            own.push("units/release/release.toml".into());
        }
        let paths = std::iter::once("contracts").chain(own.iter().map(String::as_str));
        self.read_tree_files(src, head, paths, |path| {
            hub_toml(path) || own.iter().any(|p| p == path)
        })
    }

    pub(super) fn read_tree_files<'a>(
        &self,
        src: &str,
        head: &'a str,
        paths: impl IntoIterator<Item = &'a str>,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<BTreeMap<String, String>> {
        let mut args = vec![
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-l",
            "-z",
            head,
            "--",
        ];
        args.extend(paths);
        let list = self.git(src, &args)?;
        let mut found = Vec::new();
        for entry in list.split_terminator('\0') {
            let (info, path) = entry.split_once('\t').context("invalid Git entry")?;
            if !wanted(path) {
                continue;
            }
            let info: Vec<_> = info.split_whitespace().collect();
            let [mode, _, object, size] = info[..] else {
                anyhow::bail!("invalid Git entry");
            };
            ensure!(mode.starts_with("100"), "{path} is no file");
            found.push((path, object, size.parse::<usize>()?));
        }
        // Without an object `git show` has the commit.
        if found.is_empty() {
            return Ok(BTreeMap::new());
        }
        // One command for all, since each is a run of cap, over ssh too. It gives the
        // texts one after the other, so the sizes tell where each ends.
        let mut args = vec!["show"];
        args.extend(found.iter().map(|(_, object, _)| *object));
        let out = self.exec.git(src, &args);
        let out = out.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot read the files of {head}");
        let mut rest = out.stdout.as_str();
        let mut files = BTreeMap::new();
        for (path, _, size) in found {
            // A text that is not UTF-8 has another length here than in Git.
            let (text, after) = rest
                .split_at_checked(size)
                .with_context(|| format!("cannot read {path} whole"))?;
            files.insert(path.to_owned(), text.to_owned());
            rest = after;
        }
        ensure!(rest.is_empty(), "the files of {head} have other sizes");
        Ok(files)
    }
}

crate::integration_items!("src_lane_files.rs");

//! Detect deletions introduced by the resolution of a merge from main.
use crate::{
    Trees,
    git_patch::{self, Hunk as Edit},
    limits::{Limits, MERGE_LOST_LINES},
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};

impl Trees {
    pub(crate) async fn check_merge_loss(&self, head: &str, author: &str) -> Result<()> {
        if self
            .scan(&["rev-list", "--merges", "-1", head])
            .await?
            .is_empty()
        {
            return Ok(());
        }
        let tip = self.main_tip().await?;
        let since = format!("^{tip}");
        let merges = self
            .scan(&[
                "rev-list",
                "--merges",
                "--no-commit-header",
                "--format=%H %P",
                head,
                &since,
            ])
            .await?;
        if merges.is_empty() {
            return Ok(());
        }
        let mainline = self.scan(&["rev-list", "--first-parent", &tip]).await?;
        let mainline: BTreeSet<_> = mainline.lines().collect();
        let limit = Limits::read(&self.git.stop.env).count(&MERGE_LOST_LINES);
        for line in merges.lines() {
            let parents: Vec<_> = line.split_whitespace().collect();
            let [merge, branch, others @ ..] = parents.as_slice() else {
                bail!("invalid merge ancestry");
            };
            for main in others.iter().copied().filter(|p| mainline.contains(p)) {
                let resolved = self.merge_changes(main, merge).await?;
                if resolved.is_empty() {
                    continue;
                }
                let replay = self.replay_merge(branch, main).await?;
                let base = self.merge_base_tree(branch, main).await?;
                let on_main = self.merge_changes(&base, main).await?;
                let on_branch = self.merge_changes(&base, branch).await?;
                let branch_added = on_branch
                    .values()
                    .any(|change| change.before.is_none() && change.after.is_some());
                // Follow each base path to main and each main path to the resolution.
                let main_paths: BTreeMap<_, _> = on_main
                    .iter()
                    .filter_map(|(old, change)| change.path.as_ref().map(|p| (p, old)))
                    .collect();
                for (path, change) in &resolved {
                    let old = main_paths.get(path).copied().unwrap_or(path);
                    let branch_edit = on_branch.get(old);
                    let main_edit = on_main
                        .get(old)
                        .filter(|edit| edit.path.as_ref() == Some(path));
                    if !(main_edit.is_some() && branch_edit.is_some()
                        || replay.involves(path)
                        || replay.involves(old)
                        || change.path.as_ref().is_some_and(|p| replay.involves(p)))
                    {
                        continue;
                    }
                    let Some(main_blob) = &change.before else {
                        continue;
                    };
                    let base_blob = replay
                        .base_blobs
                        .get(old)
                        .or_else(|| replay.base_blobs.get(path))
                        .or_else(|| main_edit.map_or(Some(main_blob), |edit| edit.before.as_ref()));
                    let branch_blob = replay
                        .branch_blobs
                        .get(old)
                        .or_else(|| replay.branch_blobs.get(path))
                        .or_else(|| {
                            branch_edit.map_or(base_blob, |edit| {
                                if edit.path.is_none() && branch_added {
                                    // An unmatched deletion alongside an added file may be a rewrite
                                    // at a new path. Without a match, don't credit a full deletion.
                                    base_blob
                                } else {
                                    edit.after.as_ref()
                                }
                            })
                        });
                    let resolved_diff = self
                        .blob_edits(Some(main_blob), change.after.as_ref())
                        .await?;
                    if resolved_diff.iter().all(|edit| edit.old_len == 0) {
                        continue;
                    }
                    let to_base = self.blob_edits(Some(main_blob), base_blob).await?;
                    let branch_diff = self.blob_edits(base_blob, branch_blob).await?;
                    let (count, first) = lost_lines(&resolved_diff, &to_base, &branch_diff);
                    let path = match std::str::from_utf8(path) {
                        Ok(path) => format!("{path:?}"),
                        Err(_) => format!(
                            "bytes:{}",
                            path.iter().map(|b| format!("{b:02x}")).collect::<String>()
                        ),
                    };
                    let declaration = format!("Intentional merge deletion {merge} {path}:");
                    if count > limit
                        && !author.lines().any(|line| {
                            line.strip_prefix(&declaration)
                                .is_some_and(|reason| !reason.trim().is_empty())
                        })
                    {
                        let first = first.context("a merge loss has no first line")?;
                        let blob = self.blob(main_blob).await?;
                        let sample = blob
                            .split(|b| *b == b'\n')
                            .nth(first as usize - 1)
                            .unwrap_or_default();
                        let sample =
                            crate::redact::single_line(&String::from_utf8_lossy(sample), 80);
                        return Err(Loss { detail: format!(
                                "Ready refused: {path} lost {count} lines from main in merge {merge} (limit {limit}, first lost main line {first}). If intended, include `{declaration} REASON` in the Ready body. First lost text: {sample}"
                            ) }.into());
                    }
                }
            }
        }
        Ok(())
    }

    async fn merge_changes(&self, from: &str, to: &str) -> Result<BTreeMap<Vec<u8>, Change>> {
        let out = self
            .git
            .stoppable_bytes(
                &self.checkout,
                [
                    "--no-replace-objects",
                    "diff-tree",
                    "-r",
                    "--raw",
                    "--no-abbrev",
                    // Follow renames that also removed most of the original file.
                    "--find-renames=10%",
                    "-l1000",
                    "--ignore-submodules=none",
                    "-z",
                    from,
                    to,
                    "--",
                ],
            )
            .await?;
        let mut fields = crate::nul_paths(&out);
        let mut changes = BTreeMap::new();
        while let Some(meta) = fields.next() {
            let fields_meta: Vec<_> = std::str::from_utf8(meta)?.split_whitespace().collect();
            let [old_mode, new_mode, before, after, status] = fields_meta.as_slice() else {
                bail!("invalid merge diff record");
            };
            let path = fields
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing merge diff path"))?;
            let new_path = if status.starts_with('R') {
                fields
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing rename destination"))?
            } else {
                path
            };
            let blob =
                |mode: &str, id: &str| matches!(mode, "100644" | "100755").then(|| id.to_owned());
            changes.insert(
                path.to_vec(),
                Change {
                    path: (*status != "D").then(|| new_path.to_vec()),
                    before: blob(old_mode.trim_start_matches(':'), before),
                    after: blob(new_mode, after),
                },
            );
        }
        Ok(changes)
    }

    async fn scan(&self, args: &[&str]) -> Result<String> {
        let mut argv = vec!["--no-replace-objects"];
        argv.extend_from_slice(args);
        let bytes = self.git.stoppable_bytes(&self.checkout, argv).await?;
        Ok(String::from_utf8(bytes)?)
    }

    async fn replay_merge(&self, branch: &str, main: &str) -> Result<Replay> {
        let args = [
            "--no-replace-objects",
            "merge-tree",
            "--write-tree",
            "--messages",
            "-z",
            branch,
            main,
        ];
        let out = self
            .git
            .stoppable_output(&self.checkout, args, None, None)
            .await?;
        ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "cannot replay merge {branch} with main {main}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Replay::parse(&out.stdout)
    }

    async fn merge_base_tree(&self, branch: &str, main: &str) -> Result<String> {
        let bases = self.scan(&["merge-base", "--all", branch, main]).await?;
        // The recursive merge combines the best bases from oldest to newest.
        let mut bases = bases.lines().rev().peekable();
        let mut combined = bases
            .next()
            .ok_or_else(|| anyhow::anyhow!("merge has no base"))?
            .to_owned();
        while let Some(base) = bases.next() {
            let tree = self.replay_merge(&combined, base).await?.tree;
            if bases.peek().is_none() {
                return Ok(tree);
            }
            // Preserve the ancestry of the intermediate tree for the next recursive merge.
            combined = self
                .scan(&[
                    "-c",
                    "user.name=Merge base",
                    "-c",
                    "user.email=merge-base@invalid",
                    "commit-tree",
                    "--no-gpg-sign",
                    &tree,
                    "-p",
                    &combined,
                    "-p",
                    base,
                    "-m",
                    "Merge base for Ready check",
                ])
                .await?
                .trim()
                .to_owned();
        }
        Ok(combined)
    }

    async fn blob(&self, id: &str) -> Result<Vec<u8>> {
        Ok(self
            .git
            .stoppable_bytes(&self.checkout, ["cat-file", "blob", id])
            .await?)
    }

    async fn text_lines(&self, blob: Option<&String>) -> Result<u64> {
        let Some(blob) = blob else { return Ok(0) };
        let bytes = self.blob(blob).await?;
        if bytes.iter().take(8000).any(|b| *b == 0) {
            return Ok(0);
        }
        let ends = u64::from(bytes.last().is_some_and(|b| *b != b'\n'));
        Ok(bytes.iter().filter(|b| **b == b'\n').count() as u64 + ends)
    }

    async fn blob_edits(&self, from: Option<&String>, to: Option<&String>) -> Result<Vec<Edit>> {
        if from == to {
            return Ok(Vec::new());
        }
        if let (Some(from), Some(to)) = (from, to) {
            let args = [
                "--no-replace-objects",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-indent-heuristic",
                "--diff-algorithm=myers",
                "--unified=0",
                "--inter-hunk-context=0",
                from,
                to,
                "--",
            ];
            let patch = self.git.stoppable_bytes(&self.checkout, args).await?;
            if !patch
                .split(|b| *b == b'\n')
                .any(|line| line.starts_with(b"Binary files "))
            {
                return read_edits(&patch);
            }
        }
        // For a binary transition only the text side has lines.
        let old_len = self.text_lines(from).await?;
        let new_len = self.text_lines(to).await?;
        Ok(vec![Edit {
            old: u64::from(old_len != 0),
            old_len,
            new: u64::from(new_len != 0),
            new_len,
        }])
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub(crate) struct Loss {
    detail: String,
}

struct Replay {
    tree: String,
    paths: BTreeSet<Vec<u8>>,
    base_blobs: BTreeMap<Vec<u8>, String>,
    branch_blobs: BTreeMap<Vec<u8>, String>,
}

impl Replay {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let mut fields = bytes.strip_suffix(&[0]).unwrap_or(bytes).split(|b| *b == 0);
        let tree = std::str::from_utf8(fields.next().unwrap_or_default())?.trim_end();
        crate::check_head(tree)?;
        let mut paths = BTreeSet::new();
        let mut base_blobs = BTreeMap::new();
        let mut branch_blobs = BTreeMap::new();
        for record in fields.by_ref().take_while(|record| !record.is_empty()) {
            let tab = record
                .iter()
                .position(|b| *b == b'\t')
                .context("missing conflict path")?;
            let meta: Vec<_> = std::str::from_utf8(&record[..tab])?
                .split_whitespace()
                .collect();
            let [mode, blob, stage] = meta.as_slice() else {
                bail!("invalid unmerged stage");
            };
            let path = &record[tab + 1..];
            paths.insert(path.to_vec());
            if matches!(*mode, "100644" | "100755") {
                match *stage {
                    "1" => {
                        base_blobs.insert(path.to_vec(), (*blob).to_owned());
                    }
                    "2" => {
                        branch_blobs.insert(path.to_vec(), (*blob).to_owned());
                    }
                    _ => {}
                }
            }
        }
        while let Some(count) = fields.next() {
            let count: usize = std::str::from_utf8(count)?.parse()?;
            let names: Vec<_> = fields.by_ref().take(count).collect();
            let kind = fields.next();
            ensure!(
                names.len() == count && kind.is_some() && fields.next().is_some(),
                "incomplete merge conflict record"
            );
            if kind.is_some_and(|kind| kind.starts_with(b"CONFLICT")) {
                paths.extend(names.into_iter().map(<[u8]>::to_vec));
            }
        }
        Ok(Self {
            tree: tree.to_owned(),
            paths,
            base_blobs,
            branch_blobs,
        })
    }

    fn involves(&self, path: &[u8]) -> bool {
        self.paths.contains(path)
            || path
                .iter()
                .enumerate()
                .any(|(i, byte)| *byte == b'/' && self.paths.contains(&path[..i]))
    }
}

struct Change {
    path: Option<Vec<u8>>,
    before: Option<String>,
    after: Option<String>,
}

fn read_edits(patch: &[u8]) -> Result<Vec<Edit>> {
    patch
        .split(|b| *b == b'\n')
        .filter(|line| line.starts_with(b"@@ "))
        .map(|line| Ok(git_patch::hunk(line)?))
        .collect()
}

// Map main line numbers to their unchanged base positions, then check whether the branch
// had already removed those positions. Equal text on another line grants no credit.
fn lost_lines(resolved: &[Edit], to_base: &[Edit], branch: &[Edit]) -> (u64, Option<u64>) {
    let mut base_edits = to_base.iter().peekable();
    let mut branch_edits = branch.iter().peekable();
    let (mut main_next, mut base_next) = (1, 1);
    let (mut count, mut first) = (0, None);
    for edit in resolved {
        for line in edit.old..edit.old + edit.old_len {
            while let Some(hunk) = base_edits.peek() {
                // An empty range is anchored to the preceding line.
                let end = hunk.old + hunk.old_len.max(1);
                if line < end {
                    break;
                }
                main_next = end;
                base_next = hunk.new + hunk.new_len.max(1);
                base_edits.next();
            }
            let main_only = base_edits
                .peek()
                .is_some_and(|hunk| hunk.old_len > 0 && line >= hunk.old);
            let excused = if main_only {
                false
            } else {
                let base = base_next + (line - main_next);
                while branch_edits
                    .peek()
                    .is_some_and(|hunk| hunk.old + hunk.old_len <= base)
                {
                    branch_edits.next();
                }
                branch_edits
                    .peek()
                    .is_some_and(|hunk| hunk.old <= base && hunk.old_len > 0)
            };
            if !excused {
                count += 1;
                first.get_or_insert(line);
            }
        }
    }
    (count, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edits(headers: &str) -> Vec<Edit> {
        read_edits(headers.as_bytes()).unwrap()
    }

    #[test]
    fn logical_directory_conflicts_can_have_no_unmerged_stages() {
        let mut out = b"0123456789012345678901234567890123456789\0\0".to_vec();
        for field in [
            &b"2"[..],
            b"old",
            b"new",
            b"CONFLICT (directory rename suggested)",
            b"directory moved",
            b"1",
            b"unrelated",
            b"Auto-merging",
            b"auto-merging unrelated",
        ] {
            out.extend_from_slice(field);
            out.push(0);
        }
        let replay = Replay::parse(&out).unwrap();
        assert!(replay.involves(b"old/contents"));
        assert!(replay.involves(b"new"));
        assert!(!replay.involves(b"older/contents"));
        assert!(!replay.involves(b"unrelated"));
    }

    #[test]
    fn credits_only_branch_deletions_at_the_same_base_positions() {
        let resolved = edits("@@ -2,5 +1,0 @@\n");
        // Main inserted lines 2 and 3. Its lines 4 through 6 are base lines 2 through 4.
        let to_base = edits("@@ -2,2 +1,0 @@\n");
        let branch = edits("@@ -2,2 +1,0 @@\n");
        assert_eq!(lost_lines(&resolved, &to_base, &branch), (3, Some(2)));
        assert_eq!(
            lost_lines(&edits("@@ -4,2 +3,0 @@\n"), &to_base, &branch),
            (0, None)
        );
    }

    #[test]
    fn maps_past_a_line_that_main_already_deleted() {
        let to_base = edits("@@ -1,0 +2 @@\n");
        let branch = edits("@@ -3 +2,0 @@\n");
        assert_eq!(
            lost_lines(&edits("@@ -2 +1,0 @@\n"), &to_base, &branch),
            (0, None)
        );
    }
}

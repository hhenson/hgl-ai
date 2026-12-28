//! Detect deletions introduced by the resolution of a merge from main.
use crate::{
    Trees,
    limits::{Limits, MERGE_LOST_LINES},
};
use anyhow::{Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
};

impl Trees {
    pub(crate) async fn check_merge_loss(&self, head: &str, author: &str) -> Result<()> {
        let src = &self.checkout;
        let run = |args: &[&str]| self.git.run(src, args).map_err(anyhow::Error::from);
        let any = run(&["--no-replace-objects", "rev-list", "--merges", "-1", head])?;
        if any.is_empty() {
            return Ok(());
        }
        let tip = self.main_tip().await?;
        let since = format!("^{tip}");
        let merges = run(&[
            "--no-replace-objects",
            "rev-list",
            "--merges",
            "--parents",
            head,
            &since,
        ])?;
        let limit = Limits::read(&self.git.stop.env).count(&MERGE_LOST_LINES);
        for line in merges.lines() {
            let parents: Vec<_> = line.split_whitespace().collect();
            let [merge, branch, others @ ..] = parents.as_slice() else {
                bail!("invalid merge ancestry");
            };
            let mut main_parents = Vec::new();
            let mut branch_parent = None;
            for parent in std::iter::once(branch).chain(others) {
                if self.holds(src, &tip, parent)? {
                    main_parents.push(*parent);
                } else if branch_parent.is_none() {
                    branch_parent = Some(*parent);
                }
            }
            // A branch parent can have landed separately since this merge was made.
            // With both parents now reachable from main, keep the normal merge direction.
            let branch = branch_parent.unwrap_or_else(|| {
                main_parents.retain(|parent| parent != branch);
                *branch
            });
            for main in main_parents {
                let bases = run(&["--no-replace-objects", "merge-base", "--all", branch, main])?;
                let resolved = self.merge_changes(main, merge)?;
                let conflicts = self.merge_conflicts(branch, main)?;
                for base in bases.lines() {
                    let on_main = self.merge_changes(base, main)?;
                    let on_branch = self.merge_changes(base, branch)?;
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
                            || conflicts.contains(path)
                            || conflicts.contains(old)
                            || change.path.as_ref().is_some_and(|p| conflicts.contains(p)))
                        {
                            continue;
                        }
                        let Some(main_blob) = &change.before else {
                            continue;
                        };
                        let base_blob =
                            main_edit.map_or(Some(main_blob), |edit| edit.before.as_ref());
                        let branch_blob = branch_edit.map_or(base_blob, |edit| edit.after.as_ref());
                        let resolved_diff =
                            self.blob_edits(Some(main_blob), change.after.as_ref())?;
                        if resolved_diff.iter().all(|edit| edit.old_len == 0) {
                            continue;
                        }
                        let to_base = self.blob_edits(Some(main_blob), base_blob)?;
                        let branch_diff = self.blob_edits(base_blob, branch_blob)?;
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
                            let first = first.unwrap_or_default();
                            let sample = self.main_line(main_blob, first)?;
                            bail!(
                                "Ready refused: {path} lost {count} lines from main in merge {merge} (limit {limit}, first lost main line {first}). If intended, include `{declaration} REASON` in the Ready body. First lost text: {sample}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn merge_changes(&self, from: &str, to: &str) -> Result<BTreeMap<Vec<u8>, Change>> {
        let out = self.git.run_bytes_env(
            &self.checkout,
            [
                "--no-replace-objects",
                "diff-tree",
                "-r",
                "--raw",
                "--no-abbrev",
                "--find-renames",
                "-l0",
                "--ignore-submodules=none",
                "-z",
                from,
                to,
                "--",
            ],
            &[],
        )?;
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

    fn merge_conflicts(&self, branch: &str, main: &str) -> Result<BTreeSet<Vec<u8>>> {
        let args = [
            "--no-replace-objects",
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            branch,
            main,
        ];
        // Use the byte stream so conflict paths retain their exact bytes.
        let out = self.git.raw_output(&self.checkout, args)?;
        ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "cannot replay merge {branch} with main {main}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut fields = out.stdout.split(|byte| *byte == 0);
        let tree = fields.next().unwrap_or_default();
        crate::check_head(std::str::from_utf8(tree)?.trim_end())?;
        Ok(fields
            .take_while(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn main_line(&self, blob: &str, number: u64) -> Result<String> {
        Ok(self
            .git
            .read(&self.checkout, ["cat-file", "blob", blob], |input| {
                let mut line = Vec::new();
                let mut sample = String::new();
                for n in 1.. {
                    if input.read_until(b'\n', &mut line)? == 0 {
                        break;
                    }
                    if n == number {
                        sample = crate::redact::single_line(&String::from_utf8_lossy(&line), 80);
                    }
                    // Drain the blob so Git exits successfully even when the line is near the start.
                    line.clear();
                }
                Ok(sample)
            })?)
    }

    fn blob_edits(&self, from: Option<&String>, to: Option<&String>) -> Result<Vec<Edit>> {
        match (from, to) {
            (a, b) if a == b => Ok(Vec::new()),
            (Some(from), Some(to)) => {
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
                Ok(self.git.read(&self.checkout, args, read_edits)?)
            }
            (Some(blob), None) | (None, Some(blob)) => {
                let lines = self
                    .git
                    .read(&self.checkout, ["cat-file", "blob", blob], |input| {
                        let mut line = Vec::new();
                        let mut lines = 0;
                        let mut sampled = 0;
                        let mut binary = false;
                        while input.read_until(b'\n', &mut line)? != 0 {
                            let sample = (8000usize - sampled).min(line.len());
                            binary |= line[..sample].contains(&0);
                            sampled += sample;
                            lines += 1;
                            line.clear();
                        }
                        Ok(if binary { 0 } else { lines })
                    })?;
                Ok(vec![Edit {
                    old: if from.is_some() { 1 } else { 0 },
                    old_len: if from.is_some() { lines } else { 0 },
                    new: if to.is_some() { 1 } else { 0 },
                    new_len: if to.is_some() { lines } else { 0 },
                }])
            }
            (None, None) => Ok(Vec::new()),
        }
    }
}

struct Change {
    path: Option<Vec<u8>>,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Edit {
    old: u64,
    old_len: u64,
    new: u64,
    new_len: u64,
}

fn read_edits(input: &mut dyn BufRead) -> std::io::Result<Vec<Edit>> {
    let mut edits = Vec::new();
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if line.starts_with(b"@@ ") {
            let parse = || {
                let mut fields = line.split(|b| *b == b' ').skip(1);
                let range = |field: &str, sign| {
                    let range = field.strip_prefix(sign)?;
                    let (start, len) = range.split_once(',').unwrap_or((range, "1"));
                    Some((start.parse().ok()?, len.parse().ok()?))
                };
                let (old, old_len) = range(std::str::from_utf8(fields.next()?).ok()?, '-')?;
                let (new, new_len) = range(std::str::from_utf8(fields.next()?).ok()?, '+')?;
                Some(Edit {
                    old,
                    old_len,
                    new,
                    new_len,
                })
            };
            edits.push(parse().ok_or_else(|| std::io::Error::other("invalid merge diff hunk"))?);
        }
        line.clear();
    }
    Ok(edits)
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
        read_edits(&mut headers.as_bytes()).unwrap()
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

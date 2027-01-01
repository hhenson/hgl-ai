//! Detect deletions introduced by the resolution of a merge from main.
use crate::{
    Trees,
    git_patch::{self, Hunk as Edit},
    limits::{Limits, MERGE_LOST_LINES},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

impl Trees {
    pub(crate) async fn check_merge_loss(
        &self,
        head: &str,
        task_start: &str,
        author: &str,
    ) -> std::result::Result<Vec<String>, Loss> {
        self.find_merge_loss(head, task_start, author, false).await
    }

    /// The check inside a turn, on the head and, where a merge waits for its commit, on the
    /// files as they are. What cannot be checked now is left to the round end.
    pub(crate) async fn check_merge_loss_now(
        &self,
        dir: &Path,
        task_start: &str,
        author: &str,
    ) -> std::result::Result<(), Loss> {
        let (trees, at) = (self.clone(), dir.to_owned());
        let work = tokio::task::spawn_blocking(move || trees.waiting_merge(&at));
        let made = work.await.map_err(anyhow::Error::from);
        let waiting = made.and_then(|made| Ok(made?)).unwrap_or_else(|why| {
            tracing::warn!("the merge that waits is checked at the round end alone: {why}");
            None
        });
        let waits = waiting.is_some();
        let head = waiting.as_deref().unwrap_or("HEAD");
        self.find_merge_loss(head, task_start, author, waits)
            .await?;
        Ok(())
    }

    /// `waits`: `head` stands for a merge that has no commit yet.
    async fn find_merge_loss(
        &self,
        head: &str,
        task_start: &str,
        author: &str,
        waits: bool,
    ) -> std::result::Result<Vec<String>, Loss> {
        let mut remarks = Vec::new();
        if let Err(error) = self
            .scan_merge_loss(head, task_start, author, waits, &mut remarks)
            .await
        {
            match error.downcast::<Loss>() {
                Ok(loss) => return Err(loss),
                Err(why) => remark(&mut remarks, format!("check incomplete: {why}")),
            }
        }
        Ok(remarks)
    }

    async fn scan_merge_loss(
        &self,
        head: &str,
        task_start: &str,
        author: &str,
        waits: bool,
        remarks: &mut Vec<String>,
    ) -> Result<()> {
        let before_task = format!("^{task_start}");
        if self
            .scan(&[
                "rev-list",
                "--first-parent",
                "--merges",
                "-1",
                head,
                &before_task,
            ])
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
                "--first-parent",
                "--no-commit-header",
                "--format=%H %P",
                head,
                &since,
                &before_task,
            ])
            .await?;
        if merges.is_empty() {
            return Ok(());
        }
        let wanted = merges
            .lines()
            .flat_map(|line| line.split_whitespace().skip(2))
            .collect::<BTreeSet<_>>();
        let out = self
            .git
            .stoppable_output(
                &self.checkout,
                ["--no-replace-objects", "rev-list", "--first-parent", &tip],
                None,
                Some(crate::child::Prefix::MatchingLines(&wanted)),
            )
            .await?;
        let mainline: BTreeSet<_> = std::str::from_utf8(&out.stdout)?.lines().collect();
        // Closing the pipe after the last match can interrupt rev-list.
        use std::os::unix::process::ExitStatusExt as _;
        ensure!(
            out.status.success()
                || (out.status.signal() == Some(libc::SIGPIPE) && mainline == wanted),
            "Git main history failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let limit = Limits::read(&self.git.stop.env).count(&MERGE_LOST_LINES);
        for line in merges.lines() {
            let parents: Vec<_> = line.split_whitespace().collect();
            let [merge, branch, others @ ..] = parents.as_slice() else {
                bail!("invalid merge ancestry");
            };
            let [main] = others else {
                if others.iter().any(|parent| mainline.contains(parent)) {
                    remark(remarks, format!("merge {merge} has more than two parents"));
                }
                continue;
            };
            if !mainline.contains(main) {
                continue;
            }
            let merge = Merge {
                commit: merge,
                main,
                waits: waits && *merge == head,
            };
            if let Err(why) = self
                .check_merge(merge, branch, author, limit, remarks)
                .await
            {
                if why.is::<Loss>() {
                    return Err(why);
                }
                remark(remarks, format!("{merge} skipped: {why}"));
            }
        }
        Ok(())
    }

    async fn check_merge(
        &self,
        merge: Merge<'_>,
        branch: &str,
        author: &str,
        limit: u64,
        remarks: &mut Vec<String>,
    ) -> Result<()> {
        let main = merge.main;
        let resolved = self.merge_changes(main, merge.commit).await?;
        if resolved.is_empty() {
            return Ok(());
        }
        let bases = self.scan(&["merge-base", "--all", branch, main]).await?;
        let mut bases = bases.lines();
        let Some(base) = bases.next().filter(|_| bases.next().is_none()) else {
            remark(remarks, format!("{merge} has no unique merge base"));
            return Ok(());
        };
        let conflicts = match self.merge_conflicts(branch, main).await {
            Ok(paths) => paths,
            Err(why) => {
                remark(remarks, format!("{merge}, conflict replay skipped: {why}"));
                BTreeSet::new()
            }
        };
        let on_main = self.merge_changes(base, main).await?;
        let on_branch = self.merge_changes(base, branch).await?;
        let branch_added = on_branch
            .values()
            .any(|change| change.before.is_none() && change.after.is_some());
        let resolved_added = resolved
            .values()
            .any(|change| change.before.is_none() && change.after.is_some());
        let main_removed = on_main.iter().any(|(path, change)| {
            change.path.is_none() && (on_branch.contains_key(path) || involves(&conflicts, path))
        });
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
            let Some(main_blob) = &change.before else {
                continue;
            };
            let path_label = path_label(path);
            let unresolved = change.path.is_none() && resolved_added
                || branch_edit.is_some_and(|edit| edit.path.is_none()) && branch_added
                || main_edit.is_some_and(|edit| edit.before.is_none()) && main_removed;
            if unresolved {
                remark(
                    remarks,
                    format!("{merge}, {path_label}: file correspondence is unclear"),
                );
                continue;
            }
            if !(main_edit.is_some() && branch_edit.is_some()
                || involves(&conflicts, path)
                || involves(&conflicts, old)
                || change
                    .path
                    .as_ref()
                    .is_some_and(|p| involves(&conflicts, p)))
            {
                continue;
            }
            let base_blob = main_edit.map_or(Some(main_blob), |edit| edit.before.as_ref());
            let branch_blob = branch_edit.map_or(base_blob, |edit| edit.after.as_ref());
            let Some(branch_blob) = branch_blob else {
                continue;
            };
            let file = FileComparison {
                main: main_blob,
                branch: branch_blob,
                base: base_blob,
                resolution: change.after.as_ref(),
            };
            if let Err(why) = self
                .check_file(file, merge, &path_label, author, limit, remarks)
                .await
            {
                if why.is::<Loss>() {
                    return Err(why);
                }
                remark(remarks, format!("{merge}, {path_label} skipped: {why}"));
            }
        }
        Ok(())
    }

    async fn check_file(
        &self,
        file: FileComparison<'_>,
        merge: Merge<'_>,
        path_label: &str,
        author: &str,
        limit: u64,
        remarks: &mut Vec<String>,
    ) -> Result<()> {
        let FileComparison {
            main: main_blob,
            branch: branch_blob,
            base: base_blob,
            resolution,
        } = file;
        let main_lines = self.text_lines(Some(main_blob)).await?;
        let branch_lines = self.text_lines(Some(branch_blob)).await?;
        let resolved_lines = self.text_lines(resolution).await?;
        let (Some(main_lines), Some(branch_lines)) = (main_lines, branch_lines) else {
            remark(
                remarks,
                format!("{merge}, {path_label}: a parent file is binary"),
            );
            return Ok(());
        };
        if resolved_lines.unwrap_or(0) >= main_lines.min(branch_lines) {
            return Ok(());
        }
        let resolved_diff = self.blob_edits(Some(main_blob), resolution).await?;
        if resolved_diff.iter().all(|edit| edit.old_len == 0) {
            return Ok(());
        }
        let to_base = self.blob_edits(Some(main_blob), base_blob).await?;
        let branch_diff = self.blob_edits(base_blob, Some(branch_blob)).await?;
        let (count, first) = lost_lines(&resolved_diff, &to_base, &branch_diff);
        if count > limit && !merge.declared(path_label, author) {
            let declaration = declaration(merge.name(), path_label);
            let first = first.context("a merge loss has no first line")?;
            let blob = self.blob(main_blob).await?;
            let sample = blob
                .split(|b| *b == b'\n')
                .nth(first as usize - 1)
                .unwrap_or_default();
            let sample = crate::redact::single_line(&String::from_utf8_lossy(sample), 80);
            return Err(Loss { detail: format!(
                                "Ready refused: {path_label} lost {count} lines from main in {merge} (limit {limit}, first lost main line {first}). If intended, include `{declaration} REASON` in the Ready body. First lost text: {sample}"
                            ) }.into());
        }
        Ok(())
    }

    async fn merge_changes(&self, from: &str, to: &str) -> Result<BTreeMap<Vec<u8>, Change>> {
        let out = self
            .scan_bytes([
                "--no-replace-objects",
                "diff-tree",
                "-r",
                "--raw",
                "--no-abbrev",
                "--find-renames",
                "-l1000",
                "--ignore-submodules=none",
                "-z",
                from,
                to,
                "--",
            ])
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
        let bytes = self.scan_bytes(argv).await?;
        Ok(String::from_utf8(bytes)?)
    }

    async fn scan_output<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
    ) -> Result<std::process::Output> {
        const MAX_OUTPUT: usize = 8 * 1024 * 1024;
        let out = self
            .git
            .stoppable_output(
                &self.checkout,
                args,
                None,
                Some(crate::child::Prefix::Bytes(MAX_OUTPUT as u64 + 1)),
            )
            .await?;
        ensure!(
            out.stdout.len() <= MAX_OUTPUT,
            "Git output exceeds the {MAX_OUTPUT}-byte check limit"
        );
        Ok(out)
    }

    async fn scan_bytes<'a>(&self, args: impl IntoIterator<Item = &'a str>) -> Result<Vec<u8>> {
        let out = self.scan_output(args).await?;
        ensure!(
            out.status.success(),
            "Git comparison failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    async fn merge_conflicts(&self, branch: &str, main: &str) -> Result<BTreeSet<Vec<u8>>> {
        let args = [
            "--no-replace-objects",
            "merge-tree",
            "--write-tree",
            "--messages",
            "--name-only",
            "-z",
            branch,
            main,
        ];
        let out = self.scan_output(args).await?;
        ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "cannot replay merge {branch} with main {main}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        conflict_paths(&out.stdout)
    }

    async fn blob(&self, id: &str) -> Result<Vec<u8>> {
        self.scan_bytes(["cat-file", "blob", id]).await
    }

    async fn text_lines(&self, blob: Option<&String>) -> Result<Option<u64>> {
        let Some(blob) = blob else { return Ok(Some(0)) };
        let bytes = self.blob(blob).await?;
        if bytes.iter().take(8000).any(|b| *b == 0) {
            return Ok(None);
        }
        let ends = u64::from(bytes.last().is_some_and(|b| *b != b'\n'));
        Ok(Some(
            bytes.iter().filter(|b| **b == b'\n').count() as u64 + ends,
        ))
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
            let patch = self.scan_bytes(args).await?;
            if !patch
                .split(|b| *b == b'\n')
                .any(|line| line.starts_with(b"Binary files "))
            {
                return read_edits(&patch);
            }
        }
        // For a binary transition only the text side has lines.
        let old_len = self.text_lines(from).await?.unwrap_or_default();
        let new_len = self.text_lines(to).await?.unwrap_or_default();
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

/// A merge from main under examination.
#[derive(Clone, Copy)]
struct Merge<'a> {
    commit: &'a str,
    main: &'a str,
    /// `commit` only stands for it: the round end makes another one.
    waits: bool,
}

impl Merge<'_> {
    /// What the author can call it by now.
    fn name(&self) -> &str {
        if self.waits { self.main } else { self.commit }
    }

    /// Whether `author` gives a reason for the deletion. A merge that waited when the Ready
    /// was asked for is named by its main, also once it has its commit. The author copies the
    /// line from a refusal, which each unit that hands it on escapes once more.
    fn declared(&self, path_label: &str, author: &str) -> bool {
        const MOST_ESCAPED: usize = 3;
        let labels: Vec<_> = std::iter::successors(Some(path_label.to_owned()), |label| {
            Some(crate::redact::escape(label))
        })
        .take(1 + MOST_ESCAPED)
        .collect();
        let named: Vec<_> = [self.commit, self.main]
            .iter()
            .flat_map(|name| labels.iter().map(|label| declaration(name, label)))
            .collect();
        author.lines().any(|line| {
            named
                .iter()
                .filter_map(|declaration| line.strip_prefix(declaration.as_str()))
                .any(|reason| !reason.trim().is_empty())
        })
    }
}

impl std::fmt::Display for Merge<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = if self.waits {
            "the uncommitted merge of main"
        } else {
            "merge"
        };
        write!(f, "{what} {}", self.name())
    }
}

fn declaration(name: &str, path_label: &str) -> String {
    format!("Intentional merge deletion {name} {path_label}:")
}

fn conflict_paths(bytes: &[u8]) -> Result<BTreeSet<Vec<u8>>> {
    let mut fields = bytes.strip_suffix(&[0]).unwrap_or(bytes).split(|b| *b == 0);
    let tree = std::str::from_utf8(fields.next().unwrap_or_default())?.trim_end();
    crate::check_head(tree)?;
    let mut paths: BTreeSet<_> = fields
        .by_ref()
        .take_while(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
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
    Ok(paths)
}

fn involves(paths: &BTreeSet<Vec<u8>>, path: &[u8]) -> bool {
    paths.contains(path)
        || path
            .iter()
            .enumerate()
            .any(|(i, byte)| *byte == b'/' && paths.contains(&path[..i]))
}

fn path_label(path: &[u8]) -> String {
    match std::str::from_utf8(path) {
        Ok(path) => format!("{path:?}"),
        Err(_) => format!(
            "bytes:{}",
            path.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ),
    }
}

fn remark(remarks: &mut Vec<String>, text: String) {
    match remarks.len() {
        0..=3 => remarks.push(crate::redact::single_line(&text, 280)),
        4 => remarks.push("Further merge loss remarks omitted.".into()),
        _ => {}
    }
}

struct FileComparison<'a> {
    main: &'a String,
    branch: &'a String,
    base: Option<&'a String>,
    resolution: Option<&'a String>,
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
        let paths = conflict_paths(&out).unwrap();
        assert!(involves(&paths, b"old/contents"));
        assert!(involves(&paths, b"new"));
        assert!(!involves(&paths, b"older/contents"));
        assert!(!involves(&paths, b"unrelated"));
    }

    #[test]
    fn a_deletion_is_declared_by_the_merge_or_its_main_and_with_a_reason() {
        let merge = Merge {
            commit: "c1",
            main: "m1",
            waits: false,
        };
        let waiting = Merge {
            waits: true,
            ..merge
        };
        assert_eq!((merge.name(), waiting.name()), ("c1", "m1"));
        for (text, declared) in [
            ("Intentional merge deletion c1 \"a\": moved", true),
            ("First.\nIntentional merge deletion m1 \"a\": moved", true),
            ("Intentional merge deletion m1 \"a\": ", false),
            ("Intentional merge deletion m1 \"b\": moved", false),
            ("Intentional merge deletion m2 \"a\": moved", false),
        ] {
            assert_eq!(merge.declared("\"a\"", text), declared, "{text}");
            assert_eq!(waiting.declared("\"a\"", text), declared, "{text}");
        }
    }

    #[test]
    fn a_declaration_copied_from_an_escaped_refusal_holds() {
        let merge = Merge {
            commit: "c1",
            main: "m1",
            waits: false,
        };
        for path in ["src/a.rs", "it's \"a\" \\ b", "tab\there"] {
            let label = path_label(path.as_bytes());
            let mut line = format!("{} moved", declaration("c1", &label));
            // As told in the turn, then in a failed turn's reason, then by the coordinator.
            for times in 0..=3 {
                assert!(merge.declared(&label, &line), "{times}: {line}");
                assert!(!merge.declared("\"other\"", &line), "{times}: {line}");
                line = crate::redact::single_line(&line, 1024);
            }
        }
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

    #[tokio::test]
    async fn a_long_main_still_checks_the_merge_and_reports_walk_failures() {
        let tip = "a".repeat(40);
        let parent = "b".repeat(40);
        let merge = "c".repeat(40);
        let branch = "d".repeat(40);
        let history = format!("{tip}\n").repeat(204_601) + &format!("{parent}\n");
        for (status, output) in [(0, history.as_str()), (1, "")] {
            let f = crate::scripted::fixture();
            f.script.expect(&[
                ("rev-list --first-parent --merges", 0, &merge),
                ("ls-remote", 0, &format!("{tip}\trefs/heads/main\n")),
                ("fetch", 0, ""),
                (
                    "rev-list --merges",
                    0,
                    &format!("{merge} {branch} {parent}\n"),
                ),
                ("rev-list --first-parent", status, output),
            ]);
            if status == 0 {
                f.script.expect(&[("diff-tree", 0, "")]);
            }
            let remarks = f.trees.check_merge_loss(&merge, &branch, "").await.unwrap();
            assert_eq!(remarks.is_empty(), status == 0, "{remarks:?}");
            f.script.done();
        }
    }
}

//! What no change may bring to `main`: v2's `hygiene_files` and `hygiene_lines`
//! with their defaults (crates/config/src/github.rs, crates/gh/src/gate.rs).
use crate::{
    git::{MOST_DIFF, MOST_LIST},
    landing::Staged,
    standing::{Unmet, blocked},
};
use anyhow::{Result, ensure};
use regex::Regex;
use std::{collections::BTreeSet, sync::LazyLock};

/// How many files and how many lines a refusal names.
const NAMED: usize = 5;

fn patterns(texts: &[&str]) -> Vec<Regex> {
    let one = |text: &&str| Regex::new(text).expect("hygiene pattern");
    texts.iter().map(one).collect()
}

static FILES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    patterns(&[
        r"(^|/)__pycache__/",
        r"\.pyc$",
        r"(^|/)target/",
        r"\.keep/",
        r"\.orig$",
        r"\.rej$",
        r"(^|/)\.venv",
        r"\.log$",
    ])
});
// Written so that the patterns do not match their own text.
static LINES: LazyLock<Vec<Regex>> =
    LazyLock::new(|| patterns(&["/home/[a-z]", "/tmp/claude[-]", "/Users/[A-Za-z]"]));

fn bad(text: &str, patterns: &[Regex]) -> bool {
    patterns.iter().any(|p| p.is_match(text))
}

/// The first [NAMED] matches kept for display and the total count of all matches.
struct Found {
    shown: Vec<String>,
    total: usize,
}

impl Found {
    fn new() -> Self {
        Self {
            shown: Vec::new(),
            total: 0,
        }
    }

    fn push(&mut self, item: impl FnOnce() -> String) {
        self.total += 1;
        if self.shown.len() < NAMED {
            self.shown.push(item());
        }
    }
}

/// The file and the number of each added line of this diff that names a local
/// path. The diff has no context lines and no prefix before a file's name.
fn lines(diff: &str) -> Found {
    let (mut file, mut at, mut within) = ("", 0_u64, false);
    let mut found = Found::new();
    for line in diff.split('\n') {
        if line.starts_with("diff --git ") {
            within = false;
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            within = true;
            let to = hunk.split(' ').find_map(|part| part.strip_prefix('+'));
            let from = to.and_then(|to| to.split(',').next()?.parse().ok());
            at = from.unwrap_or(0);
        } else if !within {
            file = line.strip_prefix("+++ ").map_or(file, str::trim_end);
        } else if let Some(added) = line.strip_prefix('+') {
            if bad(added, &LINES) {
                found.push(|| format!("{file}:{at}"));
            }
            at += 1;
        }
    }
    found
}

fn named(what: &str, found: &Found) -> Option<String> {
    let more = found.total.saturating_sub(found.shown.len());
    let shown = found.shown.join(", ");
    match (found.total, more) {
        (0, _) => None,
        (_, 0) => Some(format!("{what}: {shown}")),
        _ => Some(format!("{what}: {shown} and {more} more")),
    }
}

/// `files`: each path that the merge adds or changes on `main`.
fn judge(files: &BTreeSet<String>, diff: &str) -> Result<()> {
    let mut bad_files = Found::new();
    for f in files.iter().filter(|f| bad(f, &FILES)) {
        bad_files.push(|| f.clone());
    }
    let why = [
        named("files that do not belong in Git", &bad_files),
        named("lines with a local path", &lines(diff)),
    ];
    let why: Vec<_> = why.into_iter().flatten().collect();
    match why.is_empty() {
        true => Ok(()),
        false => Err(blocked(why.join("; "))),
    }
}

/// The outer error is git's, the inner is an [Unmet] for line 1. What `main` has
/// already is not this change's.
pub(crate) async fn check(ws: &crate::git::GitWorkspace, staged: &Staged) -> Result<Result<()>> {
    let diff = async |args: &[&str], what: &str, limit: usize| {
        let fixed = ["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        let ends = [staged.main.as_str(), &staged.merge, "--"];
        let args = [&fixed[..], args, &ends].concat();
        let out = match ws.run_raw_limited(&args, what, limit).await {
            Ok(out) => out,
            Err(e) if e.is::<Unmet>() => return Ok(Err(e)),
            Err(e) => return Err(e),
        };
        ensure!(out.status.success(), "git diff failed");
        Ok::<_, anyhow::Error>(Ok(out.stdout))
    };
    let names = ["--name-only", "-z", "--no-renames", "--diff-filter=AMT"];
    let names = match diff(&names, "the change's path list", MOST_LIST).await? {
        Ok(names) => names,
        Err(e) => return Ok(Err(e)),
    };
    // A file that only moves adds no line.
    let text = ["--unified=0", "--find-renames", "--dst-prefix="];
    let text = match diff(&text, "the change's diff", MOST_DIFF).await? {
        Ok(text) => text,
        Err(e) => return Ok(Err(e)),
    };
    // A name or a line that is not UTF-8 is read as far as it can be.
    let names = String::from_utf8_lossy(&names);
    let names = names.split_terminator('\0').map(String::from).collect();
    let text = String::from_utf8_lossy(&text);
    Ok(judge(&names, &text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // In two parts, so that this file passes the check itself.
    const LOCAL: &str = concat!("/ho", "me/someone/x");

    fn said(files: &[&str], diff: &str) -> Option<String> {
        let files = files.iter().map(|f| f.to_string()).collect();
        judge(&files, diff).err().map(|e| e.to_string())
    }

    #[test]
    fn generated_files_are_refused_by_name() {
        for file in [
            "units/demo/__pycache__/x.py",
            "a.pyc",
            "target/x",
            "a/target/x",
            "a.orig",
            "b/a.rej",
            ".venv/x",
            "run.log",
        ] {
            let why = said(&["src/lib.rs", file], "").unwrap();
            assert_eq!(why, format!("files that do not belong in Git: {file}"));
        }
        assert_eq!(said(&["src/target.rs", "docs/log.md", "a.logs"], ""), None);
        let many: Vec<_> = (0..7).map(|n| format!("{n}.log")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        assert!(said(&many, "").unwrap().ends_with("4.log and 2 more"));
    }

    #[test]
    fn only_an_added_line_with_a_local_path_is_refused() {
        let diff = |lines: &str| {
            format!(
                "diff --git a/docs/a.md docs/a.md\nindex 1..2 100644\n--- a/docs/a.md\n\
                 +++ docs/a.md\n@@ -3,1 +7,2 @@ see {LOCAL}\n{lines}\n"
            )
        };
        assert_eq!(said(&[], &diff(&format!("-{LOCAL}\n+x"))), None);
        let why = said(&[], &diff(&format!("+x\n+see {LOCAL}"))).unwrap();
        assert_eq!(why, "lines with a local path: docs/a.md:8");
        // A line that begins as the header of a file does.
        let why = said(&[], &diff(&format!("+++ {LOCAL}"))).unwrap();
        assert_eq!(why, "lines with a local path: docs/a.md:7");
        // Only the first NAMED locations are kept; the rest are counted.
        let many = format!("+{LOCAL}\n").repeat(10);
        let found = lines(&diff(&many));
        assert_eq!(found.shown.len(), NAMED);
        assert_eq!(found.total, 10);
        let why = said(&[], &diff(&many)).unwrap();
        assert!(why.ends_with("docs/a.md:11 and 5 more"), "{why}");
    }
}

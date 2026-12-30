//! The `script` rule: Python, Ruby and Perl files are prototypes, and nothing of the farm
//! uses one (`AGENTS.md`, "Code"). v2's `crates/ci/src/scripts.rs`, a part of its
//! `structure` step, moved. The paths that only v2 had are not in [`farm_input`], and a link
//! is followed through the tree's own files alone: one that leaves the tree is not read.

use anyhow::Result;

use crate::{finding::Finding, source::Source};

const RULE: &str = "script";
const SCRATCH: &str = "scratch-prototypes";

fn script(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, suffix)| {
        ["py", "rb", "pl"]
            .iter()
            .any(|ext| suffix.eq_ignore_ascii_case(ext))
    })
}

fn in_scratch(path: &str) -> bool {
    path.strip_prefix(SCRATCH)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// What builds, installs or runs the farm outside the units' own Rust.
fn farm_input(path: &str) -> bool {
    let (top, _) = path.split_once('/').unwrap_or((path, ""));
    matches!(
        top,
        ".github" | ".forgejo" | ".cargo" | "ci" | "golive" | "packaging" | "tooling"
    ) || path.ends_with(".sh")
}

/// The offset of the directory's name in a text, as a word of its own.
fn uses_scratch(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    lower.match_indices(SCRATCH).find_map(|(offset, _)| {
        let before = lower[..offset].chars().next_back();
        let after = lower[offset + SCRATCH.len()..].chars().next();
        (!before.is_some_and(word) && !after.is_some_and(word)).then_some(offset)
    })
}

/// The repository path where a link at `path` ends, through the links of the tree, or `None`
/// where it leaves the tree or never ends. The root is the empty path.
fn follow(head: &dyn Source, path: &str, target: &str) -> Result<Option<String>> {
    let mut at: Vec<String> = path.split('/').map(str::to_owned).collect();
    at.pop();
    let mut left = Vec::new();
    let mut next = Some(target.to_owned());
    // As many links as Linux follows in one path.
    for _ in 0..=40 {
        let Some(target) = next.take() else { break };
        if target.starts_with('/') {
            return Ok(None);
        }
        left.extend(target.split('/').rev().map(str::to_owned));
        while let Some(part) = left.pop() {
            match part.as_str() {
                "" | "." => continue,
                ".." if at.pop().is_none() => return Ok(None),
                ".." => continue,
                _ => at.push(part),
            }
            let here = at.join("/");
            if !head.exists(&here)?
                && let Some(target) = head.link_target(&here)?
            {
                at.pop();
                next = Some(target);
                break;
            }
        }
    }
    Ok(next.is_none().then(|| at.join("/")))
}

/// The line of a text that names the directory. A binary file has none.
fn scratch_line(text: &str) -> Option<usize> {
    let offset = uses_scratch(text).filter(|_| !text.contains('\0'))?;
    Some(text[..offset].matches('\n').count() + 1)
}

pub(crate) fn check(head: &dyn Source, paths: &[String]) -> Result<Vec<Finding>> {
    let mut out = Vec::new();
    let marker = format!("{SCRATCH}/README.md");
    if paths.iter().any(|path| in_scratch(path) && script(path))
        && (!paths.contains(&marker) || head.read(&marker)?.is_none())
    {
        let message = "document the standalone prototype directory";
        out.push(Finding::new(RULE, marker, message));
    }
    for path in paths.iter().filter(|path| !in_scratch(path)) {
        if script(path) {
            let message = format!("a Python, Ruby or Perl file belongs in {SCRATCH}/");
            out.push(Finding::new(RULE, path, message));
        }
        let farm = farm_input(path);
        let named = format!("what the farm runs may not name {SCRATCH}/");
        // A link is no file of the tree, and its text is its target. A path that is gone
        // from the disk, or a submodule, has none.
        if !head.exists(path)? {
            let Some(target) = head.link_target(path)? else {
                continue;
            };
            let end = follow(head, path, &target)?;
            let ends_there = |to: &str| to == SCRATCH || in_scratch(to);
            if uses_scratch(&target).is_some() || end.as_deref().is_some_and(ends_there) {
                let message = format!("a link to {SCRATCH}/ is refused");
                out.push(Finding::new(RULE, path, message));
            } else if farm && let Some(end) = end {
                if end.is_empty() || head.exists(&format!("{end}/"))? {
                    let message = "a link to a directory is refused in what the farm runs";
                    out.push(Finding::new(RULE, path, message));
                } else if let Some(line) = head.read(&end)?.as_deref().and_then(scratch_line) {
                    let message = format!("{named}: {end}:{line}");
                    out.push(Finding::new(RULE, path, message));
                }
            }
        } else if farm && let Some(line) = head.read(path)?.as_deref().and_then(scratch_line) {
            out.push(Finding::new(RULE, path, named).at(line));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn found(files: &[(&str, &str)]) -> Vec<(String, Option<usize>)> {
        let tree = Mem::new(files.iter().copied());
        let found = check(&tree, &tree.paths().unwrap()).unwrap();
        assert!(found.iter().all(|f| f.rule == RULE && !f.advisory));
        found.into_iter().map(|f| (f.file, f.line)).collect()
    }

    #[test]
    fn a_script_belongs_in_the_prototype_directory() {
        for path in [
            "a.py",
            "units/demo/build.PY",
            "docs/a.rb",
            "ci/a.pl",
            "scratch-prototypes-old/a.py",
        ] {
            assert_eq!(found(&[(path, "")]), [(path.to_owned(), None)], "{path}");
        }
        let readme = ("scratch-prototypes/README.md", "");
        assert!(found(&[readme, ("scratch-prototypes/a/b.py", "")]).is_empty());
        assert!(found(&[("ci/a.pyc.txt", ""), ("ci/py", "")]).is_empty());
    }

    #[test]
    fn the_prototype_directory_says_what_it_is() {
        let marker = ("scratch-prototypes/README.md".to_owned(), None);
        assert_eq!(found(&[("scratch-prototypes/a.py", "")]), [marker]);
        assert!(found(&[("scratch-prototypes/notes.md", "")]).is_empty());
    }

    #[test]
    fn what_the_farm_runs_names_no_prototype() {
        for path in [
            "ci/run",
            ".github/workflows/ci.yml",
            "packaging/a/b",
            "golive/a",
            "tooling/a",
            "units/demo/pack.sh",
        ] {
            let text = "true\nsh Scratch-Prototypes/a.sh\n";
            assert_eq!(found(&[(path, text)]), [(path.to_owned(), Some(2))]);
        }
        assert!(
            found(&[
                ("AGENTS.md", "scratch-prototypes/"),
                ("units/demo/src/lib.rs", "scratch-prototypes/"),
                ("ci/a", "my-scratch-prototypes scratch-prototypes2"),
                ("ci/b", "scratch-prototypes\0"),
            ])
            .is_empty()
        );
    }

    #[test]
    fn a_link_resolves_from_its_own_directory() {
        for (path, target, want) in [
            ("ci/a", "../docs/./b", Some("docs/b")),
            ("a", "b//c", Some("b/c")),
            ("ci/a", "../../b", None),
            ("ci/a", "/b", None),
            ("ci/a", "..", Some("")),
        ] {
            let end = follow(&Mem::default(), path, target).unwrap();
            assert_eq!(end.as_deref(), want, "{path} {target}");
        }
    }
}

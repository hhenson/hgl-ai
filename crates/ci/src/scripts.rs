use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result, bail};

use crate::common::{at, git, line_of, normalize_join, nul_fields, optional, parent};

const SCRATCH: &str = "scratch-prototypes";
const BASELINE: &str = "ci/legacy-scripts.txt";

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

fn baseline_paths(text: &str) -> Result<BTreeSet<&str>> {
    let mut paths = BTreeSet::new();
    for (i, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !script(line)
            || in_scratch(line)
            || line.contains(['*', '?', '[', ']', '\\', '\t'])
            || line.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            bail!(
                "{BASELINE}:{}: expected an exact repository script path",
                i + 1
            );
        }
        if !paths.insert(line) {
            bail!("{BASELINE}:{}: duplicate path {line}", i + 1);
        }
    }
    Ok(paths)
}

fn farm_input(path: &str) -> bool {
    if path == "crates/ci/src/scripts.rs" {
        return false;
    }
    let (top, _) = path.split_once('/').unwrap_or((path, ""));
    match top {
        "crates" => {
            !path
                .split('/')
                .any(|part| matches!(part, "tests" | "fixtures" | "examples"))
                && !path.ends_with("/tests.rs")
        }
        "recipes" | ".github" | ".forgejo" | ".cargo" | "ci" | "containers" | "packaging"
        | "skill" => true,
        _ => matches!(path, "Cargo.toml" | "build.rs") || path.ends_with(".sh"),
    }
}

fn uses_scratch(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    lower.match_indices(SCRATCH).find_map(|(offset, _)| {
        let separator = |c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-');
        (text[..offset].chars().next_back().is_none_or(separator)
            && text[offset + SCRATCH.len()..]
                .chars()
                .next()
                .is_none_or(separator))
        .then_some(offset)
    })
}

pub(crate) fn check(root: &Path, commit: &str, files: &BTreeSet<String>) -> Result<Vec<String>> {
    let scratch = root.canonicalize()?.join(SCRATCH);
    let scratch = scratch.canonicalize().unwrap_or(scratch);
    let text = optional(root, BASELINE)?;
    let current = baseline_paths(&text)?;
    let previous = at(root, commit, BASELINE)?;
    // Bootstrap from the merge-base tree once. After that, the list can only shrink.
    let base_files;
    let old = if let Some(previous) = &previous {
        baseline_paths(previous)?
    } else {
        base_files = git(root, &["ls-tree", "-r", "--name-only", "-z", commit])?;
        nul_fields(&base_files)
            .filter(|path| script(path) && !in_scratch(path))
            .collect()
    };
    let mut errors = Vec::new();
    let marker = format!("{SCRATCH}/README.md");
    if files.iter().any(|path| in_scratch(path) && script(path))
        && (!files.contains(&marker) || !root.join(&marker).is_file())
    {
        errors.push(format!(
            "{marker}: document the standalone prototype directory"
        ));
    }
    for &path in &current {
        if !old.contains(path) {
            errors.push(format!(
                "{BASELINE}: new exception for {path}; the legacy list can only shrink"
            ));
        }
        if !files.contains(path) || !root.join(path).is_file() {
            errors.push(format!("{BASELINE}: stale exception for {path}; delete it"));
        }
    }
    for path in files {
        if in_scratch(path) {
            continue;
        }
        if script(path) && !current.contains(path.as_str()) {
            errors.push(format!(
                "{path}: new Python, Ruby or Perl files belong in {SCRATCH}/"
            ));
        }
        let file = root.join(path);
        let meta = match fs::symlink_metadata(&file) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("read {path}")),
        };
        let farm = farm_input(path);
        let (file, meta) = if meta.is_symlink() {
            let target = fs::read_link(&file).with_context(|| format!("read link {path}"))?;
            let joined = normalize_join(parent(path), &target.to_string_lossy());
            if in_scratch(&joined)
                || joined == SCRATCH
                || uses_scratch(&target.to_string_lossy()).is_some()
            {
                errors.push(format!("{path}: symlink to {SCRATCH}/ is forbidden"));
                continue;
            }
            let resolved = match file.canonicalize() {
                Ok(resolved) => resolved,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).with_context(|| format!("resolve link {path}")),
            };
            if resolved.starts_with(&scratch) {
                errors.push(format!("{path}: symlink to {SCRATCH}/ is forbidden"));
                continue;
            }
            if !farm {
                continue;
            }
            let meta = fs::metadata(&resolved).with_context(|| format!("read {path}"))?;
            if meta.is_dir() {
                errors.push(format!(
                    "{path}: directory symlink in farm inputs is forbidden"
                ));
                continue;
            }
            (resolved, meta)
        } else {
            (file, meta)
        };
        if farm && meta.is_file() {
            let bytes = fs::read(file).with_context(|| format!("read {path}"))?;
            if !bytes.contains(&0) {
                let text = String::from_utf8_lossy(&bytes);
                if let Some(offset) = uses_scratch(&text) {
                    errors.push(format!(
                        "{path}:{}: farm inputs may not reference {SCRATCH}/",
                        line_of(&text, offset)
                    ));
                }
            }
        }
    }
    Ok(errors)
}

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

macro_rules! re {
    ($pattern:literal) => {{
        static REGEX: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).unwrap());
        &*REGEX
    }};
}

#[cfg(all(test, unix))]
pub(crate) use crate::guards_test::git_output;

#[cfg(not(all(test, unix)))]
pub(crate) fn git_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("git {}", args.join(" ")))
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(root, args)?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) fn at(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    let out = git_output(root, &["show", &format!("{commit}:{path}")])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned()))
}

pub(crate) fn nul_fields(output: &str) -> impl Iterator<Item = &str> {
    output.split_terminator('\0')
}

/// v3's packages beside the workspace (hgl-ai#2379). v3's `checks` holds the rules
/// of `deployment-literals` and the `gh-fake` count of `structure` for them: code
/// copied from `crates/` would fail a baseline kept by path (hgl-ai#2382).
pub(crate) const V3_DIRS: &[&str] = &["contracts/", "kit/", "units/"];

pub(crate) fn tracked(root: &Path, paths: &[&str]) -> Result<BTreeSet<String>> {
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend_from_slice(paths);
    Ok(nul_fields(&git(root, &args)?).map(str::to_owned).collect())
}

pub(crate) fn rust_files(root: &Path) -> Result<BTreeSet<String>> {
    let mut files = tracked(root, &["crates"])?;
    files.retain(|path| path.ends_with(".rs"));
    Ok(files)
}

pub(crate) fn read(root: &Path, path: &str) -> Result<String> {
    let data = fs::read(root.join(path)).with_context(|| format!("read {path}"))?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub(crate) fn optional(root: &Path, path: &str) -> Result<String> {
    match fs::read_to_string(root.join(path)) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("read {path}")),
    }
}

pub(crate) fn positive(value: &str) -> Option<usize> {
    value
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| value.parse::<usize>().ok())
        .flatten()
        .filter(|&n| n > 0)
}

pub(crate) fn prefix(text: &str, end: usize, limit: usize) -> &str {
    let mut start = end.saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..end]
}

pub(crate) fn line_of(text: &str, offset: usize) -> usize {
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&c| c == b'\n')
        .count()
}

pub(crate) fn preceding_line(text: &str, offset: usize) -> &str {
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    text[..start].trim_end().rsplit('\n').next().unwrap_or("")
}

pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some_and(|name| name != "..") => {
                result.pop();
            }
            Component::ParentDir if result.has_root() => {}
            _ => result.push(part),
        }
    }
    result
}

pub(crate) fn normalize_join(base: &str, path: &str) -> String {
    normalize_path(&Path::new(base).join(path))
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

pub(crate) fn key_union<'a, K: Ord, V, W>(
    first: &'a BTreeMap<K, V>,
    second: &'a BTreeMap<K, W>,
) -> BTreeSet<&'a K> {
    first.keys().chain(second.keys()).collect()
}

pub(crate) fn report(label: &str, errors: &[String]) -> u8 {
    if errors.is_empty() {
        println!("{label}: pass");
        0
    } else {
        eprintln!("{label}: {} error(s)", errors.len());
        1
    }
}

pub(crate) struct CountCheck {
    pub(crate) label: &'static str,
    pub(crate) baseline: &'static str,
    pub(crate) kinds: &'static [&'static str],
}

pub(crate) type Counts = BTreeMap<String, BTreeMap<&'static str, (usize, usize)>>;
type Entries = BTreeMap<(&'static str, String), usize>;

impl CountCheck {
    fn parse(&self, text: &str) -> Result<Entries> {
        let mut entries = Entries::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let source = format!("{}:{}", self.baseline, i + 1);
            let fields: Vec<_> = line.split('\t').collect();
            let [kind, path, value, reason] = fields[..] else {
                bail!("{source}: expected kind, path, count and reason");
            };
            let Some(kind) = self.kinds.iter().copied().find(|&k| k == kind) else {
                bail!("{source}: unknown kind or empty path or reason");
            };
            if path.is_empty() || reason.trim().is_empty() {
                bail!("{source}: unknown kind or empty path or reason");
            }
            let count =
                positive(value).with_context(|| format!("{source}: count must be positive"))?;
            if entries.insert((kind, path.to_owned()), count).is_some() {
                bail!("{source}: duplicate {kind} entry {path}");
            }
        }
        Ok(entries)
    }

    fn compare(&self, entries: &Entries, found: &Counts) -> Vec<String> {
        let mut errors = Vec::new();
        for (path, counts) in found {
            for &kind in self.kinds {
                let (have, line) = counts.get(kind).copied().unwrap_or_default();
                let want = entries
                    .get(&(kind, path.clone()))
                    .copied()
                    .unwrap_or_default();
                match (want, have) {
                    (0, 0) => {}
                    (0, _) => errors.push(format!(
                        "{path}:{line}: {kind} counted {have} with no baseline entry"
                    )),
                    (_, 0) => errors.push(stale(path, kind, want)),
                    _ if have > want => errors.push(format!(
                        "{path}:{line}: baseline {kind} {want}, counted {have}; a rise is rejected"
                    )),
                    _ if have < want => errors.push(format!(
                        "{path}: baseline {kind} {want}, counted {have}; lower the entry"
                    )),
                    _ => {}
                }
            }
        }
        for ((kind, path), &want) in entries {
            if !found.contains_key(path) {
                errors.push(stale(path, kind, want));
            }
        }
        errors
    }

    pub(crate) fn run(
        &self,
        root: &Path,
        print: bool,
        scan: impl FnOnce() -> Result<Counts>,
    ) -> Result<u8> {
        self.run_judged(root, print, scan, || Ok(Vec::new()))
    }

    /// `run`, with the errors `judge` adds once the baseline has parsed.
    pub(crate) fn run_judged(
        &self,
        root: &Path,
        print: bool,
        scan: impl FnOnce() -> Result<Counts>,
        judge: impl FnOnce() -> Result<Vec<String>>,
    ) -> Result<u8> {
        if print {
            let found = scan()?;
            let mut rows = Vec::new();
            for (path, counts) in found {
                for kind in self.kinds {
                    if let Some((count, _)) = counts.get(kind) {
                        rows.push(format!("{kind}\t{path}\t{count}\tTODO"));
                    }
                }
            }
            println!("{}", rows.join("\n"));
            return Ok(0);
        }
        let entries = self.parse(&optional(root, self.baseline)?)?;
        let found = scan()?;
        let mut errors = self.compare(&entries, &found);
        errors.extend(judge()?);
        for error in &errors {
            eprintln!("{error}");
        }
        let totals = self
            .kinds
            .iter()
            .map(|kind| {
                let count: usize = found
                    .values()
                    .filter_map(|row| row.get(kind).map(|entry| entry.0))
                    .sum();
                format!("{kind} {count}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}: {totals}; {} baseline entries",
            self.label,
            entries.len()
        );
        Ok(report(self.label, &errors))
    }
}

fn stale(path: &str, kind: &str, want: usize) -> String {
    format!("{path}: baseline {kind} entry {want} is stale (counted 0); delete it")
}

//! Build hgl-ai from the role image's filtered container context, as
//! Containerfile.toolchain's `COPY . .` sees it through `containers/context.ignore`.

use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, bail};
use regex::Regex;

pub(crate) const IGNORE: &str = "containers/context.ignore";

pub(crate) struct Rule {
    exclusion: bool,
    regex: Regex,
}

/// The `.containerignore` pattern as an anchored regular expression that also matches
/// everything below a matching directory.
fn compile(pattern: &str) -> Result<Regex> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut expression = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' if chars.get(i) == Some(&'*') => {
                i += 1;
                if chars.get(i) == Some(&'/') {
                    i += 1;
                }
                expression.push_str(if i == chars.len() { ".*" } else { "(.*/)?" });
            }
            '*' => expression.push_str("[^/]*"),
            '?' => expression.push_str("[^/]"),
            '.' | '$' => {
                expression.push('\\');
                expression.push(c);
            }
            '\\' => {
                let Some(&next) = chars.get(i) else {
                    bail!("trailing escape in context pattern");
                };
                expression.push('\\');
                expression.push(next);
                i += 1;
            }
            _ => expression.push(c),
        }
    }
    expression.push_str("(/.*)?$");
    Regex::new(&expression).with_context(|| format!("context pattern {pattern:?}"))
}

/// POSIX `normpath`: drop empty and `.` parts and resolve `..` lexically.
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else {
        usize::from(path.starts_with('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if initial == 0 && parts.last().is_none_or(|&p| p == "..") => parts.push(".."),
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let joined = "/".repeat(initial) + &parts.join("/");
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

pub(crate) fn parse_rules<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<Vec<Rule>> {
    let mut rules = Vec::new();
    for line in lines {
        let pattern = line.trim();
        if pattern.is_empty() {
            continue;
        }
        let mut pattern = normpath(pattern);
        let exclusion = pattern.starts_with('!');
        if exclusion {
            if pattern == "!" {
                bail!("illegal exclusion pattern: !");
            }
            pattern = normpath(&pattern[1..]).trim_start_matches('/').to_owned();
        }
        rules.push(Rule {
            exclusion,
            regex: compile(&pattern)?,
        });
    }
    Ok(rules)
}

pub(crate) fn ignored(path: &str, rules: &[Rule]) -> bool {
    let path = normpath(path);
    if path == "." {
        return false;
    }
    let mut matched = false;
    for rule in rules {
        if rule.regex.is_match(&path) {
            matched = !rule.exclusion;
        }
    }
    matched
}

/// Whether nothing below `dir` can be admitted: an ignoring rule matches it, and so every
/// path below it, and no later exclusion can re-admit one.
fn pruned(dir: &str, rules: &[Rule]) -> bool {
    rules.iter().enumerate().any(|(i, rule)| {
        !rule.exclusion && rule.regex.is_match(dir) && rules[i + 1..].iter().all(|r| !r.exclusion)
    })
}

/// The working tree's admitted files and symlinks, without the git index.
pub(crate) fn included_files(root: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(root.join(IGNORE)).with_context(|| format!("read {IGNORE}"))?;
    let rules = parse_rules(text.lines())?;
    let mut included = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(root.join(&dir)).with_context(|| format!("read directory {dir:?}"))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if relative == ".git" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                if !pruned(&relative, &rules) {
                    pending.push(relative);
                }
            } else if !ignored(&relative, &rules) {
                included.push(relative);
            }
        }
    }
    included.sort();
    Ok(included)
}

pub(crate) fn copy_context(root: &Path, context: &Path) -> Result<Vec<String>> {
    let files = included_files(root)?;
    for relative in &files {
        let source = root.join(relative);
        let destination = context.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::symlink_metadata(&source)?.is_symlink() {
            let target = fs::read_link(&source)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &destination)
                .with_context(|| format!("link {relative}"))?;
            #[cfg(not(unix))]
            bail!(
                "{relative}: symlink to {} needs a Unix host",
                target.display()
            );
        } else {
            fs::copy(&source, &destination).with_context(|| format!("copy {relative}"))?;
        }
    }
    Ok(files)
}

pub(crate) fn run(root: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let tmp = tempfile::Builder::new()
        .prefix("role-image-context-")
        .tempdir()?;
    let context = tmp.path().join("context");
    fs::create_dir(&context)?;
    let files = copy_context(&root, &context)?;
    println!("role image context: {} files", files.len());
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--locked", "-p", "hgl-ai"])
        .current_dir(&context)
        .status()
        .context("start cargo")?;
    if !status.success() {
        bail!("cargo build in the role image context failed: {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn rules() -> Vec<Rule> {
        parse_rules(fs::read_to_string(repo().join(IGNORE)).unwrap().lines()).unwrap()
    }

    #[test]
    fn directory_exception_also_matches_descendants() {
        let rules = parse_rules(["**", "!docs/"]).unwrap();
        assert!(!ignored("docs/build.md", &rules));
        assert!(!ignored("docs/sub/nested.md", &rules));
        assert!(ignored("README.md", &rules));
    }

    #[test]
    fn patterns_follow_containerignore() {
        let rules = parse_rules(["a/*.rs", "b/**/c", "d?", r"e\*", "./f/../g/"]).unwrap();
        assert!(ignored("a/x.rs", &rules));
        assert!(!ignored("a/y/x.rs", &rules));
        assert!(ignored("b/c", &rules) && ignored("b/x/y/c/z", &rules));
        assert!(ignored("dx", &rules) && !ignored("d/", &rules) && !ignored("dxy", &rules));
        assert!(ignored("e*", &rules) && !ignored("ex", &rules));
        assert!(ignored("g/h", &rules));
        assert!(parse_rules(["!"]).is_err());
        assert!(parse_rules([r"a\"]).is_err());
    }

    #[test]
    fn normpath_matches_posix() {
        for (path, expected) in [
            ("", "."),
            ("a//b/./c/", "a/b/c"),
            ("../a/../../b", "../../b"),
            ("/../a", "/a"),
            ("//a", "//a"),
            ("///a", "/a"),
            ("!docs/", "!docs"),
        ] {
            assert_eq!(normpath(path), expected, "{path}");
        }
    }

    #[test]
    fn compile_inputs_survive_the_context_filter() {
        let files = included_files(&repo()).unwrap();
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "crates/hgl-ai/src/cmd/backtest/replay.rs",
            "crates/config/examples/install.toml",
            "docs/roles.md",
            "containers/apt-install.sh",
            "containers/versions.toml",
            "examples/artifact-sources.toml",
            "packaging/hgl-approve-and-merge",
            "skill/SKILL.md",
            "skill/controller-runbook.md",
        ] {
            assert!(files.iter().any(|f| f == path), "{path}");
        }
        for path in ["README.md", "docs/build.md", "containers/context.ignore"] {
            assert!(!files.iter().any(|f| f == path), "{path}");
        }
    }

    #[test]
    fn unrelated_direct_and_nested_files_are_excluded() {
        let rules = rules();
        for path in [
            "docs/sub/nested.md",
            "containers/sub/file",
            "skill/other.md",
            "skill/sub/file",
            "target/file",
            "node_modules/file",
            "crates/foo/target/file",
            "crates/foo/node_modules/file",
            "packaging/target/file",
            "packaging/node_modules/file",
        ] {
            assert!(ignored(path, &rules), "{path}");
        }
        for path in ["crates/foo/src/lib.rs", "packaging/sub/file"] {
            assert!(!ignored(path, &rules), "{path}");
        }
        assert!(pruned("crates/foo/target", &rules));
        assert!(!pruned("crates", &rules) && !pruned("docs", &rules));
    }

    #[test]
    fn copy_context_contains_only_the_filtered_files() {
        let tmp = tempfile::tempdir().unwrap();
        let context = tmp.path().join("context");
        fs::create_dir(&context).unwrap();
        let files = copy_context(&repo(), &context).unwrap();
        let mut actual = Vec::new();
        let mut pending = vec![context.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                } else {
                    let path = entry.path();
                    actual.push(
                        path.strip_prefix(&context)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        actual.sort();
        assert_eq!(actual, files);
        assert_eq!(
            fs::read(context.join("docs/roles.md")).unwrap(),
            fs::read(repo().join("docs/roles.md")).unwrap()
        );
    }

    #[test]
    fn working_tree_files_are_used_without_the_git_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |path: &str, text: &str| {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write(IGNORE, &fs::read_to_string(repo().join(IGNORE)).unwrap());
        write("docs/roles.md", "roles");
        write("docs/build.md", "excluded");
        write("crates/new/untracked.rs", "included");
        write("crates/new/target/debug/out", "excluded");
        write(".git", "not part of the context");
        assert_eq!(
            included_files(root).unwrap(),
            ["crates/new/untracked.rs", "docs/roles.md"]
        );
    }
}

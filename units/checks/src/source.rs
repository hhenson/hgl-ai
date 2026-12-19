//! Where a rule reads a tree from. v2's `crates/ci/src/common.rs`: `git`, `git_output`,
//! `at`, `tracked`, `nul_fields` and `optional`, moved; `CountCheck` and `rust_files`
//! are not carried (a baseline and a count check are v2's; the rules here have none).
//!
//! A tree is the checkout (git's tracked files, read from disk), a revision of it (read
//! with git), or the files that a request gives (`Mem`), so that a fixture is an example.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail};
use hgl_ai_kit::command::Ctx;
use serde_json::Value;

use crate::{
    diff::{self, Diff},
    options::Options,
};

/// A tree of files, by their paths from the repository root with `/`.
pub trait Source {
    /// Every file of the tree, sorted.
    fn paths(&self) -> Result<Vec<String>>;
    /// A file as text (invalid UTF-8 read lossily), or `None` where the tree has none.
    fn read(&self, path: &str) -> Result<Option<String>>;
}

pub fn git_output(root: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("git {}", args.join(" ")))
}

pub fn git(root: &Path, args: &[&str]) -> Result<String> {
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

/// A file at a commit, or `None` where the commit has none.
pub fn at(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    let out = git_output(root, &["show", &format!("{commit}:{path}")])?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned()))
}

pub fn nul_fields(output: &str) -> impl Iterator<Item = &str> {
    output.split_terminator('\0')
}

/// The tracked files of the checkout, read from disk.
pub struct Checkout(pub PathBuf);

impl Source for Checkout {
    fn paths(&self) -> Result<Vec<String>> {
        let mut paths: Vec<String> = nul_fields(&git(&self.0, &["ls-files", "-z"])?)
            .map(str::to_owned)
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        match fs::read(self.0.join(path)) {
            Ok(data) => Ok(Some(String::from_utf8_lossy(&data).into_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            // A tracked directory (a submodule) is no file.
            Err(e) if self.0.join(path).is_dir() => {
                drop(e);
                Ok(None)
            }
            Err(e) => Err(e).with_context(|| format!("read {path}")),
        }
    }
}

/// The files of a commit, read with git.
pub struct Rev {
    pub root: PathBuf,
    pub commit: String,
}

impl Source for Rev {
    fn paths(&self) -> Result<Vec<String>> {
        let out = git(
            &self.root,
            &["ls-tree", "-r", "-z", "--name-only", &self.commit],
        )?;
        let mut paths: Vec<String> = nul_fields(&out).map(str::to_owned).collect();
        paths.sort();
        Ok(paths)
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        at(&self.root, &self.commit, path)
    }
}

/// The files that a request gives.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Mem(pub BTreeMap<String, String>);

impl Mem {
    pub fn new<P: Into<String>, T: Into<String>>(files: impl IntoIterator<Item = (P, T)>) -> Self {
        Self(
            files
                .into_iter()
                .map(|(p, t)| (p.into(), t.into()))
                .collect(),
        )
    }

    /// A tree from the JSON object of a request: each value is a file's text.
    pub fn from_value(what: &str, value: &Value) -> Result<Self> {
        let Value::Object(map) = value else {
            bail!("the request's {what} is not an object of file texts");
        };
        let mut files = BTreeMap::new();
        for (path, text) in map {
            let Value::String(text) = text else {
                bail!("the request's {what} has a file that is not text: {path}");
            };
            files.insert(path.clone(), text.clone());
        }
        Ok(Self(files))
    }
}

impl Source for Mem {
    fn paths(&self) -> Result<Vec<String>> {
        Ok(self.0.keys().cloned().collect())
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        Ok(self.0.get(path).cloned())
    }
}

/// What one run reads: the head, and where there is one the base.
pub struct Input {
    pub head: Box<dyn Source>,
    pub base: Option<Box<dyn Source>>,
    /// The checkout and the commit that its change is judged against, where git has them:
    /// the change is then read with git's own renames, not by comparing every file.
    pub git: Option<(PathBuf, String)>,
}

impl Input {
    /// A request's trees, or the checkout and its base. `default_base`: with no `--base`,
    /// the merge base with `origin/main`, then `main`, as v2 (the change rule); else none.
    pub fn read(ctx: &Ctx, options: &Options, default_base: bool) -> Result<Self> {
        if let Some(request) = &ctx.request {
            let Value::Object(request) = request else {
                bail!("the request is not an object");
            };
            let head = match request.get("tree") {
                Some(tree) => Mem::from_value("tree", tree)?,
                None => Mem::default(),
            };
            let base = request
                .get("base")
                .map(|b| Mem::from_value("base", b))
                .transpose()?;
            return Ok(Self {
                head: Box::new(head),
                base: base.map(|b| Box::new(b) as Box<dyn Source>),
                git: None,
            });
        }
        let root = match &options.root {
            Some(root) => root.clone(),
            None => PathBuf::from(git(Path::new("."), &["rev-parse", "--show-toplevel"])?.trim()),
        };
        let base = match (&options.base, default_base) {
            (Some(reference), _) => Some(diff::merge_base(&root, Some(reference))?.0),
            (None, true) => Some(diff::merge_base(&root, None)?.0),
            (None, false) => None,
        };
        Ok(Self {
            base: base.as_ref().map(|commit| {
                Box::new(Rev {
                    root: root.clone(),
                    commit: commit.clone(),
                }) as Box<dyn Source>
            }),
            git: base.map(|commit| (root.clone(), commit)),
            head: Box::new(Checkout(root)),
        })
    }

    /// The change from the base to the head: its added, removed, modified and moved paths.
    pub fn diff(&self) -> Result<Diff> {
        if let Some((root, commit)) = &self.git {
            return diff::renames(root, commit);
        }
        let Some(base) = &self.base else {
            bail!("there is no base to compare with");
        };
        diff::between(self.head.as_ref(), base.as_ref())
    }
}

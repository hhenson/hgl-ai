//! Check the recipe's shell inputs for the builder-owned artifact stamp (#3522).

use super::{InvalidSteps, Lane};
use crate::{Recipe, driver::STAMP_ENV, recipe::RecipeError, unit};
use anyhow::{Context, Result};
use regex::Regex;
use std::{collections::BTreeSet, sync::LazyLock};

/// Literal script paths, including extensionless operands of a shell or source command.
/// A relative source path is evaluated from the shell's working directory.
fn references(script: &str) -> impl Iterator<Item = &str> {
    static PATHS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
                (?: ^ | [\s;&|()\x60] )
                (?:
                    (?: (?:[^\s;&|()]+/)?(?:ba|da|k|z)?sh | source | \. )
                    [\t ]+ (?: -[\w-]+ [\t ]+ )*
                    ["']? (?P<operand>[\w./@%+-]+)
                    |
                    ["']? (?P<file> (?:\.\.?/[\w./@%+-]+ | [\w./@%+-]+\.sh) )
                )
                ["']? (?: $ | [\s;&|()<>\x60] )"#,
        )
        .expect("script reference pattern")
    });
    // A match may consume the separator that also precedes the next reference.
    script
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(|line| {
            let mut offset = 0;
            std::iter::from_fn(move || {
                let captures = PATHS.captures_at(line, offset)?;
                let path = captures.name("operand").or_else(|| captures.name("file"))?;
                offset = path.end();
                if line
                    .as_bytes()
                    .get(offset)
                    .is_some_and(|&b| matches!(b, b'\'' | b'"'))
                {
                    offset += 1;
                }
                Some(path.as_str())
            })
        })
}

fn resolve(cwd: &str, path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in cwd.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn refuse(by: &str) -> anyhow::Error {
    let why = format!("{by} names {STAMP_ENV}, which only the builder sets");
    InvalidSteps(RecipeError::Invalid(why)).into()
}

impl Lane {
    pub(super) fn keeps_stamp<'a>(
        &self,
        src: &str,
        unit: &str,
        recipes: impl IntoIterator<Item = &'a Recipe>,
    ) -> Result<()> {
        let mut pending = Vec::new();
        for step in recipes.into_iter().flat_map(|recipe| &recipe.steps) {
            let cwd = unit::path(unit::package(unit), &step.cwd);
            for script in step.scripts() {
                if script.contains(STAMP_ENV) {
                    return Err(refuse(&format!("the script of step {}", step.name)));
                }
                pending.extend(
                    references(script).filter_map(|word| Some((cwd.clone(), resolve(&cwd, word)?))),
                );
            }
        }

        let mut seen = BTreeSet::new();
        while let Some((cwd, path)) = pending.pop() {
            if !seen.insert((cwd.clone(), path.clone())) {
                continue;
            }
            let entries = self.git(
                src,
                &[
                    "--literal-pathspecs",
                    "ls-tree",
                    "-r",
                    "-z",
                    "HEAD",
                    "--",
                    &path,
                ],
            )?;
            for entry in entries.split_terminator('\0') {
                let (info, entry_path) = entry.split_once('\t').context("invalid Git entry")?;
                if entry_path != path {
                    continue;
                }
                let (mode, object) = info
                    .split_once(" blob ")
                    .context("script is not a Git blob")?;
                let script = self.blob(src, object)?;
                if mode == "120000" {
                    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                    if let Some(target) = resolve(parent, &script) {
                        pending.push((cwd.clone(), target));
                    }
                    continue;
                }
                if script.contains(STAMP_ENV) {
                    return Err(refuse(&path));
                }
                pending.extend(
                    references(&script)
                        .filter_map(|word| Some((cwd.clone(), resolve(&cwd, word)?))),
                );
            }
        }
        Ok(())
    }
}

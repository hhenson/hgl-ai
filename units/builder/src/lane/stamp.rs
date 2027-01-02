//! Check the recipe's shell inputs for the builder-owned artifact stamp (#3522).

use super::{InvalidSteps, Lane};
use crate::{Recipe, driver::STAMP_ENV, recipe::RecipeError, unit};
use anyhow::{Context, Result};
use regex::Regex;
use std::{collections::BTreeSet, sync::LazyLock};

/// Find commands and their literal path operands without running the shell.
/// Keep quoted words together so that command strings can be scanned separately.
fn references(script: &str, cwd: &str, pending: &mut Vec<(String, String)>) {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
                \#[^\n]* | \n | [;&|()] | <<-? | >> | [<>]
                | (?: '[^']*' | "(?:\\.|[^"\\])*" | \x60(?:\\.|[^\x60\\])*\x60
                      | \\. | [^\s;&|()<>'"\\\x60] )+
            "#,
        )
        .expect("shell word pattern")
    });
    let script = script.replace("\\\n", "");
    let mut cwd = cwd.to_owned();
    let mut parents = Vec::new();
    let mut words = Vec::new();
    for token in TOKENS.find_iter(&script).map(|m| m.as_str()).chain(["\n"]) {
        if token.starts_with('#') {
            continue;
        }
        if matches!(token, "\n" | ";" | "&" | "|" | "(" | ")") {
            command(&words, &mut cwd, pending);
            words.clear();
            match token {
                "(" => parents.push(cwd.clone()),
                ")" => {
                    if let Some(parent) = parents.pop() {
                        cwd = parent;
                    }
                }
                _ => {}
            }
        } else {
            substitutions(token, &cwd, pending);
            words.push(token);
        }
    }
}

/// A backtick substitution runs in the current directory without changing the caller's.
fn substitutions(word: &str, cwd: &str, pending: &mut Vec<(String, String)>) {
    let mut chars = word.char_indices();
    let mut quote = None;
    while let Some((start, ch)) = chars.next() {
        match (quote, ch) {
            (Some(current), ch) if current == ch => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (_, '`') => {
                while let Some((end, ch)) = chars.next() {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '`' => {
                            references(&word[start + 1..end], cwd, pending);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn unquote(word: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(inner) = word.strip_prefix(quote).and_then(|w| w.strip_suffix(quote)) {
            return inner;
        }
    }
    word
}

fn prefix(word: &str) -> bool {
    matches!(
        word,
        "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "{" | "!" | "exec" | "command"
    ) || assignment(word)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn command(words: &[&str], cwd: &mut String, pending: &mut Vec<(String, String)>) {
    let mut words = words.iter().copied().skip_while(|word| prefix(word));
    let Some(mut name) = words.next().map(unquote) else {
        return;
    };
    while matches!(name, "env" | "/usr/bin/env" | "/bin/env") {
        let Some(wrapped) = env_command(&mut words) else {
            return;
        };
        name = unquote(wrapped);
    }
    let file = match name {
        "cd" => {
            if let Some(path) = operand(words).and_then(|word| literal_path(cwd, word)) {
                *cwd = path;
            }
            return;
        }
        "." | "source" => operand(words),
        _ => match name.rsplit('/').next().unwrap_or(name) {
            "sh" | "bash" | "dash" | "ksh" | "zsh" => shell_input(words, cwd, pending),
            _ if name.contains('/') || name.ends_with(".sh") => Some(name),
            _ => None,
        },
    };
    if let Some(path) = file
        .and_then(|word| literal_path(cwd, word))
        .filter(|p| !p.is_empty())
    {
        pending.push((cwd.clone(), path));
    }
}

fn env_command<'a>(args: &mut impl Iterator<Item = &'a str>) -> Option<&'a str> {
    while let Some(arg) = args.next() {
        match unquote(arg) {
            "--" => break,
            "-" | "-i" | "--ignore-environment" => {}
            "-u" | "--unset" => {
                args.next()?;
            }
            option if option.starts_with("--unset=") => {}
            option if option.starts_with('-') => return None,
            _ if assignment(unquote(arg)) => {}
            _ => return Some(arg),
        }
    }
    args.find(|arg| !assignment(unquote(arg)))
}

fn operand<'a>(mut args: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    match args.next() {
        Some("--") => args.next(),
        first => first,
    }
}

fn shell_input<'a>(
    mut args: impl Iterator<Item = &'a str>,
    cwd: &str,
    pending: &mut Vec<(String, String)>,
) -> Option<&'a str> {
    while let Some(arg) = args.next() {
        match arg {
            "--" | "<" => return args.next(),
            "-o" | "+o" | "-O" | "+O" => {
                args.next();
            }
            _ if arg.starts_with('-') || arg.starts_with('+') => {
                if !arg.starts_with("--") && arg.starts_with('-') && arg.contains('c') {
                    references(unquote(args.next()?), cwd, pending);
                    return None;
                }
            }
            _ => return Some(arg),
        }
    }
    None
}

fn literal_path(cwd: &str, word: &str) -> Option<String> {
    let path = unquote(word);
    if path.is_empty()
        || path.contains(['$', '*', '?', '[', ']', '~', '\\', '\'', '"', '<', '>', '`'])
    {
        return None;
    }
    resolve(cwd, path)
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
    Some(parts.join("/"))
}

fn refuse(by: &str) -> anyhow::Error {
    let why = format!("{by} names {STAMP_ENV}, which only the builder sets");
    InvalidSteps(RecipeError::Invalid(why)).into()
}

impl Lane {
    pub(super) fn keeps_stamp<'a>(
        &self,
        src: &str,
        package_dir: &str,
        recipes: impl IntoIterator<Item = &'a Recipe>,
    ) -> Result<()> {
        let mut pending = Vec::new();
        for step in recipes.into_iter().flat_map(|recipe| &recipe.steps) {
            let cwd = unit::path_in(package_dir, &step.cwd);
            for script in step.scripts() {
                if script.contains(STAMP_ENV) {
                    return Err(refuse(&format!("the script of step {}", step.name)));
                }
                references(script, &cwd, &mut pending);
            }
        }

        let mut seen = BTreeSet::new();
        while let Some((cwd, path)) = pending.pop() {
            if !seen.insert((cwd.clone(), path.clone())) {
                continue;
            }
            let entries = self.git(
                src,
                &["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", &path],
            )?;
            for entry in entries.split_terminator('\0') {
                let (info, entry_path) = entry.split_once('\t').context("invalid Git entry")?;
                if entry_path != path {
                    continue;
                }
                let Some((mode, object)) = info.split_once(" blob ") else {
                    continue;
                };
                let script = self.blob(src, object)?;
                if mode == "120000" {
                    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
                    if let Some(target) = resolve(parent, &script).filter(|p| !p.is_empty()) {
                        pending.push((cwd.clone(), target));
                    }
                    continue;
                }
                if script.contains(STAMP_ENV) {
                    return Err(refuse(&path));
                }
                references(&script, &cwd, &mut pending);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::references;

    #[test]
    fn shell_commands_name_scripts_from_their_working_directory() {
        for (script, dir, path) in [
            ("cd tools && sh pack.sh", "demo/tools", "demo/tools/pack.sh"),
            ("tools/pack", "demo", "demo/tools/pack"),
            ("sh -o errexit tools/setup", "demo", "demo/tools/setup"),
            ("sh +e tools/setup", "demo", "demo/tools/setup"),
            ("sh -c '. include/setup'", "demo", "demo/include/setup"),
            ("sh -c 'sh tools/setup'", "demo", "demo/tools/setup"),
            ("sh <pack.sh", "demo", "demo/pack.sh"),
            (
                "cd include; . \\\n ./settings",
                "demo/include",
                "demo/include/settings",
            ),
        ] {
            let mut pending = Vec::new();
            references(script, "demo", &mut pending);
            assert_eq!(pending, [(dir.to_owned(), path.to_owned())], "{script}");
        }
    }

    #[test]
    fn env_wrappers_and_backticks_expose_shell_commands() {
        for script in [
            "env sh pack.sh",
            "env FOO=1 sh pack.sh",
            "env -i sh pack.sh",
            "/usr/bin/env ./pack.sh",
            "env -u FOO -- BAR=2 sh pack.sh",
            "`sh pack.sh`",
            "x=`./pack.sh`",
            "printf '%s' \"`sh pack.sh`\"",
        ] {
            let mut pending = Vec::new();
            references(script, "demo", &mut pending);
            assert_eq!(
                pending,
                [("demo".to_owned(), "demo/pack.sh".to_owned())],
                "{script}"
            );
        }
    }

    #[test]
    fn shell_arguments_and_comments_do_not_name_scripts() {
        let mut pending = Vec::new();
        references(
            "cat ./src/driver.rs ./note.sh # see golive/account.sh\n\
             printf '%s' 'sh tools/pack.sh'\n\
             printf '%s' '`sh tools/pack.sh`'\n\
             true # `sh ./golive/account.sh`\n",
            "",
            &mut pending,
        );
        assert!(pending.is_empty(), "{pending:?}");
    }
}

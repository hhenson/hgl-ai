//! The options of every command: `--root DIR`, `--base REV` and `--rule RULE`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use hgl_ai_kit::command::{Ctx, Usage};

use crate::finding;

/// The arguments beginning at the operation name, with at most one leading `checks` group.
pub(crate) fn command_args(ctx: &Ctx) -> &[String] {
    match ctx.args.as_slice() {
        [group, rest @ ..] if group == "checks" => rest,
        args => args,
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Options {
    pub root: Option<PathBuf>,
    pub base: Option<String>,
    /// Report only the findings of these rules; all of them where empty.
    pub rules: Vec<String>,
}

pub(crate) fn root(value: Option<String>) -> Result<PathBuf> {
    value
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("--root needs a value"))
}

/// The value of a `--rule`: a missing or an empty one is a usage error.
pub(crate) fn rule(value: Option<String>) -> Result<String, Usage> {
    value
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| Usage("--rule needs the name of a rule".into()))
}

/// A rule that `command` does not have would find nothing and pass: a usage error.
pub(crate) fn known(command: &str, named: &[String]) -> Result<(), Usage> {
    let Some(rules) = finding::rules(command) else {
        return Ok(());
    };
    match named.iter().find(|name| !rules.contains(&name.as_str())) {
        Some(name) => Err(Usage(format!(
            "{command} has no rule {name:?}; its rules are {}",
            rules.join(", ")
        ))),
        None => Ok(()),
    }
}

/// An option-looking value must be attached with `=`.
pub(crate) fn option_value<'a>(
    inline: Option<String>,
    it: &mut std::iter::Peekable<impl Iterator<Item = &'a String>>,
) -> Option<String> {
    inline.or_else(|| {
        if it.peek().is_some_and(|arg| !arg.starts_with('-')) {
            it.next().cloned()
        } else {
            None
        }
    })
}

impl Options {
    /// The options after the command's name; `base_ok` is whether the command has `--base`.
    pub fn parse(ctx: &Ctx, base_ok: bool) -> Result<Self> {
        let mut options = Self::default();
        let args = command_args(ctx);
        let mut it = args.iter().skip(1).peekable();
        while let Some(arg) = it.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
                _ => (arg.as_str(), None),
            };
            match flag {
                "--root" => options.root = Some(root(inline.or_else(|| it.next().cloned()))?),
                "--base" if base_ok => {
                    options.base = Some(
                        inline
                            .or_else(|| it.next().cloned())
                            .ok_or_else(|| anyhow::anyhow!("--base needs a value"))?,
                    );
                }
                "--rule" => options.rules.push(rule(option_value(inline, &mut it))?),
                _ => bail!("unknown option {arg}"),
            }
        }
        if ctx.request.is_some()
            && (options.root.is_some() || options.base.is_some() || !options.rules.is_empty())
        {
            bail!("a request gives the tree: --root, --base and --rule are not taken with it");
        }
        if let Some(command) = args.first() {
            known(command, &options.rules)?;
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE, exit_code_for};
    use serde_json::json;

    fn ctx(args: &[&str]) -> Ctx {
        Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            ..Ctx::default()
        }
    }

    #[test]
    fn command_args_strips_at_most_one_leading_checks_group() {
        assert_eq!(command_args(&ctx(&[])), Vec::<String>::new());
        assert_eq!(command_args(&ctx(&["checks"])), Vec::<String>::new());
        assert_eq!(
            command_args(&ctx(&["change", "--root", "a"])),
            ["change", "--root", "a"]
        );
        assert_eq!(
            command_args(&ctx(&["checks", "change", "--root", "a"])),
            ["change", "--root", "a"]
        );
        assert_eq!(
            command_args(&ctx(&["checks", "checks", "change"])),
            ["checks", "change"]
        );
        assert_eq!(
            command_args(&ctx(&["CHECKS", "change"])),
            ["CHECKS", "change"]
        );
        assert_eq!(
            command_args(&ctx(&["checks ", "change"])),
            ["checks ", "change"]
        );
    }

    #[test]
    fn parse_matches_with_or_without_leading_checks_group() {
        for (direct, grouped, base_ok) in [
            (
                &["change", "--root", "checks", "--base", "checks"][..],
                &["checks", "change", "--root", "checks", "--base", "checks"][..],
                true,
            ),
            (
                &["change", "--root=dir", "--base=main"][..],
                &["checks", "change", "--root=dir", "--base=main"][..],
                true,
            ),
            (
                &["units", "--root", "dir"][..],
                &["checks", "units", "--root", "dir"][..],
                false,
            ),
        ] {
            assert_eq!(
                Options::parse(&ctx(grouped), base_ok).unwrap(),
                Options::parse(&ctx(direct), base_ok).unwrap()
            );
        }

        assert!(
            Options::parse(&ctx(&["checks", "literals", "--base", "main"]), false)
                .unwrap_err()
                .to_string()
                .contains("unknown option --base")
        );
        assert!(
            Options::parse(&ctx(&["checks", "change", "checks"]), true)
                .unwrap_err()
                .to_string()
                .contains("unknown option checks")
        );
        assert!(
            Options::parse(&ctx(&["change", "checks"]), true)
                .unwrap_err()
                .to_string()
                .contains("unknown option checks")
        );
        let mut req = ctx(&["checks", "change", "--root", "dir"]);
        req.request = Some(json!({ "tree": {} }));
        assert!(
            Options::parse(&req, true)
                .unwrap_err()
                .to_string()
                .contains("a request gives the tree")
        );
    }

    #[test]
    fn rule_is_repeatable_and_takes_both_forms() {
        for (args, expected) in [
            (&["units"][..], &[][..]),
            (&["units", "--rule", "recipe"][..], &["recipe"][..]),
            (&["units", "--rule=recipe"][..], &["recipe"][..]),
            (
                &["checks", "units", "--rule", "recipe", "--rule=tests"][..],
                &["recipe", "tests"][..],
            ),
        ] {
            let options = Options::parse(&ctx(args), false).unwrap();
            assert_eq!(options.rules, expected, "{args:?}");
        }
        let options =
            Options::parse(&ctx(&["change", "--rule=one-area", "--base", "main"]), true).unwrap();
        assert_eq!(options.rules, ["one-area"]);
        assert_eq!(options.base.as_deref(), Some("main"));
        let options = Options::parse(&ctx(&["units", "--root", "dir with spaces"]), false).unwrap();
        assert_eq!(options.root, Some(PathBuf::from("dir with spaces")));
    }

    #[test]
    fn a_rule_that_the_command_does_not_have_is_refused_with_the_list() {
        for (args, command, name) in [
            (&["units", "--rule", "recpie"][..], "units", "recpie"),
            (
                &["checks", "units", "--rule=recipe", "--rule=Tests"][..],
                "units",
                "Tests",
            ),
            (&["units", "--rule= recipe"][..], "units", " recipe"),
            // The rule of another command is none of this one.
            (&["change", "--rule", "recipe"][..], "change", "recipe"),
            (&["contracts", "--rule", "x"][..], "contracts", "x"),
            (&["literals", "--rule", "x"][..], "literals", "x"),
            (&["skills", "--rule", "x"][..], "skills", "x"),
        ] {
            let err = Options::parse(&ctx(args), false).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            let rules = finding::rules(command).unwrap().join(", ");
            assert_eq!(
                err.to_string(),
                format!("{command} has no rule {name:?}; its rules are {rules}")
            );
        }
        for command in ["change", "contracts", "units", "literals", "skills"] {
            for rule in finding::rules(command).unwrap() {
                Options::parse(&ctx(&[command, "--rule", rule]), false).unwrap();
            }
        }
    }

    #[test]
    fn rule_refuses_an_empty_value_and_a_request() {
        for args in [
            &["units", "--rule"][..],
            &["units", "--rule="][..],
            &["units", "--rule", ""][..],
            &["units", "--rule", " "][..],
            &["units", "--rule=recipe", "--rule="][..],
        ] {
            let err = Options::parse(&ctx(args), false).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            assert!(err.to_string().contains("--rule needs"), "{err:#}");
        }

        let mut req = ctx(&["units", "--rule", "recipe"]);
        req.request = Some(json!({ "tree": {} }));
        let err = Options::parse(&req, false).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_FAIL, "{err:#}");
        assert!(err.to_string().contains("a request gives the tree"));
    }
}

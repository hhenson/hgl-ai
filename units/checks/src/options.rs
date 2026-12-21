//! The options of every command: `--root DIR` and `--base REV`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use hgl_ai_kit::command::Ctx;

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
}

impl Options {
    /// The options after the command's name; `base_ok` is whether the command has `--base`.
    pub fn parse(ctx: &Ctx, base_ok: bool) -> Result<Self> {
        let mut options = Self::default();
        let mut it = command_args(ctx).iter().skip(1);
        while let Some(arg) = it.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = |name: &str| match inline.clone() {
                Some(v) => Ok(v),
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{name} needs a value")),
            };
            match flag {
                "--root" => options.root = Some(PathBuf::from(value("--root")?)),
                "--base" if base_ok => options.base = Some(value("--base")?),
                _ => bail!("unknown option {arg}"),
            }
        }
        if ctx.request.is_some() && (options.root.is_some() || options.base.is_some()) {
            bail!("a request gives the tree: --root and --base are not taken with it");
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}

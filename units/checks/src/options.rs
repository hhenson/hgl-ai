//! The options of every command: `--root DIR` and `--base REV`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use hgl_ai_kit::command::Ctx;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Options {
    pub root: Option<PathBuf>,
    pub base: Option<String>,
}

impl Options {
    /// The options after the command's name; `base_ok` is whether the command has `--base`.
    pub fn parse(ctx: &Ctx, base_ok: bool) -> Result<Self> {
        let mut options = Self::default();
        let mut it = ctx.args.iter().skip(1);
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

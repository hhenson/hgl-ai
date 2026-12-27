//! Format only the regular Rust files selected for the turn-end commit.

use super::{Named, Trees, os_path};
use crate::Result;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

impl Trees {
    pub(super) fn format_staged(
        &self,
        src: &Path,
        git_dir: &Path,
        before: &str,
        merge: &[String],
        env: &[(&str, &OsStr)],
    ) -> Result<Option<String>> {
        let pin = match crate::read_regular(&src.join("rust-toolchain.toml")) {
            Ok(pin) => pin,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                tracing::warn!("rustfmt skipped: cannot read rust-toolchain.toml: {e}");
                return Ok(None);
            }
        };
        let mut paths = self.staged_paths(src, before, &["--diff-filter=AMT"], env)?;
        paths.retain(|p| rust_source(&os_path(p)));
        if paths.is_empty() {
            return Ok(None);
        }
        if let [theirs] = merge {
            for path in self.only_merged(src, before, theirs, env)? {
                paths.remove(&path);
            }
        }
        let pin = pin.parse::<toml::Value>().ok();
        let Some(channel) = pin
            .as_ref()
            .and_then(|pin| pin.get("toolchain")?.get("channel")?.as_str())
            .filter(|pin| !pin.is_empty() && !pin.starts_with('-'))
        else {
            tracing::warn!("rustfmt skipped: rust-toolchain.toml has no usable channel");
            return Ok(None);
        };

        let formatter = Formatter::pinned(channel);
        let mut names = Named::default();
        let paths: Vec<_> = paths.into_iter().map(|p| os_path(&p)).collect();
        for chunk in paths.chunks(100) {
            let mut attrs = [
                "check-attr",
                "--cached",
                "-z",
                "linguist-generated",
                "hgl-ai-fixture",
                "--",
            ]
            .map(OsString::from)
            .to_vec();
            attrs.extend(chunk.iter().map(|p| p.as_os_str().to_owned()));
            let attrs = self.git.run_bytes_env(src, attrs, env)?;
            let fields: Vec<_> = attrs.split(|b| *b == 0).collect();
            let (attributes, _) = fields.as_chunks::<6>();

            let mut add = ["--literal-pathspecs", "add", "--renormalize", "--"]
                .map(OsString::from)
                .to_vec();
            for (path, &[_, _, generated, _, _, fixture]) in chunk.iter().zip(attributes) {
                if ![generated, fixture]
                    .into_iter()
                    .all(|v| matches!(v, b"unset" | b"unspecified" | b"false"))
                {
                    continue;
                }
                match format_file(src, git_dir, path, &formatter) {
                    Ok(true) => {
                        names.push(&path.to_string_lossy());
                        add.push(path.as_os_str().to_owned());
                    }
                    Ok(false) => {}
                    Err(why) => {
                        let path = self.diagnostic(&path.to_string_lossy());
                        let why = self.diagnostic(&why);
                        tracing::warn!("rustfmt skipped {path}: {why}");
                    }
                }
            }
            if add.len() > 4 {
                // Restage exact paths and force Git to read them even if stat data matches.
                self.git.run_env(src, add, env)?;
            }
        }
        Ok((!names.is_empty()).then(|| format!("The previous round end ran rustfmt on {names}.")))
    }
}

fn rust_source(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
        && !path
            .components()
            .any(|p| matches!(p.as_os_str().to_str(), Some("fixture" | "fixtures")))
}

enum Formatter<'a> {
    Distribution(PathBuf),
    Rustup(&'a str),
}

impl<'a> Formatter<'a> {
    fn pinned(channel: &'a str) -> Self {
        // Installed stacks may have the pinned distribution on PATH without rustup.
        if let Some(path) = std::env::var_os("PATH") {
            for bin in std::env::split_paths(&path)
                .filter(|p| p.is_absolute() && p.ends_with("toolchain/bin"))
            {
                let version = Command::new(bin.join("rustc")).arg("--version").output();
                if let Ok(version) = version
                    && version.status.success()
                    && String::from_utf8_lossy(&version.stdout)
                        .split_whitespace()
                        .nth(1)
                        .is_some_and(|v| {
                            v == channel
                                || v.strip_prefix(channel).is_some_and(|s| s.starts_with('.'))
                        })
                    && bin.join("rustfmt").is_file()
                {
                    return Self::Distribution(bin.join("rustfmt"));
                }
            }
        }
        Self::Rustup(channel)
    }

    fn command(&self) -> Command {
        match self {
            Self::Distribution(bin) => Command::new(bin),
            Self::Rustup(channel) => {
                let mut cmd = Command::new("rustup");
                cmd.args(["run", channel, "rustfmt"]);
                cmd
            }
        }
    }
}

fn format_file(
    src: &Path,
    git_dir: &Path,
    path: &Path,
    formatter: &Formatter<'_>,
) -> std::result::Result<bool, String> {
    let file = src.join(path);
    let parent = path
        .parent()
        .expect("a staged path is relative to the checkout");
    let cwd = src.join(parent);
    // No symlink or non-regular entry is an input, including a symlink in a parent path.
    for dir in parent.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        if !fs::symlink_metadata(src.join(dir)).is_ok_and(|m| m.is_dir()) {
            return Ok(false);
        }
    }
    let metadata = fs::symlink_metadata(&file).map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Ok(false);
    }
    let original = fs::read(&file).map_err(|e| e.to_string())?;
    let mut input = tempfile::tempfile().map_err(|e| e.to_string())?;
    input.write_all(&original).map_err(|e| e.to_string())?;
    input.rewind().map_err(|e| e.to_string())?;
    // Stdin confines rustfmt to this file, even if the file declares external modules.
    let output = formatter
        .command()
        .args(["--edition", "2024", "--emit", "stdout"])
        .current_dir(cwd)
        .env_remove(crate::endpoint::ENDPOINT_ENV)
        .env_remove(crate::endpoint::TOKEN_ENV)
        .stdin(Stdio::from(input))
        .output()
        .map_err(|e| format!("cannot run the pinned formatter: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if original == output.stdout {
        return Ok(false);
    }
    // Publish a complete rewrite only after rustfmt succeeds. A failed write leaves the
    // original alone. The replace must not overwrite edits made while rustfmt was running.
    let mut replacement = tempfile::Builder::new()
        .prefix(super::PRIVATE_PREFIX)
        .suffix(".rustfmt")
        .tempfile_in(git_dir)
        .map_err(|e| e.to_string())?;
    replacement
        .write_all(&output.stdout)
        .map_err(|e| e.to_string())?;
    replacement
        .as_file()
        .set_permissions(metadata.permissions())
        .map_err(|e| e.to_string())?;
    if fs::read(&file).map_err(|e| e.to_string())? != original {
        return Err("file changed while rustfmt was running".into());
    }
    replacement.persist(file).map_err(|e| e.error.to_string())?;
    Ok(true)
}

#[cfg(test)]
#[test]
fn selects_rust_sources_outside_fixture_directories() {
    for path in ["src/lib.rs", "fixture_helpers/example.rs"] {
        assert!(rust_source(Path::new(path)), "{path}");
    }
    for path in [
        "tests/fixture/example.rs",
        "fixtures/example.rs",
        "src/lib.rs.bak",
    ] {
        assert!(!rust_source(Path::new(path)), "{path}");
    }
}

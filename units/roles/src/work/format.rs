//! Format only the regular Rust files selected for the turn-end commit.

use super::{
    Discard, Trees, WorkRecord, aside, discard_if_untouched, open_parent, open_regular_at, os_path,
    parent_still_bound, regular_matches_expected, same_inode, stream_print, whole, write_work,
};
use crate::{Result, TreeError, child, limits::FORMAT_ANSWER};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, Stat, fstat, open, renameat_with, statat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

impl Trees {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn format_staged(
        &self,
        src: &Path,
        dir: &Path,
        git_dir: &Path,
        before: &str,
        merge: &[String],
        env: &[(&str, &OsStr)],
        rec: &mut WorkRecord,
        errors: &mut String,
    ) -> Result<bool> {
        let pin = match crate::read_regular(&src.join("rust-toolchain.toml")) {
            Ok(pin) => pin,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                report(
                    errors,
                    &format!("rustfmt skipped: cannot read rust-toolchain.toml: {e}"),
                );
                return Ok(false);
            }
        };
        let mut paths = self.staged_paths(src, before, &["--diff-filter=AMT"], env)?;
        paths.retain(|p| rust_source(&os_path(p)));
        if let [theirs] = merge {
            for path in self.only_merged(src, before, theirs, env)? {
                paths.remove(&path);
            }
        }
        if paths.is_empty() {
            return Ok(false);
        }
        let pin = pin.parse::<toml::Value>().ok();
        let Some(channel) = pin
            .as_ref()
            .and_then(|pin| pin.get("toolchain")?.get("channel")?.as_str())
            .filter(|pin| !pin.is_empty() && !pin.starts_with('-'))
        else {
            report(
                errors,
                "rustfmt skipped: rust-toolchain.toml has no usable channel",
            );
            return Ok(false);
        };

        let formatter = match Formatter::pinned(channel, &self.git.stop).await {
            Ok(formatter) => formatter,
            Err(why) => {
                report(errors, &self.diagnostic(&why));
                return Ok(false);
            }
        };
        let mut changed = false;
        let paths: Vec<_> = paths.into_iter().collect();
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
            attrs.extend(chunk.iter().map(|p| os_path(p).into_os_string()));
            let attrs = self.git.run_bytes_env(src, attrs, env)?;
            let fields: Vec<_> = attrs.split(|b| *b == 0).collect();
            let (attributes, _) = fields.as_chunks::<6>();

            let mut add = ["--literal-pathspecs", "add", "--renormalize", "--"]
                .map(OsString::from)
                .to_vec();
            for (path, &[_, _, generated, _, _, fixture]) in chunk.iter().zip(attributes) {
                if self.git.stop.stopped() {
                    report(errors, "rustfmt stopped by a controller's end");
                    break;
                }
                if ![generated, fixture]
                    .into_iter()
                    .all(|v| matches!(v, b"unset" | b"unspecified" | b"false"))
                {
                    continue;
                }
                match format_file(
                    src,
                    dir,
                    git_dir,
                    path,
                    &formatter,
                    &self.git.stop,
                    rec,
                    errors,
                )
                .await
                {
                    Ok(true) => {
                        changed = true;
                        let name = whole(path);
                        // An undelivered notice remains alongside the newly formatted paths.
                        match &mut rec.formatted {
                            Some(line) => {
                                line.push_str(", ");
                                line.push_str(&name);
                            }
                            slot => *slot = Some(name),
                        }
                        write_work(dir, rec)?;
                        add.push(os_path(path).into_os_string());
                    }
                    Ok(false) => {}
                    Err(e) if rec.formatting.is_some() => {
                        return Err(TreeError::Invalid(e.to_string()));
                    }
                    Err(why) => {
                        report(
                            errors,
                            &format!(
                                "rustfmt skipped {}: {}",
                                whole(path),
                                self.diagnostic(&why.to_string())
                            ),
                        );
                    }
                }
            }
            if add.len() > 4 {
                // Restage exact paths and force Git to read them even if stat data matches.
                self.git.run_env(src, add, env)?;
            }
            if self.git.stop.stopped() {
                break;
            }
        }
        Ok(changed)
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
    async fn pinned(channel: &'a str, stop: &child::Stop) -> std::result::Result<Self, String> {
        // Installed stacks may have the pinned distribution on PATH without rustup.
        if let Some(path) = std::env::var_os("PATH") {
            for bin in std::env::split_paths(&path)
                .filter(|p| p.is_absolute() && p.ends_with("toolchain/bin"))
            {
                let mut probe = Command::new(bin.join("rustc"));
                probe.arg("--version");
                let version = child::output(&mut probe, stop, Some(&FORMAT_ANSWER)).await;
                if let Ok(Err(why)) = &version {
                    return Err(format!("rustfmt skipped: rustc probe {why}"));
                }
                if let Ok(Ok(version)) = version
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
                    return Ok(Self::Distribution(bin.join("rustfmt")));
                }
            }
        }
        Ok(Self::Rustup(channel))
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

/// Kept outside the worktree. It must survive a stopped role until recovery has
/// either restored the original or reported where it is held.
const ORIGINAL: &str = "HGL_AI_RUSTFMT_ORIGINAL";
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Recovery {
    path: Vec<u8>,
    parent: String,
}

fn parent_id(st: &Stat) -> String {
    format!("{}:{}", st.st_dev, st.st_ino)
}

pub(super) fn recover(
    src: &Path,
    dir: &Path,
    git_dir: &Path,
    rec: &mut WorkRecord,
    errors: &mut String,
) -> Result<()> {
    let Some(saved) = &rec.formatting else {
        return Ok(());
    };
    let backup = git_dir.join(ORIGINAL);
    let git =
        open(git_dir, DIRECTORY, Mode::empty()).map_err(|e| TreeError::io(git_dir, e.into()))?;
    match statat(&git, ORIGINAL, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => {
            let root =
                open(src, DIRECTORY, Mode::empty()).map_err(|e| TreeError::io(src, e.into()))?;
            let restored = if let Some((parent, name)) = open_parent(&root, src, &saved.path)? {
                let state = fstat(&parent).map_err(|e| TreeError::io(src, e.into()))?;
                parent_id(&state) == saved.parent
                    && renameat_with(&git, ORIGINAL, &parent, &name, RenameFlags::NOREPLACE).is_ok()
            } else {
                false
            };
            if !restored {
                let kept = format!("hgl-ai-rustfmt-original-{}", uuid::Uuid::new_v4());
                renameat_with(&git, ORIGINAL, &git, kept.as_str(), RenameFlags::NOREPLACE)
                    .map_err(|e| TreeError::io(&backup, e.into()))?;
                report(
                    errors,
                    &format!(
                        "rustfmt kept the original of {} at {} because its worktree slot could not be restored",
                        whole(&saved.path),
                        git_dir.join(kept).display()
                    ),
                );
            }
        }
        Err(Errno::NOENT) => {}
        Err(e) => return Err(TreeError::io(&backup, e.into())),
    }
    rec.formatting = None;
    write_work(dir, rec)
}

fn report(errors: &mut String, reason: &str) {
    tracing::warn!("{reason}");
    // The Ready request carries a bounded diagnosis, independent of the prompt's full file list.
    if errors.len() < 2048 {
        if !errors.is_empty() {
            errors.push('\n');
        }
        errors.push_str(&crate::redact::single_line(reason, 2048 - errors.len()));
    }
}

#[allow(clippy::too_many_arguments)]
async fn format_file(
    src: &Path,
    dir: &Path,
    git_dir: &Path,
    path: &[u8],
    formatter: &Formatter<'_>,
    stop: &child::Stop,
    rec: &mut WorkRecord,
    errors: &mut String,
) -> anyhow::Result<bool> {
    use anyhow::{Context as _, bail};
    let file = src.join(os_path(path));
    let root = open(src, DIRECTORY, Mode::empty()).map_err(std::io::Error::from)?;
    let Some((parent, name)) = open_parent(&root, src, path)? else {
        return Ok(false);
    };
    let parent_state = fstat(&parent).map_err(std::io::Error::from)?;
    let (entry, state) = match open_regular_at(&parent, &name) {
        Ok(Some(file)) => file,
        Ok(None) | Err(Errno::LOOP | Errno::ISDIR | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(false);
        }
        Err(e) => return Err(std::io::Error::from(e).into()),
    };
    let mut original = Vec::new();
    (&entry)
        .take(state.st_size as u64 + 1)
        .read_to_end(&mut original)?;
    if !aside::same_stat(&state, &fstat(&entry).map_err(std::io::Error::from)?) {
        bail!("file changed while rustfmt was reading it");
    }
    let mut input = tempfile::tempfile()?;
    input.write_all(&original)?;
    input.rewind()?;
    let mut cmd = formatter.command();
    cmd.args(["--edition", "2024", "--emit", "stdout"])
        .current_dir(file.parent().expect("source has a parent"))
        .env_remove(crate::endpoint::ENDPOINT_ENV)
        .env_remove(crate::endpoint::TOKEN_ENV);
    // Stdin confines rustfmt to this file, even if the file declares external modules.
    let output = child::output_with_input(&mut cmd, stop, Some(&FORMAT_ANSWER), Stdio::from(input))
        .await
        .context("cannot run the pinned formatter")?
        .map_err(anyhow::Error::msg)?;
    if !output.status.success() {
        bail!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if original == output.stdout {
        return Ok(false);
    }
    let git = open(git_dir, DIRECTORY, Mode::empty()).map_err(std::io::Error::from)?;
    let mut replacement = tempfile::Builder::new()
        .prefix(super::PRIVATE_PREFIX)
        .suffix(".rustfmt")
        .tempfile_in(git_dir)?;
    replacement.write_all(&output.stdout)?;
    let permissions = entry.metadata()?.permissions();
    replacement.as_file().set_permissions(permissions)?;
    let mut expected = tempfile::tempfile()?;
    expected.write_all(&original)?;
    let print = stream_print(&mut expected, &state, &file)?;

    let current =
        statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
    if !same_inode(&state, &current)
        || !aside::same_stat(&state, &current)
        || !parent_still_bound(&root, src, path, &parent_state)?
    {
        bail!("file changed while rustfmt was running");
    }
    rec.formatting = Some(Recovery {
        path: path.to_vec(),
        parent: parent_id(&parent_state),
    });
    write_work(dir, rec)?;
    if let Err(e) = renameat_with(&parent, &name, &git, ORIGINAL, RenameFlags::NOREPLACE) {
        recover(src, dir, git_dir, rec, errors)?;
        return Err(std::io::Error::from(e).into());
    }
    let backup = git_dir.join(ORIGINAL);
    let moved = statat(&git, ORIGINAL, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
    // Moving the inode can change ctime. Verify the full mode, identity and contents of
    // the moved file, and never place the replacement over a new worktree entry.
    if !same_inode(&state, &moved)
        || state.st_mode != moved.st_mode
        || state.st_mtime != moved.st_mtime
        || state.st_mtime_nsec != moved.st_mtime_nsec
        || !regular_matches_expected(
            &git,
            OsStr::new(ORIGINAL),
            &backup,
            &mut expected,
            &state,
            &file,
        )?
        || !parent_still_bound(&root, src, path, &parent_state)?
    {
        // Use the bound descriptor here even if its parent no longer has the same path.
        let _ = renameat_with(&git, ORIGINAL, &parent, &name, RenameFlags::NOREPLACE);
        recover(src, dir, git_dir, rec, errors)?;
        bail!("file changed while rustfmt was running");
    }
    let replacement_name = replacement
        .path()
        .file_name()
        .expect("temporary file has a name");
    if let Err(e) = renameat_with(
        &git,
        replacement_name,
        &parent,
        &name,
        RenameFlags::NOREPLACE,
    ) {
        recover(src, dir, git_dir, rec, errors)?;
        return Err(std::io::Error::from(e).into());
    }
    let discarded = discard_if_untouched(
        dir,
        rec,
        &git,
        ORIGINAL,
        &backup,
        &mut expected,
        &state,
        &file,
        &print,
        path,
        true,
    )?;
    if let Discard::Kept(at) = discarded {
        if at != backup {
            report(
                errors,
                &format!(
                    "rustfmt kept the original of {} at {}",
                    whole(path),
                    at.display()
                ),
            );
        }
        recover(src, dir, git_dir, rec, errors)?;
    } else {
        rec.formatting = None;
        write_work(dir, rec)?;
    }
    if !parent_still_bound(&root, src, path, &parent_state)? {
        bail!("parent directory moved during replacement");
    }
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

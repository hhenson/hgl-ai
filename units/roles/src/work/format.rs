//! Format only the regular Rust files selected for the turn-end commit.

use super::{
    Discard, Trees, WorkRecord, aside, discard_if_untouched, open_archives, open_parent,
    open_regular_at, os_path, parent_still_bound, path_key, regular_matches_expected, same_inode,
    stream_print, whole, write_work,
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
                match format_file(src, dir, git_dir, path, &formatter, &self.git.stop, rec).await {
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
                    Err(e) if rec.formatting.is_some() || e.is::<ChangedOriginal>() => {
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
pub(super) const ORIGINAL: &str = "HGL_AI_RUSTFMT_ORIGINAL";
const ARCHIVE_PREFIX: &str = "hgl-ai-rustfmt-original-";
const KEPT_AS: &str = "rustfmt kept an original in the Git directory as ";
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Recovery {
    path: Vec<u8>,
    parent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "rustfmt original of {path} changed during replacement and is kept as {name} at {saved}; restore those edits before committing",
    name = .saved.file_name().unwrap_or_default().display()
)]
struct ChangedOriginal {
    path: String,
    saved: PathBuf,
}

fn parent_id(st: &Stat) -> String {
    format!("{}:{}", st.st_dev, st.st_ino)
}

pub(super) fn recover(
    src: &Path,
    dir: &Path,
    git_dir: &Path,
    rec: &mut WorkRecord,
) -> Result<Option<PathBuf>> {
    let Some(saved) = rec.formatting.clone() else {
        return Ok(None);
    };
    let backup = git_dir.join(ORIGINAL);
    let git =
        open(git_dir, DIRECTORY, Mode::empty()).map_err(|e| TreeError::io(git_dir, e.into()))?;
    let mut held = match statat(&git, ORIGINAL, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => true,
        Err(Errno::NOENT) => false,
        Err(e) => return Err(TreeError::io(&backup, e.into())),
    };
    if held && saved.archive.is_none() {
        held = !reconcile_held_link(dir, rec, &git, &backup, &saved.path)?;
    }
    let restored = if held && saved.archive.is_none() {
        let root = open(src, DIRECTORY, Mode::empty()).map_err(|e| TreeError::io(src, e.into()))?;
        if let Some((parent, name)) = open_parent(&root, src, &saved.path)? {
            let state = fstat(&parent).map_err(|e| TreeError::io(src, e.into()))?;
            parent_id(&state) == saved.parent
                && renameat_with(&git, ORIGINAL, &parent, &name, RenameFlags::NOREPLACE).is_ok()
        } else {
            false
        }
    } else {
        false
    };
    let archived = if let Some(id) = saved.archive {
        let id = uuid::Uuid::parse_str(&id)
            .map_err(|_| TreeError::Invalid("invalid rustfmt archive identifier".into()))?;
        Some(archive_original(git_dir, &git, id, held)?)
    } else if held && !restored {
        let id = uuid::Uuid::new_v4();
        rec.formatting.as_mut().unwrap().archive = Some(id.to_string());
        write_work(dir, rec)?;
        Some(archive_original(git_dir, &git, id, true)?)
    } else {
        None
    };
    if let Some(at) = &archived {
        let notice = kept_notice(&saved.path, at);
        tracing::warn!("{notice}");
        rec.pending_format_archives.push(notice);
    }
    rec.formatting = None;
    write_work(dir, rec)?;
    Ok(archived)
}

/// The archive's name comes first and apart from its path: a home path is masked to its
/// end, and nothing before the name can take it into a mask (hgl-ai#6432).
fn kept_notice(path: &[u8], at: &Path) -> String {
    let name = at.file_name().unwrap_or_default().display();
    let text = format!(
        "{KEPT_AS}{name}: it was {}, at {}",
        whole(path),
        at.display()
    );
    crate::redact::single_line(&text, usize::MAX)
}

/// The archive that a notice names. An earlier version had the name at the end alone.
fn archive_id(notice: &str) -> Option<uuid::Uuid> {
    let id = match notice.strip_prefix(KEPT_AS) {
        Some(rest) => rest.strip_prefix(ARCHIVE_PREFIX)?.split_once(':')?.0,
        None => notice.rsplit_once(ARCHIVE_PREFIX)?.1,
    };
    uuid::Uuid::parse_str(id).ok()
}

/// Finish the unlink if the formatter stopped between linking its original and
/// removing the holding name. The archive stays on the same inode for open writers.
fn reconcile_held_link(
    dir: &Path,
    rec: &WorkRecord,
    git: &std::os::fd::OwnedFd,
    backup: &Path,
    path: &[u8],
) -> Result<bool> {
    let key = path_key(path);
    let mut names = rec
        .archived
        .iter()
        .filter_map(|(name, entry)| (entry.path == key).then_some(name));
    let Some(first) = names.next() else {
        return Ok(false);
    };
    let (file, held_st) = match open_regular_at(git, OsStr::new(ORIGINAL)) {
        Ok(Some(held)) if held.1.st_nlink == 2 => held,
        Ok(_) | Err(Errno::NOENT | Errno::LOOP | Errno::NXIO | Errno::OPNOTSUPP) => {
            return Ok(false);
        }
        Err(e) => return Err(TreeError::io(backup, e.into())),
    };
    let archives = open_archives(dir, rec)?;
    for name in std::iter::once(first).chain(names) {
        match statat(&archives, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if same_inode(&st, &held_st) => {
                if aside::unlink_if_same_inode(git, ORIGINAL, backup, &file, &held_st, true)? {
                    return Ok(true);
                }
                return Err(TreeError::Busy(
                    "rustfmt original changed during recovery".into(),
                ));
            }
            Ok(_) | Err(Errno::NOENT) => {}
            Err(e) => {
                return Err(TreeError::io(
                    &dir.join(aside::ARCHIVES).join(name),
                    e.into(),
                ));
            }
        }
    }
    Ok(false)
}

fn archive_original(
    git_dir: &Path,
    git: &std::os::fd::OwnedFd,
    id: uuid::Uuid,
    held: bool,
) -> Result<PathBuf> {
    let name = format!("{ARCHIVE_PREFIX}{id}");
    let path = git_dir.join(&name);
    if held {
        renameat_with(git, ORIGINAL, git, name.as_str(), RenameFlags::NOREPLACE)
            .map_err(|e| TreeError::io(&path, e.into()))?;
    }
    Ok(path)
}

const DIAGNOSTIC_LIMIT: usize = 2048;

/// Earlier journals stored the rendered notices as one string.
pub(super) fn read_archive_notices<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Notices(Vec<String>),
        Rendered(String),
    }
    Ok(match Stored::deserialize(input)? {
        Stored::Notices(notices) => notices,
        Stored::Rendered(text) => text.lines().map(str::to_owned).collect(),
    })
}

/// Move notices into the selected head's bounded diagnostics. Keep the full
/// mapping when only the archive name can be reported.
pub(super) fn render_diagnostics(
    notices: &mut Vec<String>,
    long_archives: &mut Vec<String>,
    errors: String,
) -> String {
    let mut rendered = String::new();
    notices.retain(|notice| {
        let shortened;
        let line = if notice.len() > DIAGNOSTIC_LIMIT {
            let Some(id) = archive_id(notice) else {
                return true;
            };
            shortened =
                format!("{KEPT_AS}{ARCHIVE_PREFIX}{id}. The work journal has the full notice.");
            shortened.as_str()
        } else {
            notice.as_str()
        };
        if rendered.len() + usize::from(!rendered.is_empty()) + line.len() > DIAGNOSTIC_LIMIT {
            return true;
        }
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(line);
        if notice.len() > DIAGNOSTIC_LIMIT {
            long_archives.push(notice.clone());
        }
        false
    });
    if rendered.is_empty() {
        return errors;
    }
    if !errors.is_empty() && rendered.len() < DIAGNOSTIC_LIMIT {
        rendered.push('\n');
        rendered.push_str(&crate::redact::cut(
            errors,
            DIAGNOSTIC_LIMIT - rendered.len(),
        ));
    }
    rendered
}

fn report(errors: &mut String, reason: &str) {
    tracing::warn!("{reason}");
    // The Ready request carries a bounded diagnosis, independent of the prompt's full file list.
    if errors.len() < DIAGNOSTIC_LIMIT {
        if !errors.is_empty() {
            errors.push('\n');
        }
        errors.push_str(&crate::redact::single_line(
            reason,
            DIAGNOSTIC_LIMIT - errors.len(),
        ));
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
        archive: None,
    });
    write_work(dir, rec)?;
    if let Err(e) = renameat_with(&parent, &name, &git, ORIGINAL, RenameFlags::NOREPLACE) {
        let _ = recover(src, dir, git_dir, rec)?;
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
        let _ = recover(src, dir, git_dir, rec)?;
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
        let _ = recover(src, dir, git_dir, rec)?;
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
        let archived = recover(src, dir, git_dir, rec)?;
        return Err(ChangedOriginal {
            path: whole(path),
            saved: archived.unwrap_or(if at == backup { file } else { at }),
        }
        .into());
    }
    rec.formatting = None;
    write_work(dir, rec)?;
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

#[cfg(test)]
#[test]
fn ready_budget_leaves_complete_archive_notices_pending() {
    let first = format!("{} archive-one", "a".repeat(1500));
    let second = format!("{} archive-two", "b".repeat(1000));
    let mut notices = vec![first.clone(), second.clone()];
    assert_eq!(
        render_diagnostics(&mut notices, &mut Vec::new(), String::new()),
        first
    );
    assert_eq!(notices.as_slice(), std::slice::from_ref(&second));
    assert_eq!(
        render_diagnostics(&mut notices, &mut Vec::new(), String::new()),
        second
    );
    assert!(notices.is_empty());
}

/// hgl-ai#6432: a home path is masked to its end, and the archive's name with it.
#[cfg(test)]
#[test]
fn each_kept_original_is_named_in_order_below_a_home_directory() {
    let temp = tempfile::tempdir().unwrap();
    // Built when it runs, so that this source holds no such path.
    let dir = temp.path().join(["home", "someone"].join("/"));
    let (src, git_dir) = (dir.join("src"), dir.join("src/.git"));
    std::fs::create_dir_all(&git_dir).unwrap();
    let secret = "token=abcdefgh";
    let mut rec = WorkRecord::default();
    let mut names = Vec::new();
    for (n, source) in ["a.rs", "b.rs", &format!("{secret}.rs")].iter().enumerate() {
        // Something else has the place of the original, so it is archived.
        std::fs::write(src.join(source), "newer\n").unwrap();
        std::fs::write(git_dir.join(ORIGINAL), format!("original {n}\n")).unwrap();
        rec.formatting = Some(Recovery {
            path: source.as_bytes().to_vec(),
            parent: parent_id(&fstat(std::fs::File::open(&src).unwrap()).unwrap()),
            archive: None,
        });
        write_work(&dir, &rec).unwrap();
        // Each is a turn of its own, which reads the journal again.
        rec = super::read_work(&dir).unwrap();
        let at = recover(&src, &dir, &git_dir, &mut rec).unwrap().unwrap();
        names.push(at.file_name().unwrap().to_str().unwrap().to_owned());
    }

    let mut rec = super::read_work(&dir).unwrap();
    assert_eq!(rec.pending_format_archives.len(), names.len());
    for (notice, name) in rec.pending_format_archives.iter().zip(&names) {
        assert!(notice.contains(name.as_str()), "{notice}");
        assert!(!notice.contains("someone"), "{notice}");
        assert!(!notice.contains("abcdefgh"), "{notice}");
        assert_eq!(archive_id(notice), archive_id(&format!(" {name}")));
    }
    let told = render_diagnostics(
        &mut rec.pending_format_archives,
        &mut rec.long_format_archives,
        "a later error".into(),
    );
    let lines: Vec<_> = told.lines().collect();
    assert_eq!(lines.len(), names.len() + 1, "{told}");
    for (line, name) in lines.iter().zip(&names) {
        assert!(line.contains(name.as_str()), "{told}");
    }
    assert!(rec.pending_format_archives.is_empty());
    for (n, name) in names.iter().enumerate() {
        let kept = std::fs::read_to_string(git_dir.join(name)).unwrap();
        assert_eq!(kept, format!("original {n}\n"));
    }
}

/// The name is found where this version has it and where an earlier one had it.
#[cfg(test)]
#[test]
fn an_oversized_notice_of_either_form_keeps_its_name() {
    let id = "b1483ca6-5c7a-4b68-b72b-4da66625a45d";
    let other = "00000000-5c7a-4b68-b72b-4da66625a45d";
    let archive = format!("{ARCHIVE_PREFIX}{id}");
    // The source can have such a name too.
    let source = format!("{}{ARCHIVE_PREFIX}{other}", "dir/".repeat(600));
    let at = Path::new("/srv/x/.git").join(&archive);
    for notice in [
        kept_notice(source.as_bytes(), &at),
        format!("rustfmt kept the original of {source} at {}", at.display()),
    ] {
        let mut notices = vec![notice.clone()];
        let mut long = Vec::new();
        let told = render_diagnostics(&mut notices, &mut long, String::new());
        assert!(told.contains(&archive) && !told.contains(other), "{told}");
        assert!(told.len() <= DIAGNOSTIC_LIMIT && notices.is_empty());
        assert_eq!(long, [notice]);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn held_formatter_originals_use_path_hashes_without_leases() {
    use super::{Discard, check_archived};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let git_dir = dir.join("git");
    std::fs::create_dir(&git_dir).unwrap();
    let git = open(&git_dir, DIRECTORY, Mode::empty()).unwrap();
    let backup = git_dir.join(ORIGINAL);
    let mut rec = WorkRecord::default();
    let contents = b"fn example(){}\n";

    let mut writers = Vec::new();
    let mut names = Vec::new();
    for (path, suffix) in [(b"a.rs".as_slice(), ""), (b"b.rs", ""), (b"a.rs", ".1")] {
        let mut expected = tempfile::tempfile().unwrap();
        expected.write_all(contents).unwrap();
        std::fs::write(&backup, contents).unwrap();
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&backup)
            .unwrap();
        let st = fstat(&writer).unwrap();
        let print = stream_print(&mut expected, &st, &backup).unwrap();
        let result = aside::run_without_lease(|| {
            discard_if_untouched(
                dir,
                &mut rec,
                &git,
                ORIGINAL,
                &backup,
                &mut expected,
                &st,
                &backup,
                &print,
                path,
                true,
            )
        });
        assert!(matches!(result.unwrap(), Discard::Removed));
        let name = format!("orig.{}{suffix}", aside::name_of(path));
        assert_eq!(rec.archived[&name].path, super::path_key(path));
        assert!(!backup.exists());
        assert_eq!(
            std::fs::read(dir.join(aside::ARCHIVES).join(&name)).unwrap(),
            contents
        );
        names.push(name);
        writers.push(writer);
    }

    // Reopen a journal from the affected formatter, including a numbered name.
    let archive_dir = dir.join(aside::ARCHIVES);
    for (name, suffix) in names.iter().rev().zip([".1", ""]) {
        let legacy = format!("orig.{ORIGINAL}{suffix}");
        std::fs::rename(archive_dir.join(name), archive_dir.join(&legacy)).unwrap();
        let entry = rec.archived.remove(name).unwrap();
        rec.archived.insert(legacy, entry);
    }
    write_work(dir, &rec).unwrap();
    let mut rec = super::read_work(dir).unwrap();
    check_archived(dir, &rec).unwrap();

    writers.last_mut().unwrap().write_all(b"late edit").unwrap();
    let edited_name = format!("orig.{ORIGINAL}.1");
    let edited = archive_dir.join(&edited_name);
    let err = check_archived(dir, &rec).unwrap_err().to_string();
    assert!(err.contains(&edited_name), "{err}");
    let result = aside::run_without_lease(|| super::cleanup_archived(dir, &mut rec));
    assert!(result.is_err());
    assert_eq!(rec.archived.len(), 1);
    assert!(rec.archived.contains_key(&edited_name));
    assert!(archive_dir.join(format!("orig.{ORIGINAL}")).is_file());
    assert!(std::fs::read(edited).unwrap().starts_with(b"late edit"));
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn restart_reconciles_the_holding_link_before_lease_cleanup() {
    use super::{Archived, check_archived, cleanup_archived, read_work};

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let src = dir.join("src");
    let git_dir = src.join(".git");
    let archive_dir = dir.join(aside::ARCHIVES);
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::create_dir(&archive_dir).unwrap();
    let backup = git_dir.join(ORIGINAL);
    let path = b"example.rs";
    std::fs::write(src.join("example.rs"), b"fn example() {}\n").unwrap();

    for name in [
        format!("orig.{ORIGINAL}.1"),
        format!("orig.{}", aside::name_of(path)),
    ] {
        let archive = archive_dir.join(&name);
        std::fs::write(&backup, b"fn example(){}\n").unwrap();
        std::fs::hard_link(&backup, &archive).unwrap();
        let mut original = std::fs::File::open(&backup).unwrap();
        let st = fstat(&original).unwrap();
        let print = stream_print(&mut original, &st, &backup).unwrap();
        let rec = WorkRecord {
            formatting: Some(Recovery {
                path: path.to_vec(),
                parent: parent_id(&fstat(std::fs::File::open(&src).unwrap()).unwrap()),
                archive: None,
            }),
            archived: std::collections::BTreeMap::from([(
                name,
                Archived {
                    path: path_key(path),
                    print,
                },
            )]),
            ..WorkRecord::default()
        };
        write_work(dir, &rec).unwrap();

        let mut rec = read_work(dir).unwrap();
        assert!(recover(&src, dir, &git_dir, &mut rec).unwrap().is_none());
        assert!(read_work(dir).unwrap().formatting.is_none());
        assert!(!backup.exists());
        assert_eq!(fstat(&original).unwrap().st_nlink, 1);
        check_archived(dir, &rec).unwrap();
        let can_lease = matches!(
            aside::try_exclusive_lease(&original, &archive).unwrap(),
            aside::ExclusiveLease::Acquired(_)
        );
        cleanup_archived(dir, &mut rec).unwrap();
        assert_eq!(archive.exists(), !can_lease);
        assert!(rec.archived.is_empty());
    }
}

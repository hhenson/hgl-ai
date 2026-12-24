//! No stash that another task can take. Git keeps one `refs/stash` for all the worktrees
//! of a clone, so a hook in the shared clone refuses every entry (hgl-ai#3136). An
//! autostash can hold an edit that is no longer in the checkout, so each refused entry
//! first gets a ref of its own.
use super::*;
use crate::place::real_dir;
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

const STASH: &str = "refs/stash";
/// Each entry that was refused or set aside, at `<commit>` below. The hook has the name too.
const ASIDE: &str = "refs/hgl-ai/stash";
const HOOK_NAME: &str = "reference-transaction";
/// How each version of the hook begins. Another hook is not tree's to replace.
const MANAGED: &str = "#!/bin/sh\n# Written by hgl-ai tree.";

const HOOK: &str = r#"#!/bin/sh
# Written by hgl-ai tree. All task trees of this clone share refs/stash.
[ "$1" = prepared ] || exit 0
while read -r _ new name; do
    [ "$name" = refs/stash ] || continue
    case $new in
    *[!0]*) ;;
    *)
        # A removal. Git holds the lock of the ref here, so the log cannot change: each
        # entry gets its ref before the log goes, or nothing goes.
        log=$(git rev-parse --git-path logs/refs/stash) || exit 1
        [ -e "$log" ] || continue
        [ -f "$log" ] || exit 1
        while read -r _ oid _ || [ -n "$oid" ]; do
            git update-ref "refs/hgl-ai/stash/$oid" "$oid" </dev/null || exit 1
        done <"$log" || exit 1
        continue
        ;;
    esac
    # Packing the refs writes the value that is there.
    [ "$(git rev-parse --verify --quiet refs/stash)" = "$new" ] && continue
    echo "hgl-ai: git stash is refused: all task trees share one stash. Commit on the task's branch instead." >&2
    if git update-ref "refs/hgl-ai/stash/$new" "$new"; then
        echo "hgl-ai: edits that are no longer in the checkout, as after an autostash: git stash apply $new" >&2
    else
        echo "hgl-ai: the entry has no ref and Git can delete it. Take it now if you need it: git stash apply $new" >&2
    fi
    exit 1
done
exit 0
"#;

fn refused(why: String) -> TreeError {
    TreeError::Refused("tree", why)
}

impl Trees {
    /// Before a user has the checkout `src`: the hook is in the shared clone, Git runs it,
    /// and no entry is left in the shared list. Requires the clone lock.
    pub(crate) fn guard_stash(&self, clone: &Path, src: &Path) -> Result<()> {
        self.check_storage(clone)?;
        let hooks = clone.join("hooks");
        real_dir(&hooks)?;
        mkdir(&hooks)?;
        let hook = hooks.join(HOOK_NAME);
        self.check_other_hooks(src, &hooks)?;
        install(&hooks, &hook)?;
        self.use_hooks(clone, src, &hooks, &hook)?;
        if has_stash(clone)? {
            self.set_stash_aside(clone, &hooks)?;
        }
        Ok(())
    }

    /// The stash is looked for in files, so another storage would hide it.
    fn check_storage(&self, clone: &Path) -> Result<()> {
        let args = ["config", "--local", "--get", "extensions.refStorage"];
        let set = self.git.output(clone, args)?;
        match (set.code, set.stdout.trim()) {
            (Some(1), _) | (Some(0), "files") => Ok(()),
            (Some(0), other) => Err(refused(format!(
                "the shared clone keeps its refs as {}, where the shared stash cannot be \
                 guarded: only the storage files is supported",
                single_line(other, 64)
            ))),
            _ => Err(refused("the clone's ref storage cannot be read".into())),
        }
    }

    /// The clone's setting will go before every other `core.hooksPath`. Refuse, before
    /// anything is written, where that would switch off a hook that Git runs now.
    fn check_other_hooks(&self, src: &Path, hooks: &Path) -> Result<()> {
        let args = ["config", "--type=path", "-z", "--get-all", "core.hooksPath"];
        let set = match self.git.run_bytes_env(src, args, &[]) {
            Ok(set) => set,
            Err(TreeError::Git { code: Some(1), .. }) => return Ok(()),
            Err(e) => return Err(e),
        };
        for path in nul_paths(&set) {
            // Git takes a relative one from the top of the worktree.
            let dir = src.join(OsStr::from_bytes(path));
            if dir != hooks
                && let Some(name) = first_hook(&dir)?
            {
                return Err(refused(format!(
                    "core.hooksPath names {}, which has the hook {}. A task tree runs only the \
                     hooks of the shared clone: unset it, or move the hook to the clone",
                    dir.display(),
                    name.to_string_lossy()
                )));
            }
        }
        Ok(())
    }

    /// A `core.hooksPath` elsewhere would switch the hook off, so the clone has its own.
    fn use_hooks(&self, clone: &Path, src: &Path, hooks: &Path, hook: &Path) -> Result<()> {
        let args = ["config", "--local", "--get", "core.hooksPath"];
        let set = self.git.output(clone, args)?;
        if !set.ok || Path::new(set.stdout.trim_end_matches('\n')) != hooks {
            let args: [&OsStr; 5] = [
                "config".as_ref(),
                "--local".as_ref(),
                "--replace-all".as_ref(),
                "core.hooksPath".as_ref(),
                hooks.as_os_str(),
            ];
            self.git.run(clone, args)?;
        }
        let name = format!("hooks/{HOOK_NAME}");
        let args = ["rev-parse", "--path-format=absolute", "--git-path", &name];
        let found = self.git.run(src, args)?;
        let found = Path::new(found.trim_end_matches('\n')).canonicalize().ok();
        if found.is_none() || found != hook.canonicalize().ok() {
            return Err(refused(
                "core.hooksPath of this worktree switches off the hook that refuses git stash: unset it"
                    .into(),
            ));
        }
        Ok(())
    }

    /// The entries from before the hook, and those of a Git that ran without hooks. The
    /// hook gives every entry of the log its ref while Git holds the lock for the removal.
    fn set_stash_aside(&self, clone: &Path, hooks: &Path) -> Result<()> {
        let tip = self.rev(clone, STASH)?;
        // A list without a log has this one entry.
        self.git
            .run(clone, ["update-ref", &format!("{ASIDE}/{tip}"), &tip])?;
        // Named here too: the removal must not run without the hook.
        let mut own = std::ffi::OsString::from("core.hooksPath=");
        own.push(hooks);
        let args: [&OsStr; 6] = [
            "-c".as_ref(),
            &own,
            "update-ref".as_ref(),
            "-d".as_ref(),
            STASH.as_ref(),
            tip.as_ref(),
        ];
        self.git.run(clone, args).map(drop)
    }
}

/// Whether Git would run the hook at `path`: it asks the same. Also false for a file with
/// the right mode on a file system mounted without execution.
fn runs(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

/// A hook in `dir` that Git would run. Its samples are none.
fn first_hook(dir: &Path) -> Result<Option<std::ffi::OsString>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) => return Err(TreeError::io(dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| TreeError::io(dir, e))?;
        let path = entry.path();
        if !path.is_dir() && path.extension() != Some(OsStr::new("sample")) && runs(&path) {
            return Ok(Some(entry.file_name()));
        }
    }
    Ok(None)
}

/// The bytes of a regular file. Never follows a link or waits on a FIFO: the clone lock
/// is held. `None` where there is no file, also where Git left an empty directory.
fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let read = || {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Ok(None);
        }
        if !meta.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(Some(text))
    };
    match read() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        read => read.map_err(|e| TreeError::io(path, e)),
    }
}

fn install(hooks: &Path, hook: &Path) -> Result<()> {
    let current = match hook.symlink_metadata() {
        Ok(meta) => {
            let text = if meta.is_file() {
                read_file(hook)?
            } else {
                None
            };
            let Some(text) = text.filter(|text| text.starts_with(MANAGED.as_bytes())) else {
                return Err(refused(format!(
                    "the shared clone has another {HOOK_NAME} hook, which is kept: move it away, \
                     so that tree can put its own there"
                )));
            };
            text == HOOK.as_bytes() && runs(hook)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(TreeError::io(hook, e)),
    };
    if !current {
        write_hook(hooks, hook).map_err(|e| TreeError::io(hook, e))?;
    }
    if !runs(hook) {
        return Err(refused(
            "the hook that refuses git stash cannot run: the file system of the shared clone \
             must allow execution"
                .into(),
        ));
    }
    Ok(())
}

fn write_hook(hooks: &Path, hook: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut fresh = tempfile::NamedTempFile::new_in(hooks)?;
    fresh.write_all(HOOK.as_bytes())?;
    fresh
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    fresh.persist(hook)?;
    Ok(())
}

/// Read from the files: the usual clone has none, and needs no Git command to say so.
fn has_stash(clone: &Path) -> Result<bool> {
    let packed = |refs: Vec<u8>| {
        refs.split(|b| *b == b'\n')
            .any(|line| line.ends_with(b" refs/stash"))
    };
    Ok(read_file(&clone.join(STASH))?.is_some()
        || read_file(&clone.join("packed-refs"))?.is_some_and(packed))
}

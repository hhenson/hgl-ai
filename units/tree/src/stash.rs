//! No stash that another task can take. Git keeps one `refs/stash` for all the worktrees
//! of a clone, so a hook in the shared clone refuses every entry (hgl-ai#3136). An
//! autostash can hold an edit that is no longer in the checkout, so each refused entry
//! first gets a ref of its own.
use super::*;
use crate::place::real_dir;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;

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
    # A removal has only zeros.
    case $new in *[!0]*) ;; *) continue ;; esac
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
        let hooks = clone.join("hooks");
        real_dir(&hooks)?;
        mkdir(&hooks)?;
        let hook = hooks.join(HOOK_NAME);
        install(&hooks, &hook)?;
        self.use_hooks(clone, src, &hooks, &hook)?;
        if has_stash(clone)? {
            self.set_stash_aside(clone)?;
        }
        Ok(())
    }

    /// A `core.hooksPath` of a login or a system, or one that a task's tools wrote to the
    /// shared configuration, would switch the hook off. The clone's own setting goes first.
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

    /// The entries from before the hook, and those of a Git that ran without hooks. The list
    /// goes last, and only if each entry has its ref and no other came.
    fn set_stash_aside(&self, clone: &Path) -> Result<()> {
        let tip = self.rev(clone, STASH)?;
        let mut entries = logged(&clone.join("logs").join(STASH))?;
        entries.push(tip.clone());
        for oid in &entries {
            self.git
                .run(clone, ["update-ref", &format!("{ASIDE}/{oid}"), oid])?;
        }
        self.git
            .run(clone, ["update-ref", "-d", STASH, &tip])
            .map(drop)
    }
}

/// The commits of a reflog, from its file: Git lists one that it cannot read as empty.
fn logged(log: &Path) -> Result<Vec<String>> {
    let text = match std::fs::read(log) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(TreeError::io(log, e)),
    };
    String::from_utf8_lossy(&text)
        .lines()
        .map(|line| {
            line.split(' ')
                .nth(1)
                .filter(|oid| check_head(oid).is_ok())
                .map(str::to_owned)
                .ok_or_else(|| refused("the log of the shared stash cannot be read".into()))
        })
        .collect()
}

fn install(hooks: &Path, hook: &Path) -> Result<()> {
    match hook.symlink_metadata() {
        Ok(meta) => {
            let text = std::fs::read(hook).map_err(|e| TreeError::io(hook, e))?;
            if !meta.is_file() || !text.starts_with(MANAGED.as_bytes()) {
                return Err(refused(format!(
                    "the shared clone has another {HOOK_NAME} hook, which is kept: move it away, \
                     so that tree can put its own there"
                )));
            }
            if text == HOOK.as_bytes() && meta.permissions().mode() & 0o111 == 0o111 {
                return Ok(());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(TreeError::io(hook, e)),
    }
    write_hook(hooks, hook).map_err(|e| TreeError::io(hook, e))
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
    let read = |path: PathBuf| match std::fs::read(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(&path, e)),
    };
    Ok(read(clone.join(STASH))?.is_some()
        || read(clone.join("packed-refs"))?.is_some_and(|refs| {
            refs.split(|b| *b == b'\n')
                .any(|line| line.ends_with(b" refs/stash"))
        }))
}

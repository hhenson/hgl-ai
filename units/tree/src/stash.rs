//! No stash that another task can take. Git keeps one `refs/stash` for all the worktrees
//! of a clone, so a hook in the shared clone refuses an entry (hgl-ai#3136). An autostash
//! holds an edit that is no longer in the checkout: it is set aside under a ref of its own.
use super::*;
use std::os::unix::fs::PermissionsExt as _;

const STASH: &str = "refs/stash";
/// The set-aside entries, each at `<commit>` below. The hook has the same name.
const ASIDE: &str = "refs/hgl-ai/stash";

const HOOK: &str = r#"#!/bin/sh
# Written by hgl-ai tree. All task trees of this clone share refs/stash.
case $1 in prepared | committed) ;; *) exit 0 ;; esac
stored=
while read -r _ new name; do
    [ "$name" = refs/stash ] || continue
    # A removal has only zeros.
    case $new in *[!0]*) ;; *) continue ;; esac
    if [ "$1" = committed ]; then
        stored=$new
        continue
    fi
    case $(git show -s --format=%s "$new") in
    "On "*": autostash") ;;
    *)
        echo "hgl-ai: git stash is refused: all task trees share one stash. Your edits are as they were. Commit them on the task's branch instead." >&2
        exit 1
        ;;
    esac
done
[ -n "$stored" ] || exit 0
# Every entry has a ref of its own before the list goes. It stays if another entry came.
{
    echo "$stored"
    git reflog show --format=%H refs/stash --
} | while read -r oid; do
    git update-ref "refs/hgl-ai/stash/$oid" "$oid" || exit 1
done && git update-ref -d refs/stash "$stored" &&
    echo "hgl-ai: the autostash is not in the stash list. Take it with: git stash apply $stored" >&2
exit 0
"#;

impl Trees {
    /// Put the hook in the shared clone, and set aside what its stash list still holds: the
    /// entries from before the hook, and those of a Git that ran without hooks. Requires
    /// the clone lock.
    pub(crate) fn guard_stash(&self, clone: &Path) -> Result<()> {
        let hooks = clone.join("hooks");
        mkdir(&hooks)?;
        let hook = hooks.join("reference-transaction");
        let current = std::fs::read(&hook).is_ok_and(|text| text == HOOK.as_bytes())
            && std::fs::metadata(&hook).is_ok_and(|m| m.permissions().mode() & 0o111 == 0o111);
        if !current {
            write_hook(&hooks, &hook).map_err(|e| TreeError::io(&hook, e))?;
        }
        if has_stash(clone)
            && let Err(e) = self.set_stash_aside(clone)
        {
            // Nothing is lost: the list goes last. The next `make` tries again.
            tracing::warn!(clone = %clone.display(), "setting the shared stash aside: {e}");
        }
        Ok(())
    }

    fn set_stash_aside(&self, clone: &Path) -> Result<()> {
        let tip = self.rev(clone, STASH)?;
        let logged = self
            .git
            .run(clone, ["reflog", "show", "--format=%H", STASH, "--"])?;
        for oid in std::iter::once(tip.as_str()).chain(logged.lines()) {
            self.git
                .run(clone, ["update-ref", &format!("{ASIDE}/{oid}"), oid])?;
        }
        self.git
            .run(clone, ["update-ref", "-d", STASH, &tip])
            .map(drop)
    }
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

/// Read from the files: `make` runs no Git command for the usual clone, which has none.
fn has_stash(clone: &Path) -> bool {
    clone.join(STASH).symlink_metadata().is_ok()
        || std::fs::read(clone.join("packed-refs")).is_ok_and(|refs| {
            refs.split(|b| *b == b'\n')
                .any(|line| line.ends_with(b" refs/stash"))
        })
}

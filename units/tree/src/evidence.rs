//! Files that a task left beside its checkouts. Git has none of them, so a removal copies
//! them out of a place whose work did not land (hgl-ai#1671).
use super::*;
use crate::place::{Place, real_dir};
use serde_json::{Value, json};
use std::io::{Read as _, Write as _};

/// The most that is copied of one file, and of one place.
const FILE_BYTES: u64 = 10 << 20;
const PLACE_BYTES: u64 = 50 << 20;
/// The most that their names take in the removal's record, which must stay readable.
const NAMES_BYTES: usize = 4 << 20;

/// The farm's own files directly in a tree.
const TREE_RECORDS: [&str; 8] = [
    TASK_FILE,
    REMOVING_FILE,
    clean::CLEANING_FILE,
    "user.json",
    "pushed-head.json",
    "turn.lock",
    "work.json",
    "work.lock",
];
/// Those beside the trees. `opening.json` is one only where tree wrote it.
/// The last is of a removal that stopped.
const PLACE_RECORDS: [&str; 3] = ["life.json", crate::reopen::OPENING, ".removal.json"];

impl Trees {
    /// The files directly in the place and in its `trees` that a removal copies. None where
    /// all of `work` landed: the commit that the task's tree stands at, and its local branch.
    /// An error where the removal's record cannot name them all. Writes nothing.
    pub(crate) fn loose_files(
        &self,
        p: &Place,
        trees: &[PathBuf],
        clone: &Path,
        work: &[String],
    ) -> Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let places = std::iter::once((&p.root, &PLACE_RECORDS[..]));
        for (dir, records) in places.chain(trees.iter().map(|dir| (dir, &TREE_RECORDS[..]))) {
            for entry in std::fs::read_dir(dir).map_err(|e| TreeError::io(dir, e))? {
                let entry = entry.map_err(|e| TreeError::io(dir, e))?;
                let path = entry.path();
                let kind = entry.file_type().map_err(|e| TreeError::io(&path, e))?;
                let name = entry.file_name();
                let theirs = *dir == p.root && name == crate::reopen::OPENING && !p.owns_opening();
                let own = !theirs && records.iter().any(|own| name == *own);
                if !kind.is_dir() && !(own && kind.is_file()) {
                    found.push(path);
                }
            }
        }
        // The forge is asked only where something is at stake. Without its answer, keep.
        if found.is_empty() || self.landed(clone, &p.repo, work).unwrap_or(false) {
            return Ok(Vec::new());
        }
        let names: usize = found.iter().map(|path| name_bytes(p, path)).sum();
        if names > NAMES_BYTES {
            return Err(TreeError::Invalid(format!(
                "{} files beside the checkouts are too many to list",
                found.len()
            )));
        }
        found.sort();
        Ok(found)
    }

    /// Copy the files `found`, from [`Trees::loose_files`], to the salvage directory. The
    /// result names the copies, and the files that were `left` and go with the place.
    pub(crate) fn keep_evidence(&self, p: &Place, found: Vec<PathBuf>) -> Result<Value> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let to = tempfile::Builder::new()
            .prefix(&format!(
                "files-{}-",
                p.root.file_name().unwrap().to_string_lossy()
            ))
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))?;
        let (mut files, mut left) = (Vec::new(), Vec::new());
        let mut room = PLACE_BYTES;
        for from in found {
            let name = from.strip_prefix(&p.root).expect("a file of the place");
            let copied = copy(&from, &to.path().join(name), room.min(FILE_BYTES))?;
            let shown = name.to_string_lossy().into_owned();
            match copied {
                Some(bytes) => {
                    room -= bytes;
                    files.push(shown);
                }
                None => left.push(shown),
            }
        }
        // With no copy the directory goes again, and `dir` is null.
        let dir = (!files.is_empty()).then(|| to.keep());
        Ok(json!({"dir":dir,"files":files,"left":left}))
    }

    /// Whether `main` on the forge has all of `work` as merged work. A commit of main's own
    /// line is where a tree without a commit stands, and no landing.
    fn landed(&self, clone: &Path, repo: &str, work: &[String]) -> Result<bool> {
        if work.is_empty() {
            return Ok(false);
        }
        let (main, _) = self.pushed_heads(clone, repo, "main")?;
        for commit in work {
            if !self.is_pushed(clone, commit, std::slice::from_ref(&main))? {
                return Ok(false);
            }
        }
        let line = self
            .git
            .run(clone, ["rev-list", "--first-parent", &main, "--"])?;
        Ok(!line.lines().any(|own| work.iter().any(|w| w == own)))
    }
}

/// What the name of `path` takes in a record: a control character takes six bytes.
fn name_bytes(p: &Place, path: &Path) -> usize {
    let name = path.strip_prefix(&p.root).unwrap_or(path);
    json!(name.to_string_lossy()).to_string().len() + 1
}

/// Copy a regular file of at most `limit` bytes. `None` when it is another kind of file,
/// is larger or cannot be read. A copy that cannot be written is an error.
fn copy(from: &Path, to: &Path, limit: u64) -> Result<Option<u64>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(from);
    let Ok(source) = opened else {
        return Ok(None);
    };
    if !source
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= limit)
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    // One byte more shows a file that grew.
    if source.take(limit + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > limit {
        return Ok(None);
    }
    mkdir(to.parent().expect("a file in the salvage"))?;
    std::fs::File::create_new(to)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })
        .map_err(|e| TreeError::io(to, e))?;
    Ok(Some(bytes.len() as u64))
}

#[cfg(test)]
mod tests {
    use crate::scripted::fixture;

    #[test]
    fn main_itself_needs_no_other_heads_or_history() {
        let f = fixture();
        let main = "a".repeat(40);
        let other = "b".repeat(40);
        let listed =
            format!("{other}\trefs/heads/other/refs/heads/main\n{main}\trefs/heads/main\n");
        f.script.expect(&[
            (" refs/heads/main", 0, &listed),
            (&format!(" {main}"), 0, ""),
        ]);
        assert!(!f.trees.landed(&f.dir.join("src"), "demo", &[main]).unwrap());
        f.script.done();
    }
}

//! Files that a task left beside its checkouts. Git has none of them, so a removal copies
//! them out of a place whose work did not land (hgl-ai#1671).
use super::*;
use crate::place::{Place, real_dir};
use serde_json::{Value, json};
use std::io::{Read as _, Write as _};

/// The most that is copied of one file, and of one place.
const FILE_BYTES: u64 = 10 << 20;
const PLACE_BYTES: u64 = 50 << 20;

/// The farm's own files in a tree and beside the trees.
const RECORDS: [&str; 10] = [
    TASK_FILE,
    REMOVING_FILE,
    clean::CLEANING_FILE,
    "task.json.tmp",
    "user.json",
    "pushed-head.json",
    "turn.lock",
    "work.json",
    "work.lock",
    "life.json",
];

impl Trees {
    /// Copy the files directly in the place and in its `trees` to the salvage directory.
    /// The result names the copies, and the files that were `left` and go with the place.
    /// `None` where there is no such file, or where the work at `head` landed.
    pub(crate) fn keep_evidence(
        &self,
        p: &Place,
        trees: &[PathBuf],
        clone: &Path,
        head: Option<&str>,
    ) -> Result<Option<Value>> {
        let mut found = Vec::new();
        for dir in std::iter::once(&p.root).chain(trees) {
            for entry in read_dir(dir)? {
                let name = entry.file_name();
                let shown = name.to_string_lossy();
                // `.tmp*` and `.removal.json` are of a write or a removal that stopped.
                let own = RECORDS.contains(&shown.as_ref())
                    || shown.starts_with(".tmp")
                    || shown == ".removal.json";
                let kind = entry
                    .file_type()
                    .map_err(|e| TreeError::io(&entry.path(), e))?;
                if !own && !kind.is_dir() {
                    found.push(entry.path());
                }
            }
        }
        // The forge is asked only where something is at stake. Without its answer, keep.
        if found.is_empty()
            || head.is_some_and(|head| self.landed(clone, &p.repo, head).unwrap_or(false))
        {
            return Ok(None);
        }
        found.sort();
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
        Ok(Some(json!({"dir":dir,"files":files,"left":left})))
    }

    /// Whether `main` on the forge has `head` as merged work. A commit of main's own line
    /// is where a tree without a commit stands, and no landing.
    fn landed(&self, clone: &Path, repo: &str, head: &str) -> Result<bool> {
        let (main, _) = self.pushed_heads(clone, repo, "main")?;
        if !self.is_pushed(clone, head, std::slice::from_ref(&main))? {
            return Ok(false);
        }
        let line = self
            .git
            .run(clone, ["rev-list", "--first-parent", &main, "--"])?;
        Ok(!line.lines().any(|commit| commit == head))
    }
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

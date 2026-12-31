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

/// Copies belong to the removal only once its rename succeeds.
#[derive(Default)]
pub(crate) struct Copies(Option<tempfile::TempDir>);

impl Copies {
    pub(crate) fn commit(mut self) {
        if let Some(dir) = self.0.take() {
            let _ = dir.keep();
        }
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let path = dir.path().to_owned();
            if let Err(error) = dir.close() {
                tracing::warn!(path = %path.display(), %error, "could not remove uncommitted copies");
            }
        }
    }
}

/// The receipt uses display names. Only the private journal has the original bytes.
/// An earlier receipt with copies but no sizes cannot authorize deletion.
pub(crate) fn intact(p: &Place, journal: &Value) -> bool {
    let kept = &journal["result"]["kept"];
    let manifest = &journal["copies"];
    if kept.is_null() {
        return manifest.is_null();
    }
    let Some(names) = kept["files"].as_array() else {
        return false;
    };
    if names.is_empty() {
        return kept["dir"].is_null()
            && (manifest.is_null() || manifest.as_array().is_some_and(Vec::is_empty));
    }
    let (Some(dir), Some(entries)) = (kept["dir"].as_str(), manifest.as_array()) else {
        return false;
    };
    let dir = Path::new(dir);
    if dir.parent() != Some(p.salvage.as_path())
        || !real_dir(&p.salvage).unwrap_or(false)
        || !real_dir(dir).unwrap_or(false)
        || entries.len() != names.len()
    {
        return false;
    }
    entries.iter().zip(names).all(|(entry, shown)| {
        let Some(raw) = entry[0].as_str().and_then(|s| hex::decode(s).ok()) else {
            return false;
        };
        let name = Path::new(OsStr::from_bytes(&raw));
        if shown.as_str() != Some(name.to_string_lossy().as_ref())
            || !name
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return false;
        }
        let file = dir.join(name);
        file.parent().is_some_and(|parent| {
            (parent == dir || parent.parent() == Some(dir) && real_dir(parent).unwrap_or(false))
                && file
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && entry[1].as_u64() == Some(m.len()))
        })
    })
}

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
    pub(crate) fn keep_evidence(
        &self,
        p: &Place,
        found: Vec<PathBuf>,
        copies: &mut Copies,
    ) -> Result<(Value, Value)> {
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
        let to = copies.0.insert(to);
        let mut manifest = Vec::new();
        let (mut files, mut left) = (Vec::new(), Vec::new());
        let mut room = PLACE_BYTES;
        for from in found {
            let name = from.strip_prefix(&p.root).expect("a file of the place");
            let copied = copy(&from, &to.path().join(name), room.min(FILE_BYTES))?;
            let shown = name.to_string_lossy().into_owned();
            match copied {
                Some(bytes) => {
                    room -= bytes;
                    manifest.push(json!([hex::encode(name.as_os_str().as_bytes()), bytes]));
                    files.push(shown);
                }
                None => left.push(shown),
            }
        }
        // With no copy the directory goes again, and `dir` is null.
        if files.is_empty() {
            *copies = Copies::default();
        }
        let dir = copies.0.as_ref().map(|d| d.path());
        Ok((
            json!({"dir":dir,"files":files,"left":left}),
            Value::Array(manifest),
        ))
    }

    /// Whether `main` on the forge has all of `work` as merged work. A commit of main's own
    /// line is where a tree without a commit stands, and no landing.
    fn landed(&self, clone: &Path, repo: &str, work: &[String]) -> Result<bool> {
        if work.is_empty() {
            return Ok(false);
        }
        let url = self.remote.clone_url_for(repo);
        let listed = self.git.run(
            clone,
            ["ls-remote", "--heads", "--", &url, "refs/heads/main"],
        )?;
        // A pattern can also match the tail of a longer ref.
        let main = listed
            .lines()
            .find_map(|line| line.strip_suffix("\trefs/heads/main"))
            .ok_or_else(|| TreeError::BranchBlocked("main is missing on the forge".into()))?;
        check_head(main)?;
        self.fetch_commits(clone, &url, &[main.to_owned()])?;
        let mut tip = main.to_owned();
        let mut pending = work.to_vec();
        pending.sort_unstable();
        pending.dedup();
        if pending.contains(&tip) {
            return Ok(false);
        }
        let limit = format!("--max-count={}", crate::restore::TIPS_PER_COMMAND);
        loop {
            // Once a candidate leaves the ancestry of the first-parent line, it came
            // through a merge. At main itself it must be reachable to begin with.
            let mut remaining = Vec::new();
            for id in pending {
                let out = self.git.output(
                    clone,
                    [
                        "--no-replace-objects",
                        "merge-base",
                        "--is-ancestor",
                        &id,
                        &tip,
                    ],
                )?;
                match out.code {
                    Some(0) => remaining.push(id),
                    Some(1) if tip != main && out.stderr.is_empty() => {}
                    _ => return Ok(false),
                }
            }
            pending = remaining;
            if pending.is_empty() {
                return Ok(true);
            }
            let line = self.git.run(
                clone,
                [
                    "--no-replace-objects",
                    "rev-list",
                    "--first-parent",
                    "--skip=1",
                    &limit,
                    &tip,
                    "--",
                ],
            )?;
            // Check every commit before excluding candidates at the next boundary.
            let mut last = None;
            for parent in line.lines() {
                check_head(parent)?;
                if pending.iter().any(|id| id == parent) {
                    return Ok(false);
                }
                last = Some(parent);
            }
            let Some(parent) = last else { return Ok(false) };
            tip = parent.to_owned();
        }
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

    #[test]
    fn a_merged_tip_stops_at_the_first_parent_that_excludes_it() {
        let f = fixture();
        let main = "a".repeat(40);
        let parent = "b".repeat(40);
        let task = "c".repeat(40);
        f.script.expect(&[
            (" refs/heads/main", 0, &format!("{main}\trefs/heads/main\n")),
            (&format!(" {main}"), 0, ""),
            (&format!("--is-ancestor {task} {main}"), 0, ""),
            ("--first-parent --skip=1", 0, &format!("{parent}\n")),
            (&format!("--is-ancestor {task} {parent}"), 1, ""),
        ]);
        assert!(f.trees.landed(&f.dir.join("src"), "demo", &[task]).unwrap());
        f.script.done();
    }

    #[test]
    fn a_distant_first_parent_takes_two_batches() {
        let f = fixture();
        let main = "a".repeat(40);
        let task = "b".repeat(40);
        let count = crate::restore::TIPS_PER_COMMAND;
        use std::fmt::Write as _;
        let mut batch = String::new();
        for n in 1..=count {
            writeln!(batch, "{n:040x}").unwrap();
        }
        let last = format!("{count:040x}");
        let limit = format!("--max-count={count}");
        f.script.expect(&[
            (" refs/heads/main", 0, &format!("{main}\trefs/heads/main\n")),
            (&format!(" {main}"), 0, ""),
            (&format!("--is-ancestor {task} {main}"), 0, ""),
            (&format!("{limit} {main}"), 0, &batch),
            (&format!("--is-ancestor {task} {last}"), 0, ""),
            (&format!("{limit} {last}"), 0, &format!("{task}\n")),
        ]);
        assert!(!f.trees.landed(&f.dir.join("src"), "demo", &[task]).unwrap());
        f.script.done();
    }
}

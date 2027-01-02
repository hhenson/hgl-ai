//! Private to the supervisor. A shard lock spans lookup through publication.
//! The short index lock serializes evictions with publication across handovers.
use super::*;
use crate::lock::FileLock;
use std::time::SystemTime;

fn shard(key: &str) -> &str {
    &key[..2]
}

pub(super) fn digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(hex::encode(hash.finalize()))
}

#[test]
fn publication_and_live_reduction_sweep_only_abandoned_copies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for shard in ["aa", "bb", "cc"] {
        let path = root.join(format!("pending-{shard}"));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("payload"), b"tar").unwrap();
    }
    let held = FileLock::try_lock(&root.join("cc")).unwrap().unwrap();
    trim(root, Some(&"bb".repeat(32)), 0).unwrap();
    assert!(!root.join("pending-aa").exists());
    assert!(root.join("pending-bb/payload").exists());
    assert!(root.join("pending-cc/payload").exists());
    reduce(root, 0).unwrap();
    assert!(!root.join("pending-bb").exists());
    assert!(root.join("pending-cc/payload").exists());
    drop(held);
    reduce(root, 0).unwrap();
    assert!(!root.join("pending-cc").exists());
}

pub(crate) fn reduce(root: &Path, limit: u64) -> Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    ensure!(root.symlink_metadata()?.is_dir(), "invalid resource store");
    let _index = FileLock::lock(&root.join("index"))?;
    trim(root, None, limit)
}

// A publisher already owns its shard. A live reduction owns no shard.
fn trim(root: &Path, key: Option<&str>, limit: u64) -> Result<()> {
    let mut entries = Vec::new();
    let mut total = 0u128;
    for item in fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name();
        // The caller may still be publishing its own pending copy.
        if let Some(other) = name.to_str().and_then(|s| s.strip_prefix("pending-"))
            && other.len() == 2
            && other.bytes().all(|b| b.is_ascii_hexdigit())
            && Some(other) != key.map(shard)
            && let Some(_held) = FileLock::try_lock(&root.join(other))?
            && item.path().is_dir()
        {
            fs::remove_dir_all(item.path())?;
        }
        let Some(id) = name
            .to_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        let path = item.path();
        let size = path
            .join("payload")
            .symlink_metadata()
            .map_or(0, |m| m.len());
        total += u128::from(size);
        entries.push((item.metadata()?.modified()?, id.to_owned(), path, size));
    }
    entries.sort();
    for (_, id, path, size) in entries {
        if total <= u128::from(limit) {
            break;
        }
        if Some(id.as_str()) == key {
            continue;
        }
        let _lock = if Some(shard(&id)) == key.map(shard) {
            None
        } else {
            let Some(held) = FileLock::try_lock(&root.join(shard(&id)))? else {
                continue;
            };
            Some(held)
        };
        fs::remove_dir_all(path)?;
        total -= u128::from(size);
    }
    ensure!(total <= u128::from(limit), "resource cache is full");
    Ok(())
}

// Validate the bytes of the independent copy which this build will serve.
// No link from a build artifact can ever change the cache.
fn take(entry: &Path, key: &str, dest: &Path, limit: u64) -> Result<String> {
    let dir = crate::log::open_dir(entry)?;
    let mut meta = String::new();
    crate::log::open_file(&dir, Path::new("digest"))?
        .take(130)
        .read_to_string(&mut meta)?;
    let mut payload = crate::log::open_file(&dir, Path::new("payload"))?;
    let m = payload.metadata()?;
    ensure!(
        m.is_file() && m.len() <= limit && m.len() > 0,
        "invalid cached tar"
    );
    let mut copy = File::create(dest)?;
    io::copy(&mut payload, &mut copy)?;
    let sum = digest(dest)?;
    ensure!(meta == format!("{key} {sum}"), "resource digest mismatch");
    dir.set_modified(SystemTime::now())?;
    Ok(sum)
}

pub(super) fn obtain(
    root: &Path,
    key: &str,
    dest: &Path,
    budget: &crate::exec::ArtifactLimit,
    cancel: &Cancel,
    produce: impl FnOnce(&Path) -> Result<()>,
) -> Result<(bool, String)> {
    fs::create_dir_all(root)?;
    ensure!(root.symlink_metadata()?.is_dir(), "invalid resource store");
    let wait = ResourceWait::unbounded("repository resource", cancel);
    let _held = wait
        .lock(&root.join(shard(key)))
        .map_err(anyhow::Error::msg)?;
    let index = || wait.lock(&root.join("index")).map_err(anyhow::Error::msg);
    let entry = root.join(key);
    let pending = root.join(format!("pending-{}", shard(key)));
    if pending.exists() {
        fs::remove_dir_all(&pending)?;
    }
    if entry.symlink_metadata().is_ok() {
        match take(&entry, key, dest, budget.get()) {
            Ok(sum) => {
                let _index = index()?;
                if let Err(error) = trim(root, Some(key), budget.get()) {
                    tracing::warn!(%key, %error, "could not trim resource cache after reuse");
                }
                return Ok((false, sum));
            }
            Err(error) => {
                tracing::warn!(%key, %error, "discarding unusable resource");
                let _index = index()?;
                if entry.symlink_metadata()?.is_dir() {
                    fs::remove_dir_all(&entry)?;
                } else {
                    fs::remove_file(&entry)?;
                }
            }
        }
    }
    produce(dest)?;
    wait.check().map_err(anyhow::Error::msg)?;
    let size = dest.metadata()?.len();
    ensure!(size > 0, "empty resource");
    let sum = digest(dest)?;
    // The build owns a complete artifact now. Retention is optional, and
    // busy entries may leave too little room for another copy.
    let save = || -> Result<()> {
        ensure!(size <= budget.get(), "resource exceeds cache budget");
        fs::create_dir(&pending)?;
        let payload = pending.join("payload");
        fs::copy(dest, &payload)?;
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o400))?;
        fs::write(pending.join("digest"), format!("{key} {sum}"))?;
        let _index = index()?;
        trim(
            root,
            Some(key),
            budget
                .get()
                .checked_sub(size)
                .context("resource exceeds cache budget")?,
        )?;
        fs::rename(&pending, &entry)?;
        Ok(())
    };
    if let Err(error) = save() {
        if let Err(cleanup) = fs::remove_dir_all(&pending)
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%key, %cleanup, "could not clear pending resource");
        }
        wait.check().map_err(anyhow::Error::msg)?;
        tracing::warn!(%key, %error, "resource made for this build but not cached");
    }
    Ok((true, sum))
}

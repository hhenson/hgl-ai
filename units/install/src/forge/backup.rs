//! Offline portion of v2 forge/backup.rs. The operator supplies a frozen
//! capture. Publish a manifest only after both halves have been verified.
use super::store::Inventory;
use crate::{
    client::digest,
    files,
    managed::Managed,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Check;
use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MANIFEST: &str = "manifest.json";
const LIMIT: u64 = 64 << 20;
pub const MAX_AGE_SECS: i64 = 2 * 60 * 60;
type Sums = BTreeMap<PathBuf, String>;

fn source(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() },
        "unsafe snapshot file"
    );
    Ok(file)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut source(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

// Keep the original dump time across copy and restore. Recopying an old
// snapshot must not turn it into evidence of a recent backup.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LatestDump {
    unix_secs: i64,
    files: Sums,
}

fn capture(root: &Path) -> Result<(LatestDump, Inventory)> {
    let store = root.join("store");
    crate::managed::check_snapshot(&files::directory(&store, false)?)?;
    let inventory = Inventory::read(&store)?;
    let held = root.join(crate::plan::BUCKETS).try_exists()?;
    let record = if held {
        let mut text = String::new();
        let file = source(&root.join(crate::plan::BUCKETS))?;
        io::Read::read_to_string(&mut io::Read::take(file, LIMIT), &mut text)?;
        Some(text)
    } else {
        None
    };
    inventory.verify_hub(&store, record.as_deref())?;
    let database = root.join("forge.db").try_exists()?;
    let mut names = vec![if database { "forge.db" } else { "forge.zip" }];
    if database && root.join("app.ini").try_exists()? {
        names.push("app.ini");
    }
    if held {
        names.push(crate::plan::BUCKETS);
    }
    // A SQLite .backup is self-contained. Never silently omit a journal
    // or choose between competing dumps in a staging directory.
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        ensure!(
            name == "store" || name == MANIFEST || names.iter().any(|n| name == *n),
            "unexpected snapshot entry"
        );
    }
    let mut files = Sums::new();
    let unix_secs = source(&root.join(names[0]))?.metadata()?.mtime();
    for name in names {
        let path = root.join(name);
        let m = source(&path)?.metadata()?;
        ensure!(
            m.len() > 0 && m.mode() & 0o7777 == 0o600,
            "need private Forgejo inputs"
        );
        files.insert(name.into(), sha256_file(&path)?);
    }
    for name in inventory.0.keys() {
        let name = Path::new("store").join(name);
        files.insert(name.clone(), sha256_file(&root.join(name))?);
    }
    Ok((LatestDump { unix_secs, files }, inventory))
}

fn verify_database(system: &impl System, root: &Path, files: &Sums) -> Result<()> {
    if !files.contains_key(Path::new("forge.db")) {
        return Ok(());
    }
    // v2 restore_from_dump checks SQLite integrity before restoring. Keep
    // the frozen input read-only and never use paths from the copied ini.
    // The check takes minutes on a large database. As in v2, it has no limit.
    let cmd = Cmd::new("sqlite3")
        .cwd(root)
        .args([
            "-batch",
            "-init",
            "/dev/null",
            "-readonly",
            "file:forge.db?immutable=1",
        ])
        .arg(
            "PRAGMA trusted_schema=OFF; PRAGMA integrity_check;
              SELECT lower_name, owner_name, is_archived FROM repository LIMIT 0;",
        )
        .bounded_output(4096)
        .time_limit(None);
    let result = system.run(&cmd).context("cannot check SQLite dump")?;
    ensure!(
        result.ok() && result.stdout.trim() == "ok",
        "invalid Forgejo SQLite dump"
    );
    Ok(())
}

struct Verified {
    bytes: Vec<u8>,
    unix_secs: Option<i64>,
}

// Never derive a path from the manifest. Compare against an independent
// inventory, including unexpected files and every JetStream block.
fn verify(from: &File, sums: &Sums, pin: &str) -> Result<Verified> {
    let bytes = files::read_at(from, MANIFEST, LIMIT)?;
    ensure!(digest(&bytes) == pin, "backup manifest digest mismatch");
    let unix_secs = if bytes == serde_json::to_vec(sums)? {
        // #2721 wrote only the file map. It can still be restored, but
        // supplies no trustworthy timestamp for the freshness check.
        None
    } else {
        let latest: LatestDump = serde_json::from_slice(&bytes)?;
        ensure!(
            latest.files == *sums,
            "backup contents differ from manifest"
        );
        Some(latest.unix_secs)
    };
    Ok(Verified { bytes, unix_secs })
}

fn check_manifest_age(unix_secs: i64, now: i64, limit: i64) -> Result<()> {
    ensure!(limit > 0, "invalid age limit");
    ensure!(
        unix_secs <= now.saturating_add(300),
        "future dump timestamp"
    );
    ensure!(
        now.saturating_sub(unix_secs) <= limit,
        "backup exceeds age limit"
    );
    Ok(())
}

pub fn doctor_check(root: &Path, pin: &str, now: i64, limit: i64) -> Check {
    let check = || -> Result<()> {
        let from = files::DirectoryLock::acquire(files::directory(root, false)?)?;
        let (dump, _) = capture(root)?;
        let verified = verify(&from, &dump.files, pin)?;
        verify_database(&RealSystem, root, &dump.files)?;
        check_manifest_age(
            verified.unix_secs.context("backup has no timestamp")?,
            now,
            limit,
        )
    };
    match check() {
        Ok(()) => Check::ok(
            "forge backup",
            "dump and hub store match the pin and age limit",
        ),
        Err(e) => Check::fail(
            "forge backup",
            e.to_string(),
            "verify the mounted snapshot and pin or take a new backup",
        ),
    }
}

// Capture and recovery share the same no-overwrite copy. Create components
// relative to the locked destination and sync each new directory entry.
fn copy(from: &Path, to: &File, name: &Path) -> Result<()> {
    let mut parent = to.try_clone()?;
    for part in name.parent().context("no parent")? {
        let part = part.to_str().context("invalid snapshot name")?;
        let child = files::child_dir(&parent, part, true)?;
        parent.sync_all()?;
        parent = child;
    }
    let mut out = File::from(openat(
        &parent,
        name.file_name().context("missing file name")?,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    io::copy(&mut source(&from.join(name))?, &mut out)?;
    out.sync_all()?;
    parent.sync_all()?;
    Ok(())
}

pub fn transfer(src: &Path, dst: &Path, expected: Option<&str>) -> Result<()> {
    let from = files::DirectoryLock::acquire(files::directory(src, false)?)?;
    let to = files::DirectoryLock::acquire(files::directory(dst, false)?)?;
    let src = src.canonicalize()?;
    let dst = dst.canonicalize()?;
    ensure!(
        !src.starts_with(&dst) && !dst.starts_with(&src) && fs::read_dir(&dst)?.next().is_none(),
        "need a separate empty private destination"
    );
    let (dump, inventory) = capture(&src)?;
    let bytes = if let Some(pin) = expected {
        verify(&from, &dump.files, pin)?.bytes
    } else {
        ensure!(
            matches!(src.join(MANIFEST).symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "use restore for an existing backup"
        );
        serde_json::to_vec(&dump)?
    };
    ensure!(bytes.len() as u64 <= LIMIT, "oversized backup manifest");
    verify_database(&RealSystem, &src, &dump.files)?;
    for name in dump.files.keys() {
        copy(&src, &to, name)?;
    }
    for (stage, dir) in [("copy", &dst), ("source", &src)] {
        let (after, seen) = capture(dir)?;
        inventory.verify_capture(stage, &seen)?;
        ensure!(dump.files == after.files, "snapshot changed during copy");
    }
    if let Some(pin) = expected {
        verify(&from, &dump.files, pin)?;
    }
    let managed = Managed::new(&dst, to.metadata()?.uid());
    managed.write(&dst.join(MANIFEST), std::str::from_utf8(&bytes)?, None)?;
    report!("verified manifest {}", digest(&bytes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_database_check_has_no_time_limit() {
        struct Unlimited;
        impl System for Unlimited {
            fn run(&self, cmd: &Cmd) -> io::Result<crate::sys::Output> {
                assert_eq!(*cmd, cmd.clone().time_limit(None));
                Ok(crate::sys::Output::success("ok\n"))
            }
        }
        let files = Sums::from([("forge.db".into(), String::new())]);
        verify_database(&Unlimited, Path::new("/"), &files).unwrap();
    }

    #[test]
    fn doctor_checks_dump_age_and_future_skew() {
        let stamp = 10_000;
        assert!(check_manifest_age(stamp, stamp + 7200, MAX_AGE_SECS).is_ok());
        assert!(check_manifest_age(stamp, stamp + 7201, MAX_AGE_SECS).is_err());
        assert!(check_manifest_age(stamp, stamp - 300, MAX_AGE_SECS).is_ok());
        assert!(check_manifest_age(stamp, stamp - 301, MAX_AGE_SECS).is_err());
        assert!(check_manifest_age(i64::MIN, stamp, MAX_AGE_SECS).is_err());
        assert!(check_manifest_age(stamp, stamp, 0).is_err());
    }
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use crate::forge::store;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    #[test]
    fn backup_copies_forge_dump_and_hub_store_off_host_and_verifies_restore() -> Result<()> {
        let root = hgl_ai_kit::testing::hub_process::OwnedDir::new("cold")?;
        let dir = |name: &str| -> Result<_> {
            let p = root.path().join(name);
            files::directory(&p, true)?;
            Ok(p)
        };
        let src = dir("source")?;
        let off = dir("mounted")?;
        let restored = dir("restored")?;
        let store = dir("source/store")?;
        let streams = store.join("jetstream/HUB/streams");
        for name in store::required_streams(None)? {
            let d = streams.join(name);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&d)?;
            for meta in ["meta.inf", "meta.sum"] {
                fs::write(d.join(meta), "header")?;
                fs::set_permissions(d.join(meta), fs::Permissions::from_mode(0o600))?;
            }
        }
        let dump = src.join("forge.zip");
        fs::write(&dump, "dump")?;
        fs::set_permissions(&dump, fs::Permissions::from_mode(0o600))?;
        assert!(transfer(&src, &off, None).is_err());
        let records = streams.join("KV_doc_state/msgs");
        files::directory(&records, true)?;
        fs::write(records.join("1.blk"), "records")?;
        fs::set_permissions(records.join("1.blk"), fs::Permissions::from_mode(0o600))?;
        // An interrupted or concurrent writer cannot bless a partial image.
        let lock = files::DirectoryLock::acquire(File::open(&src)?)?;
        assert!(transfer(&src, &off, None).is_err());
        drop(lock);
        let partial = dir("partial")?;
        fs::write(partial.join("forge.zip"), "unfinished")?;
        assert!(transfer(&src, &partial, None).is_err());
        assert!(!partial.join(MANIFEST).exists());
        let link = records.join("other.blk");
        std::os::unix::fs::symlink(&dump, &link)?;
        assert!(transfer(&src, &off, None).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(&dump, &link)?;
        assert!(transfer(&src, &off, None).is_err());
        fs::remove_file(link)?;
        assert!(off.read_dir()?.next().is_none());
        transfer(&src, &off, None)?;
        let sha = sha256_file(&off.join("manifest.json"))?;
        let stamp = dump.metadata()?.mtime();
        let check = |age| doctor_check(&off, &sha, stamp + age, MAX_AGE_SECS);
        assert_eq!(check(7199).level, hgl_ai_kit::Level::Ok);
        assert_eq!(check(7201).level, hgl_ai_kit::Level::Fail);
        assert_eq!(check(-301).level, hgl_ai_kit::Level::Fail);
        transfer(&off, &restored, Some(&sha))?;
        crate::managed::Managed::new(&restored, restored.metadata()?.uid())
            .check_store(&restored)?;
        assert_eq!(fs::read(restored.join("forge.zip"))?, b"dump");
        let legacy = dir("legacy")?;
        let old_manifest = serde_json::to_vec(&capture(&restored)?.0.files)?;
        fs::write(restored.join(MANIFEST), &old_manifest)?;
        let old_pin = digest(&old_manifest);
        transfer(&restored, &legacy, Some(&old_pin))?;
        assert_eq!(fs::read(legacy.join("forge.zip"))?, b"dump");
        assert_eq!(
            doctor_check(&legacy, &old_pin, stamp, MAX_AGE_SECS).level,
            hgl_ai_kit::Level::Fail
        );

        // A hub from before a new identity: it is asked only for its own
        // buckets, before and after a restore, and for every one of those.
        let older = dir("older")?;
        transfer(&restored, &older, Some(&old_pin))?;
        fs::remove_file(older.join(MANIFEST))?;
        fs::remove_dir_all(older.join("store/jetstream/HUB/streams/KV_doc_receiver"))?;
        let whole = |to: &Path, pin| transfer(&older, to, pin).map_err(|e| e.to_string());
        let (kept, back) = (dir("kept")?, dir("back")?);
        assert!(whole(&kept, None).unwrap_err().contains("incomplete"));
        let record = older.join(crate::plan::BUCKETS);
        for bad in ["", "admin\n", "admin\n../x", "admin\nstate\nreceiver"] {
            fs::write(&record, bad)?;
            fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;
            assert!(whole(&kept, None).is_err(), "{bad:?}");
        }
        fs::write(&record, "admin\nstate\nusage")?;
        whole(&kept, None).unwrap();
        let pin = sha256_file(&kept.join(MANIFEST))?;
        transfer(&kept, &back, Some(&pin))?;
        assert_eq!(fs::read(back.join("buckets"))?, b"admin\nstate\nusage");

        fs::write(off.join("forge.zip"), "lost")?;
        let bad = dir("bad")?;
        assert!(transfer(&off, &bad, Some(&sha)).is_err());
        assert!(fs::read_dir(&bad)?.next().is_none());
        Ok(())
    }
}

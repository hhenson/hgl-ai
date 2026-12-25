//! Offline portion of v2 forge/backup.rs. The operator supplies a frozen
//! capture. Publish a manifest only after every part has been verified. A
//! restore stages and checks the whole backup before it moves anything.
use super::store::Inventory;
use crate::{
    client::digest,
    files,
    managed::Managed,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Check, clock::parse_stamp};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MANIFEST: &str = "manifest.json";
const LIMIT: u64 = 64 << 20;
/// Bare mirrors, as the forge keeps them: `repos/OWNER/NAME.git`.
const REPOS: &str = "repos";
/// A restore in progress, and what a restore took the place of.
const STAGE: &str = ".restore-";
const REPLACED: &str = ".replaced-";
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
    /// Those of `repos/`: Git refuses a repository without its empty `refs/`.
    /// Absent in a manifest of a backup that has no repositories.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    directories: BTreeSet<PathBuf>,
    /// The files of `repos/` that their owner may run, such as hooks.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    executables: BTreeSet<PathBuf>,
}

impl LatestDump {
    /// The same but for the time, which a copy has of its own.
    fn same_contents(&self, other: &Self) -> bool {
        self.files == other.files
            && self.directories == other.directories
            && self.executables == other.executables
    }

    fn repositories(&self) -> impl Iterator<Item = &PathBuf> {
        self.directories.iter().filter(|d| d.iter().count() == 3)
    }

    fn add_repositories(&mut self, root: &Path, dir: &Path, device: u64) -> Result<()> {
        // Git would find what is missing elsewhere, or not call it missing.
        const BORROWS: [&str; 4] = [
            "commondir",
            "shallow",
            "objects/info/alternates",
            "objects/info/http-alternates",
        ];
        let uid = unsafe { libc::geteuid() };
        let depth = dir.iter().count();
        let m = root.join(dir).symlink_metadata()?;
        ensure!(
            depth < 64
                && m.is_dir()
                && m.uid() == uid
                && m.dev() == device
                && m.mode() & 0o777 == 0o700,
            "unsafe repository entry {}",
            dir.display()
        );
        self.directories.insert(dir.into());
        for entry in fs::read_dir(root.join(dir))? {
            let name = dir.join(entry?.file_name());
            let m = root.join(&name).symlink_metadata()?;
            if m.is_dir() {
                ensure!(
                    depth != 2 || name.extension().is_some_and(|e| e == "git"),
                    "expected a bare mirror OWNER/NAME.git: {}",
                    name.display()
                );
                self.add_repositories(root, &name, device)?;
                continue;
            }
            ensure!(
                depth > 2
                    && m.is_file()
                    && m.nlink() == 1
                    && m.uid() == uid
                    && m.dev() == device
                    && m.mode() & 0o7077 == 0,
                "unsafe repository entry {}",
                name.display()
            );
            let inner: PathBuf = name.iter().skip(3).collect();
            ensure!(
                !BORROWS.map(Path::new).contains(&inner.as_path())
                    && inner.extension().is_none_or(|e| e != "promisor"),
                "the mirror is not complete in itself: {}",
                name.display()
            );
            let sum = sha256_file(&root.join(&name))?;
            if m.mode() & 0o100 != 0 {
                self.executables.insert(name.clone());
            }
            self.files.insert(name, sum);
        }
        Ok(())
    }
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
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
            name == "store"
                || name == REPOS
                || name == MANIFEST
                || names.iter().any(|n| name == *n),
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
    let mut dump = LatestDump {
        unix_secs,
        files,
        directories: BTreeSet::new(),
        executables: BTreeSet::new(),
    };
    if present(&root.join(REPOS))? {
        dump.add_repositories(root, Path::new(REPOS), root.metadata()?.dev())?;
        ensure!(
            dump.repositories().next().is_some(),
            "repos/ holds no repository"
        );
    }
    Ok((dump, inventory))
}

// Keep the frozen input read-only and never use paths from the copied ini.
// The check takes minutes on a large database. As in v2, it has no limit.
fn sqlite(root: &Path, query: &str) -> Cmd {
    Cmd::new("sqlite3")
        .cwd(root)
        .args([
            "-batch",
            "-init",
            "/dev/null",
            "-readonly",
            "file:forge.db?immutable=1",
        ])
        .arg(query)
        .time_limit(None)
}

fn verify_database(system: &impl System, root: &Path, files: &Sums) -> Result<()> {
    if !files.contains_key(Path::new("forge.db")) {
        return Ok(());
    }
    // v2 restore_from_dump checks SQLite integrity before restoring.
    let cmd = sqlite(
        root,
        "PRAGMA trusted_schema=OFF; PRAGMA integrity_check;
              SELECT lower_name, owner_name, is_archived FROM repository LIMIT 0;",
    )
    .bounded_output(4096);
    let result = system.run(&cmd).context("cannot check SQLite dump")?;
    ensure!(
        result.ok() && result.stdout.trim() == "ok",
        "invalid Forgejo SQLite dump"
    );
    Ok(())
}

/// Every mirror is whole, and the database names none that is missing.
fn verify_repositories(system: &impl System, root: &Path, dump: &LatestDump) -> Result<()> {
    if dump.directories.is_empty() {
        return Ok(());
    }
    if dump.files.contains_key(Path::new("forge.db")) {
        let cmd = sqlite(
            root,
            "PRAGMA trusted_schema=OFF;
              SELECT coalesce(lower(owner_name), '') || '/' || coalesce(lower_name, '')
              || '.git' FROM repository;",
        )
        .bounded_output(LIMIT);
        let named = system.run(&cmd).context("cannot list the repositories")?;
        ensure!(named.ok(), "cannot list the repositories");
        let held: BTreeSet<_> = dump.repositories().map(PathBuf::as_path).collect();
        for name in named.stdout.lines() {
            ensure!(
                held.contains(Path::new(REPOS).join(name).as_path()),
                "repos/ has no {name}, which the database names"
            );
        }
    }
    for repo in dump.repositories() {
        let git = |args: &[&str]| {
            let cmd = Cmd::new("git")
                .cwd(root.join(repo))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["--git-dir", "."])
                .args(args.iter().copied())
                .bounded_output(1 << 20)
                .time_limit(None);
            system
                .run(&cmd)
                .with_context(|| format!("cannot check {}", repo.display()))
        };
        ensure!(
            git(&["fsck", "--full", "--no-dangling", "--no-progress"])?.ok(),
            "git fsck refuses {}",
            repo.display()
        );
        // To fsck, a repository that lost its refs is only an empty one.
        let refs = git(&["for-each-ref", "--count=1"])?;
        let objects = repo.join("objects");
        let holds = dump.files.keys().any(|f| {
            f.strip_prefix(&objects).is_ok_and(|f| {
                f.extension().is_some_and(|e| e == "pack")
                    || f.parent().is_some_and(|d| d.as_os_str().len() == 2)
            })
        });
        ensure!(
            refs.ok() && (!holds || !refs.stdout.trim().is_empty()),
            "{} has objects and no refs",
            repo.display()
        );
    }
    Ok(())
}

fn verify_contents(root: &Path, dump: &LatestDump) -> Result<()> {
    verify_database(&RealSystem, root, &dump.files)?;
    verify_repositories(&RealSystem, root, dump)
}

struct Verified {
    bytes: Vec<u8>,
    unix_secs: Option<i64>,
}

// Never derive a path from the manifest. Compare against an independent
// inventory, including unexpected files and every JetStream block.
fn verify(from: &File, dump: &LatestDump, pin: &str) -> Result<Verified> {
    let bytes = files::read_at(from, MANIFEST, LIMIT)?;
    ensure!(digest(&bytes) == pin, "backup manifest digest mismatch");
    let unix_secs = if dump.directories.is_empty() && bytes == serde_json::to_vec(&dump.files)? {
        // #2721 wrote only the file map. It can still be restored, but
        // supplies no trustworthy timestamp for the freshness check.
        None
    } else {
        let latest: LatestDump = serde_json::from_slice(&bytes)?;
        ensure!(
            latest.same_contents(dump),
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
        let verified = verify(&from, &dump, pin)?;
        verify_contents(root, &dump)?;
        check_manifest_age(
            verified.unix_secs.context("backup has no timestamp")?,
            now,
            limit,
        )
    };
    match check() {
        Ok(()) => Check::ok(
            "forge backup",
            "dump, hub store and any repositories match the pin and age limit",
        ),
        Err(e) => Check::fail(
            "forge backup",
            e.to_string(),
            "verify the mounted snapshot and pin or take a new backup",
        ),
    }
}

/// Restore the backup into a directory of its own in `within`, with every check of a
/// restore, and remove that again.
pub fn practise(root: &Path, pin: &str, within: &Path) -> Check {
    let run = || -> Result<()> {
        let scratch = Scratch::new(within, "hgl-v3-restore-")?;
        carry(root, &scratch.0, Some(pin), false)?;
        fs::remove_dir_all(&scratch.0).context("cannot remove the scratch directory")
    };
    match run() {
        Ok(()) => Check::ok("forge restore", "the backup restores whole"),
        Err(e) => Check::fail(
            "forge restore",
            format!("{e:#}"),
            "check the space for the scratch copy, sqlite3 and git, or take a new backup",
        ),
    }
}

/// A private directory that goes with its owner.
struct Scratch(PathBuf);

impl Scratch {
    fn new(within: &Path, prefix: &str) -> Result<Self> {
        let path = within.join(format!("{prefix}{}", hgl_ai_kit::hub::new_id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .context("cannot create a scratch directory")?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Create components relative to the locked destination and sync each new
// directory entry.
fn make(to: &File, dir: &Path) -> Result<File> {
    let mut parent = to.try_clone()?;
    for part in dir {
        let part = part.to_str().context("invalid snapshot name")?;
        let child = files::child_dir(&parent, part, true)?;
        parent.sync_all()?;
        parent = child;
    }
    Ok(parent)
}

// Capture and recovery share the same no-overwrite copy.
fn copy(from: &Path, to: &File, name: &Path, executable: bool) -> Result<()> {
    let parent = make(to, name.parent().context("no parent")?)?;
    let mut input = source(&from.join(name))?;
    let mut out = File::from(openat(
        &parent,
        name.file_name().context("missing file name")?,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        if executable {
            Mode::RWXU
        } else {
            Mode::RUSR | Mode::WUSR
        },
    )?);
    io::copy(&mut input, &mut out)?;
    out.sync_all()?;
    parent.sync_all()?;
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))
}

/// Move a checked stage into the destination. What it takes the place of goes to a
/// directory beside it, which is returned. A move that fails undoes those before it.
fn place(stage: &Path, dst: &Path) -> Result<Option<PathBuf>> {
    // The manifest leaves first and comes last. A journal of the old database
    // must not meet the new one.
    const OLD: [&str; 10] = [
        MANIFEST,
        "store",
        "forge.db",
        "forge.db-wal",
        "forge.db-shm",
        "forge.db-journal",
        "forge.zip",
        "app.ini",
        crate::plan::BUCKETS,
        REPOS,
    ];
    let mut new = fs::read_dir(stage)?
        .map(|e| Ok(e?.file_name()))
        .collect::<Result<Vec<OsString>>>()?;
    new.sort_by_key(|n| n == MANIFEST);
    let mut old = vec![];
    for name in OLD {
        if present(&dst.join(name))? {
            old.push(name);
        }
    }
    for name in ["app.ini", crate::plan::BUCKETS, REPOS] {
        ensure!(
            !old.contains(&name) || new.iter().any(|n| n == name),
            "the destination holds {name} and the backup does not"
        );
    }
    let aside = if old.is_empty() {
        None
    } else {
        let path = dst.join(format!("{REPLACED}{}", hgl_ai_kit::hub::new_id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Some(path)
    };
    let mut moves = vec![];
    if let Some(aside) = &aside {
        moves.extend(old.iter().map(|n| (dst.join(n), aside.join(n))));
    }
    moves.extend(new.iter().map(|n| (stage.join(n), dst.join(n))));
    for (done, (from, to)) in moves.iter().enumerate() {
        #[cfg(test)]
        let moved = crate::managed::cut().and_then(|()| rename(from, to));
        #[cfg(not(test))]
        let moved = rename(from, to);
        if let Err(e) = moved {
            for (from, to) in moves[..done].iter().rev() {
                rename(to, from).with_context(|| format!("cannot undo a restore ({e:#})"))?;
            }
            if let Some(aside) = &aside {
                let _ = fs::remove_dir(aside);
            }
            return Err(e);
        }
    }
    if let Some(aside) = &aside {
        File::open(aside)?.sync_all()?;
    }
    File::open(dst)?.sync_all()?;
    Ok(aside)
}

/// Back up without `expected`, else restore the backup of that manifest.
pub fn transfer(src: &Path, dst: &Path, expected: Option<&str>) -> Result<()> {
    let (pin, _) = carry(src, dst, expected, false)?;
    report!("verified manifest {pin}");
    Ok(())
}

/// Restore into a directory that is in use, whose servers the operator has stopped.
pub fn replace(src: &Path, dst: &Path, pin: &str) -> Result<()> {
    let (pin, aside) = carry(src, dst, Some(pin), true)?;
    report!("verified manifest {pin}");
    if let Some(aside) = aside {
        report!("kept what was there in {}", aside.display());
    }
    Ok(())
}

fn carry(
    src: &Path,
    dst: &Path,
    expected: Option<&str>,
    replace: bool,
) -> Result<(String, Option<PathBuf>)> {
    let from = files::DirectoryLock::acquire(files::directory(src, false)?)?;
    let to = files::DirectoryLock::acquire(files::directory(dst, false)?)?;
    let src = src.canonicalize()?;
    let dst = dst.canonicalize()?;
    ensure!(
        !src.starts_with(&dst) && !dst.starts_with(&src),
        "need a separate destination"
    );
    ensure!(
        replace || fs::read_dir(&dst)?.next().is_none(),
        "need a separate empty private destination"
    );
    let (dump, inventory) = capture(&src)?;
    let bytes = if let Some(pin) = expected {
        verify(&from, &dump, pin)?.bytes
    } else {
        ensure!(
            !present(&src.join(MANIFEST))?,
            "use restore for an existing backup"
        );
        serde_json::to_vec(&dump)?
    };
    ensure!(bytes.len() as u64 <= LIMIT, "oversized backup manifest");
    let stage = if expected.is_some() {
        Some(Scratch::new(&dst, STAGE)?)
    } else {
        verify_contents(&src, &dump)?;
        None
    };
    let target = stage.as_ref().map_or(dst.as_path(), |s| s.0.as_path());
    let into = files::directory(target, false)?;
    for dir in &dump.directories {
        make(&into, dir)?;
    }
    for name in dump.files.keys() {
        copy(&src, &into, name, dump.executables.contains(name))?;
    }
    for (step, dir) in [("copy", target), ("source", src.as_path())] {
        let (after, seen) = capture(dir)?;
        inventory.verify_capture(step, &seen)?;
        ensure!(dump.same_contents(&after), "snapshot changed during copy");
    }
    if let Some(pin) = expected {
        verify(&from, &dump, pin)?;
        verify_contents(target, &dump)?;
    }
    let managed = Managed::new(target, to.metadata()?.uid());
    managed.write(&target.join(MANIFEST), std::str::from_utf8(&bytes)?, None)?;
    let aside = match &stage {
        Some(stage) => place(&stage.0, &dst)?,
        None => None,
    };
    Ok((digest(&bytes), aside))
}

/// What an inventory of a store leaves out, and a backup never has: the server's PID
/// and a directory with no file below it.
fn verify_nothing_beside(root: &Path, files: &Sums) -> Result<()> {
    ensure!(
        !present(&root.join("store/nats.pid"))?,
        "unexpected snapshot entry store/nats.pid"
    );
    let made: BTreeSet<_> = files.keys().flat_map(|f| f.ancestors().skip(1)).collect();
    let mut left = vec![PathBuf::from("store")];
    while let Some(dir) = left.pop() {
        ensure!(
            made.contains(dir.as_path()),
            "unexpected snapshot entry {}",
            dir.display()
        );
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                left.push(dir.join(entry.file_name()));
            }
        }
    }
    Ok(())
}

/// Remove the backups that `dir` holds under a time as their name, `YYYYMMDDTHHMMSSZ`
/// in UTC, but for the newest `keep`. Each that counts or goes is first checked against
/// its own manifest, under its lock. Anything else there stays, and takes no other's
/// place.
pub fn prune(dir: &Path, keep: usize) -> Result<()> {
    ensure!(keep > 0, "keep at least one backup");
    let held = files::DirectoryLock::acquire(files::directory(dir, false)?)?;
    let mut names = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && parse_stamp(&name).is_some()
            && entry.file_type()?.is_dir()
        {
            names.push(name);
        }
    }
    // The order of these names is that of their times.
    names.sort();
    // Its own manifest is no pin, but shows what was lost, changed or added since.
    let check = |path: &Path| -> Result<files::DirectoryLock> {
        let lock = files::DirectoryLock::acquire(files::directory(path, false)?)?;
        let pin = digest(&files::read_at(&lock, MANIFEST, LIMIT)?);
        let dump = capture(path)?.0;
        verify(&lock, &dump, &pin)?;
        verify_nothing_beside(path, &dump.files)?;
        Ok(lock)
    };
    let mut kept = 0;
    for name in names.iter().rev() {
        let path = dir.join(name);
        let lock = match check(&path) {
            Ok(lock) => lock,
            Err(e) => {
                report!("left {name}, which is no whole backup or is in use: {e:#}");
                continue;
            }
        };
        if kept < keep {
            kept += 1;
            continue;
        }
        let remove = || -> Result<()> {
            // Cut off after this, it no longer counts as a backup.
            unlinkat(&*lock, MANIFEST, AtFlags::empty())?;
            lock.sync_all()?;
            fs::remove_dir_all(&path)?;
            Ok(())
        };
        remove().with_context(|| format!("cannot remove {name}"))?;
        report!("removed {name}");
    }
    held.sync_all()?;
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
    fn a_manifest_without_repositories_reads_and_writes_as_before() {
        let old = r#"{"unix_secs":7,"files":{"forge.db":"00"}}"#;
        let dump: LatestDump = serde_json::from_str(old).unwrap();
        assert!(dump.directories.is_empty() && dump.executables.is_empty());
        assert_eq!(serde_json::to_string(&dump).unwrap(), old);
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
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    const REPO: &str = "repos/example/active.git";

    fn put(path: &Path, data: &str) {
        fs::write(path, data).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn private(path: PathBuf) -> PathBuf {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        path
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=x", "-c", "user.email=x@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn owner_only(path: &Path) {
        let dir = path.is_dir();
        let mode = if dir { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        if dir {
            for entry in path.read_dir().unwrap() {
                owner_only(&entry.unwrap().path());
            }
        }
    }

    /// Every file and directory below `root`.
    fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut all = BTreeMap::new();
        let mut left = vec![root.to_path_buf()];
        while let Some(dir) = left.pop() {
            for entry in dir.read_dir().unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    all.insert(name, None);
                    left.push(path);
                } else {
                    all.insert(name, Some(fs::read(path).unwrap()));
                }
            }
        }
        all
    }

    /// A snapshot with an opaque dump, whose text is `dump`.
    fn snapshot(path: PathBuf, dump: &str, repository: bool) -> PathBuf {
        let root = private(path);
        put(&root.join("forge.zip"), dump);
        for name in store::required_streams(None).unwrap() {
            let dir = private(root.join("store/jetstream/HUB/streams").join(name));
            put(&dir.join("meta.inf"), "header");
            put(&dir.join("meta.sum"), "header");
            put(&private(dir.join("msgs")).join("1.blk"), dump);
        }
        if repository {
            let repo = private(root.join(REPO));
            git(&repo, &["init", "--quiet", "--bare", "--template="]);
            let tree = git(&repo, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
            let commit = git(&repo, &["commit-tree", &tree, "-m", dump]);
            git(&repo, &["update-ref", "refs/heads/main", &commit]);
            // This leaves directories with no file in them.
            git(&repo, &["pack-refs", "--all"]);
            owner_only(&root.join(REPOS));
        }
        root
    }

    fn back_up(from: &Path, to: PathBuf) -> (PathBuf, String) {
        let to = private(to);
        transfer(from, &to, None).unwrap();
        let pin = sha256_file(&to.join(MANIFEST)).unwrap();
        (to, pin)
    }

    #[test]
    fn a_backup_holds_whole_repositories_and_restores_them() -> Result<()> {
        let tmp = OwnedDir::new("repos")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "one", true);
        let hook = private(src.join(REPO).join("hooks")).join("update");
        put(&hook, "hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
        let (off, pin) = back_up(&src, root.join("off"));
        let manifest: LatestDump = serde_json::from_slice(&fs::read(off.join(MANIFEST))?)?;
        for file in ["HEAD", "packed-refs", "hooks/update"] {
            let name = Path::new(REPO).join(file);
            assert_eq!(manifest.files[&name], sha256_file(&src.join(&name))?);
        }
        let back = private(root.join("back"));
        transfer(&off, &back, Some(&pin))?;
        assert!(tree(&back) == tree(&off));
        assert!(back.join(REPO).join("refs/heads").is_dir());
        let mode = back.join(REPO).join("hooks/update").metadata()?.mode();
        assert_eq!(mode & 0o777, 0o700);
        let log = |root: &Path| git(&root.join(REPO), &["log", "--format=%H %s", "main"]);
        assert_eq!(log(&back), log(&src));
        // Whether a hook runs is part of the backup, and not taken from the mount.
        let hook = off.join(REPO).join("hooks/update");
        assert!(manifest.executables.contains(hook.strip_prefix(&off)?));
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o600))?;
        let unset = private(root.join("unset"));
        assert!(transfer(&off, &unset, Some(&pin)).is_err());
        assert_eq!(practise(&off, &pin, root).level, Level::Fail);
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
        transfer(&off, &unset, Some(&pin))?;
        // So is a directory with no file in it.
        fs::remove_dir(off.join(REPO).join("refs/heads"))?;
        assert!(transfer(&off, &private(root.join("cut")), Some(&pin)).is_err());

        // What the source may not hold.
        let none = private(root.join("none"));
        let refused = |why: &str| {
            let error = format!("{:#}", transfer(&src, &none, None).unwrap_err());
            assert!(error.contains(why), "{error}");
            assert!(none.read_dir().unwrap().next().is_none());
        };
        let repo = src.join(REPO);
        let extra = repo.join("extra");
        symlink("HEAD", &extra)?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        fs::hard_link(repo.join("HEAD"), &extra)?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        put(&extra, "x");
        fs::set_permissions(&extra, fs::Permissions::from_mode(0o640))?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        fs::set_permissions(repo.join("refs"), fs::Permissions::from_mode(0o750))?;
        refused("unsafe repository entry");
        fs::set_permissions(repo.join("refs"), fs::Permissions::from_mode(0o700))?;
        let alternates = private(repo.join("objects/info")).join("alternates");
        put(&alternates, "/elsewhere");
        refused("not complete in itself");
        fs::remove_file(alternates)?;
        let bundle = src.join("repos/example/active.bundle");
        put(&bundle, "x");
        refused("unsafe repository entry");
        fs::remove_file(bundle)?;
        let refs = fs::read_to_string(repo.join("packed-refs"))?;
        let commit = git(&repo, &["rev-parse", "main"]);
        fs::remove_file(repo.join("packed-refs"))?;
        refused("no refs");
        put(&repo.join("packed-refs"), &refs);
        let object = repo.join("objects").join(&commit[..2]).join(&commit[2..]);
        let bytes = fs::read(&object)?;
        fs::remove_file(&object)?;
        refused("git fsck refuses");
        fs::write(&object, bytes)?;
        fs::set_permissions(&object, fs::Permissions::from_mode(0o600))?;

        // The database names each repository that has to be there.
        fs::remove_file(src.join("forge.zip"))?;
        let run = |sql: &str| {
            let db = src.join("forge.db").display().to_string();
            let cmd = Cmd::new("sqlite3").args(["-batch", "-init", "/dev/null", &db, sql]);
            assert!(RealSystem.run(&cmd).unwrap().ok());
            fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        };
        run(
            "CREATE TABLE repository(owner_name TEXT, lower_name TEXT, is_archived INTEGER);
             INSERT INTO repository VALUES ('Example','active',0),('Example','other',0);",
        );
        refused("no example/other.git");
        let only = "DELETE FROM repository
                    WHERE owner_name IS NOT 'Example' OR lower_name IS NOT 'active';";
        for row in ["(NULL,'active',0)", "('Example',NULL,0)", "('','',0)"] {
            run(&format!("{only} INSERT INTO repository VALUES {row};"));
            refused("which the database names");
        }
        run(only);
        transfer(&src, &none, None)
    }

    #[test]
    fn a_failed_restore_leaves_live_data_and_a_good_one_keeps_it_aside() -> Result<()> {
        let tmp = OwnedDir::new("replace")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "new", true);
        let (off, pin) = back_up(&src, root.join("off"));
        let live = snapshot(root.join("live"), "old", true);
        put(&live.join("forge.db-wal"), "journal");
        put(&live.join("notes"), "not of a backup");
        let before = tree(&live);
        let unchanged = |result: Result<()>| {
            assert!(result.is_err());
            assert!(tree(&live) == before, "the live data changed");
        };
        unchanged(transfer(&off, &live, Some(&pin)));
        unchanged(replace(&off, &live, &"0".repeat(64)));
        for name in [
            "forge.zip",
            "store/jetstream/HUB/streams/KV_doc_state/meta.inf",
            "repos/example/active.git/HEAD",
        ] {
            let path = off.join(name);
            let good = fs::read_to_string(&path)?;
            put(&path, "corrupt");
            unchanged(replace(&off, &live, &pin));
            fs::remove_file(&path)?;
            unchanged(replace(&off, &live, &pin));
            put(&path, &good);
        }
        // A backup without repositories does not take those that are there.
        let bare = snapshot(root.join("bare"), "bare", false);
        let (bare, bare_pin) = back_up(&bare, root.join("bare-off"));
        unchanged(replace(&bare, &live, &bare_pin));

        // Cut off at the manifest, then at each move.
        let mut cuts = 0;
        loop {
            crate::managed::CUT.set(Some(cuts));
            let result = replace(&off, &live, &pin);
            crate::managed::CUT.set(None);
            if result.is_ok() {
                break;
            }
            unchanged(result);
            cuts += 1;
        }
        // The manifest, four that go and four that come.
        assert_eq!(cuts, 9);
        let mut after = tree(&live);
        let notes = after.remove(Path::new("notes"));
        assert!(notes.is_some());
        let aside = after
            .keys()
            .find(|p| p.to_string_lossy().starts_with(REPLACED))
            .unwrap()
            .clone();
        let mut kept = tree(&live.join(&aside));
        kept.insert("notes".into(), notes.unwrap());
        assert!(kept == before);
        after.retain(|path, _| !path.starts_with(&aside));
        assert!(after == tree(&off));

        // Nothing says whose a directory like a stage is, so none is removed.
        let back = private(root.join("back"));
        put(&private(back.join(".restore-notes")).join("mine"), "notes");
        let before = tree(&back);
        assert!(transfer(&off, &back, Some(&pin)).is_err());
        assert!(replace(&off, &back, &"0".repeat(64)).is_err());
        assert!(tree(&back) == before);
        replace(&off, &back, &pin)?;
        assert_eq!(fs::read(back.join(".restore-notes/mine"))?, b"notes");
        Ok(())
    }

    #[test]
    fn a_practised_restore_passes_or_fails_and_leaves_nothing() -> Result<()> {
        let tmp = OwnedDir::new("practise")?;
        let root = tmp.path();
        let scratch = private(root.join("scratch"));
        let level = |off: &Path, pin: &str| {
            let check = practise(off, pin, &scratch);
            assert!(scratch.read_dir().unwrap().next().is_none());
            check.level
        };
        let src = snapshot(root.join("source"), "one", true);
        let (off, pin) = back_up(&src, root.join("off"));
        assert_eq!(level(&off, &pin), Level::Ok);
        assert_eq!(level(&off, &"0".repeat(64)), Level::Fail);

        // The digests hold and the repository is not whole: only Git can tell.
        fs::remove_file(off.join(MANIFEST))?;
        put(&off.join(REPO).join("HEAD"), "nothing");
        let manifest = serde_json::to_string(&capture(&off)?.0)?;
        put(&off.join(MANIFEST), &manifest);
        assert_eq!(level(&off, &digest(manifest.as_bytes())), Level::Fail);

        // One from before repositories, with the first form of the manifest too.
        let src = snapshot(root.join("bare"), "one", false);
        let (off, pin) = back_up(&src, root.join("bare-off"));
        assert!(!fs::read_to_string(off.join(MANIFEST))?.contains("directories"));
        assert_eq!(level(&off, &pin), Level::Ok);
        let first = serde_json::to_string(&capture(&off)?.0.files)?;
        put(&off.join(MANIFEST), &first);
        assert_eq!(level(&off, &digest(first.as_bytes())), Level::Ok);
        Ok(())
    }

    #[test]
    fn pruning_keeps_the_newest_backups_and_whatever_is_no_backup() -> Result<()> {
        let tmp = OwnedDir::new("prune")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "one", false);
        let all = private(root.join("all"));
        let day = |n: u32| all.join(format!("202612{n:02}T000000Z"));
        for n in 1..=4 {
            back_up(&src, day(n));
        }
        // One that was cut off, one under another name and a link.
        put(&private(day(5)).join("forge.zip"), "half");
        back_up(&src, all.join("by-hand"));
        symlink(day(4), day(6))?;
        // No such time.
        back_up(&src, all.join("20261332T250000Z"));
        let held = || -> BTreeSet<PathBuf> {
            let entries = all.read_dir().unwrap();
            entries.map(|e| e.unwrap().path()).collect()
        };
        let before = held();
        assert!(prune(&all, 0).is_err());
        prune(&all, 4)?;
        assert_eq!(held(), before);
        // One that is not whole takes no place of one that is: 4, 2 and 1 are three.
        put(&day(3).join("forge.zip"), "lost");
        prune(&all, 3)?;
        assert_eq!(held(), before);
        put(&day(3).join("forge.zip"), "one");
        // What is no backup, or holds more than one, stays as it is.
        let manifest = fs::read_to_string(day(1).join(MANIFEST))?;
        put(&day(1).join(MANIFEST), "{bad");
        put(&day(2).join("notes"), "mine");
        let trees = [tree(&day(1)), tree(&day(2))];
        prune(&all, 1)?;
        assert!(trees == [tree(&day(1)), tree(&day(2))]);
        let mut left = before.clone();
        left.remove(&day(3));
        assert_eq!(held(), left);
        put(&day(1).join(MANIFEST), &manifest);
        fs::remove_file(day(2).join("notes"))?;
        // So does one with something that its manifest cannot name.
        let notes = private(day(2).join("store/notes/empty"));
        put(&day(1).join("store/nats.pid"), "1");
        prune(&all, 1)?;
        assert_eq!(held(), left);
        assert!(notes.is_dir());
        fs::remove_dir_all(day(2).join("store/notes"))?;
        fs::remove_file(day(1).join("store/nats.pid"))?;
        // One that is being read stays.
        let lock = files::DirectoryLock::acquire(File::open(day(1))?)?;
        prune(&all, 2)?;
        assert_eq!(held(), left);
        drop(lock);
        prune(&all, 2)?;
        left.remove(&day(1));
        assert_eq!(held(), left);
        Ok(())
    }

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

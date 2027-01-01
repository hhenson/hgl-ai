//! Offline portion of v2 forge/backup.rs. The operator supplies a frozen
//! capture. Publish a manifest only after every part has been verified. A
//! restore stages and checks the whole backup before it moves anything.
use super::store::Inventory;
use crate::{
    client::digest,
    files,
    managed::Managed,
    refusal::{Found, look, seen},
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
    opened(path, "unsafe snapshot file", |found| found)
}

/// A file of the forge in a snapshot: as `source` takes it, and also private and not empty.
fn input(path: &Path) -> Result<File> {
    opened(path, "need private Forgejo inputs:", |found| {
        found.filled().exactly(0o600)
    })
}

fn opened(path: &Path, what: &str, more: fn(Found) -> Found) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open the snapshot file {}", path.display()))?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().owner(unsafe { libc::geteuid() });
    more(found.one_link()).accept(what, path)?;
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
        let at = root.join(dir);
        let m = look(&at)?;
        let found = Found::new(&m).also(depth < 64, "it is too deep").folder();
        let found = found.owner(uid).device(device).mode(0o700);
        found.accept("unsafe repository entry", &at)?;
        self.directories.insert(dir.into());
        for entry in fs::read_dir(root.join(dir))? {
            let name = dir.join(entry?.file_name());
            let at = root.join(&name);
            let m = look(&at)?;
            if m.is_dir() {
                ensure!(
                    depth != 2 || name.extension().is_some_and(|e| e == "git"),
                    "expected a bare mirror OWNER/NAME.git: {}",
                    name.display()
                );
                self.add_repositories(root, &name, device)?;
                continue;
            }
            let mode = m.mode() & 0o7777;
            let open = format!("its mode {mode:04o} gives more than the rights of its owner");
            let found = Found::new(&m).also(depth > 2, "it is in no repository");
            let found = found.file().one_link().owner(uid).device(device);
            let found = found.also(mode & 0o7077 == 0, open);
            found.accept("unsafe repository entry", &at)?;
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
    Ok(seen(path)?.is_some())
}

fn capture(root: &Path) -> Result<(LatestDump, Inventory)> {
    let store = root.join("store");
    crate::managed::check_snapshot(&files::directory(&store, false)?, &store)?;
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
            "unexpected snapshot entry {}: it is no part of a backup with {}",
            root.join(&name).display(),
            names.join(", ")
        );
    }
    let mut files = Sums::new();
    let unix_secs = input(&root.join(names[0]))?.metadata()?.mtime();
    for name in names {
        let path = root.join(name);
        input(&path)?;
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
fn verify(from: &File, at: &Path, dump: &LatestDump, pin: &str) -> Result<Verified> {
    let bytes = files::read_at(from, &at.join(MANIFEST), LIMIT)?;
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
        let verified = verify(&from, root, &dump, pin)?;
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
            format!("{e:#}"),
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

// Create components relative to the locked destination `at` and sync each new
// directory entry.
fn make(to: &File, at: &Path, dir: &Path) -> Result<File> {
    let (mut parent, mut at) = (to.try_clone()?, at.to_owned());
    for part in dir {
        at.push(part.to_str().context("invalid snapshot name")?);
        let child = files::child_dir(&parent, &at, true)?;
        parent.sync_all()?;
        parent = child;
    }
    Ok(parent)
}

// Capture and recovery share the same no-overwrite copy.
fn copy(from: &Path, (to, at): (&File, &Path), name: &Path, executable: bool) -> Result<()> {
    let parent = make(to, at, name.parent().context("no parent")?)?;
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
    // With the server stopped, the destination lock excludes new holders.
    // Never replace the very store that records an interrupted operation.
    ensure!(
        !present(&dst.join("nats.pid"))?,
        "stop the hub before restore"
    );
    let streams = dst.join("store/jetstream/HUB/streams");
    if present(&streams)? {
        for entry in fs::read_dir(streams)? {
            let name = entry?.file_name();
            ensure!(
                !name.as_encoded_bytes().starts_with(b"MAINT_doc_"),
                "recover bucket maintenance before restore: {name:?}"
            );
        }
    }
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
        verify(&from, &src, &dump, pin)?.bytes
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
        make(&into, target, dir)?;
    }
    for name in dump.files.keys() {
        copy(&src, (&into, target), name, dump.executables.contains(name))?;
    }
    for (step, dir) in [("copy", target), ("source", src.as_path())] {
        let (after, seen) = capture(dir)?;
        inventory.verify_capture(step, &seen)?;
        ensure!(dump.same_contents(&after), "snapshot changed during copy");
    }
    if let Some(pin) = expected {
        verify(&from, &src, &dump, pin)?;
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
        "unexpected snapshot entry {}: a backup holds no PID of a server",
        root.join("store/nats.pid").display()
    );
    let made: BTreeSet<_> = files.keys().flat_map(|f| f.ancestors().skip(1)).collect();
    let mut left = vec![PathBuf::from("store")];
    while let Some(dir) = left.pop() {
        ensure!(
            made.contains(dir.as_path()),
            "unexpected snapshot entry {}: no file is below this folder",
            root.join(&dir).display()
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
        let pin = digest(&files::read_at(&lock, &path.join(MANIFEST), LIMIT)?);
        let dump = capture(path)?.0;
        verify(&lock, path, &dump, &pin)?;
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
    use hgl_ai_kit::Level;

    #[test]
    fn a_refused_file_of_a_snapshot_is_named_with_what_is_wrong() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, root, _) = place();
        let path = root.join("file");
        file(&path, "", 0o600);
        fs::hard_link(&path, root.join("second")).unwrap();
        assert_eq!(
            why(source(&path)),
            format!(
                "unsafe snapshot file {}: it has 2 hard links, not 1",
                path.display()
            )
        );
        let gone = why(source(&root.join("none")));
        assert!(
            gone.starts_with("cannot open the snapshot file ") && gone.contains("os error 2"),
            "{gone}"
        );

        let repos = root.join("repos");
        fs::create_dir(&repos).unwrap();
        chmod(&repos, 0o750);
        let device = repos.metadata().unwrap().dev();
        let check = || {
            let mut dump = LatestDump {
                unix_secs: 0,
                files: Sums::new(),
                directories: BTreeSet::new(),
                executables: BTreeSet::new(),
            };
            why(dump.add_repositories(&root, Path::new("repos"), device))
        };
        assert_eq!(
            check(),
            format!(
                "unsafe repository entry {}: its mode is 0750, not 0700",
                repos.display()
            )
        );
        chmod(&repos, 0o700);
        let stray = repos.join("stray");
        file(&stray, "", 0o640);
        assert_eq!(
            check(),
            format!(
                "unsafe repository entry {}: it is in no repository, and its mode 0640 gives \
                 more than the rights of its owner",
                stray.display()
            )
        );
    }

    /// A backup that has its store alone.
    fn whole_store(backup: &Path) {
        use crate::refusal::tests::file;
        let folder = |path: &Path| {
            let made = fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(path);
            made.unwrap();
        };
        folder(backup);
        let streams = backup.join("store/jetstream/HUB/streams");
        for name in super::super::store::required_streams(None).unwrap() {
            let dir = streams.join(name);
            folder(&dir.join("msgs"));
            for name in ["meta.inf", "meta.sum", "msgs/1.blk"] {
                file(&dir.join(name), "x", 0o600);
            }
        }
    }

    #[test]
    fn a_refused_entry_of_a_snapshot_is_named_in_the_row_of_doctor() {
        use crate::refusal::tests::{file, place, why};
        let (_dir, root, _) = place();
        let backup = root.join("backup");
        let row = || {
            let row = doctor_check(&backup, "", 0, 1);
            assert_eq!((row.level, &*row.name), (Level::Fail, "forge backup"));
            row.detail
        };
        // Each row has the cause too.
        let said = row();
        let at = format!("cannot open the private folder {}: ", backup.display());
        assert!(
            said.starts_with(&at) && said.contains("os error 2"),
            "{said}"
        );
        whole_store(&backup);
        let said = row();
        let zip = backup.join("forge.zip");
        let at = format!("cannot open the snapshot file {}: ", zip.display());
        assert!(
            said.starts_with(&at) && said.contains("os error 2"),
            "{said}"
        );
        // All at once.
        file(&zip, "", 0o640);
        fs::hard_link(&zip, root.join("second")).unwrap();
        let wanted = format!(
            "need private Forgejo inputs: {}: it has 2 hard links, not 1, and it is empty, and its \
             mode is 0640, not 0600",
            zip.display()
        );
        assert_eq!(why(capture(&backup).map(drop)), wanted);
        assert_eq!(row(), wanted);
        fs::remove_file(root.join("second")).unwrap();
        file(&zip, "zip", 0o600);
        // The manifest is the last that is looked for.
        assert!(row().starts_with(&format!(
            "cannot open {}: ",
            backup.join(MANIFEST).display()
        )));
        let stray = backup.join("forge.db-wal");
        file(&stray, "", 0o600);
        assert_eq!(
            row(),
            format!(
                "unexpected snapshot entry {}: it is no part of a backup with forge.zip",
                stray.display()
            )
        );
        fs::remove_file(&stray).unwrap();

        let files = Sums::from([("store/kept".into(), String::new())]);
        let beside = || why(verify_nothing_beside(&backup, &files));
        let empty = backup.join("store/empty");
        fs::remove_dir_all(backup.join("store")).unwrap();
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            beside(),
            format!(
                "unexpected snapshot entry {}: no file is below this folder",
                empty.display()
            )
        );
        let pid = backup.join("store/nats.pid");
        file(&pid, "1", 0o600);
        assert_eq!(
            beside(),
            format!(
                "unexpected snapshot entry {}: a backup holds no PID of a server",
                pid.display()
            )
        );
    }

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

crate::integration_items!("src_forge_backup.rs");

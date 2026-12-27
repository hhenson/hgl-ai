//! Per-login files under `<data_dir>/logins/<account>.toml` (hgl-ai#5684).
//!
//! Each login has a file of its own, so adding, renewing or removing one touches
//! neither `host.toml` nor any other login. Entries here overlay `[bridge.logins]`
//! from `host.toml`; `removed = true` removes a login that `host.toml` still names.
use super::Login;
use hgl_ai_kit::{self as kit, adaptor::binding::account_ok};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Read as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{
            ffi::OsStrExt as _,
            fs::{MetadataExt as _, OpenOptionsExt as _},
        },
    },
    path::{Path, PathBuf},
};

const DIR: &str = "logins";
const MAX_FILE_BYTES: u64 = 16 * 1024;

/// Identifies one version of a per-login file so a renewal (rewrite or atomic
/// replace) triggers a fresh reading even when `Login` fields stay the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    sha256: [u8; 32],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default)]
    removed: bool,
    runtime: Option<String>,
    user: Option<String>,
    login_dir: Option<bool>,
}

enum Outcome {
    Active(Login, Stamp),
    Removed,
}

#[derive(Default)]
pub(super) struct Loaded {
    active: BTreeMap<String, (Login, Stamp)>,
    removed: BTreeSet<String>,
    failed: BTreeSet<String>,
    dir_failed: bool,
    pub errors: Vec<String>,
}

fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR)
}

fn open_entry(dir: &File, name: &str) -> io::Result<File> {
    let c_name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in file name"))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `dir` is an open directory descriptor and `c_name` is a NUL-terminated entry name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c_name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a new owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_entry(file: File, path: &Path) -> Result<Outcome, String> {
    let meta = file.metadata().map_err(|e| e.kind().to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.kind().to_string())?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("exceeds {MAX_FILE_BYTES} bytes"));
    }
    let entry: Entry = kit::settings::parse_at(&text, path, "login").map_err(|e| e.to_string())?;
    if entry.removed {
        if entry.runtime.is_some() || entry.user.is_some() || entry.login_dir.is_some() {
            return Err("removed = true cannot set runtime, user or login_dir".into());
        }
        return Ok(Outcome::Removed);
    }
    let runtime = entry.runtime.ok_or("missing key `runtime`")?;
    let user = entry.user.ok_or("missing key `user`")?;
    let login_dir = entry.login_dir.ok_or("missing key `login_dir`")?;
    let stamp = Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        sha256: Sha256::digest(text.as_bytes()).into(),
    };
    Ok(Outcome::Active(
        Login {
            runtime,
            user,
            login_dir,
        },
        stamp,
    ))
}

/// Read `<data_dir>/logins/*.toml`. Missing directory is empty with no errors.
/// Hidden dot-files (atomic staging temporaries, lock files) and non-`.toml` files
/// are ignored; each malformed or unsafe `.toml` file is isolated to its own login.
pub(super) fn load(data_dir: &Path) -> Loaded {
    let path = dir(data_dir);
    let dir_file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::default(),
        Err(e) => {
            return Loaded {
                dir_failed: true,
                errors: vec![format!("logins directory: {}", e.kind())],
                ..Loaded::default()
            };
        }
    };
    let dir_meta = match dir_file.metadata() {
        Ok(meta) => meta,
        Err(e) => {
            return Loaded {
                dir_failed: true,
                errors: vec![format!("logins directory: {}", e.kind())],
                ..Loaded::default()
            };
        }
    };
    let entries = match std::fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(e) => {
            return Loaded {
                dir_failed: true,
                errors: vec![format!("logins directory: {}", e.kind())],
                ..Loaded::default()
            };
        }
    };
    let after = std::fs::symlink_metadata(&path);
    if !after.is_ok_and(|m| m.dev() == dir_meta.dev() && m.ino() == dir_meta.ino()) {
        return Loaded {
            dir_failed: true,
            errors: vec!["logins directory changed while reading".into()],
            ..Loaded::default()
        };
    }
    let mut loaded = Loaded::default();
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => names.push(entry.file_name()),
            Err(e) => {
                loaded.dir_failed = true;
                loaded
                    .errors
                    .push(format!("logins directory: {}", e.kind()));
                return loaded;
            }
        }
    }
    names.sort();
    for raw in names {
        let bytes = raw.as_bytes();
        if bytes.starts_with(b".") || !bytes.ends_with(b".toml") {
            continue;
        }
        let Some(name) = raw.to_str() else {
            loaded.errors.push("login file: non-UTF-8 file name".into());
            continue;
        };
        let Some(account) = name.strip_suffix(".toml") else {
            continue;
        };
        if !account_ok(account) {
            loaded
                .errors
                .push(format!("login file {name:?}: invalid account name"));
            continue;
        }
        let file = match open_entry(&dir_file, name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                loaded.failed.insert(account.to_owned());
                loaded.errors.push(format!("login {account}: {}", e.kind()));
                continue;
            }
        };
        match read_entry(file, &path.join(name)) {
            Ok(Outcome::Active(login, stamp)) => {
                loaded.active.insert(account.to_owned(), (login, stamp));
            }
            Ok(Outcome::Removed) => {
                loaded.removed.insert(account.to_owned());
            }
            Err(why) => {
                loaded.failed.insert(account.to_owned());
                loaded.errors.push(format!("login {account}: {why}"));
            }
        }
    }
    loaded
}

impl Loaded {
    /// Overlay per-login files onto `base` (from `[bridge.logins]` of the host
    /// file). When one file fails to load, keep any previous good entry for that
    /// login alone; when the directory itself fails, keep `dir_fallback`.
    pub fn apply(
        &self,
        base: &BTreeMap<String, Login>,
        previous: &BTreeMap<String, Login>,
        prev_stamps: &BTreeMap<String, Stamp>,
        dir_fallback: &BTreeMap<String, Login>,
    ) -> (BTreeMap<String, Login>, BTreeMap<String, Stamp>) {
        if self.dir_failed {
            return (dir_fallback.clone(), prev_stamps.clone());
        }
        let mut merged = base.clone();
        let mut stamps = BTreeMap::new();
        for name in &self.removed {
            merged.remove(name);
        }
        for (name, (login, stamp)) in &self.active {
            merged.insert(name.clone(), login.clone());
            stamps.insert(name.clone(), stamp.clone());
        }
        for name in &self.failed {
            match previous.get(name) {
                Some(kept) => {
                    merged.insert(name.clone(), kept.clone());
                }
                None => {
                    merged.remove(name);
                }
            }
            if let Some(stamp) = prev_stamps.get(name) {
                stamps.insert(name.clone(), stamp.clone());
            }
        }
        (merged, stamps)
    }
}

pub(super) fn format_errors(errors: &[String]) -> Option<String> {
    (!errors.is_empty()).then(|| errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn login(runtime: &str, user: &str) -> Login {
        Login {
            runtime: runtime.into(),
            user: user.into(),
            login_dir: true,
        }
    }

    fn write_login(data: &Path, name: &str, text: &str) {
        let dir = dir(data);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(format!(".tmp-{name}"));
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, dir.join(format!("{name}.toml"))).unwrap();
    }

    #[test]
    fn missing_directory_is_empty_with_no_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = load(tmp.path());
        assert!(loaded.errors.is_empty());
        assert!(!loaded.dir_failed);
        let base = BTreeMap::from([("legacy".into(), login("codex", "svc"))]);
        let (merged, stamps) = loaded.apply(&base, &BTreeMap::new(), &BTreeMap::new(), &base);
        assert_eq!(merged, base);
        assert!(stamps.is_empty());
    }

    #[test]
    fn per_login_files_add_override_renew_and_remove_without_touching_base() {
        let tmp = tempfile::tempdir().unwrap();
        let base = BTreeMap::from([
            ("legacy".into(), login("codex", "svc")),
            ("kept".into(), login("claude", "svc")),
        ]);
        write_login(
            tmp.path(),
            "added",
            "[login]\nruntime = 'claude'\nuser = 'svc'\nlogin_dir = true\n",
        );
        // Hidden staging files and non-.toml files are ignored.
        std::fs::write(dir(tmp.path()).join(".hgl-v3-staging"), "not toml {{{{").unwrap();
        std::fs::write(dir(tmp.path()).join("added.lock"), "1234\n").unwrap();

        let loaded = load(tmp.path());
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let (merged, stamps) = loaded.apply(&base, &BTreeMap::new(), &BTreeMap::new(), &base);
        let names: Vec<_> = merged.keys().cloned().collect();
        assert_eq!(names, ["added", "kept", "legacy"]);
        assert_eq!(merged["added"], login("claude", "svc"));
        let first_stamp = stamps["added"].clone();

        // Atomic replace with identical content changes inode, producing a new stamp.
        write_login(
            tmp.path(),
            "added",
            "[login]\nruntime = 'claude'\nuser = 'svc'\nlogin_dir = true\n",
        );
        let renewed = load(tmp.path());
        assert!(renewed.errors.is_empty(), "{:?}", renewed.errors);
        let (merged2, stamps2) = renewed.apply(&base, &merged, &stamps, &merged);
        assert_eq!(merged2["added"], login("claude", "svc"));
        assert_ne!(stamps2["added"], first_stamp);

        // Tombstone removes a login that host.toml still names; deleting removes a file-only login.
        write_login(tmp.path(), "legacy", "[login]\nremoved = true\n");
        std::fs::remove_file(dir(tmp.path()).join("added.toml")).unwrap();
        let after = load(tmp.path());
        assert!(after.errors.is_empty(), "{:?}", after.errors);
        let (merged3, stamps3) = after.apply(&base, &merged2, &stamps2, &merged2);
        assert_eq!(merged3.keys().cloned().collect::<Vec<_>>(), ["kept"]);
        assert!(stamps3.is_empty());
    }

    #[test]
    fn bad_or_unsafe_files_are_isolated_and_leak_no_secrets() {
        const MARKER: &str = "secret-marker-9f1a";
        let tmp = tempfile::tempdir().unwrap();
        let base = BTreeMap::from([("legacy".into(), login("codex", "svc"))]);
        write_login(
            tmp.path(),
            "good",
            "[login]\nruntime = 'codex'\nuser = 'svc'\nlogin_dir = true\n",
        );
        let (prev, prev_stamps) = {
            let first = load(tmp.path());
            first.apply(&base, &BTreeMap::new(), &BTreeMap::new(), &base)
        };

        // Symlink, directory, oversized, invalid name, unknown field, bad TOML, bad tombstone.
        let outside = tmp.path().join("outside.toml");
        std::fs::write(
            &outside,
            "[login]\nruntime = 'codex'\nuser = 'svc'\nlogin_dir = true\n",
        )
        .unwrap();
        symlink(&outside, dir(tmp.path()).join("linked.toml")).unwrap();
        std::fs::create_dir(dir(tmp.path()).join("subdir.toml")).unwrap();
        write_login(tmp.path(), "huge", &"a".repeat(MAX_FILE_BYTES as usize + 1));
        std::fs::write(
            dir(tmp.path()).join("Bad Name.toml"),
            "[login]\nruntime = 'codex'\nuser = 'svc'\nlogin_dir = true\n",
        )
        .unwrap();
        write_login(
            tmp.path(),
            "unknown",
            &format!(
                "[login]\nruntime = 'codex'\nuser = 'svc'\nlogin_dir = true\nextra = '{MARKER}'\n"
            ),
        );
        write_login(
            tmp.path(),
            "broken",
            &format!("[login]\nruntime = '{MARKER}\n"),
        );
        write_login(
            tmp.path(),
            "tomb",
            "[login]\nremoved = true\nruntime = 'codex'\n",
        );
        // Corrupt the previously good login file: its prior good entry stays in force.
        write_login(
            tmp.path(),
            "good",
            &format!("[login]\nruntime = '{MARKER}\n"),
        );

        let loaded = load(tmp.path());
        assert!(!loaded.dir_failed);
        assert_eq!(loaded.errors.len(), 8, "{:?}", loaded.errors);
        for err in &loaded.errors {
            assert!(!err.contains(MARKER), "leaked secret in error: {err}");
        }
        let (merged, stamps) = loaded.apply(&base, &prev, &prev_stamps, &prev);
        let names: Vec<_> = merged.keys().cloned().collect();
        assert_eq!(names, ["good", "legacy"]);
        assert_eq!(merged["good"], prev["good"]);
        assert_eq!(stamps["good"], prev_stamps["good"]);
    }

    #[test]
    fn symlinked_logins_directory_is_refused_and_keeps_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("sneaky.toml"),
            "[login]\nruntime = 'codex'\nuser = 'svc'\nlogin_dir = true\n",
        )
        .unwrap();
        symlink(&elsewhere, dir(tmp.path())).unwrap();

        let loaded = load(tmp.path());
        assert!(loaded.dir_failed);
        assert_eq!(loaded.errors.len(), 1);
        let fallback = BTreeMap::from([("kept".into(), login("codex", "svc"))]);
        let (merged, _) = loaded.apply(&BTreeMap::new(), &fallback, &BTreeMap::new(), &fallback);
        assert_eq!(merged, fallback);
    }

    #[test]
    fn a_corrupt_file_does_not_resurrect_a_removed_legacy_login() {
        let tmp = tempfile::tempdir().unwrap();
        let base = BTreeMap::from([("legacy".into(), login("codex", "svc"))]);
        write_login(tmp.path(), "legacy", "[login]\nremoved = true\n");
        let (removed_state, removed_stamps) =
            load(tmp.path()).apply(&base, &base, &BTreeMap::new(), &base);
        assert!(removed_state.is_empty());

        write_login(tmp.path(), "legacy", "[login]\nruntime = 'unclosed\n");
        let loaded = load(tmp.path());
        assert!(!loaded.errors.is_empty());
        let (after, _) = loaded.apply(&base, &removed_state, &removed_stamps, &removed_state);
        assert!(after.is_empty());
    }

    #[test]
    fn startup_fails_closed_when_logins_directory_is_unreadable_or_symlinked() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, dir(&data)).unwrap();

        let host_file = tmp.path().join("host.toml");
        let host_text = format!(
            "[bridge]\nhost = 'one'\nroles = 'roles'\ndata_dir = '{}'\n\
             [bridge.logins.legacy]\nuser = 'svc'\nruntime = 'codex'\nlogin_dir = true\n",
            data.display()
        );
        std::fs::write(&host_file, host_text).unwrap();

        let (opts, warnings) = crate::Options::load_from_with_warnings(&host_file).unwrap();
        assert!(opts.logins.is_empty(), "{:?}", opts.logins);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}

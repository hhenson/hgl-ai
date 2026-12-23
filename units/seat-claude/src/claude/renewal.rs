//! One sign-in for all the bindings of a login (hgl-ai#3797).
//!
//! The CLI renews a sign-in by a new file renamed over `.credentials.json`, and the
//! renewal uses the refresh token up: any other copy of the old sign-in is then dead.
//! `cap` lets a run write its binding's directory alone, so a renewal inside a run
//! cannot reach the login's file. Hence:
//!
//! - Each binding's directory holds a copy of the login's file. It is no link: `cap`
//!   grants a link's target by its inode, so a running worker could not read a new file.
//! - [`Held::gather`] takes the copy that ends last as the login's, and gives it to every
//!   binding. A running CLI reads its file again before each request (2.1.354).
//! - [`settle`] also renews a login that ends within `renew_before`, before the CLI of any
//!   worker would (5 minutes before the end, 2.1.354).
//!
//! All of it is under one lock per login. The commands outside a run's sandbox do it:
//! `where`, `usage` (which the bridge calls every 15 minutes) and `forget`.
//! No message here holds anything of a sign-in.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde_json::Value;

use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_kit::adaptor::stamp::sha256_hex;

use super::Config;
use super::auth::{self, FILE};
use super::usage::{Sources, run_claude};

/// The other name of a copy, while it changes places with [`FILE`]. What a stopped
/// command left there is gathered too.
const PART: &str = ".credentials.json.hgl";
const LOCK: &str = ".renewal.lock";
/// The CLI's directory for a renewal of the login itself.
const RENEWAL: &str = "renewal";
/// The hash of the refresh token that the vendor last refused.
const REFUSED: &str = ".renewal.refused";
/// A worker can write its own copy at any time. It cannot hold the lock by doing so.
const ROUNDS: usize = 4;

/// One copy of a sign-in, whole. It has no `Debug`, so that it is never printed.
struct SignIn {
    bytes: Vec<u8>,
    value: Value,
}

impl SignIn {
    fn of(bytes: Vec<u8>) -> Option<Self> {
        let value = serde_json::from_slice(&bytes).ok()?;
        Some(SignIn { bytes, value })
    }

    /// A worker can write its directory, so a link there is not followed.
    fn copy(path: &Path) -> Option<Self> {
        auth::read_with(path, libc::O_NOFOLLOW).and_then(Self::of)
    }

    fn token(&self, key: &str) -> Option<&str> {
        self.value["claudeAiOauth"][key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
    }

    /// When the access token ends, in milliseconds since 1970.
    fn ends(&self) -> Option<i64> {
        self.value["claudeAiOauth"]["expiresAt"].as_i64()
    }

    fn renewable(&self) -> bool {
        self.token("accessToken").is_some() && self.token("refreshToken").is_some()
    }

    fn present(&self) -> bool {
        self.token("accessToken").is_some() || self.token("refreshToken").is_some()
    }

    fn refresh_id(&self) -> Option<String> {
        self.token("refreshToken").map(|t| sha256_hex(t.as_bytes()))
    }

    /// Whether this copy is a renewal of `old`.
    fn renews(&self, old: &SignIn, refused: Option<&str>) -> bool {
        self.renewable()
            && self.ends().unwrap_or(0) > old.ends().unwrap_or(0)
            && self.refresh_id().as_deref() != refused
    }
}

/// The login's lock, held until this is dropped.
pub struct Held<'a> {
    login: &'a Path,
    _lock: File,
}

impl<'a> Held<'a> {
    /// Wait for the lock. In a run's sandbox it cannot be opened (`PermissionDenied`).
    pub fn lock(login: &'a Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(login.join(LOCK))?;
        file.lock()?;
        Ok(Held { login, _lock: file })
    }

    /// The login's own copy; `None` where the login is signed out.
    fn own(&self) -> Option<SignIn> {
        auth::read(&self.login.join(FILE)).and_then(SignIn::of)
    }

    fn refused(&self) -> Option<String> {
        std::fs::read_to_string(self.login.join(REFUSED)).ok()
    }

    /// The bindings' directories, without the forgotten list and any link.
    fn bindings(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(self.login.join("sessions")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && !entry.file_name().as_encoded_bytes().starts_with(b".")
            {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }

    /// Make the newest sign-in the login's, and give it to every binding. An error is the
    /// login's own file; a binding that cannot be written is left for the next time.
    /// A login without its file is signed out, and stays so.
    pub fn gather(&self) -> io::Result<()> {
        let refused = self.refused();
        let refused = refused.as_deref();
        for _ in 0..ROUNDS {
            let Some(mut newest) = self.own() else {
                return Ok(());
            };
            let bindings = self.bindings()?;
            let mut copies = vec![self.login.join(PART), self.login.join(RENEWAL).join(FILE)];
            copies.extend(bindings.iter().flat_map(|d| [d.join(FILE), d.join(PART)]));
            let mut renewed = false;
            for copy in copies.iter().filter_map(|p| SignIn::copy(p)) {
                if copy.renews(&newest, refused) {
                    newest = copy;
                    renewed = true;
                }
            }
            // What a put displaced can be newer still: the CLI wrote it in between.
            let mut again = renewed && put(self.login, &newest, refused)?;
            if !newest.present() {
                return Ok(());
            }
            for dir in &bindings {
                match put(dir, &newest, refused) {
                    Ok(displaced) => again |= displaced,
                    Err(e) => tracing::warn!("a binding's copy of the sign-in: {e}"),
                }
            }
            if !again {
                break;
            }
        }
        Ok(())
    }

    /// Whether the login's sign-in ends within `renew_before` of `now` and can be renewed.
    fn due(&self, cfg: &Config, now: i64) -> bool {
        let before = i64::try_from(cfg.renew_before.as_millis()).unwrap_or(i64::MAX);
        self.own().is_some_and(|s| {
            s.renewable()
                && s.ends().is_some_and(|e| e.saturating_sub(now) <= before)
                && s.refresh_id() != self.refused()
        })
    }

    /// Have the CLI renew the login, in a directory of its own: a refusal clears the copy
    /// that the CLI was given, and an unreachable vendor leaves it as it was. The copy
    /// says that it has ended, or the CLI would not renew it yet.
    async fn renew(&self, cfg: &Config) -> io::Result<()> {
        let Some(old) = self.own() else {
            return Ok(());
        };
        let dir = self.login.join(RENEWAL);
        remove(&dir)?;
        private_dir(&dir)?;
        let mut value = old.value.clone();
        value["claudeAiOauth"]["expiresAt"] = 1.into();
        write_new(&dir.join(FILE), &serde_json::to_vec(&value)?)?;
        let src = Sources {
            claude: &cfg.program,
            env: &cfg.env,
            dir: &dir,
            timeout: cfg.usage_timeout,
        };
        let ran = run_claude(&src, &["auth", "status"]).await;
        let cleared = SignIn::copy(&dir.join(FILE)).is_some_and(|s| !s.renewable());
        // On an error the directory stays, and the next command gathers from it.
        self.gather()?;
        if self.own().and_then(|s| s.refresh_id()) == old.refresh_id() {
            if cleared {
                tracing::warn!("the vendor refused to renew the login's sign-in");
                let id = old.refresh_id().unwrap_or_default();
                std::fs::write(self.login.join(REFUSED), id)?;
            } else {
                let why = ran
                    .err()
                    .map_or("the CLI renewed nothing".into(), |s| s.why);
                tracing::warn!("the login's sign-in was not renewed: {why}");
            }
        }
        remove(&dir)
    }
}

/// Gather the login's newest sign-in, and renew it where it ends within `renew_before` of
/// `now` (milliseconds since 1970).
pub async fn settle(cfg: &Config, login: &Path, now: i64) -> io::Result<()> {
    let held = Held::lock(login)?;
    held.gather()?;
    if held.due(cfg, now) {
        held.renew(cfg).await?;
    }
    Ok(())
}

/// Only [`Held::gather`], under the lock.
pub fn gather(login: &Path) -> io::Result<()> {
    Held::lock(login)?.gather()
}

/// The time that [`settle`] takes.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Put `new` in `dir` in one step. `true`: the copy that it took the place of renews `new`,
/// and is kept as [`PART`].
fn put(dir: &Path, new: &SignIn, refused: Option<&str>) -> io::Result<bool> {
    let (file, part) = (dir.join(FILE), dir.join(PART));
    if SignIn::copy(&file).is_some_and(|c| c.bytes == new.bytes) {
        remove(&part)?;
        return Ok(false);
    }
    remove(&part)?;
    write_new(&part, &new.bytes)?;
    match renameat_with(CWD, &part, CWD, &file, RenameFlags::EXCHANGE) {
        Ok(()) => {}
        // Nothing is there yet, or the file system cannot exchange.
        Err(_) => std::fs::rename(&part, &file)?,
    }
    if SignIn::copy(&part).is_some_and(|c| c.renews(new, refused)) {
        return Ok(true);
    }
    remove(&part)?;
    Ok(false)
}

/// A file that was not there, for this user alone, and on the disk before it is used.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Remove what is at `path`, whatever a worker put there.
fn remove(path: &Path) -> io::Result<()> {
    let gone = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        gone => gone,
    }
}

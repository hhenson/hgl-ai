//! What `[console.sign_in] dir` holds: the cookie key, the passkeys in v2's format, and the
//! sign-outs. Both lists are read again at each use, so a passkey that is removed, by the
//! command or by hand, is out at once, and so is a session that the command revokes. An edit
//! by hand takes no turn ([`turn`]): a sign-in at the same moment can write back what it
//! removed.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use webauthn_rs::prelude::{CredentialID, Passkey, Uuid};

use super::auth::{AuthError, SESSIONS, Session, random_hex};

const PASSKEYS: &str = "passkeys.json";
const SIGNED_OUT: &str = "signed-out.json";
const COOKIE_KEY: &str = "cookie.key";
const SIGNED_OUT_GEN: &str = "gen";
const SIGNED_OUT_ALL: &str = "all";
const SIGNED_OUT_USER: &str = "user:";

fn user_cutoff_key(user: &str) -> String {
    format!("{SIGNED_OUT_USER}{}", user.to_lowercase())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredPasskey {
    pub passkey: Passkey,
    pub added_at: String,
    #[serde(default)]
    pub last_used: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredUser {
    /// The user's key (email).
    pub user: String,
    pub uuid: Uuid,
    pub passkeys: Vec<StoredPasskey>,
}

/// `<dir>/passkeys.json` (mode 0600): each user's passkeys.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Store {
    pub users: Vec<StoredUser>,
}

impl Store {
    /// Whether `user` has the passkey with this [`passkey_id`].
    pub fn has(&self, user: &str, id: &str) -> bool {
        let mut own = self.users.iter().filter(|u| u.user == user);
        own.any(|u| {
            u.passkeys
                .iter()
                .any(|p| passkey_id(p.passkey.cred_id()) == id)
        })
    }
}

/// The short name of a passkey, for a session, a list and a removal.
pub(super) fn passkey_id(id: &CredentialID) -> String {
    hex::encode(&Sha256::digest(id.as_slice())[..8])
}

fn setup(path: &Path, e: impl std::fmt::Display) -> AuthError {
    AuthError::Setup(format!("{}: {e}", path.display()))
}

/// Write `data` to `path` atomically with mode 0600, for the owner of its directory: root
/// may remove a passkey, and the service has to read the file after that.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let file = {
        use std::io::Write as _;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown};
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        if let Some(dir) = path.parent() {
            let dir = std::fs::metadata(dir)?;
            if dir.uid() != file.metadata()?.uid() {
                fchown(&file, Some(dir.uid()), Some(dir.gid()))?;
            }
        }
    }
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Refuse what group or others may open: who can write there lets himself in.
fn private(path: &Path) -> Result<(), AuthError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let m = std::fs::metadata(path)
            .map_err(|e| setup(path, e))?
            .permissions()
            .mode();
        if m & 0o077 != 0 {
            return Err(AuthError::Setup(format!(
                "{}: mode {:o} is open to group or others; a secret needs 0600, its directory 0700",
                path.display(),
                m & 0o777
            )));
        }
    }
    Ok(())
}

/// A secret file: trimmed content, refused when group or others may read it.
pub fn read_secret(path: &Path) -> Result<String, AuthError> {
    private(path)?;
    let s = std::fs::read_to_string(path).map_err(|e| setup(path, e))?;
    let s = s.trim().to_string();
    if s.is_empty() {
        return Err(AuthError::Setup(format!("{} is empty", path.display())));
    }
    Ok(s)
}

/// The login that this process acts as. Not the owner of `/proc/self`: that is root for a
/// process that cannot be dumped.
#[cfg(unix)]
fn own_login() -> Result<u32, AuthError> {
    let status = Path::new("/proc/self/status");
    let text = std::fs::read_to_string(status).map_err(|e| setup(status, e))?;
    effective(&text).ok_or_else(|| setup(status, "it does not name this process's login"))
}

/// The second figure of `Uid:`, after the real one.
#[cfg(unix)]
fn effective(status: &str) -> Option<u32> {
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    ids.split_whitespace().nth(1)?.parse().ok()
}

/// Why the host file does not count for who may sign in.
#[derive(Debug, thiserror::Error)]
#[error("{why}")]
pub(crate) struct Unguarded {
    why: AuthError,
    /// Others can change it. Else it could not be looked at.
    pub open: bool,
}

impl From<AuthError> for Unguarded {
    fn from(why: AuthError) -> Self {
        Self { why, open: false }
    }
}

impl From<Unguarded> for AuthError {
    fn from(e: Unguarded) -> Self {
        e.why
    }
}

/// Who can change the host file can name himself in `users`, or give a provider's address
/// of his own. So it, and each directory and link on the way to it, belong to root or to
/// this login, and nobody else may write there. Root, who removes a passkey, may read any.
///
/// Only `top` and what lies below it are judged; `top` is a path without links. The console
/// always gives the root ([`crate::settings::Live::at`]), a test its own directory.
#[cfg(unix)]
pub(crate) fn guarded(top: &Path, host_file: &Path) -> Result<(), Unguarded> {
    use std::{ffi::OsString, os::unix::fs::MetadataExt as _, path::Component};
    /// As many links as Linux follows.
    const LINKS: u32 = 40;
    // The last part first, so that a link's target takes the link's place.
    let parts = |path: &Path| -> Vec<OsString> {
        path.components()
            .rev()
            .filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir))
            .map(|c| c.as_os_str().to_owned())
            .collect()
    };
    let open = |path: &Path, why: &str| Unguarded {
        why: setup(path, why),
        open: true,
    };
    let by_mode = |path: &Path, mode: u32| {
        let mode = mode & 0o7777;
        let why = format!("mode {mode:o} lets group or others change who may sign in");
        open(path, &why)
    };
    let judged = |path: &Path| path.starts_with(top);
    let own = own_login()?;
    let named = std::path::absolute(host_file).map_err(|e| setup(host_file, e))?;
    let (mut at, mut left, mut links) = (PathBuf::from("/"), parts(&named), 0);
    while let Some(part) = left.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        let dir = std::fs::metadata(&at).map_err(|e| setup(&at, e))?;
        let m = std::fs::symlink_metadata(&next).map_err(|e| setup(&next, e))?;
        // In a directory such as /tmp nobody can replace another's directory.
        let kept = dir.mode() & 0o1000 != 0 && m.is_dir();
        if judged(&at) && dir.mode() & 0o022 != 0 && !kept {
            return Err(by_mode(&at, dir.mode()));
        }
        if judged(&next) && ![0, own].contains(&m.uid()) && own != 0 {
            return Err(open(
                &next,
                "its owner, neither root nor the console's login, can change who may sign in",
            ));
        }
        if m.is_symlink() {
            links += 1;
            if links > LINKS {
                return Err(setup(&named, "too many links").into());
            }
            let target = std::fs::read_link(&next).map_err(|e| setup(&next, e))?;
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            left.extend(parts(&target));
        } else {
            at = next;
        }
    }
    let m = std::fs::metadata(&at).map_err(|e| setup(&at, e))?;
    if judged(&at) && m.mode() & 0o022 != 0 {
        return Err(by_mode(&at, m.mode()));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn guarded(_: &Path, _: &Path) -> Result<(), Unguarded> {
    Ok(())
}

/// A private file's text as it is now; none where there is no file.
fn text_of(path: &Path) -> Result<String, AuthError> {
    if path.try_exists().map_err(|e| setup(path, e))? {
        read_secret(path)
    } else {
        Ok(String::new())
    }
}

/// The service and a command take turns by a lock on `dir`, so neither writes back what the
/// other changed. It ends with the value.
fn turn(dir: &Path) -> Result<std::fs::File, AuthError> {
    let turn = std::fs::File::open(dir).map_err(|e| setup(dir, e))?;
    turn.lock().map_err(|e| setup(dir, e))?;
    Ok(turn)
}

/// Each session that was signed out, by its key on the hub, until it would have ended.
/// Bulk revocations (`--user`, `--all`) also advance a monotonic generation `gen` and record
/// `user:<email>` or `all` at that generation: any session whose `rev_gen` is below that
/// cutoff is signed out, including one not yet written to the hub, while logins after the
/// revocation get the new `gen` even in the same second.
type SignedOut = BTreeMap<String, i64>;

fn signed_out(path: &Path, text: &str) -> Result<SignedOut, AuthError> {
    if text.is_empty() {
        return Ok(SignedOut::new());
    }
    serde_json::from_str(text).map_err(|e| setup(path, e))
}

/// Keep in `dir` that `session` was signed out, whether or not the hub hears of it. A
/// service that runs on `dir` takes it at its next look. It makes no `dir`.
pub(super) fn sign_out(dir: &Path, session: &str, until: i64, now: i64) -> Result<(), AuthError> {
    let _turn = turn(dir)?;
    private(dir)?;
    let path = dir.join(SIGNED_OUT);
    let mut out = signed_out(&path, &text_of(&path)?)?;
    out.retain(|k, until| !k.starts_with(SESSIONS) || *until > now);
    out.insert(session.to_owned(), until);
    let text = serde_json::to_vec_pretty(&out).map_err(|e| setup(&path, e))?;
    write_private(&path, &text).map_err(|e| setup(&path, e))
}

/// Record a bulk revocation cutoff generation in `dir` for `user` (or all users when `None`),
/// so a running console rejects matching in-memory sessions created before this revocation
/// even before they are written to the hub, while later logins proceed in the same second.
/// Returns the recorded cutoff generation. It makes no `dir`.
pub(super) fn sign_out_scope(dir: &Path, user: Option<&str>, now: i64) -> Result<i64, AuthError> {
    let _turn = turn(dir)?;
    private(dir)?;
    let path = dir.join(SIGNED_OUT);
    let mut out = signed_out(&path, &text_of(&path)?)?;
    out.retain(|k, until| !k.starts_with(SESSIONS) || *until > now);
    let current = out
        .iter()
        .filter(|(k, _)| !k.starts_with(SESSIONS))
        .map(|(_, &v)| v)
        .max()
        .unwrap_or(0);
    let next = current.saturating_add(1);
    out.insert(SIGNED_OUT_GEN.to_owned(), next);
    let key = match user {
        Some(user) => user_cutoff_key(user),
        None => SIGNED_OUT_ALL.to_owned(),
    };
    out.insert(key, next);
    let text = serde_json::to_vec_pretty(&out).map_err(|e| setup(&path, e))?;
    write_private(&path, &text).map_err(|e| setup(&path, e))?;
    Ok(next)
}

/// The passkeys, with the text that they were read from.
#[derive(Default)]
struct Kept {
    text: String,
    store: Store,
}

pub(super) struct Files {
    pub dir: PathBuf,
    pub key: Vec<u8>,
    kept: Mutex<Kept>,
    /// The sign-outs, with the text that they were read from.
    signed_out: Mutex<(String, SignedOut)>,
}

impl Files {
    pub fn open(dir: &Path) -> Result<Files, AuthError> {
        let mut make = std::fs::DirBuilder::new();
        make.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
        make.create(dir).map_err(|e| setup(dir, e))?;
        private(dir)?;
        let key_path = dir.join(COOKIE_KEY);
        let key = match read_secret(&key_path) {
            Ok(k) => hex::decode(k).map_err(|e| setup(&key_path, e))?,
            Err(_) if !key_path.exists() => {
                let k = random_hex();
                write_private(&key_path, format!("{k}\n").as_bytes())
                    .map_err(|e| setup(&key_path, e))?;
                hex::decode(k).expect("hex")
            }
            Err(e) => return Err(e),
        };
        let files = Files {
            dir: dir.to_owned(),
            key,
            kept: Mutex::default(),
            signed_out: Mutex::default(),
        };
        files.readable()?;
        Ok(files)
    }

    /// Whether both lists can be read now. While one cannot, no session holds.
    pub fn readable(&self) -> Result<(), AuthError> {
        drop(self.kept()?);
        self.signed_out().map(drop)
    }

    /// The passkeys as the file has them now. One that cannot be read lets nobody in.
    fn kept(&self) -> Result<MutexGuard<'_, Kept>, AuthError> {
        let path = self.dir.join(PASSKEYS);
        let mut kept = self.kept.lock().expect("passkeys");
        private(&self.dir)?;
        let text = text_of(&path)?;
        if text != kept.text {
            let store = if text.is_empty() {
                Store::default()
            } else {
                serde_json::from_str(&text).map_err(|e| setup(&path, e))?
            };
            *kept = Kept { text, store };
        }
        Ok(kept)
    }

    pub fn store(&self) -> Result<Store, AuthError> {
        Ok(self.kept()?.store.clone())
    }

    /// Change the passkeys as the file has them now, in turn with a command.
    pub fn change<T>(
        &self,
        act: impl FnOnce(&mut Store) -> Result<T, AuthError>,
    ) -> Result<T, AuthError> {
        let _turn = turn(&self.dir)?;
        let mut kept = self.kept()?;
        let mut store = kept.store.clone();
        let done = act(&mut store)?;
        let path = self.dir.join(PASSKEYS);
        let text = serde_json::to_string_pretty(&store).map_err(|e| setup(&path, e))?;
        write_private(&path, text.as_bytes()).map_err(|e| setup(&path, e))?;
        *kept = Kept { text, store };
        Ok(done)
    }

    pub fn known(&self) -> Result<Vec<Known>, AuthError> {
        let store = self.store()?;
        let of = |u: &StoredUser| -> Vec<Known> {
            let own = u.passkeys.iter();
            own.map(|p| known(&u.user, p)).collect()
        };
        Ok(store.users.iter().flat_map(of).collect())
    }

    /// Remove the passkey `id` of a user whom `whose` takes.
    pub fn remove(&self, id: &str, whose: impl Fn(&str) -> bool) -> Result<Known, AuthError> {
        self.change(|store| {
            for u in store.users.iter_mut().filter(|u| whose(&u.user)) {
                let at = |p: &StoredPasskey| passkey_id(p.passkey.cred_id()) == id;
                if let Some(i) = u.passkeys.iter().position(at) {
                    return Ok(known(&u.user, &u.passkeys.remove(i)));
                }
            }
            Err(AuthError::Bad(format!("no passkey {id}")))
        })
    }

    /// The sign-outs as the file has them now.
    fn signed_out(&self) -> Result<MutexGuard<'_, (String, SignedOut)>, AuthError> {
        let path = self.dir.join(SIGNED_OUT);
        let mut out = self.signed_out.lock().expect("sign-outs");
        private(&self.dir)?;
        let text = text_of(&path)?;
        if text != out.0 {
            let read = signed_out(&path, &text)?;
            *out = (text, read);
        }
        Ok(out)
    }

    /// The current bulk revocation generation, stamped on each new session.
    pub fn revocation_gen(&self) -> Result<i64, AuthError> {
        let out = self.signed_out()?;
        Ok(out.1.get(SIGNED_OUT_GEN).copied().unwrap_or(0))
    }

    /// Whether `session` (at `key`) was signed out directly or by a `--user` / `--all` cutoff.
    pub fn is_signed_out(&self, key: &str, session: &Session) -> Result<bool, AuthError> {
        let out = self.signed_out()?;
        if out.1.contains_key(key) {
            return Ok(true);
        }
        let at = out.1.get(SIGNED_OUT_ALL).copied();
        if at.is_some_and(|at| session.rev_gen < at) {
            return Ok(true);
        }
        let user_key = user_cutoff_key(&session.user);
        let at = out.1.get(&user_key).copied();
        Ok(at.is_some_and(|at| session.rev_gen < at))
    }

    /// [`sign_out`] in this directory.
    pub fn sign_out(&self, session: &str, until: i64, now: i64) -> Result<(), AuthError> {
        sign_out(&self.dir, session, until, now)
    }
}

/// A passkey as `hgl-ai console passkeys` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Known {
    pub id: String,
    pub user: String,
    pub added_at: String,
    pub last_used: Option<String>,
}

fn known(user: &str, p: &StoredPasskey) -> Known {
    Known {
        id: passkey_id(p.passkey.cred_id()),
        user: user.to_owned(),
        added_at: p.added_at.clone(),
        last_used: p.last_used.clone(),
    }
}

/// For a command: `dir` as the service made it.
fn made(dir: &Path) -> Result<Files, AuthError> {
    if !dir.join(PASSKEYS).try_exists().map_err(|e| setup(dir, e))? {
        return Err(setup(dir, "no passkey was registered there"));
    }
    Files::open(dir)
}

/// How many passkeys `dir` holds, or why the service cannot use it. It writes nothing, and
/// a file that the service has yet to make is no fault.
pub(crate) fn look(dir: &Path) -> Result<usize, AuthError> {
    private(dir)?;
    let key = dir.join(COOKIE_KEY);
    hex::decode(text_of(&key)?).map_err(|e| setup(&key, e))?;
    let files = Files {
        dir: dir.to_owned(),
        key: Vec::new(),
        kept: Mutex::default(),
        signed_out: Mutex::default(),
    };
    files.readable()?;
    Ok(files.known()?.len())
}

/// The passkeys in `dir`, each user's in the order in which they were added.
pub fn passkeys(dir: &Path) -> Result<Vec<Known>, AuthError> {
    made(dir)?.known()
}

/// Remove a passkey. The service needs no restart, and the sessions of it are over.
pub fn remove_passkey(dir: &Path, id: &str) -> Result<Known, AuthError> {
    made(dir)?.remove(id, |_| true)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::*;
    use crate::signin::below_open;

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn secrets_need_mode_600() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s");
        fs::write(&p, "x\n").unwrap();
        chmod(&p, 0o644);
        assert!(read_secret(&p).unwrap_err().to_string().contains("0600"));
        chmod(&p, 0o600);
        assert_eq!(read_secret(&p).unwrap(), "x");
    }

    #[test]
    fn a_host_file_that_others_can_change_is_refused() {
        let (_open, top) = below_open();
        let (etc, far) = (top.join("etc"), top.join("far"));
        for dir in [&etc, &far] {
            fs::create_dir(dir).unwrap();
            chmod(dir, 0o755);
        }
        let (file, link) = (far.join("host.toml"), etc.join("host.toml"));
        fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        // Others may read it.
        chmod(&file, 0o644);
        guarded(&top, &link).unwrap();
        for (path, mode) in [(&file, 0o664), (&file, 0o646), (&far, 0o775), (&etc, 0o757)] {
            let before = fs::metadata(path).unwrap().permissions();
            chmod(path, mode);
            let e = guarded(&top, &link).unwrap_err().to_string();
            assert!(e.contains("change who may sign in"), "{e}");
            fs::set_permissions(path, before).unwrap();
        }
        guarded(&top, &link).unwrap();
    }

    #[test]
    fn each_link_and_directory_on_the_way_to_the_host_file_counts() {
        use std::os::unix::fs::symlink;
        let (_open, top) = below_open();
        let at = |name: &str| top.join(name);
        for dir in ["etc", "mid", "mid/deep", "top", "top/far"] {
            fs::create_dir(at(dir)).unwrap();
            chmod(&at(dir), 0o755);
        }
        fs::write(at("top/far/host.toml"), "").unwrap();
        chmod(&at("top/far/host.toml"), 0o644);
        // One link leads to the next, by a relative way too, and one is to a directory.
        symlink(at("mid/deep/host.toml"), at("etc/host.toml")).unwrap();
        symlink("../way/host.toml", at("mid/deep/host.toml")).unwrap();
        symlink("../top/far", at("mid/way")).unwrap();
        let link = at("etc/host.toml");
        guarded(&top, &link).unwrap();
        for open in ["etc", "mid", "mid/deep", "top", "top/far"] {
            chmod(&at(open), 0o775);
            let e = guarded(&top, &link).unwrap_err().to_string();
            let named = format!("{}: mode 775", at(open).canonicalize().unwrap().display());
            assert!(e.starts_with(&named), "{open}: {e}");
            chmod(&at(open), 0o755);
        }
        // Like /tmp: a directory in it stays another's, but a link or a file does not count.
        chmod(&at("top"), 0o1777);
        guarded(&top, &link).unwrap();
        chmod(&at("etc"), 0o1777);
        assert!(guarded(&top, &link).is_err());
        chmod(&at("etc"), 0o755);

        symlink("round", at("etc/round")).unwrap();
        let e = guarded(&top, &at("etc/round")).unwrap_err();
        assert!(!e.open && e.to_string().contains("too many links"), "{e}");
    }

    #[test]
    fn the_login_is_the_one_that_the_process_acts_as() {
        let status = "Name:\tconsole\nUid:\t1000\t1001\t1002\t1003\nGid:\t7\t7\t7\t7\n";
        assert_eq!(effective(status), Some(1001));
        assert_eq!(effective("Name:\tconsole\n"), None);
        // A file that this process makes is its own.
        let made = tempfile::NamedTempFile::new().unwrap();
        let uid = std::os::unix::fs::MetadataExt::uid(&made.as_file().metadata().unwrap());
        assert_eq!(own_login().unwrap(), uid);
    }
}

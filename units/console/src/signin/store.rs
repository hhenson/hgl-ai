//! What `[console.sign_in] dir` holds: the cookie key, the passkeys in v2's format, and the
//! sign-outs. The passkeys are read again at each use, so one that is removed, by the
//! command or by hand, is out at once.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use webauthn_rs::prelude::{CredentialID, Passkey, Uuid};

use super::auth::{AuthError, random_hex};

const PASSKEYS: &str = "passkeys.json";
const SIGNED_OUT: &str = "signed-out.json";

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

/// Who can change the host file can name himself in `users`, or give a provider's address
/// of his own. So it, its directory and what a link leads to belong to root or to this
/// login, and nobody else may write there. Root, who removes a passkey, may read any.
#[cfg(unix)]
pub(crate) fn guarded(host_file: &Path) -> Result<(), AuthError> {
    use std::os::unix::fs::MetadataExt as _;
    // Owned by the login that this process acts as.
    let this = Path::new("/proc/self");
    let own = std::fs::metadata(this).map_err(|e| setup(this, e))?.uid();
    let named = std::path::absolute(host_file).map_err(|e| setup(host_file, e))?;
    let real = named.canonicalize().map_err(|e| setup(&named, e))?;
    for path in [named.parent(), Some(&real), real.parent()]
        .into_iter()
        .flatten()
    {
        let m = std::fs::metadata(path).map_err(|e| setup(path, e))?;
        if m.mode() & 0o022 != 0 {
            let why = format!(
                "mode {:o} lets group or others change who may sign in",
                m.mode() & 0o777
            );
            return Err(setup(path, why));
        }
        if ![0, own].contains(&m.uid()) && own != 0 {
            return Err(setup(
                path,
                "its owner, neither root nor the console's login, can change who may sign in",
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn guarded(_: &Path) -> Result<(), AuthError> {
    Ok(())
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
    /// Each session that was signed out, by its key on the hub, until it would have ended.
    signed_out: Mutex<BTreeMap<String, i64>>,
}

impl Files {
    pub fn open(dir: &Path) -> Result<Files, AuthError> {
        let mut make = std::fs::DirBuilder::new();
        make.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
        make.create(dir).map_err(|e| setup(dir, e))?;
        private(dir)?;
        let key_path = dir.join("cookie.key");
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
        let out = dir.join(SIGNED_OUT);
        let signed_out = if out.exists() {
            serde_json::from_str(&read_secret(&out)?).map_err(|e| setup(&out, e))?
        } else {
            BTreeMap::new()
        };
        let files = Files {
            dir: dir.to_owned(),
            key,
            kept: Mutex::default(),
            signed_out: Mutex::new(signed_out),
        };
        files.store()?;
        Ok(files)
    }

    /// The passkeys as the file has them now. One that cannot be read lets nobody in.
    fn kept(&self) -> Result<MutexGuard<'_, Kept>, AuthError> {
        let path = self.dir.join(PASSKEYS);
        let mut kept = self.kept.lock().expect("passkeys");
        private(&self.dir)?;
        let text = if path.try_exists().map_err(|e| setup(&path, e))? {
            read_secret(&path)?
        } else {
            String::new()
        };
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

    /// Change the passkeys as the file has them now. The service and the command take
    /// turns by a lock on `dir`, so neither writes back what the other removed.
    pub fn change<T>(
        &self,
        act: impl FnOnce(&mut Store) -> Result<T, AuthError>,
    ) -> Result<T, AuthError> {
        let turn = std::fs::File::open(&self.dir).map_err(|e| setup(&self.dir, e))?;
        turn.lock().map_err(|e| setup(&self.dir, e))?;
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

    pub fn is_signed_out(&self, session: &str) -> bool {
        let out = self.signed_out.lock().expect("sign-outs");
        out.contains_key(session)
    }

    /// Keep that `session` was signed out, whether or not the hub hears of it before the
    /// service ends.
    pub fn sign_out(&self, session: &str, until: i64, now: i64) -> Result<(), AuthError> {
        let path = self.dir.join(SIGNED_OUT);
        let mut out = self.signed_out.lock().expect("sign-outs");
        out.retain(|_, until| *until > now);
        out.insert(session.to_owned(), until);
        let text = serde_json::to_vec_pretty(&*out).map_err(|e| setup(&path, e))?;
        write_private(&path, &text).map_err(|e| setup(&path, e))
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
        let d = tempfile::tempdir().unwrap();
        let (etc, far) = (d.path().join("etc"), d.path().join("far"));
        for dir in [&etc, &far] {
            fs::create_dir(dir).unwrap();
            chmod(dir, 0o755);
        }
        let (file, link) = (far.join("host.toml"), etc.join("host.toml"));
        fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        // Others may read it.
        chmod(&file, 0o644);
        guarded(&link).unwrap();
        for (path, mode) in [(&file, 0o664), (&file, 0o646), (&far, 0o775), (&etc, 0o757)] {
            let before = fs::metadata(path).unwrap().permissions();
            chmod(path, mode);
            let e = guarded(&link).unwrap_err().to_string();
            assert!(e.contains("change who may sign in"), "{e}");
            fs::set_permissions(path, before).unwrap();
        }
        guarded(&link).unwrap();
    }
}

//! One sign-in for all the bindings of the native login, after seat-claude's `renewal`
//! (hgl-ai#3797, #3826, #3835).
//!
//! Kimi Code (2.8.1, `packages/oauth/src/oauth-manager.ts`) renews a sign-in when half of
//! its life is over, writes the new one beside `credentials/<name>.json` and renames it
//! into place. A link there is replaced, not followed, and the renewal can use the old
//! refresh token up. `cap` lets a run write its binding's directory alone and grants this
//! adaptor no read of the native login. Hence:
//!
//! - Each binding holds a copy of the native `config.toml` and credential. The copy says
//!   no life (`expires_in` 0), so that the CLI of a worker renews it only in its last
//!   5 minutes, and a command here comes first.
//! - A newer sign-in in a binding is only an offer: a worker can write anything there. The
//!   vendor renews it here, outside the sandbox, and names its account. Only that of the
//!   login's own account becomes the login's.
//! - [`settle`] takes the offers, renews a login that is due, and gives the result to every
//!   binding. A running CLI reads its file again before each request.
//! - A person signs in in a directory apart ([`Staged`]), which [`signed_in`] installs.
//!
//! All of it is under one lock per login. `where`, `usage` and `forget` do it, and `run`
//! where it has no sandbox. No message here holds anything of a sign-in.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_kit::adaptor::stamp::sha256_hex;
use serde_json::{Map, Value};

use super::session::transaction::remove;
use super::{Config, auth};

/// A sign-in is renewed at the latest this long before its end, in seconds: the bridge
/// reads the usage every 15 minutes, and the CLI of a worker renews in the last 5.
const RENEW_LEAST: i64 = 20 * 60;
/// The end that a copy is given to be renewed at once. The CLI takes 0 for no end.
const ENDED: i64 = 1;

const LOCK: &str = ".renewal.lock";
/// The CLI's home for a renewal of the login's own sign-in.
const RENEWAL: &str = "renewal";
/// The same for an offer. What the vendor renewed stays there until it has an account.
const OFFER: &str = "renewal.offer";
/// Offers of forgotten bindings that the vendor has not answered for.
const LEFT: &str = "renewal.left";
/// The account that the login is bound to and the refresh token it had then, as hashes.
const ACCOUNT: &str = ".renewal.account";
/// The hashes of the refresh tokens that the vendor refused or that are used up.
const REFUSED: &str = ".renewal.refused";
/// The start of the name of a directory where a person signs in.
const STAGED: &str = "sign-in.";
/// Held while such a directory is made.
const STAGING_LOCK: &str = ".sign-in.lock";

/// What only the vendor can say. The tests have one of their own.
pub(super) trait Vendor {
    /// Have the CLI renew the sign-in in the home `home`, if it can.
    async fn renew(&self, home: &Path) -> Result<(), String>;
    /// The fingerprint of the account of the access token `token`.
    async fn account(&self, config: &[u8], token: &str) -> Result<String, String>;
}

/// One sign-in, whole. It has no `Debug`, so that it is never printed.
#[derive(Clone)]
struct SignIn(Map<String, Value>);

impl SignIn {
    fn read(path: &Path) -> Option<Self> {
        match serde_json::from_slice(&auth::read(path)?).ok()? {
            Value::Object(fields) => Some(SignIn(fields)),
            _ => None,
        }
    }

    fn token(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)?
            .as_str()
            .filter(|token| !token.trim().is_empty())
    }

    fn access(&self) -> Option<&str> {
        self.token("access_token")
    }

    fn seconds(&self, key: &str) -> i64 {
        self.0.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    /// When the access token ends, in seconds since 1970.
    fn ends(&self) -> i64 {
        self.seconds("expires_at")
    }

    fn renewable(&self) -> bool {
        self.access().is_some() && self.token("refresh_token").is_some()
    }

    fn id(&self) -> Option<String> {
        self.token("refresh_token")
            .map(|token| sha256_hex(token.as_bytes()))
    }

    /// Whether this says that it is a renewal of `old`, which used its refresh token up.
    fn says_newer(&self, old: &SignIn) -> bool {
        self.renewable() && self.ends() > old.ends().max(ENDED) && self.id() != old.id()
    }

    /// Whether this, which the vendor gave, is later than `old`.
    fn follows(&self, old: &SignIn) -> bool {
        self.id() != old.id() && self.ends() >= old.ends()
    }

    /// The known fields alone, by their types: a worker can have written the rest.
    fn known(&self) -> Self {
        let text = ["access_token", "refresh_token", "scope", "token_type"];
        let number = ["expires_at", "expires_in"];
        SignIn(
            self.0
                .iter()
                .filter(|(k, v)| {
                    text.contains(&k.as_str()) && v.is_string()
                        || number.contains(&k.as_str()) && v.is_i64()
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    fn with(&self, key: &str, value: i64) -> Self {
        let mut fields = self.0.clone();
        fields.insert(key.into(), value.into());
        SignIn(fields)
    }

    fn bytes(&self) -> Vec<u8> {
        Value::Object(self.0.clone()).to_string().into_bytes()
    }
}

/// The native login as it is now.
struct Own {
    config: Vec<u8>,
    /// The credential's file name.
    file: String,
    sign_in: SignIn,
}

/// What came of a renewal.
enum Outcome {
    /// The new sign-in is in the directory of the renewal.
    Renewed(SignIn),
    Refused,
    /// The vendor did not say.
    Unknown,
}

/// The login's lock, held until this is dropped.
pub struct Held<'a> {
    cfg: &'a Config,
    login: &'a Path,
    _lock: File,
}

impl<'a> Held<'a> {
    /// Wait for the lock. In a run's sandbox it cannot be opened (`PermissionDenied`).
    pub fn lock(cfg: &'a Config, login: &'a Path) -> io::Result<Self> {
        let file = lock_file(&login.join(LOCK), true)?;
        file.lock()?;
        Ok(Held {
            cfg,
            login,
            _lock: file,
        })
    }

    fn native(&self) -> PathBuf {
        self.cfg.home.join(auth::NATIVE)
    }

    /// `None`: the login is signed out.
    fn own(&self) -> io::Result<Option<Own>> {
        let native = self.native();
        let Some(file) = auth::active(&native, self.cfg.managed())? else {
            return Ok(None);
        };
        let config = auth::read(&native.join(auth::CONFIG_FILE));
        let sign_in = SignIn::read(&native.join(auth::CREDENTIALS_DIR).join(&file));
        Ok(config.zip(sign_in).map(|(config, sign_in)| Own {
            config,
            file,
            sign_in,
        }))
    }

    pub fn is_signed_in(&self) -> bool {
        self.own().is_ok_and(|own| own.is_some())
    }

    /// Whether the vendor refused to renew the login's own sign-in.
    pub fn is_refused(&self) -> bool {
        let id = self.own().ok().flatten().and_then(|own| own.sign_in.id());
        id.is_some_and(|id| self.refused().contains(&id))
    }

    /// Make `new` the login's, unless a person signed it in anew since `own` was read.
    fn put(&self, own: &mut Own, new: SignIn) -> io::Result<()> {
        let file = self.native().join(auth::CREDENTIALS_DIR).join(&own.file);
        if SignIn::read(&file).is_none_or(|now| now.id() != own.sign_in.id()) {
            return Err(io::Error::other("the login changed meanwhile"));
        }
        let bound = self.record().filter(|(_, id)| *id == own.sign_in.id());
        replace(&file, &new.bytes())?;
        if let Some((account, _)) = bound {
            self.bind(&account, &new)?;
        }
        own.sign_in = new;
        Ok(())
    }

    /// The bound account and the hash of the refresh token that the login had then.
    fn record(&self) -> Option<(String, Option<String>)> {
        let text = String::from_utf8(auth::read(&self.login.join(ACCOUNT))?).ok()?;
        let (account, id) = text.trim_end().split_once('\n')?;
        Some((account.into(), Some(id.into())))
    }

    fn bind(&self, account: &str, sign_in: &SignIn) -> io::Result<()> {
        let text = format!("{account}\n{}\n", sign_in.id().unwrap_or_default());
        replace(&self.login.join(ACCOUNT), text.as_bytes())
    }

    /// The account of the login. No worker can write the native login, so one that a
    /// person signed in there by hand is bound anew. `None`: nobody can say yet.
    async fn account(&self, vendor: &impl Vendor, own: &Own) -> io::Result<Option<String>> {
        if let Some((account, id)) = self.record()
            && id == own.sign_in.id()
        {
            return Ok(Some(account));
        }
        let Some(token) = own.sign_in.access() else {
            return Ok(None);
        };
        match vendor.account(&own.config, token).await {
            Ok(account) => {
                self.bind(&account, &own.sign_in)?;
                Ok(Some(account))
            }
            Err(why) => {
                tracing::warn!("the login's account is not known yet: {why}");
                Ok(None)
            }
        }
    }

    fn refused(&self) -> BTreeSet<String> {
        let text = auth::read(&self.login.join(REFUSED)).unwrap_or_default();
        String::from_utf8_lossy(&text)
            .lines()
            .map(String::from)
            .collect()
    }

    /// Note that `sign_in` is no good, and drop the notes of those that are gone.
    fn refuse(&self, own: &Own, sign_in: &SignIn) -> io::Result<()> {
        let mut there: BTreeSet<_> = own.sign_in.id().into_iter().collect();
        for copy in self.copies(own)? {
            there.extend(copy.id());
        }
        let mut refused = self.refused();
        refused.retain(|id| there.contains(id));
        refused.extend(sign_in.id());
        let lines: String = refused.iter().map(|id| format!("{id}\n")).collect();
        replace(&self.login.join(REFUSED), lines.as_bytes())
    }

    /// The bindings' directories, without any link and the adaptor's own.
    fn bindings(&self) -> io::Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for entry in entries(&self.login.join("sessions"))? {
            if entry.file_type()?.is_dir()
                && !entry.file_name().as_encoded_bytes().starts_with(b".")
            {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }

    /// Every copy that a worker could write, and those of forgotten bindings.
    fn copies(&self, own: &Own) -> io::Result<Vec<SignIn>> {
        let mut copies: Vec<_> = self
            .bindings()?
            .iter()
            .filter_map(|dir| copy_of(dir, &own.file))
            .collect();
        for entry in entries(&self.login.join(LEFT))? {
            copies.extend(SignIn::read(&entry.path()));
        }
        Ok(copies)
    }

    fn is_offer(&self, own: &Own, copy: &SignIn) -> bool {
        copy.says_newer(&own.sign_in) && copy.id().is_some_and(|id| !self.refused().contains(&id))
    }

    /// Have the vendor renew what the bindings offer, the last to end first.
    async fn take_offers(&self, vendor: &impl Vendor, own: &mut Own) -> io::Result<()> {
        let Some(account) = self.account(vendor, own).await? else {
            return Ok(());
        };
        if !self.take_renewed(vendor, own, &account).await? {
            return Ok(());
        }
        let mut offers = self.copies(own)?;
        offers.retain(|copy| self.is_offer(own, copy));
        offers.sort_by_key(|offer| std::cmp::Reverse(offer.ends()));
        for offer in offers {
            // The one before it may have been the newer, or the same.
            if !self.is_offer(own, &offer) {
                continue;
            }
            match self.renew(vendor, own, &offer.known(), OFFER).await? {
                Outcome::Refused => {
                    tracing::warn!("the vendor refused a sign-in that a binding held");
                    self.refuse(own, &offer)?;
                }
                // This says nothing of the next one.
                Outcome::Unknown => {}
                Outcome::Renewed(_) => {
                    // Its refresh token is used up, whoever it belongs to.
                    self.refuse(own, &offer)?;
                    if !self.take_renewed(vendor, own, &account).await? {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Make what the vendor renewed of an offer the login's, where it is of its account.
    /// `false`: nobody can say yet, and it stays for the next command.
    async fn take_renewed(
        &self,
        vendor: &impl Vendor,
        own: &mut Own,
        account: &str,
    ) -> io::Result<bool> {
        let dir = self.login.join(OFFER);
        if let Some(new) = staged_in(&dir, &own.file)
            && new.follows(&own.sign_in)
        {
            match vendor
                .account(&own.config, new.access().unwrap_or_default())
                .await
            {
                Ok(its) if its == account => self.put(own, new)?,
                Ok(_) => tracing::warn!(
                    "refused a sign-in that a binding held: it is of another account than the login"
                ),
                Err(why) => {
                    tracing::warn!("a renewed sign-in waits for its account's name: {why}");
                    return Ok(false);
                }
            }
        }
        remove(&dir)?;
        Ok(true)
    }

    /// Have the CLI renew `sign_in` in the home `name`. It gets a copy that has ended, or it
    /// would not renew it yet. A refusal clears that copy; an unreachable vendor leaves it.
    async fn renew(
        &self,
        vendor: &impl Vendor,
        own: &Own,
        sign_in: &SignIn,
        name: &str,
    ) -> io::Result<Outcome> {
        let dir = self.login.join(name);
        remove(&dir)?;
        private_dir(&dir.join(auth::CREDENTIALS_DIR))?;
        replace(&dir.join(auth::CONFIG_FILE), &own.config)?;
        let file = dir.join(auth::CREDENTIALS_DIR).join(&own.file);
        replace(&file, &sign_in.with("expires_at", ENDED).bytes())?;
        let ran = vendor.renew(&dir).await;
        let outcome = match SignIn::read(&file) {
            Some(new) if new.renewable() && new.ends() > ENDED => return Ok(Outcome::Renewed(new)),
            Some(new) if new.access().is_none() => Outcome::Refused,
            _ => {
                let why = ran
                    .err()
                    .unwrap_or_else(|| "the CLI renewed nothing".into());
                tracing::warn!("a sign-in was not renewed: {why}");
                Outcome::Unknown
            }
        };
        remove(&dir)?;
        Ok(outcome)
    }

    /// What a stopped command had the vendor renew of the login's own sign-in.
    fn recover(&self, own: &mut Own) -> io::Result<()> {
        let dir = self.login.join(RENEWAL);
        if let Some(new) = staged_in(&dir, &own.file)
            && new.follows(&own.sign_in)
        {
            self.put(own, new)?;
        }
        remove(&dir)
    }

    async fn renew_own(&self, vendor: &impl Vendor, own: &mut Own, now: i64) -> io::Result<()> {
        let least = RENEW_LEAST.max(own.sign_in.seconds("expires_in") / 2);
        let due = own.sign_in.renewable()
            && own.sign_in.ends() > 0
            && own.sign_in.ends().saturating_sub(now) <= least;
        if !due || self.is_refused() {
            return Ok(());
        }
        match self.renew(vendor, own, &own.sign_in, RENEWAL).await? {
            Outcome::Renewed(new) => {
                self.put(own, new)?;
                remove(&self.login.join(RENEWAL))?;
                // The vendor would have refused that, had an offer been a renewal of it.
                for copy in self.copies(own)? {
                    if self.is_offer(own, &copy) {
                        tracing::warn!("dropped a sign-in that the vendor did not answer for");
                        self.refuse(own, &copy)?;
                    }
                }
            }
            Outcome::Refused => {
                tracing::warn!("the vendor refused to renew the login's sign-in");
                self.refuse(own, &own.sign_in)?;
            }
            Outcome::Unknown => {}
        }
        Ok(())
    }

    /// Give the login's sign-in to every binding but those that still offer their own. One
    /// that cannot be written is left for the next time.
    fn give(&self, own: &Own) -> io::Result<()> {
        for dir in self.bindings()? {
            let copy = copy_of(&dir, &own.file);
            if copy.is_some_and(|copy| !self.is_offer(own, &copy))
                && let Err(e) = super::session::place_credential(&dir, &own.file, &given(own))
            {
                tracing::warn!("a binding's copy of the sign-in: {e}");
            }
        }
        for entry in entries(&self.login.join(LEFT))? {
            if SignIn::read(&entry.path()).is_none_or(|copy| !self.is_offer(own, &copy)) {
                remove(&entry.path())?;
            }
        }
        Ok(())
    }

    /// Give the binding in `dir` the login's configuration and sign-in, or take both away
    /// where the login is signed out (#2806). `false`: it is.
    pub fn place(&self, dir: &super::session::Held) -> io::Result<bool> {
        let own = self.own()?;
        let Some(own) = own else {
            super::session::place_login(dir, None)?;
            return Ok(false);
        };
        if copy_of(dir, &own.file).is_some_and(|copy| self.is_offer(&own, &copy)) {
            return Ok(true);
        }
        super::session::place_login(dir, Some((&own.config, &own.file, &given(&own))))?;
        Ok(true)
    }

    /// Before the binding in `dir` goes: what it offers can be the only sign-in that still
    /// works, so that is kept until the vendor answers for it.
    pub fn save_offer(&self, dir: &Path) -> io::Result<()> {
        let Some(own) = self.own()? else {
            return Ok(());
        };
        if let Some(copy) = copy_of(dir, &own.file)
            && self.is_offer(&own, &copy)
            && let Some(id) = copy.id()
        {
            let left = self.login.join(LEFT);
            private_dir(&left)?;
            replace(&left.join(format!("{id}.json")), &copy.known().bytes())?;
        }
        Ok(())
    }

    /// The vendor named `account` for the login's own sign-in.
    pub fn named(&self, account: &str) {
        let bound = match self.own() {
            Ok(Some(own)) => self.bind(account, &own.sign_in),
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = bound {
            tracing::warn!("noting the login's account: {e}");
        }
    }
}

/// The login's sign-in as a binding gets it: a CLI takes half the life that it reads for
/// the time to renew, and 5 minutes where there is none.
fn given(own: &Own) -> Vec<u8> {
    own.sign_in.with("expires_in", 0).bytes()
}

fn copy_of(binding: &Path, file: &str) -> Option<SignIn> {
    super::session::read_credential(binding, file)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .map(SignIn)
}

fn staged_in(home: &Path, file: &str) -> Option<SignIn> {
    SignIn::read(&home.join(auth::CREDENTIALS_DIR).join(file)).filter(SignIn::renewable)
}

/// Take what the bindings offer, renew a login that is due at `now` (seconds since 1970)
/// and give every binding the result. The lock is still held in what this returns.
pub(super) async fn settle_by<'a>(
    cfg: &'a Config,
    vendor: &impl Vendor,
    login: &'a Path,
    now: i64,
) -> io::Result<Held<'a>> {
    let held = Held::lock(cfg, login)?;
    if let Some(mut own) = held.own()? {
        held.recover(&mut own)?;
        held.take_offers(vendor, &mut own).await?;
        held.renew_own(vendor, &mut own, now).await?;
        held.give(&own)?;
    }
    Ok(held)
}

pub async fn settle<'a>(cfg: &'a Config, login: &'a Path) -> io::Result<Held<'a>> {
    settle_by(cfg, &Kimi(cfg), login, chrono::Utc::now().timestamp()).await
}

/// The vendor, by its own CLI and its usage address.
struct Kimi<'a>(&'a Config);

impl Vendor for Kimi<'_> {
    /// `kimi login` with a sign-in renews it and asks nobody. Once the vendor refuses, it
    /// clears the sign-in and shows a code for a person: nobody waits for that.
    async fn renew(&self, home: &Path) -> Result<(), String> {
        super::login::renew(self.0, home).await
    }

    async fn account(&self, config: &[u8], token: &str) -> Result<String, String> {
        super::usage::account_of(self.0, config, token).await
    }
}

/// Where a person signs in: a CLI home of its own in the login's directory, with no
/// sign-in, so that the CLI asks for one. It goes when this is dropped.
pub struct Staged {
    dir: PathBuf,
    /// Held for as long as the sign-in goes on: without it the directory is a leftover.
    _lock: File,
}

impl Staged {
    /// Make one, and remove those that a stopped command left (#7496).
    pub fn new(cfg: &Config, login: &Path) -> io::Result<Self> {
        // So that nobody takes a directory for a leftover before its own lock is held.
        let making = lock_file(&login.join(STAGING_LOCK), true)?;
        making.lock()?;
        for entry in entries(login)? {
            if entry.file_type()?.is_dir()
                && staged_name(&entry.file_name())
                && let Err(e) = remove_left(&entry.path())
            {
                tracing::warn!("what a stopped sign-in left: {e}");
            }
        }
        let dir = login.join(format!("{STAGED}{}", uuid::Uuid::new_v4()));
        private_dir(&dir.join(auth::CREDENTIALS_DIR))?;
        let lock = lock_file(&dir.join(LOCK), true)?;
        lock.lock()?;
        let staged = Staged { dir, _lock: lock };
        // The region of the login and a person's other settings are in there.
        let config = cfg.home.join(auth::NATIVE).join(auth::CONFIG_FILE);
        if let Some(config) = auth::read(&config) {
            replace(&staged.dir.join(auth::CONFIG_FILE), &config)?;
        }
        Ok(staged)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(e) = remove(&self.dir) {
            tracing::warn!("removing the directory of a sign-in: {e}");
        }
    }
}

fn staged_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_prefix(STAGED))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// Remove the directory of a sign-in that nobody holds.
fn remove_left(dir: &Path) -> io::Result<()> {
    let lock = match lock_file(&dir.join(LOCK), false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        file => Some(file?),
    };
    match lock.as_ref().map(File::try_lock) {
        Some(Err(TryLockError::WouldBlock)) => Ok(()),
        Some(Err(TryLockError::Error(e))) => Err(e),
        None | Some(Ok(())) => remove(dir),
    }
}

/// Make the sign-in in `staged` the native login's and give it to every binding, whatever
/// that one holds. `false`: there is none.
pub async fn signed_in(cfg: &Config, login: &Path, staged: &Staged) -> io::Result<bool> {
    signed_in_by(cfg, &Kimi(cfg), login, staged).await
}

async fn signed_in_by(
    cfg: &Config,
    vendor: &impl Vendor,
    login: &Path,
    staged: &Staged,
) -> io::Result<bool> {
    let dir = staged.dir();
    let Some(file) = auth::active(dir, cfg.managed())? else {
        return Ok(false);
    };
    let config = auth::read(&dir.join(auth::CONFIG_FILE));
    let sign_in = SignIn::read(&dir.join(auth::CREDENTIALS_DIR).join(&file));
    let Some((config, sign_in)) = config.zip(sign_in) else {
        return Ok(false);
    };
    let held = Held::lock(cfg, login)?;
    // What was renewed or offered is of the old sign-in.
    for old in [RENEWAL, OFFER, LEFT, ACCOUNT, REFUSED] {
        remove(&login.join(old))?;
    }
    let native = held.native();
    let credentials = native.join(auth::CREDENTIALS_DIR);
    private_dir(&credentials)?;
    replace(&credentials.join(&file), &sign_in.bytes())?;
    replace(&native.join(auth::CONFIG_FILE), &config)?;
    let own = Own {
        config,
        file,
        sign_in,
    };
    for dir in held.bindings()? {
        if let Err(e) = super::session::place_credential(&dir, &own.file, &given(&own)) {
            tracing::warn!("a binding's copy of the new sign-in: {e}");
        }
    }
    held.account(vendor, &own).await?;
    Ok(true)
}

fn entries(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        entries => entries?.collect(),
    }
}

/// Open a file to lock it: a regular one alone, and with no wait on a FIFO in its place.
pub(super) fn lock_file(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(create)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("a lock is no regular file"));
    }
    Ok(file)
}

/// Write `path` in one step, for this user alone.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::binding::Binding;
    use serde_json::json;
    use std::cell::RefCell;

    const NOW: i64 = 1_800_000_000;
    const LIFE: i64 = 3600;
    const FILE: &str = "kimi-code.json";

    /// A vendor whose tokens are `<account>-<n>`: a refresh token is good once.
    #[derive(Default)]
    struct Fake {
        used: RefCell<Vec<String>>,
        renewed: RefCell<u32>,
        silent: bool,
        nameless: bool,
    }

    impl Vendor for Fake {
        async fn renew(&self, home: &Path) -> Result<(), String> {
            if self.silent {
                return Err("out of reach".into());
            }
            let file = home.join(auth::CREDENTIALS_DIR).join(FILE);
            let old = SignIn::read(&file).unwrap();
            assert_eq!(old.ends(), ENDED);
            assert!(home.join(auth::CONFIG_FILE).is_file());
            let token = old.token("refresh_token").unwrap().to_owned();
            let account = token.split('-').next().unwrap();
            if account == "fake" || self.used.borrow().contains(&token) {
                replace(&file, br#"{"access_token":"","refresh_token":""}"#).unwrap();
                return Err("the CLI asked for a new sign-in".into());
            }
            self.used.borrow_mut().push(token.clone());
            *self.renewed.borrow_mut() += 1;
            let n = 100 + *self.renewed.borrow();
            let new = sign_in(&format!("{account}-{n}"), NOW + LIFE);
            replace(&file, new.to_string().as_bytes()).unwrap();
            Ok(())
        }

        async fn account(&self, _: &[u8], token: &str) -> Result<String, String> {
            if self.nameless {
                return Err("out of reach".into());
            }
            Ok(token.split('-').next().unwrap().to_owned())
        }
    }

    fn sign_in(token: &str, ends: i64) -> Value {
        json!({"access_token": format!("{token}-access"), "refresh_token": token,
               "expires_at": ends, "expires_in": LIFE, "scope": "s", "token_type": "Bearer"})
    }

    struct Host {
        _dir: tempfile::TempDir,
        cfg: Config,
        login: PathBuf,
    }

    impl Host {
        fn new(own: &Value) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let cfg = Config::resolve(
                &super::super::Settings {
                    account: Some("kimi-a".into()),
                    logins: Some(root.join("logins").to_string_lossy().into_owned()),
                    program: Some("/nonexistent/kimi".into()),
                    ..Default::default()
                },
                &hgl_ai_kit::command::Ctx {
                    env: [("HOME".into(), root.clone().into())].into(),
                    ..Default::default()
                },
            )
            .unwrap();
            cfg.logins.create("kimi-a").unwrap();
            let login = cfg.logins.checked("kimi-a").unwrap();
            let host = Host {
                _dir: dir,
                cfg,
                login,
            };
            host.sign_in(&root.join(auth::NATIVE), own);
            host
        }

        fn sign_in(&self, home: &Path, own: &Value) {
            private_dir(&home.join(auth::CREDENTIALS_DIR)).unwrap();
            let config = "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\n\
                          key = \"oauth/kimi-code\"\n";
            replace(&home.join(auth::CONFIG_FILE), config.as_bytes()).unwrap();
            let file = home.join(auth::CREDENTIALS_DIR).join(FILE);
            replace(&file, own.to_string().as_bytes()).unwrap();
        }

        /// A binding with a copy of the login, as `where` makes it.
        fn binding(&self, number: u64) -> PathBuf {
            let b = Binding::from_value(&json!({
                "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
                "number": number,
            }))
            .unwrap();
            let dir = super::super::session::prepare(&self.login, &b).unwrap();
            let held = Held::lock(&self.cfg, &self.login).unwrap();
            assert!(held.place(&dir).unwrap());
            dir.to_path_buf()
        }

        /// What a turn's CLI, or the turn itself, writes in its binding.
        fn write(&self, binding: &Path, new: &Value) {
            let file = binding.join(".kimi-code/credentials").join(FILE);
            replace(&file, new.to_string().as_bytes()).unwrap();
        }

        fn own(&self) -> SignIn {
            SignIn::read(&self.cfg.home.join(".kimi-code/credentials").join(FILE)).unwrap()
        }

        fn refresh(&self) -> String {
            self.own().token("refresh_token").unwrap().to_owned()
        }

        async fn settle(&self, vendor: &Fake, now: i64) {
            drop(
                settle_by(&self.cfg, vendor, &self.login, now)
                    .await
                    .unwrap(),
            );
        }
    }

    fn refresh_of(binding: &Path) -> String {
        let copy = copy_of(binding, FILE).unwrap();
        copy.token("refresh_token").unwrap().to_owned()
    }

    /// #605: the CLI of a worker renews the sign-in in its own directory and uses the
    /// login's refresh token up. The login and every other binding get the new one.
    #[tokio::test]
    async fn what_a_worker_renewed_becomes_the_logins() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let (one, two) = (host.binding(1), host.binding(2));
        // The CLI renews at half of the life that it reads: it reads none.
        let copy = copy_of(&one, FILE).unwrap();
        assert_eq!((copy.ends(), copy.seconds("expires_in")), (NOW + LIFE, 0));

        vendor.used.borrow_mut().push("a-1".into());
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-101");
        assert_eq!(refresh_of(&one), "a-101");
        assert_eq!(refresh_of(&two), "a-101");
        for left in [OFFER, RENEWAL] {
            assert!(!host.login.join(left).exists());
        }
        // Once more changes nothing and asks for no renewal.
        host.settle(&vendor, NOW).await;
        assert_eq!(*vendor.renewed.borrow(), 1);
    }

    #[tokio::test]
    async fn a_login_is_renewed_before_it_ends() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        let one = host.binding(1);
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-1");
        host.settle(&vendor, NOW + LIFE / 2).await;
        assert_eq!(host.refresh(), "a-101");
        assert_eq!(refresh_of(&one), "a-101");

        // A vendor out of reach leaves it, and a refused one is not asked again.
        let silent = Fake {
            silent: true,
            ..Default::default()
        };
        host.settle(&silent, NOW + LIFE).await;
        assert_eq!(host.refresh(), "a-101");
        vendor.used.borrow_mut().push("a-101".into());
        host.settle(&vendor, NOW + LIFE).await;
        host.settle(&vendor, NOW + LIFE).await;
        assert_eq!(host.refresh(), "a-101");
        assert!(Held::lock(&host.cfg, &host.login).unwrap().is_refused());
        assert_eq!(*vendor.renewed.borrow(), 1);
    }

    /// A worker can write any sign-in in its binding: one that the vendor does not know,
    /// and one of another account. Neither becomes the login's.
    #[tokio::test]
    async fn a_made_up_or_foreign_sign_in_is_not_taken() {
        for planted in ["fake-1", "b-1"] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let one = host.binding(1);
            host.write(&one, &sign_in(planted, i64::MAX));
            host.settle(&vendor, NOW).await;
            assert_eq!(host.refresh(), "a-1", "{planted}");
            assert_eq!(refresh_of(&one), "a-1", "{planted}");
        }
    }

    /// While the vendor names no account for what it renewed, nothing is taken or lost.
    #[tokio::test]
    async fn a_renewed_sign_in_waits_for_its_account() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        vendor.used.borrow_mut().push("a-1".into());
        host.write(&one, &sign_in("a-2", NOW + LIFE - 1 + LIFE));
        let nameless = Fake {
            nameless: true,
            ..Default::default()
        };
        host.settle(&nameless, NOW).await;
        assert_eq!(host.refresh(), "a-1");
        assert!(host.login.join(OFFER).is_dir());
    }

    /// The binding of a forgotten worker can hold the only sign-in that still works.
    #[tokio::test]
    async fn an_offer_outlives_its_binding() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        vendor.used.borrow_mut().push("a-1".into());
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        let silent = Fake {
            silent: true,
            ..Default::default()
        };
        host.settle(&silent, NOW).await;
        assert_eq!(refresh_of(&one), "a-2");
        Held::lock(&host.cfg, &host.login)
            .unwrap()
            .save_offer(&one)
            .unwrap();
        std::fs::remove_dir_all(&one).unwrap();
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-101");
        assert_eq!(entries(&host.login.join(LEFT)).unwrap().len(), 0);
    }

    /// A person's new sign-in is the login's at once, also of another account, and no copy
    /// of the old one comes back. What a stopped sign-in left goes (#7496).
    #[tokio::test]
    async fn a_new_sign_in_replaces_the_old_one_everywhere() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.write(&one, &sign_in("a-2", NOW + 9 * LIFE));
        let left = host
            .login
            .join("sign-in.00000000-0000-4000-8000-000000000000");
        private_dir(&left).unwrap();

        let staged = Staged::new(&host.cfg, &host.login).unwrap();
        assert!(!left.exists());
        assert!(
            !signed_in_by(&host.cfg, &vendor, &host.login, &staged)
                .await
                .unwrap()
        );
        assert_eq!(host.refresh(), "a-1");
        // Another sign-in that goes on is no leftover.
        let other = Staged::new(&host.cfg, &host.login).unwrap();
        assert!(staged.dir().is_dir());
        drop(other);

        host.sign_in(staged.dir(), &sign_in("b-1", NOW + LIFE));
        assert!(
            signed_in_by(&host.cfg, &vendor, &host.login, &staged)
                .await
                .unwrap()
        );
        let dir = staged.dir().to_owned();
        drop(staged);
        assert!(!dir.exists());
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "b-1");
        assert_eq!(refresh_of(&one), "b-1");
    }

    /// A person can also sign in by hand in the native place. The record of the account
    /// before that takes back none of its sign-ins.
    #[tokio::test]
    async fn a_sign_in_by_hand_binds_the_login_anew() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.sign_in(
            &host.cfg.home.join(auth::NATIVE),
            &sign_in("b-1", NOW + LIFE),
        );
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "b-1");
        assert_eq!(refresh_of(&one), "b-1");
    }
}

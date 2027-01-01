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
//! - A copy can be renewed only once the login is bound to an account. Before that a worker
//!   could use up the one refresh token, and nobody could say whose the new one is.
//! - A running CLI can write its new sign-in at any moment and takes no lock for it. A copy
//!   is therefore exchanged, never written over: what it took the place of is looked at too.
//! - A binding whose file system cannot exchange, or that lacks a part of its copy, is put
//!   right only while no run holds it. One that a run holds while its login is signed out or
//!   changed is void: what its CLI still writes counts for nothing, and no run begins there
//!   before the next command has put it right. That is noted in the login's directory, where
//!   no worker can write.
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
use super::{Config, auth, session};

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
/// In either, the hash of the refresh token that the login had then.
const SOURCE: &str = ".source";
/// Offers of forgotten bindings that the vendor has not answered for.
const LEFT: &str = "renewal.left";
/// The account that the login is bound to and the refresh token it had then, as hashes.
const ACCOUNT: &str = ".renewal.account";
/// The hashes of the refresh tokens that the vendor refused or that are used up.
const REFUSED: &str = ".renewal.refused";
/// A file for each binding that is void, by its directory's name.
const VOID: &str = "renewal.void";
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
    /// A binding is about to get its copy: where a test has a CLI write.
    fn giving(&self, _binding: &Path) {}
    /// Whether the file system exchanges two files: a test has one that does not.
    fn exchanges(&self) -> bool {
        true
    }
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

    /// What tells this sign-in from any other, also one that cannot be renewed.
    fn mark(&self) -> String {
        self.id()
            .unwrap_or_else(|| sha256_hex(self.access().unwrap_or_default().as_bytes()))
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

    /// `None`: the login is signed out. Files that are there and cannot be read are an
    /// error: nobody ended that sign-in.
    fn own(&self) -> io::Result<Option<Own>> {
        let native = self.native();
        if is_gone(&native) {
            return Ok(None);
        }
        let lost = || io::Error::other("the native login cannot be read");
        let Some(file) = auth::active(&native, self.cfg.managed())? else {
            let config = native.join(auth::CONFIG_FILE);
            if is_gone(&config) {
                return Ok(None);
            }
            let bytes = auth::read(&config).ok_or_else(lost)?;
            if !auth::is_config(&bytes) {
                return Err(lost());
            }
            let file = auth::provider(&bytes, self.cfg.managed())
                .and_then(|provider| auth::credential_file_name(&provider))
                .map(|name| native.join(auth::CREDENTIALS_DIR).join(name));
            return match file {
                Some(file) if !is_gone(&file) && SignIn::read(&file).is_none() => Err(lost()),
                _ => Ok(None),
            };
        };
        let config = auth::read(&native.join(auth::CONFIG_FILE)).ok_or_else(lost)?;
        let credential = native.join(auth::CREDENTIALS_DIR).join(&file);
        let sign_in = SignIn::read(&credential).ok_or_else(lost)?;
        Ok(Some(Own {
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
        let bound = self.record()?.filter(|(_, id)| *id == own.sign_in.id());
        replace(&file, &new.bytes())?;
        if let Some((account, _)) = bound {
            self.bind(&account, &new)?;
        }
        own.sign_in = new;
        Ok(())
    }

    /// The bound account and the hash of the refresh token that the login had then.
    /// A record that is there and cannot be read is an error: the login was bound.
    fn record(&self) -> io::Result<Option<(String, Option<String>)>> {
        let file = self.login.join(ACCOUNT);
        if is_gone(&file) {
            return Ok(None);
        }
        let text = read_sealed(&file)?;
        let mut lines = text.lines();
        let account = lines.next().unwrap_or_default();
        // A sign-in that cannot be renewed has none.
        let id = lines.next().filter(|id| !id.is_empty());
        Ok(Some((account.into(), id.map(String::from))))
    }

    fn is_bound(&self, own: &Own) -> io::Result<bool> {
        let record = self.record()?;
        Ok(record.is_some_and(|(_, id)| id == own.sign_in.id()))
    }

    fn bind(&self, account: &str, sign_in: &SignIn) -> io::Result<()> {
        let text = format!("{account}\n{}\n", sign_in.id().unwrap_or_default());
        replace(&self.login.join(ACCOUNT), &sealed(&text))
    }

    /// The account of the login. No worker can write the native login, so one that a
    /// person signed in there by hand is bound anew. `None`: nobody can say yet.
    async fn account(&self, vendor: &impl Vendor, own: &Own) -> io::Result<Option<String>> {
        if let Some((account, id)) = self.record()?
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
        let mut copies = Vec::new();
        for dir in self.bindings()? {
            // One that cannot be read now is looked at again when no run holds it.
            copies.extend(self.copies_in(own, &dir).unwrap_or_default());
        }
        for entry in entries(&self.login.join(LEFT))? {
            if is_left_of(own, &entry) {
                copies.extend(SignIn::read(&entry.path()));
            }
        }
        Ok(copies)
    }

    fn void_note(&self, binding: &Path) -> PathBuf {
        let name = binding.file_name().unwrap_or_default();
        self.login.join(VOID).join(name)
    }

    /// Whether what the binding holds is of a login before. A doubt is an error. An empty note
    /// says so. Else it names each new sign-in that was to take the login's place, and counts
    /// if one of them did. The sign-in before need not be known for that, nor be readable.
    fn is_void(&self, now: Option<&Own>, binding: &Path) -> io::Result<bool> {
        let note = self.void_note(binding);
        if is_gone(&note) {
            return Ok(false);
        }
        let text = read_sealed(&note)?;
        Ok(text.is_empty() || now.is_some_and(|now| names(&text, now)))
    }

    /// Nothing that the binding holds counts once `new` is the login's sign-in. `None`: from
    /// now on. No run begins there either way.
    fn make_void(&self, new: Option<&SignIn>, binding: &Path) -> io::Result<()> {
        private_dir(&self.login.join(VOID))?;
        let note = self.void_note(binding);
        let text = match new {
            None => Some(String::new()),
            Some(new) if is_gone(&note) => Some(format!("{}\n", new.mark())),
            Some(new) => match read_sealed(&note) {
                // One that is void already stays so.
                Ok(text) if text.is_empty() => None,
                Ok(text) => Some(format!("{text}{}\n", new.mark())),
                // Nothing there counts or is lost while that is so, and a new sign-in is what
                // ends it.
                Err(e) if note.is_file() => {
                    tracing::warn!("{e}");
                    None
                }
                Err(e) => return Err(e),
            },
        };
        if let Some(text) = text {
            replace(&note, &sealed(&text))?;
        }
        // The note decides. What a turn does to its own directory holds up no sign-in.
        if let Err(e) = session::end_ready(binding) {
            tracing::warn!("a binding's mark for a run: {e}");
        }
        Ok(())
    }

    /// The same for all: the login becomes another, and no copy of before may come back.
    fn make_all_void(&self, new: Option<&SignIn>) -> io::Result<()> {
        self.bindings()?
            .iter()
            .try_for_each(|dir| self.make_void(new, dir))
    }

    /// Before the login's sign-in is renewed, and is then none that a note names: a new one
    /// that took its place makes the notes of it empty. One that was stopped before leaves
    /// none.
    fn decide_void(&self, own: &Own) -> io::Result<()> {
        for entry in entries(&self.login.join(VOID))? {
            let note = entry.path();
            match read_sealed(&note)? {
                text if text.is_empty() => {}
                text if names(&text, own) => replace(&note, &sealed(""))?,
                _ => remove(&note)?,
            }
        }
        Ok(())
    }

    /// A person signed in or out by hand in the native place since the login was bound. That
    /// is found out only now, and ends every copy of before like a sign-in through here.
    fn end_earlier(&self, own: &Own) -> io::Result<()> {
        if self.record()?.is_some() && !self.is_bound(own)? {
            self.make_all_void(None)?;
            self.clear()?;
        }
        Ok(())
    }

    /// The held binding has its copy of the login as it is now.
    fn make_ready(&self, binding: &session::Held) -> io::Result<()> {
        remove(&self.void_note(binding))?;
        session::make_ready(binding)
    }

    /// The copies in a binding that count: its own, and the one that an exchange took out.
    fn copies_in(&self, own: &Own, binding: &Path) -> io::Result<Vec<SignIn>> {
        match self.is_void(Some(own), binding)? {
            true => Ok(Vec::new()),
            false => read_copies(binding, &own.file),
        }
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
        if let Some(new) = staged_in(&dir, own)? {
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
        let source = own.sign_in.id().unwrap_or_default();
        replace(&dir.join(SOURCE), &sealed(&source))?;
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
        if let Some(new) = staged_in(&dir, own)? {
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

    /// The login's sign-in as a binding gets it: a CLI takes half the life that it reads for
    /// the time to renew, and 5 minutes where there is none.
    fn given(&self, own: &Own) -> Vec<u8> {
        match self.is_bound(own).unwrap_or(false) {
            true => own.sign_in.with("expires_in", 0).bytes(),
            false => lent(own),
        }
    }

    fn offers(&self, own: &Own, binding: &Path) -> Vec<SignIn> {
        let mut copies = self.copies_in(own, binding).unwrap_or_default();
        copies.retain(|copy| self.is_offer(own, copy));
        copies
    }

    /// Give the login's sign-in to every binding but those that still offer their own. One
    /// that cannot be written is left for the next time. `true`: a CLI wrote a new one
    /// meanwhile, which is an offer now.
    fn give(&self, vendor: &impl Vendor, own: &Own) -> io::Result<bool> {
        let mut again = false;
        for dir in self.bindings()? {
            if !self.offers(own, &dir).is_empty() {
                continue;
            }
            vendor.giving(&dir);
            let given = match self.exchange(vendor, own, &dir) {
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    self.put_right(vendor, own, &dir)
                }
                given => given,
            };
            match given {
                Ok(more) => again |= more,
                Err(e) => tracing::warn!("a binding's copy of the sign-in: {e}"),
            }
        }
        for entry in entries(&self.login.join(VOID))? {
            if is_gone(&self.login.join("sessions").join(entry.file_name())) {
                remove(&entry.path())?;
            }
        }
        for entry in entries(&self.login.join(LEFT))? {
            let left = SignIn::read(&entry.path()).filter(|_| is_left_of(own, &entry));
            if left.is_none_or(|copy| !self.is_offer(own, &copy)) {
                remove(&entry.path())?;
            }
        }
        Ok(again)
    }

    /// Whether the CLI of a run finds a new credential of this login where it has its own.
    fn can_exchange(&self, vendor: &impl Vendor, own: &Own, dir: &Path) -> bool {
        let provider = |config: &[u8]| auth::provider(config, self.cfg.managed());
        vendor.exchanges()
            && session::read_credential(dir, &own.file).is_some()
            && session::read_config(dir).and_then(|c| provider(&c)) == provider(&own.config)
    }

    /// Exchange the credential of a binding that a CLI may be using. `Unsupported`: it has no
    /// whole copy of this login, or its file system cannot. `true`: what came out is an offer.
    fn exchange(&self, vendor: &impl Vendor, own: &Own, dir: &Path) -> io::Result<bool> {
        if self.is_void(Some(own), dir)? || !self.can_exchange(vendor, own, dir) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        session::exchange_credential(dir, &own.file, &self.given(own))?;
        if !self.offers(own, dir).is_empty() {
            return Ok(true);
        }
        session::drop_exchanged(dir, &own.file)?;
        Ok(false)
    }

    /// Give a binding its configuration and credential together, while no run holds it. One
    /// that is held has its turn when that has ended. `true`: it has an offer by now.
    fn put_right(&self, vendor: &impl Vendor, own: &Own, dir: &Path) -> io::Result<bool> {
        match session::hold_path(dir) {
            Ok(Some(held)) => return self.place_in(own, &held),
            Ok(None) => {}
            Err(_) if self.is_void(Some(own), dir)? => self.lend(vendor, own, dir)?,
            Err(e) => tracing::debug!("a binding's login waits: {e}"),
        }
        Ok(false)
    }

    /// The run that holds a void binding can go on with the login as it is now, where its CLI
    /// finds it. It gets no refresh token: what it made of that would not count either, and
    /// the login would be without one. Else it loses what it has, which is of another login.
    fn lend(&self, vendor: &impl Vendor, own: &Own, dir: &Path) -> io::Result<()> {
        if self.can_exchange(vendor, own, dir) {
            match session::exchange_credential(dir, &own.file, &lent(own)) {
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
                lent => return lent.and_then(|()| session::drop_exchanged(dir, &own.file)),
            }
        }
        session::place_login(dir, None)
    }

    /// The same for a binding that is held. What it offers is looked at again: a CLI can have
    /// written that just before its run ended.
    fn place_in(&self, own: &Own, dir: &session::Held) -> io::Result<bool> {
        self.restore_access(own, dir)?;
        let mut copies = self.copies_in(own, dir)?;
        copies.retain(|copy| self.is_offer(own, copy));
        if !copies.is_empty() {
            return Ok(true);
        }
        self.write_in(own, dir)?;
        Ok(false)
    }

    /// Both files of the login as they are here, over whatever the held binding has.
    fn write_in(&self, own: &Own, dir: &session::Held) -> io::Result<()> {
        let given = self.given(own);
        match session::place_login(dir, Some((&own.config, &own.file, &given))) {
            // No run was prepared there yet.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            placed => placed?,
        }
        self.make_ready(dir)
    }

    fn restore_access(&self, own: &Own, dir: &session::Held) -> io::Result<()> {
        for name in [own.file.clone(), session::exchanged(&own.file)] {
            session::restore_access(dir, &name)?;
        }
        Ok(())
    }

    /// The login is signed out: no binding keeps a copy, and nothing of it comes back. One
    /// that a run is using loses it now, and once more when that has ended.
    fn withdraw(&self) -> io::Result<()> {
        let mut failed = Ok(());
        for dir in self.bindings()? {
            let gone = self.make_void(None, &dir).and_then(|()| {
                let held = session::hold_path(&dir);
                session::place_login(&dir, None)?;
                match held {
                    Ok(Some(_)) => remove(&self.void_note(&dir)),
                    _ => Ok(()),
                }
            });
            if let Err(e) = gone {
                failed = Err(e);
            }
        }
        self.clear()?;
        failed
    }

    fn clear(&self) -> io::Result<()> {
        // The record of the account last: by that a stopped command is found out.
        for old in [RENEWAL, OFFER, LEFT, REFUSED, ACCOUNT] {
            remove(&self.login.join(old))?;
        }
        Ok(())
    }

    /// Give the held binding `dir` the login's configuration and sign-in, or take both away
    /// where the login is signed out (#2806). `false`: it is.
    pub fn place(&self, dir: &session::Held) -> io::Result<bool> {
        let Some(own) = self.own()? else {
            session::end_ready(dir)?;
            session::place_login(dir, None)?;
            return Ok(false);
        };
        // What a worker wrote is no login to begin a run with, also while the vendor has not
        // answered for it. It is kept here until then.
        self.save_offers(dir)?;
        self.write_in(&own, dir)?;
        Ok(true)
    }

    /// Before the held binding `dir` goes: what it offers can be the only sign-in that still
    /// works, so that is kept until the vendor answers for it.
    pub fn save_offers(&self, dir: &session::Held) -> io::Result<()> {
        let Some(own) = self.own()? else {
            return Ok(());
        };
        // One that cannot be read can be the only one that is left.
        self.restore_access(&own, dir)?;
        let copies = self.copies_in(&own, dir)?;
        for copy in copies.iter().filter(|copy| self.is_offer(&own, copy)) {
            let left = self.login.join(LEFT);
            private_dir(&left)?;
            let of = own.sign_in.id().unwrap_or_default();
            let name = copy.id().unwrap_or_default();
            replace(
                &left.join(format!("{of}.{name}.json")),
                &copy.known().bytes(),
            )?;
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

/// The login's sign-in without what renews it.
fn lent(own: &Own) -> Vec<u8> {
    let mut copy = own.sign_in.with("expires_in", 0);
    copy.0.insert("refresh_token".into(), "".into());
    copy.bytes()
}

fn read_copies(binding: &Path, file: &str) -> io::Result<Vec<SignIn>> {
    let mut copies = Vec::new();
    for name in [file.to_owned(), session::exchanged(file)] {
        let bytes = session::find_credential(binding, &name)?;
        copies.extend(bytes.and_then(|b| serde_json::from_slice(&b).ok().map(SignIn)));
    }
    Ok(copies)
}

/// What the vendor renewed in `home` while the login was still what it is now. A person can
/// have signed in since a command was stopped there.
fn staged_in(home: &Path, own: &Own) -> io::Result<Option<SignIn>> {
    let source = home.join(SOURCE);
    if is_gone(&source) {
        return Ok(None);
    }
    let source = Some(read_sealed(&source)?);
    Ok(
        SignIn::read(&home.join(auth::CREDENTIALS_DIR).join(&own.file))
            .filter(|new| new.renewable() && new.ends() > ENDED && new.follows(&own.sign_in))
            .filter(|_| source == own.sign_in.id()),
    )
}

/// What the adaptor notes for itself, with a hash at its end. A part of it that is lost could
/// else read as another login, and end copies that still count.
fn sealed(text: &str) -> Vec<u8> {
    format!("{text}{}\n", sha256_hex(text.as_bytes())).into_bytes()
}

/// Such a note. One that is not whole is an error.
fn read_sealed(file: &Path) -> io::Result<String> {
    let whole = || {
        let text = String::from_utf8(auth::read(file)?).ok()?;
        let end = text.len().checked_sub(65)?;
        let (note, hash) = (text.get(..end)?, text.get(end..)?);
        (hash.strip_suffix('\n')? == sha256_hex(note.as_bytes())).then(|| note.to_owned())
    };
    whole().ok_or_else(|| {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        io::Error::other(format!("the adaptor's note {name} cannot be read whole"))
    })
}

/// Whether a note names the sign-in that the login has now.
fn names(note: &str, own: &Own) -> bool {
    note.lines().any(|line| line == own.sign_in.mark())
}

/// Whether a saved offer is one to the sign-in that the login has now, by its name.
fn is_left_of(own: &Own, entry: &std::fs::DirEntry) -> bool {
    let name = entry.file_name();
    let of = name.to_str().and_then(|name| name.split('.').next());
    of.is_some_and(|of| own.sign_in.id().as_deref() == Some(of))
}

fn is_gone(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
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
    let Some(mut own) = held.own()? else {
        held.withdraw()?;
        return Ok(held);
    };
    // Once more where a CLI renewed in between. What comes later yet is still an offer.
    held.decide_void(&own)?;
    held.end_earlier(&own)?;
    for _ in 0..2 {
        held.recover(&mut own)?;
        held.take_offers(vendor, &mut own).await?;
        held.renew_own(vendor, &mut own, now).await?;
        // One that was unknown while its access token had ended.
        held.account(vendor, &own).await?;
        if !held.give(vendor, &own)? {
            break;
        }
    }
    Ok(held)
}

pub async fn settle<'a>(cfg: &'a Config, login: &'a Path) -> io::Result<Held<'a>> {
    settle_by(cfg, &Kimi(cfg), login, (cfg.clock)().timestamp()).await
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
    // What a binding offers is of the old sign-in, also by the same account. That is noted
    // first and has to succeed, and counts from the moment that the new one is the login's:
    // a command stopped before loses no offer, and one stopped after brings none back.
    held.make_all_void(Some(&sign_in))?;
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
    held.make_all_void(None)?;
    held.clear()?;
    held.account(vendor, &own).await?;
    for dir in held.bindings()? {
        if let Err(e) = held.put_right(vendor, &own, &dir) {
            tracing::warn!("a binding's copy of the new sign-in: {e}");
        }
    }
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
        /// It never answers whose a sign-in is.
        stuck: bool,
        /// The file system cannot exchange.
        plain: bool,
        /// What a CLI writes in its binding just before that gets a copy.
        late: RefCell<Option<(PathBuf, Value)>>,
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
            if self.stuck {
                return std::future::pending().await;
            }
            if self.nameless {
                return Err("out of reach".into());
            }
            // An access token that has ended names nobody.
            if token.contains("ended") {
                return Err("401".into());
            }
            Ok(token.split('-').next().unwrap().to_owned())
        }

        fn exchanges(&self) -> bool {
            !self.plain
        }

        fn giving(&self, binding: &Path) {
            let late = self.late.borrow_mut().take_if(|(dir, _)| dir == binding);
            if let Some((dir, new)) = late {
                let file = dir.join(".kimi-code/credentials").join(FILE);
                replace(&file, new.to_string().as_bytes()).unwrap();
            }
        }
    }

    fn sign_in(token: &str, ends: i64) -> Value {
        json!({"access_token": format!("{token}-access"), "refresh_token": token,
               "expires_at": ends, "expires_in": LIFE, "scope": "s", "token_type": "Bearer"})
    }

    fn worker(number: u64) -> Binding {
        Binding::from_value(&json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": number,
        }))
        .unwrap()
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
            replace(
                &home.join(auth::CONFIG_FILE),
                super::super::testing::CONFIG.as_bytes(),
            )
            .unwrap();
            let file = home.join(auth::CREDENTIALS_DIR).join(FILE);
            replace(&file, own.to_string().as_bytes()).unwrap();
        }

        /// A binding with a copy of the login, as `where` makes it.
        fn binding(&self, number: u64) -> PathBuf {
            let b = worker(number);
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

        fn is_void(&self, binding: &Path) -> bool {
            let held = Held::lock(&self.cfg, &self.login).unwrap();
            let void = held.is_void(held.own().unwrap().as_ref(), binding).unwrap();
            assert!(!(void && session::is_ready(binding)));
            void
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
        let copy = read_copies(binding, FILE).unwrap().remove(0);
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
        let copy = read_copies(&one, FILE).unwrap().remove(0);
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
        let dir = super::super::session::prepare(&host.login, &worker(1)).unwrap();
        let held = Held::lock(&host.cfg, &host.login).unwrap();
        held.save_offers(&dir).unwrap();
        drop((held, dir));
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

    /// A CLI takes no lock for its new sign-in, and can write it between the look at its
    /// binding and the new copy there. It is exchanged out, found and taken.
    #[tokio::test]
    async fn a_renewal_during_the_giving_is_not_lost() {
        for plain in [false, true] {
            a_late_renewal(plain).await;
        }
    }

    async fn a_late_renewal(plain: bool) {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake {
            plain,
            ..Default::default()
        };
        host.settle(&vendor, NOW).await;
        let (one, two) = (host.binding(1), host.binding(2));
        // The login itself is due, so every binding gets a new copy.
        let new = sign_in("a-2", NOW + 9 * LIFE);
        *vendor.late.borrow_mut() = Some((one.clone(), new));
        host.settle(&vendor, NOW + LIFE / 2).await;
        assert!(vendor.used.borrow().contains(&"a-2".to_owned()));
        let own = host.refresh();
        assert!(own.starts_with("a-10"), "{own}");
        for binding in [&one, &two] {
            assert_eq!(refresh_of(binding), own);
            assert_eq!(read_copies(binding, FILE).unwrap().len(), 1);
        }
    }

    /// Signed out in the native place: no binding keeps a copy, and no offer comes back.
    #[tokio::test]
    async fn a_sign_out_reaches_every_binding() {
        for by in ["logout", "removed", "cleared"] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let (one, two) = (host.binding(1), host.binding(2));
            host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
            let native = host.cfg.home.join(auth::NATIVE);
            let file = native.join(auth::CREDENTIALS_DIR).join(FILE);
            match by {
                "logout" => std::fs::remove_file(file).unwrap(),
                "removed" => std::fs::remove_dir_all(native).unwrap(),
                _ => replace(&file, br#"{"access_token":"","refresh_token":""}"#).unwrap(),
            }
            host.settle(&vendor, NOW).await;
            for binding in [&one, &two] {
                assert!(read_copies(binding, FILE).unwrap().is_empty(), "{by}");
                assert!(!binding.join(".kimi-code/config.toml").exists(), "{by}");
            }
        }
    }

    /// A file that is cut off is no sign-out: the copies stay.
    #[tokio::test]
    async fn an_unreadable_login_takes_no_copy_away() {
        for file in ["config.toml", "credentials/kimi-code.json"] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let one = host.binding(1);
            let path = host.cfg.home.join(auth::NATIVE).join(file);
            replace(&path, b"{\"cut").unwrap();
            let settled = settle_by(&host.cfg, &vendor, &host.login, NOW).await;
            assert!(settled.is_err(), "{file}");
            assert_eq!(refresh_of(&one), "a-1", "{file}");
        }
    }

    /// What a stopped command had renewed is of the sign-in before: a person's new one
    /// stays, also where it ends at the same time.
    #[tokio::test]
    async fn an_old_renewal_does_not_replace_a_new_sign_in() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let renewed = |source: &str| {
            let dir = host.login.join(RENEWAL);
            host.sign_in(&dir, &sign_in("a-9", NOW + 2 * LIFE));
            replace(&dir.join(SOURCE), &sealed(&sha256_hex(source.as_bytes()))).unwrap();
        };
        renewed("a-1");
        let native = host.cfg.home.join(auth::NATIVE);
        host.sign_in(&native, &sign_in("a-5", NOW + LIFE));
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-5");
        // With nobody in between it is the login's.
        renewed("a-5");
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-9");
    }

    /// Before the login has an account, no worker can use its refresh token up.
    #[tokio::test]
    async fn an_unbound_login_gives_no_renewable_copy() {
        let host = Host::new(&sign_in("a-ended", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let copy = read_copies(&one, FILE).unwrap().remove(0);
        assert_eq!(copy.access(), Some("a-ended-access"));
        assert_eq!(copy.token("refresh_token"), None);
        // So the login can still be renewed, which then names its account.
        host.settle(&vendor, NOW + 2 * LIFE).await;
        assert_eq!(host.refresh(), "a-101");
        assert_eq!(refresh_of(&one), "a-101");
    }

    /// A sign-in in another region has a credential of another name.
    #[tokio::test]
    async fn a_credential_of_another_name_replaces_the_old_one() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let staged = Staged::new(&host.cfg, &host.login).unwrap();
        let config = super::super::testing::CONFIG.replace("kimi-code\"\n", "kimi-code-env-1\"\n");
        assert!(config.contains("oauth/kimi-code-env-1"));
        let new = "kimi-code-env-1.json";
        replace(&staged.dir().join(auth::CONFIG_FILE), config.as_bytes()).unwrap();
        let file = staged.dir().join(auth::CREDENTIALS_DIR).join(new);
        replace(&file, sign_in("b-1", NOW + LIFE).to_string().as_bytes()).unwrap();
        assert!(
            signed_in_by(&host.cfg, &vendor, &host.login, &staged)
                .await
                .unwrap()
        );
        assert!(read_copies(&one, FILE).unwrap().is_empty());
        let copy = read_copies(&one, new).unwrap().remove(0);
        assert_eq!(copy.token("refresh_token"), Some("b-1"));
        let given = std::fs::read_to_string(one.join(".kimi-code/config.toml")).unwrap();
        assert_eq!(given, config);
    }

    /// Hold the binding as a run does to its end.
    fn running(host: &Host, number: u64) -> super::super::session::Held {
        super::super::session::prepare(&host.login, &worker(number)).unwrap()
    }

    /// Where the file system cannot exchange, a binding that a run holds is left alone: its
    /// CLI can write at any moment.
    #[tokio::test]
    async fn a_held_binding_is_not_written_without_an_exchange() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake {
            plain: true,
            ..Default::default()
        };
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let run = running(&host, 1);
        host.settle(&vendor, NOW + LIFE / 2).await;
        assert_eq!(refresh_of(&one), "a-1");
        drop(run);
        host.settle(&vendor, NOW).await;
        assert_eq!(refresh_of(&one), host.refresh());
    }

    /// Signed out during a run: its CLI can still write the sign-in that it had. That counts
    /// for nothing, no confined run begins on it, and the next command removes it.
    #[tokio::test]
    async fn a_sign_out_outlasts_the_run_that_holds_the_binding() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let run = running(&host, 1);
        let native = host.cfg.home.join(auth::NATIVE);
        std::fs::remove_file(native.join(auth::CREDENTIALS_DIR).join(FILE)).unwrap();
        host.settle(&vendor, NOW).await;
        assert!(session::read_credential(&one, FILE).is_none());
        assert!(host.is_void(&one));
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));

        // Also where the same account signs in again meanwhile.
        host.sign_in(&native, &sign_in("a-5", NOW + LIFE));
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-5");
        assert!(host.is_void(&one));
        drop(run);
        host.settle(&vendor, NOW).await;
        assert!(!host.is_void(&one) && session::is_ready(&one));
        assert_eq!(refresh_of(&one), "a-5");
    }

    /// Signed in anew during a run, also by the same account: what the old CLI writes last is
    /// of the sign-in before and does not come back. Under the same name the run goes on with
    /// the new one, which it cannot renew. Under another it loses the old one.
    #[tokio::test]
    async fn a_new_sign_in_is_not_undone_by_the_run_that_holds_the_binding() {
        for name in ["kimi-code", "kimi-code-env-1"] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let one = host.binding(1);
            let run = running(&host, 1);
            let staged = Staged::new(&host.cfg, &host.login).unwrap();
            let config =
                super::super::testing::CONFIG.replace("oauth/kimi-code", &format!("oauth/{name}"));
            replace(&staged.dir().join(auth::CONFIG_FILE), config.as_bytes()).unwrap();
            let file = format!("{name}.json");
            let new = sign_in("a-5", NOW + LIFE).to_string();
            let to = staged.dir().join(auth::CREDENTIALS_DIR).join(&file);
            replace(&to, new.as_bytes()).unwrap();
            let done = signed_in_by(&host.cfg, &vendor, &host.login, &staged).await;
            assert!(done.unwrap());
            assert!(host.is_void(&one));
            let now = read_copies(&one, FILE).unwrap();
            if file == FILE {
                assert_eq!(now[0].access(), Some("a-5-access"));
                assert_eq!(now[0].token("refresh_token"), None);
            } else {
                // Nothing of the former login is left for it, or for a run after it.
                assert!(now.is_empty() && session::read_config(&one).is_none());
            }
            // A turn can write the mark for a run, but not the adaptor's own.
            std::fs::write(one.join(".hgl-ready"), "").unwrap();
            host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
            host.settle(&vendor, NOW).await;
            assert_eq!(*vendor.renewed.borrow(), 0);
            drop(run);
            host.write(&one, &sign_in("a-3", NOW + 2 * LIFE));
            host.settle(&vendor, NOW).await;
            assert_eq!(*vendor.renewed.borrow(), 0);
            let own = SignIn::read(&host.cfg.home.join(".kimi-code/credentials").join(&file));
            assert_eq!(own.unwrap().token("refresh_token"), Some("a-5"));
            assert!(!host.is_void(&one) && session::is_ready(&one));
            let copy = read_copies(&one, &file).unwrap().remove(0);
            assert_eq!(copy.token("refresh_token"), Some("a-5"), "{name}");
            assert_eq!(session::read_config(&one).unwrap(), config.as_bytes());
            assert_eq!(session::read_credential(&one, FILE).is_some(), file == FILE);
        }
    }

    /// A sign-in that is stopped before the new one is the login's: the binding can hold the
    /// only sign-in that still works, and it still counts.
    #[tokio::test]
    async fn a_sign_in_stopped_before_its_end_loses_no_offer() {
        use std::os::unix::fs::PermissionsExt as _;
        for stopped in [
            "note 1",
            "note 2",
            "native",
            "unreadable",
            "both",
            "both in part",
        ] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let (one, two) = (host.binding(1), host.binding(2));
            vendor.used.borrow_mut().push("a-1".into());
            host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
            let new = staged(&host, &sign_in("a-5", NOW + LIFE));
            let note = |dir: &Path| host.login.join(VOID).join(dir.file_name().unwrap());
            let native = host.cfg.home.join(".kimi-code/credentials");
            let mode = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&native, mode).unwrap();
            };
            // For a time the native login cannot be read, and is there again later.
            let file = native.join(FILE);
            let old = std::fs::read(&file).unwrap();
            if matches!(stopped, "unreadable" | "both" | "both in part") {
                std::fs::write(&file, "{\"cut").unwrap();
            }
            // The record of its account as well.
            let record = host.login.join(ACCOUNT);
            let bound = std::fs::read(&record).unwrap();
            // Its account is whole, and the line after that is not.
            let cut = match stopped {
                "both" => Some(&b"cut"[..]),
                "both in part" => Some(&bound[..bound.len() / 4]),
                _ => None,
            };
            if let Some(cut) = cut {
                std::fs::write(&record, cut).unwrap();
            }
            let blocked = match stopped {
                "note 1" => Some(note(&one)),
                "note 2" => Some(note(&two)),
                _ => None,
            };
            match &blocked {
                Some(note) => private_dir(&note.join("in the way")).unwrap(),
                None => mode(0o500),
            }
            let done = signed_in_by(&host.cfg, &vendor, &host.login, &new).await;
            match &blocked {
                Some(note) => std::fs::remove_dir_all(note).unwrap(),
                None => mode(0o700),
            }
            if done.is_ok() {
                continue; // The superuser can write there.
            }
            std::fs::write(&file, old).unwrap();
            if cut.is_some() {
                // While only the login is back, nothing is decided and nothing lost.
                assert!(
                    settle_by(&host.cfg, &vendor, &host.login, NOW)
                        .await
                        .is_err()
                );
                assert_eq!(refresh_of(&one), "a-2");
            }
            std::fs::write(&record, bound).unwrap();
            assert_eq!(host.refresh(), "a-1", "{stopped}");
            host.settle(&vendor, NOW).await;
            assert_eq!(host.refresh(), "a-101", "{stopped}");
            assert_eq!(refresh_of(&one), "a-101", "{stopped}");
            assert!(entries(&host.login.join(VOID)).unwrap().is_empty());
            // No note is left that would count once the login is renewed.
            host.settle(&vendor, NOW + LIFE / 2).await;
            assert!(!host.is_void(&one) && !host.is_void(&two));
        }
    }

    /// A binding that was void before such a sign-in stays so: what it has is older still.
    #[tokio::test]
    async fn a_stopped_sign_in_makes_no_void_binding_count_again() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let run = running(&host, 1);
        let new = staged(&host, &sign_in("a-5", NOW + LIFE));
        let done = signed_in_by(&host.cfg, &vendor, &host.login, &new).await;
        assert!(done.unwrap() && host.is_void(&one));
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        let held = Held::lock(&host.cfg, &host.login).unwrap();
        let another = SignIn(sign_in("a-7", NOW).as_object().unwrap().clone());
        held.make_all_void(Some(&another)).unwrap();
        drop(held);
        host.settle(&vendor, NOW).await;
        assert!(host.is_void(&one));
        drop(run);
        host.settle(&vendor, NOW).await;
        assert_eq!(host.refresh(), "a-5");
        assert_eq!(refresh_of(&one), "a-5");
    }

    /// An offer that `where` or `forget` had saved is of the sign-in before as well.
    #[tokio::test]
    async fn a_saved_offer_ends_with_its_sign_in() {
        for by_hand in [true, false] {
            let host = Host::new(&sign_in("a-1", NOW + LIFE));
            let vendor = Fake::default();
            host.settle(&vendor, NOW).await;
            let one = host.binding(1);
            host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
            host.binding(1);
            let left = || entries(&host.login.join(LEFT)).unwrap().len();
            assert_eq!(left(), 1);
            let new = sign_in("a-5", NOW + LIFE);
            if by_hand {
                host.sign_in(&host.cfg.home.join(auth::NATIVE), &new);
            } else {
                // Stopped once the new one is the login's, before anything is cleared.
                let record = std::fs::read(host.login.join(ACCOUNT)).unwrap();
                let saved = entries(&host.login.join(LEFT)).unwrap().remove(0).path();
                let offer = std::fs::read(&saved).unwrap();
                let new = staged(&host, &new);
                let done = signed_in_by(&host.cfg, &vendor, &host.login, &new).await;
                assert!(done.unwrap());
                assert_eq!(left(), 0);
                private_dir(saved.parent().unwrap()).unwrap();
                std::fs::write(&saved, offer).unwrap();
                std::fs::write(host.login.join(ACCOUNT), record).unwrap();
            }
            host.settle(&vendor, NOW).await;
            assert_eq!(*vendor.renewed.borrow(), 0);
            assert_eq!(host.refresh(), "a-5");
            assert_eq!(left(), 0);
        }
    }

    /// While the vendor does not answer, a run begins with the login's copy all the same, and
    /// not with what the run before left in its place.
    #[tokio::test]
    async fn a_run_begins_with_nothing_that_a_worker_wrote() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.write(&one, &sign_in("b-2", NOW + 2 * LIFE));
        replace(&one.join(".kimi-code/config.toml"), b"[providers]\n").unwrap();
        let silent = Fake {
            silent: true,
            ..Default::default()
        };
        host.settle(&silent, NOW).await;
        assert_eq!(refresh_of(&one), "b-2");
        assert_eq!(host.binding(1), one);
        assert_eq!(refresh_of(&one), "a-1");
        let config = session::read_config(&one).unwrap();
        assert_eq!(config, super::super::testing::CONFIG.as_bytes());
        assert_eq!(entries(&host.login.join(LEFT)).unwrap().len(), 1);
    }

    /// A login that cannot be renewed is bound too, and its bindings stay what they are.
    #[tokio::test]
    async fn a_login_without_a_refresh_token_is_bound_once() {
        let mut own = sign_in("a-1", NOW + LIFE);
        own["refresh_token"] = "".into();
        let host = Host::new(&own);
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.settle(&vendor, NOW).await;
        assert!(session::is_ready(&one) && !host.is_void(&one));
        let held = Held::lock(&host.cfg, &host.login).unwrap();
        assert!(held.is_bound(&held.own().unwrap().unwrap()).unwrap());
    }

    /// The adaptor's damaged notes stop its own commands, and a person's sign-in mends them.
    #[tokio::test]
    async fn a_new_sign_in_mends_damaged_notes() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        private_dir(&host.login.join(VOID)).unwrap();
        let note = host.login.join(VOID).join(one.file_name().unwrap());
        for file in [&note, &host.login.join(ACCOUNT)] {
            std::fs::write(file, "cut").unwrap();
        }
        let settled = settle_by(&host.cfg, &vendor, &host.login, NOW).await;
        assert!(settled.is_err());
        let new = staged(&host, &sign_in("a-5", NOW + LIFE));
        let done = signed_in_by(&host.cfg, &vendor, &host.login, &new).await;
        assert!(done.unwrap() && !host.is_void(&one));
        host.settle(&vendor, NOW).await;
        assert_eq!(refresh_of(&one), "a-5");
    }

    #[test]
    fn a_note_counts_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note");
        for text in ["", "a\n\n", "0123456789ab\nfingerprint\n"] {
            let whole = sealed(text);
            std::fs::write(&file, &whole).unwrap();
            assert_eq!(read_sealed(&file).unwrap(), text);
            for end in 0..whole.len() {
                std::fs::write(&file, &whole[..end]).unwrap();
                assert!(read_sealed(&file).is_err(), "{text:?} {end}");
            }
        }
    }

    fn staged(host: &Host, new: &Value) -> Staged {
        let staged = Staged::new(&host.cfg, &host.login).unwrap();
        host.sign_in(staged.dir(), new);
        staged
    }

    /// A sign-in that is stopped while the vendor is asked for the account: an old renewal of
    /// the same account does not take the new one's place.
    #[tokio::test]
    async fn a_stopped_sign_in_brings_nothing_old_back() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let run = running(&host, 1);
        let stuck = Fake {
            stuck: true,
            ..Default::default()
        };
        let new = staged(&host, &sign_in("a-5", NOW + LIFE));
        {
            let mut done = Box::pin(signed_in_by(&host.cfg, &stuck, &host.login, &new));
            tokio::select! {
                biased;
                _ = &mut done => panic!("it waits for the vendor"),
                () = std::future::ready(()) => {}
            }
        }
        assert_eq!(host.refresh(), "a-5");
        assert!(host.is_void(&one));
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        for run in [Some(run), None] {
            host.settle(&vendor, NOW).await;
            assert_eq!(host.refresh(), "a-5");
            assert_eq!(*vendor.renewed.borrow(), 0);
            drop(run);
        }
        assert_eq!(refresh_of(&one), "a-5");
    }

    /// Without a note that the bindings are void the login stays what it was.
    #[tokio::test]
    async fn a_sign_in_that_cannot_end_the_old_copies_is_refused() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        std::fs::write(host.login.join(VOID), "").unwrap();
        let new = staged(&host, &sign_in("a-5", NOW + LIFE));
        let done = signed_in_by(&host.cfg, &vendor, &host.login, &new).await;
        assert!(done.is_err());
        assert_eq!(host.refresh(), "a-1");
        assert_eq!(refresh_of(&one), "a-1");
    }

    /// The same account by hand in the native place, where no command could note anything.
    #[tokio::test]
    async fn a_sign_in_by_hand_of_the_same_account_ends_the_old_copies() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        host.sign_in(
            &host.cfg.home.join(auth::NATIVE),
            &sign_in("a-5", NOW + LIFE),
        );
        host.settle(&vendor, NOW).await;
        assert_eq!(*vendor.renewed.borrow(), 0);
        assert_eq!(host.refresh(), "a-5");
        assert_eq!(refresh_of(&one), "a-5");
    }

    /// Half of a copy is none: the next command gives both parts.
    #[tokio::test]
    async fn a_binding_with_the_configuration_of_before_is_put_right() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        let config = one.join(".kimi-code/config.toml");
        for old in [
            "",
            "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code-env-1\"\n",
        ] {
            replace(&config, old.as_bytes()).unwrap();
            host.settle(&vendor, NOW).await;
            let now = std::fs::read_to_string(&config).unwrap();
            assert_eq!(now, super::super::testing::CONFIG);
        }
    }

    /// A turn that took the permissions of its credential does not make it go unsaved.
    #[tokio::test]
    async fn an_offer_without_permissions_is_saved() {
        let host = Host::new(&sign_in("a-1", NOW + LIFE));
        let vendor = Fake::default();
        host.settle(&vendor, NOW).await;
        let one = host.binding(1);
        host.write(&one, &sign_in("a-2", NOW + 2 * LIFE));
        let file = one.join(".kimi-code/credentials").join(FILE);
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let run = running(&host, 1);
        let held = Held::lock(&host.cfg, &host.login).unwrap();
        held.save_offers(&run).unwrap();
        assert_eq!(entries(&host.login.join(LEFT)).unwrap().len(), 1);
    }
}

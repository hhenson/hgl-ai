//! One sign-in for all the bindings of a login (hgl-ai#3797).
//!
//! The CLI renews a sign-in by a new file renamed over `.credentials.json`, and the
//! renewal uses the refresh token up: any other copy of the old sign-in is then dead.
//! `cap` lets a run write its binding's directory alone, so a renewal inside a run
//! cannot reach the login's file. Hence:
//!
//! - Each binding's directory holds a copy of the login's file. It is no link: `cap`
//!   grants a link's target by its inode, so a running worker could not read a new file.
//! - A copy that a worker wrote is only an offer (hgl-ai#3826): its tokens and its end are
//!   what the worker says. The vendor renews it here, outside the sandbox, and only what
//!   comes of that is the login's. A refused offer changes nothing and is overwritten.
//! - Nor may an offer change whose login it is (hgl-ai#3835): the login is bound to the
//!   account of its sign-in, and the vendor names the account of what it renewed. Another
//!   one is refused. With no name it is kept here, for the next command to ask again: the
//!   refresh token of the offer is used up. The login's own file is renewed unasked, since
//!   no worker can write that.
//! - An offer with the login's own refresh token is no renewal, and is not asked for. One
//!   that the vendor does not answer goes once the login's own is renewed: that would have
//!   been refused, had the offer been a renewal of it (hgl-ai#3730).
//! - [`settle`] does so with each offer, renews a login that ends within `renew_before`,
//!   before the CLI of any worker would ([`CLI_RENEWS`]), and gives the login's file to
//!   every binding. A running CLI reads its file again before each request (2.1.354).
//!
//! All of it is under one lock per login. The commands outside a run's sandbox do it:
//! `where`, `usage` (which the bridge calls every `usage_every`) and `forget`.
//! No message here holds anything of a sign-in.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde_json::Value;

use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_kit::adaptor::stamp::sha256_hex;

use super::Config;
use super::auth::{self, FILE};
use super::usage::{Sources, USAGE, run_claude};

/// How long before its end the CLI of a worker renews a sign-in by itself (2.1.354).
pub const CLI_RENEWS: Duration = Duration::from_secs(5 * 60);

/// The other name of a copy, while it changes places with [`FILE`]. What a stopped
/// command left there is read too.
const PART: &str = ".credentials.json.hgl";
const LOCK: &str = ".renewal.lock";
/// The CLI's directory for a renewal of the login's own file. No worker can write it.
const RENEWAL: &str = "renewal";
/// The same for an offer. What the vendor renewed stays there until it has a name.
const OFFER: &str = "renewal.offer";
/// The fingerprint of the account that the login is bound to. No worker can write it.
const ACCOUNT: &str = ".renewal.account";
/// The hashes of the refresh tokens that the vendor refused, of the copies still there.
const REFUSED: &str = ".renewal.refused";
/// The end that a copy is given to be renewed at once.
const ENDED: i64 = 1;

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

    /// A file that is there and holds no sign-in: empty, cut off or too large.
    fn none() -> Self {
        SignIn {
            bytes: Vec::new(),
            value: Value::Null,
        }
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

    /// Whether this copy says that it is a renewal of `old`. Every renewal has an access
    /// token of its own; the same one with another end is no news, unless `old` lost its end.
    fn says_newer(&self, old: &SignIn) -> bool {
        self.renewable()
            && self.ends().unwrap_or(0) > old.ends().unwrap_or(0).max(ENDED)
            && (self.token("accessToken") != old.token("accessToken") || old.ends().is_none())
    }
}

/// The login's file `own` with the sign-in of `offer`. A worker wrote the offer and the CLI
/// that reads this has no sandbox: it gets the known fields, by their types, and no more.
fn offered(own: &SignIn, offer: &SignIn) -> SignIn {
    let from = &offer.value["claudeAiOauth"];
    let mut to = serde_json::Map::new();
    for key in [
        "accessToken",
        "refreshToken",
        "subscriptionType",
        "rateLimitTier",
    ] {
        if from[key].is_string() {
            to.insert(key.into(), from[key].clone());
        }
    }
    if let Some(scopes) = from["scopes"].as_array() {
        let scopes = scopes.iter().filter(|s| s.is_string()).cloned().collect();
        to.insert("scopes".into(), Value::Array(scopes));
    }
    let mut value = match &own.value {
        Value::Object(_) => own.value.clone(),
        _ => Value::Object(Default::default()),
    };
    value["claudeAiOauth"] = Value::Object(to);
    SignIn {
        bytes: Vec::new(),
        value,
    }
}

/// What came of a renewal.
enum Outcome {
    /// The new sign-in is in the directory of the renewal.
    Renewed(SignIn),
    Refused,
    /// The vendor did not say: out of reach, or the CLI did not run.
    Unknown,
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

    /// The login's own copy; `None` where the login is signed out, with no file. A file
    /// that cannot be read is a sign-in that was lost, not one that was ended.
    fn own(&self) -> Option<SignIn> {
        let file = self.login.join(FILE);
        match auth::read(&file).and_then(SignIn::of) {
            None if std::fs::symlink_metadata(&file).is_ok() => Some(SignIn::none()),
            own => own,
        }
    }

    fn refused(&self) -> BTreeSet<String> {
        let text = std::fs::read_to_string(self.login.join(REFUSED)).unwrap_or_default();
        text.lines().map(String::from).collect()
    }

    /// Note that the vendor refused `sign_in`, and drop the notes of copies that are gone.
    fn refuse(&self, sign_in: &SignIn) -> io::Result<()> {
        let mut there: BTreeSet<_> = self
            .own()
            .and_then(|s| s.refresh_id())
            .into_iter()
            .collect();
        for dir in self.bindings()? {
            there.extend(copies(&dir).filter_map(|c| c.refresh_id()));
        }
        let mut refused = self.refused();
        refused.retain(|id| there.contains(id));
        refused.extend(sign_in.refresh_id());
        let lines: String = refused.iter().map(|id| format!("{id}\n")).collect();
        std::fs::write(self.login.join(REFUSED), lines)
    }

    /// What the binding in `dir` offers: copies newer than the login's by their own word
    /// that the vendor has not refused. A renewal uses the refresh token up, so one that
    /// still has the login's own is none, and holds nothing that the login has not. Where
    /// the login's own copy cannot be renewed as it is, partly cleared, it does count.
    fn offers(&self, dir: &Path) -> Vec<SignIn> {
        let (own, refused) = (self.own().unwrap_or_else(SignIn::none), self.refused());
        let whole = own.renewable() && own.ends().is_some();
        copies(dir)
            .filter(|c| c.says_newer(&own))
            .filter(|c| !(whole && c.refresh_id() == own.refresh_id()))
            .filter(|c| c.refresh_id().is_none_or(|id| !refused.contains(&id)))
            .collect()
    }

    /// After the vendor renewed the login's own sign-in: what is still offered was made up
    /// or is used up, and the login lacks none of it.
    fn drop_offers(&self) -> io::Result<()> {
        for dir in self.bindings()? {
            for offer in self.offers(&dir) {
                tracing::warn!("dropped a binding's sign-in that the vendor did not answer for");
                self.refuse(&offer)?;
            }
        }
        Ok(())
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

    /// The account that the login is bound to. One that was signed in before there was a
    /// record is bound to the account it has now; `None`: the vendor named none yet.
    fn account(&self) -> io::Result<Option<String>> {
        let bound = std::fs::read_to_string(self.login.join(ACCOUNT)).unwrap_or_default();
        if !bound.trim().is_empty() {
            return Ok(Some(bound.trim().into()));
        }
        let now = auth::account(self.login);
        if now.is_some() {
            tracing::warn!(
                "the login had no record of its account and is bound to the one it has now; \
                 `seat-claude login` binds it anew"
            );
            self.bind(now.as_deref())?;
        }
        Ok(now)
    }

    fn bind(&self, account: Option<&str>) -> io::Result<()> {
        let (file, part) = (
            self.login.join(ACCOUNT),
            self.login.join(format!("{ACCOUNT}.hgl")),
        );
        remove(&part)?;
        match account {
            None => remove(&file),
            Some(account) => {
                write_new(&part, account.as_bytes())?;
                std::fs::rename(part, file)
            }
        }
    }

    /// What a stopped command left in the login's own directory, where no worker writes.
    fn recover(&self) -> io::Result<()> {
        for path in [self.login.join(RENEWAL).join(FILE), self.login.join(PART)] {
            if let (Some(own), Some(left)) = (self.own(), SignIn::copy(&path))
                && left.says_newer(&own)
            {
                std::fs::rename(path, self.login.join(FILE))?;
            }
        }
        remove(&self.login.join(PART))?;
        remove(&self.login.join(RENEWAL))
    }

    /// Have the vendor renew what the bindings offer, the last to end first. While one that
    /// it renewed has no name, or the login has none, the others stay offers.
    async fn take_offers(&self, cfg: &Config) -> io::Result<()> {
        if !self.take_renewed(cfg).await? {
            return Ok(());
        }
        let mut offers = Vec::new();
        for dir in self.bindings()? {
            offers.extend(self.offers(&dir));
        }
        if !offers.is_empty() && self.account()?.is_none() {
            tracing::warn!("a binding's sign-in waits: the login's own account has no name yet");
            return Ok(());
        }
        offers.sort_by_key(|o| std::cmp::Reverse(o.ends()));
        offers.dedup_by_key(|o| o.refresh_id());
        for offer in offers {
            // The one before it may have been the newer.
            let Some(own) = self.own().filter(|own| offer.says_newer(own)) else {
                continue;
            };
            let dir = self.login.join(OFFER);
            match self.renew(cfg, &offered(&own, &offer), &dir).await? {
                Outcome::Refused => {
                    tracing::warn!("the vendor refused a sign-in that a binding held");
                    self.refuse(&offer)?;
                }
                // No answer says nothing of the next one: a worker can write a token that
                // never gets a clear one.
                Outcome::Unknown => {}
                Outcome::Renewed(_) if !self.take_renewed(cfg).await? => return Ok(()),
                // Of another account, or with an end that is not the vendor's: used up.
                Outcome::Renewed(_) => {
                    if self.own().is_none_or(|own| offer.says_newer(&own)) {
                        self.refuse(&offer)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Make what the vendor renewed of an offer the login's, where it is of the login's
    /// account. `false`: nobody can say yet, and it stays.
    async fn take_renewed(&self, cfg: &Config) -> io::Result<bool> {
        let dir = self.login.join(OFFER);
        let renewed = || {
            let own = self.own()?;
            SignIn::copy(&dir.join(FILE)).filter(|new| new.says_newer(&own))
        };
        if renewed().is_some() && auth::account(&dir).is_none() {
            // It asks the vendor whose sign-in this is, and costs no turn of a model.
            let _ = run_claude(&sources(cfg, &dir), &USAGE).await;
        }
        // Read after that: the CLI can have renewed it once more.
        if let Some(new) = renewed() {
            match (auth::account(&dir), self.account()?) {
                (Some(its), Some(ours)) if its == ours => put(self.login, &new)?,
                (Some(_), Some(_)) => tracing::warn!(
                    "refused a sign-in that a binding held: it is of another account than the login"
                ),
                _ => {
                    tracing::warn!("a renewed sign-in waits: the vendor named no account for it");
                    return Ok(false);
                }
            }
        }
        remove(&dir)?;
        Ok(true)
    }

    /// Give the login's file to every binding, apart from those that still offer one of
    /// their own. `true`: a CLI wrote a new one in between. A binding that cannot be
    /// written is left for the next time.
    fn give(&self) -> io::Result<bool> {
        let Some(own) = self.own().filter(SignIn::present) else {
            return Ok(false);
        };
        let mut again = false;
        for dir in self.bindings()? {
            if self.offers(&dir).is_empty() {
                if let Err(e) = put(&dir, &own) {
                    tracing::warn!("a binding's copy of the sign-in: {e}");
                }
                if self.offers(&dir).is_empty() {
                    let _ = remove(&dir.join(PART));
                } else {
                    again = true;
                }
            }
        }
        Ok(again)
    }

    /// Whether the login's sign-in ends within `renew_before` of `now` and can be renewed.
    fn due(&self, cfg: &Config, now: i64) -> Option<SignIn> {
        let before = i64::try_from(cfg.renew_before.as_millis()).unwrap_or(i64::MAX);
        self.own().filter(|s| {
            s.renewable()
                && s.ends().is_some_and(|e| e.saturating_sub(now) <= before)
                && s.refresh_id()
                    .is_none_or(|id| !self.refused().contains(&id))
        })
    }

    /// Have the CLI renew `sign_in`, in a directory of its own: a refusal clears the copy
    /// that the CLI was given, and an unreachable vendor leaves it as it was. The copy
    /// says that it has ended, or the CLI would not renew it yet. A renewed one stays in
    /// `dir` until the caller has put it in its place.
    async fn renew(&self, cfg: &Config, sign_in: &SignIn, dir: &Path) -> io::Result<Outcome> {
        remove(dir)?;
        private_dir(dir)?;
        let mut value = sign_in.value.clone();
        value["claudeAiOauth"]["expiresAt"] = ENDED.into();
        write_new(&dir.join(FILE), &serde_json::to_vec(&value)?)?;
        let ran = run_claude(&sources(cfg, dir), &["auth", "status"]).await;
        let outcome = match SignIn::copy(&dir.join(FILE)) {
            Some(new) if new.renewable() && new.ends().is_some_and(|e| e > ENDED) => {
                return Ok(Outcome::Renewed(new));
            }
            Some(new) if !new.renewable() => Outcome::Refused,
            _ => {
                let why = ran
                    .err()
                    .map_or("the CLI renewed nothing".into(), |s| s.why);
                tracing::warn!("a sign-in was not renewed: {why}");
                Outcome::Unknown
            }
        };
        remove(dir)?;
        Ok(outcome)
    }

    /// Whether the binding in `dir` holds a sign-in that is not yet the login's.
    pub fn holds_back(&self, dir: &Path) -> bool {
        self.own().is_some() && !self.offers(dir).is_empty()
    }
}

/// Take what the bindings offer, renew a login that ends within `renew_before` of `now`
/// (milliseconds since 1970), and give every binding the login's file. A login without its
/// file is signed out, and stays so. The lock is still held in what this returns.
pub async fn settle<'a>(cfg: &Config, login: &'a Path, now: i64) -> io::Result<Held<'a>> {
    let held = Held::lock(login)?;
    if held.own().is_none() {
        return Ok(held);
    }
    // Before anything asks the vendor: bound to what the login has now.
    held.account()?;
    // Once more where a CLI renewed in between. What comes later yet is still an offer.
    for _ in 0..2 {
        held.recover()?;
        held.take_offers(cfg).await?;
        if let Some(own) = held.due(cfg, now) {
            let dir = login.join(RENEWAL);
            match held.renew(cfg, &own, &dir).await? {
                // On an error the directory stays, for the next command to recover.
                Outcome::Renewed(new) => {
                    put(login, &new)?;
                    remove(&dir)?;
                    held.drop_offers()?;
                }
                Outcome::Refused => {
                    tracing::warn!("the vendor refused to renew the login's sign-in");
                    held.refuse(&own)?;
                }
                Outcome::Unknown => {}
            }
        }
        if !held.give()? {
            break;
        }
    }
    Ok(held)
}

/// Give the bindings the login's file, and ask no vendor.
pub fn give(login: &Path) -> io::Result<()> {
    Held::lock(login)?.give().map(drop)
}

/// After a sign-in by a person: it goes to every binding, whatever that one holds, and the
/// login is bound to its account, also where that is another one.
pub fn signed_in(login: &Path) -> io::Result<()> {
    // Before the lock: it is what the person's CLI has just written.
    let new = SignIn::copy(&login.join(FILE)).ok_or(io::ErrorKind::InvalidData)?;
    let account = auth::account(login);
    let held = Held::lock(login)?;
    held.bind(account.as_deref())?;
    remove(&login.join(OFFER))?;
    for dir in held.bindings()?.iter().map(PathBuf::as_path).chain([login]) {
        put(dir, &new)?;
        remove(&dir.join(PART))?;
    }
    remove(&login.join(RENEWAL))
}

/// The time that [`settle`] takes.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn sources<'a>(cfg: &'a Config, dir: &'a Path) -> Sources<'a> {
    Sources {
        claude: &cfg.program,
        env: &cfg.env,
        dir,
        timeout: cfg.usage_timeout,
    }
}

/// The copies in a binding's directory.
fn copies(dir: &Path) -> impl Iterator<Item = SignIn> {
    [FILE, PART]
        .into_iter()
        .filter_map(|name| SignIn::copy(&dir.join(name)))
}

/// Put `new` in `dir` in one step. What it took the place of is then [`PART`].
fn put(dir: &Path, new: &SignIn) -> io::Result<()> {
    let (file, part) = (dir.join(FILE), dir.join(PART));
    if SignIn::copy(&file).is_some_and(|c| c.bytes == new.bytes) {
        return Ok(());
    }
    remove(&part)?;
    write_new(&part, &new.bytes)?;
    match renameat_with(CWD, &part, CWD, &file, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(()),
        // Nothing is there yet, or the file system cannot exchange.
        Err(_) => std::fs::rename(&part, &file),
    }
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
pub(super) fn remove(path: &Path) -> io::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// hgl-ai#3826: nothing else that a worker writes reaches a CLI outside its sandbox.
    #[test]
    fn an_offer_gives_its_sign_in_and_no_more() {
        let sign_in = |value: Value| SignIn::of(value.to_string().into_bytes()).unwrap();
        let offer = sign_in(json!({
            "claudeAiOauth": {"accessToken": "a", "refreshToken": "r", "expiresAt": 5,
                "scopes": ["user:inference", {"x": 1}], "subscriptionType": ["max"],
                "helper": "/bin/x"},
            "mcpOAuth": {"theirs": 1},
        }));
        let taken = json!({"accessToken": "a", "refreshToken": "r", "scopes": ["user:inference"]});
        let own = sign_in(json!({"claudeAiOauth": {"accessToken": "o"}, "mcpOAuth": {"ours": 1}}));
        assert_eq!(
            offered(&own, &offer).value,
            json!({"claudeAiOauth": taken, "mcpOAuth": {"ours": 1}})
        );
        assert_eq!(
            offered(&SignIn::none(), &offer).value,
            json!({"claudeAiOauth": taken})
        );
    }
}

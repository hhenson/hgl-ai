//! The logins of this host, a file for each: `<base>/bridge/logins/<account>.toml`, over what
//! `[install.logins]` of the host file has from before (hgl-ai#5693). The bridge reads the
//! same files (`units/bridge/src/logins.rs`) and passes over a name that starts with a dot:
//! here the locks and what [`crate::managed::Managed::write`] has not renamed yet.
use crate::{
    client::{Host, Login},
    files::{self, DirectoryLock},
};
use anyhow::{Context, Result, anyhow, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, settings};
use rustix::{
    fs::{AtFlags, Dir, Mode, OFlags, openat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

/// As the bridge has it.
const LIMIT: u64 = 16 * 1024;
const DIR: &str = "bridge/logins";
const REMOVED: &str = "[login]\nremoved = true\n";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default)]
    removed: bool,
    runtime: Option<String>,
    user: Option<String>,
    login_dir: Option<bool>,
}

#[derive(Serialize)]
struct Record<'a> {
    login: &'a Login,
}

/// What the file of an account says.
enum Said {
    /// There is no file.
    Nothing,
    Removed,
    Login(Login),
}

fn dir(host: &Host) -> PathBuf {
    host.base.join(DIR)
}

fn file(host: &Host, account: &str) -> PathBuf {
    dir(host).join(format!("{account}.toml"))
}

/// How the file of an account is named to the operator.
pub fn shown(account: &str) -> String {
    format!("{DIR}/{account}.toml")
}

/// The directory to read, as the bridge opens it: whoever owns it and whatever its mode.
fn opened(host: &Host) -> Result<Option<File>> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir(host));
    match dir {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!("cannot open {DIR}: {e}")),
    }
}

/// The directory to write in, if there is one. A Mac has no `bridge` before its first use.
fn present(host: &Host) -> Result<Option<File>> {
    let bridge = host.base.join("bridge");
    if host.managed.optional_dir(&bridge)?.is_none() {
        return Ok(None);
    }
    host.managed.optional_dir(&dir(host))
}

fn create(host: &Host) -> Result<File> {
    for path in [host.base.join("bridge"), dir(host)] {
        if host.managed.optional_dir(&path)?.is_none()
            && let Err(e) = host.managed.mkdir(&path)
        {
            // Another sign-in may have made it meanwhile.
            host.managed.optional_dir(&path)?.ok_or(e)?;
        }
    }
    host.managed.dir(&dir(host))
}

/// What is registered here. The keys of the last two are paths in the base.
pub struct Found {
    pub logins: BTreeMap<String, Login>,
    /// Why a file is not used. The bridge starts without such a login.
    pub faults: BTreeMap<String, String>,
    /// What is used, and is not as install writes it.
    pub loose: BTreeMap<String, String>,
}

impl Found {
    /// The logins, where each file can be read.
    pub fn whole(self) -> Result<BTreeMap<String, Login>> {
        if let Some((name, why)) = self.faults.first_key_value() {
            anyhow::bail!("cannot read {name}: {why}");
        }
        Ok(self.logins)
    }
}

/// How the owner, the mode or the links of `of` differ from what install makes.
fn loose(host: &Host, of: &File, mode: u32) -> Result<Option<String>> {
    let m = of.metadata()?;
    let (uid, now) = (host.managed.uid(), m.mode() & 0o777);
    Ok(if m.uid() != uid {
        Some(format!("UID {} owns it, not {uid}", m.uid()))
    } else if now != mode {
        Some(format!("its mode is {now:04o}, not {mode:04o}"))
    } else if m.is_file() && m.nlink() != 1 {
        Some("it has another hard link".into())
    } else {
        None
    })
}

/// What the bridge would take from the file, and how it is loose.
fn said(host: &Host, dir: &File, account: &str) -> Result<(Said, Option<String>)> {
    let name = format!("{account}.toml");
    let file = match files::open_at(dir, name.as_ref()) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok((Said::Nothing, None)),
        Err(e) => return Err(e.into()),
    };
    ensure!(file.metadata()?.is_file(), "it is no plain file");
    let loose = loose(host, &file, 0o600)?;
    let bytes = files::read_bounded(file, LIMIT)?;
    let bytes = bytes.with_context(|| format!("it has more than {LIMIT} bytes"))?;
    let text = String::from_utf8(bytes).map_err(|_| anyhow!("it is not UTF-8"))?;
    let entry: Entry = settings::parse_at(&text, name.as_ref(), "login")?;
    if entry.removed {
        ensure!(
            entry.runtime.is_none() && entry.user.is_none() && entry.login_dir.is_none(),
            "removed = true goes with no other key"
        );
        return Ok((Said::Removed, loose));
    }
    let login = Login {
        user: entry.user.context("missing key `user`")?,
        runtime: entry.runtime.context("missing key `runtime`")?,
        login_dir: entry.login_dir.context("missing key `login_dir`")?,
    };
    Ok((Said::Login(login), loose))
}

/// The logins in force: `base`, those of the host file, with the files over them.
pub fn read(host: &Host, base: &BTreeMap<String, Login>) -> Result<Found> {
    let mut found = Found {
        logins: base.clone(),
        faults: BTreeMap::new(),
        loose: BTreeMap::new(),
    };
    let Some(dir) = opened(host)? else {
        return Ok(found);
    };
    if let Some(why) = loose(host, &dir, 0o700)? {
        found.loose.insert(DIR.into(), why);
    }
    for item in Dir::read_from(&dir)? {
        let item = item?;
        let name = item.file_name().to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let Some(account) = name.strip_suffix(".toml") else {
            continue;
        };
        let read = if account_ok(account) {
            said(host, &dir, account)
        } else {
            Err(anyhow!("its name is no name of an account"))
        };
        let (said, loose) = read.unwrap_or_else(|e| {
            found.faults.insert(shown(account), format!("{e:#}"));
            (Said::Removed, None)
        });
        match said {
            // Removed since the directory was read.
            Said::Nothing => {}
            Said::Removed => {
                found.logins.remove(account);
            }
            Said::Login(login) => {
                found.logins.insert(account.to_owned(), login);
            }
        }
        if let Some(why) = loose {
            found.loose.insert(shown(account), why);
        }
    }
    Ok(found)
}

type Take = fn(File) -> Result<DirectoryLock>;

/// A lock file stays: once one is unlinked, two could hold the same name.
fn lock(dir: &File, name: &str, take: Take) -> Result<DirectoryLock> {
    let file = openat(
        dir,
        format!(".{name}.lock"),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?;
    take(File::from(file))
}

// No account, user or runtime has an `@` in its name, so these are apart from the locks of
// the accounts and of the native logins (`runtime@user`).
fn of_user(user: &str) -> String {
    format!("@{user}")
}
fn of_adaptor(runtime: &str) -> String {
    format!("{runtime}@")
}

fn usable(host: &Host) -> Result<File> {
    create(host).map_err(|e| anyhow!("cannot use {DIR}: {e:#}"))
}

/// For the length of a sign-in, taken while the host is still locked: `user` is given to no
/// console or release meanwhile, and no stage replaces the adaptor of `staged`, a runtime.
/// Other sign-ins hold the same.
pub fn signing_in(host: &Host, user: &str, staged: Option<&str>) -> Result<Vec<DirectoryLock>> {
    let dir = usable(host)?;
    let names = std::iter::once(of_user(user)).chain(staged.map(of_adaptor));
    names
        .map(|name| lock(&dir, &name, DirectoryLock::shared))
        .collect()
}

fn no_sign_in(host: &Host, name: &str, of: &str) -> Result<Option<DirectoryLock>> {
    // Without the directory nobody has signed in yet.
    let Some(dir) = present(host)? else {
        return Ok(None);
    };
    let held = lock(&dir, name, DirectoryLock::acquire)
        .with_context(|| format!("a sign-in {of} is in progress. Repeat this after it"))?;
    Ok(Some(held))
}

/// Refused while a sign-in under `user` is pending: it is not registered yet.
pub fn no_sign_in_of(host: &Host, user: &str) -> Result<Option<DirectoryLock>> {
    no_sign_in(host, &of_user(user), &format!("under {user}"))
}

/// Refused while a sign-in runs the staged adaptor of `runtime`.
pub fn no_sign_in_by(host: &Host, runtime: &str) -> Result<Option<DirectoryLock>> {
    no_sign_in(host, &of_adaptor(runtime), &format!("with seat-{runtime}"))
}

/// One account of this host, for one sign-in or removal at a time. Others go on beside it.
pub struct Held<'a> {
    host: &'a Host,
    account: &'a str,
    _locks: Vec<DirectoryLock>,
}

/// `native` is the user and the runtime of a CLI that keeps one login for each user: two
/// accounts of it cannot sign in at once either.
pub fn hold<'a>(
    host: &'a Host,
    account: &'a str,
    native: Option<(&str, &str)>,
) -> Result<Held<'a>> {
    ensure!(account_ok(account), "invalid account");
    let dir = usable(host)?;
    let native = native.map(|(user, runtime)| format!("{runtime}@{user}"));
    let mut locks = vec![];
    for name in std::iter::once(account.to_owned()).chain(native) {
        let held = lock(&dir, &name, DirectoryLock::acquire)
            .with_context(|| format!("a sign-in or removal of {name} is in progress"))?;
        locks.push(held);
    }
    Ok(Held {
        host,
        account,
        _locks: locks,
    })
}

impl Held<'_> {
    /// Refuse, before the person signs in, what [`Held::register`] could not replace.
    pub fn replaceable(&self) -> Result<()> {
        match file(self.host, self.account).symlink_metadata() {
            Ok(m) => ensure!(!m.is_dir(), "{} is a directory", shown(self.account)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow!("{}: {e}", shown(self.account))),
        }
        Ok(())
    }

    // Whatever is there: only this lock lets anyone write it, and it may be unreadable.
    fn put(&self, text: &str) -> Result<()> {
        let path = file(self.host, self.account);
        self.host.managed.replace(&path, text)
    }

    /// Also with the same content: by the new file the bridge knows of a new sign-in.
    pub fn register(&self, login: &Login) -> Result<()> {
        self.put(&toml::to_string(&Record { login })?)
    }

    /// Whether there was something to remove. `listed` says that the host file has it.
    fn remove(&self, listed: bool) -> Result<bool> {
        let dir = self.host.managed.dir(&dir(self.host))?;
        if listed {
            if matches!(said(self.host, &dir, self.account), Ok((Said::Removed, _))) {
                return Ok(false);
            }
            self.put(REMOVED)?;
            return Ok(true);
        }
        match unlinkat(&dir, format!("{}.toml", self.account), AtFlags::empty()) {
            Ok(()) => dir.sync_all()?,
            Err(Errno::NOENT) => return Ok(false),
            Err(e) => return Err(anyhow!("{}: {e}", shown(self.account))),
        }
        Ok(true)
    }
}

/// Take the registration of `account` away, one in `base` by a file that says so. Whether
/// there was one.
pub fn remove(host: &Host, base: &BTreeMap<String, Login>, account: &str) -> Result<bool> {
    ensure!(account_ok(account), "invalid account");
    let listed = base.contains_key(account);
    if !listed && present(host)?.is_none() {
        return Ok(false);
    }
    hold(host, account, None)?.remove(listed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn home() -> Result<(OwnedDir, Host)> {
        let tmp = OwnedDir::new("logins")?;
        let home = tmp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for name in ["bin", "logins", "queue-bridge"] {
            files::directory(&home.join(name), true)?;
        }
        let host = Host::open_at(home, true)?;
        Ok((tmp, host))
    }

    fn login(runtime: &str) -> Login {
        Login {
            user: "worker".into(),
            runtime: runtime.into(),
            login_dir: true,
        }
    }

    fn names(host: &Host, base: &BTreeMap<String, Login>) -> Result<Vec<String>> {
        Ok(read(host, base)?.whole()?.into_keys().collect())
    }

    #[test]
    fn a_login_comes_and_goes_with_its_own_file() -> Result<()> {
        let (_tmp, host) = home()?;
        let none = BTreeMap::new();
        assert!(names(&host, &none)?.is_empty());
        // Nothing is made for what is not there.
        assert!(!remove(&host, &none, "one")?);
        assert!(!host.base.join("bridge").exists());

        hold(&host, "one", None)?.register(&login("claude"))?;
        hold(&host, "two", None)?.register(&login("codex"))?;
        let path = file(&host, "one");
        assert_eq!(
            fs::read_to_string(&path)?,
            "[login]\nuser = \"worker\"\nruntime = \"claude\"\nlogin_dir = true\n"
        );
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(names(&host, &none)?, ["one", "two"]);
        // A sign-in again is a new file, also with the same content.
        let kept = File::open(&path)?;
        hold(&host, "one", None)?.register(&login("claude"))?;
        assert_ne!(path.metadata()?.ino(), kept.metadata()?.ino());

        assert!(remove(&host, &none, "one")?);
        assert!(!path.exists());
        assert!(!remove(&host, &none, "one")?);
        assert_eq!(names(&host, &none)?, ["two"]);
        assert!(remove(&host, &none, "../two").is_err());
        assert!(!host.file.exists());
        Ok(())
    }

    #[test]
    fn a_login_of_the_host_file_is_removed_by_a_file_and_can_come_back() -> Result<()> {
        let (_tmp, host) = home()?;
        let base = BTreeMap::from([
            ("old".to_owned(), login("codex")),
            ("kept".to_owned(), login("claude")),
        ]);
        assert_eq!(names(&host, &base)?, ["kept", "old"]);
        assert!(remove(&host, &base, "old")?);
        assert_eq!(fs::read_to_string(file(&host, "old"))?, REMOVED);
        assert!(!remove(&host, &base, "old")?);
        assert_eq!(names(&host, &base)?, ["kept"]);
        hold(&host, "old", None)?.register(&login("agy"))?;
        assert_eq!(read(&host, &base)?.logins["old"].runtime, "agy");
        Ok(())
    }

    #[test]
    fn a_bad_file_takes_out_its_own_login_and_is_named() -> Result<()> {
        let (_tmp, host) = home()?;
        let base = BTreeMap::from([("bad".to_owned(), login("codex"))]);
        hold(&host, "good", None)?.register(&login("claude"))?;
        let at = |name: &str| dir(&host).join(name);
        let put = |name: &str, text: &str, mode| -> Result<()> {
            fs::write(at(name), text)?;
            fs::set_permissions(at(name), fs::Permissions::from_mode(mode))?;
            Ok(())
        };
        put("bad.toml", "[login]\nruntime = 'codex'\n", 0o600)?;
        put("both.toml", "[login]\nremoved = true\nuser = 'a'\n", 0o600)?;
        put("long.toml", &"#".repeat(LIMIT as usize + 1), 0o600)?;
        put(
            "open.toml",
            "[login]\nruntime = 'codex'\nuser = 'a'\nlogin_dir = true\n",
            0o644,
        )?;
        put("No.toml", REMOVED, 0o600)?;
        put("notes", "no login", 0o644)?;
        put(".hgl-v3-part", "[lo", 0o600)?;
        symlink(at("good.toml"), at("link.toml"))?;
        let found = read(&host, &base)?;
        // One that others can read is used, as the bridge does, and named apart.
        assert_eq!(found.logins.keys().collect::<Vec<_>>(), ["good", "open"]);
        let loose: Vec<_> = found.loose.iter().collect();
        assert_eq!(loose.len(), 1);
        assert_eq!(loose[0].0, "bridge/logins/open.toml");
        assert_eq!(loose[0].1, "its mode is 0644, not 0600");
        let bad = ["No", "bad", "both", "link", "long"].map(shown);
        assert!(found.faults.keys().eq(&bad), "{:?}", found.faults);
        assert!(found.faults[&bad[1]].contains("`user`"));
        assert!(found.whole().is_err());
        // Each can be signed in over, and removed.
        for account in ["bad", "open"] {
            let held = hold(&host, account, None)?;
            held.replaceable()?;
            held.register(&login("codex"))?;
            assert_eq!(file(&host, account).metadata()?.mode() & 0o777, 0o600);
        }
        for account in ["both", "link", "long"] {
            assert!(remove(&host, &base, account)?, "{account}");
        }
        assert!(at("good.toml").is_file());
        fs::remove_file(at("No.toml"))?;
        assert_eq!(names(&host, &base)?, ["bad", "good", "open"]);
        fs::create_dir(at("made.toml"))?;
        assert!(hold(&host, "made", None)?.replaceable().is_err());
        assert!(remove(&host, &base, "made").is_err());
        Ok(())
    }

    #[test]
    fn a_login_of_the_host_file_is_removed_under_any_file() -> Result<()> {
        let (_tmp, host) = home()?;
        let base = BTreeMap::from([("old".to_owned(), login("codex"))]);
        for (text, mode) in [
            (
                "[login]\nruntime = 'codex'\nuser = 'a'\nlogin_dir = true\n",
                0o644,
            ),
            ("[lo", 0o600),
            ("", 0o000),
        ] {
            hold(&host, "old", None)?.put(text)?;
            let path = file(&host, "old");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            assert!(remove(&host, &base, "old")?, "{mode:o}");
            assert_eq!(fs::read_to_string(&path)?, REMOVED);
            assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
            assert!(names(&host, &base)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_pending_sign_in_keeps_its_user_and_its_adaptor() -> Result<()> {
        let (_tmp, host) = home()?;
        // Nobody has signed in, and nothing is made to see that.
        assert!(no_sign_in_of(&host, "worker")?.is_none());
        assert!(!host.base.join("bridge").exists());
        let one = signing_in(&host, "worker", Some("claude"))?;
        let two = signing_in(&host, "worker", Some("codex"))?;
        let said = |held: Result<Option<DirectoryLock>>| held.err().map(|e| e.to_string());
        let why = said(no_sign_in_of(&host, "worker")).unwrap();
        assert!(why.starts_with("a sign-in under worker is in progress"));
        let why = said(no_sign_in_by(&host, "claude")).unwrap();
        assert!(why.starts_with("a sign-in with seat-claude is in progress"));
        assert!(no_sign_in_of(&host, "other")?.is_some());
        assert!(no_sign_in_by(&host, "agy")?.is_some());
        drop(one);
        assert!(no_sign_in_by(&host, "claude")?.is_some());
        assert!(no_sign_in_of(&host, "worker").is_err());
        drop(two);
        assert!(no_sign_in_of(&host, "worker")?.is_some());
        Ok(())
    }

    #[test]
    fn only_the_same_account_or_native_login_is_refused_meanwhile() -> Result<()> {
        let (_tmp, host) = home()?;
        let one = hold(&host, "one", None)?;
        let two = hold(&host, "two", Some(("worker", "agy")))?;
        let refused = |account, native| hold(&host, account, native).err().unwrap().to_string();
        assert_eq!(
            refused("one", None),
            "a sign-in or removal of one is in progress"
        );
        assert!(remove(&host, &BTreeMap::new(), "one").is_err());
        assert!(refused("three", Some(("worker", "agy"))).contains("agy@worker"));
        hold(&host, "three", Some(("other", "agy")))?;
        drop((one, two));
        hold(&host, "one", Some(("worker", "agy")))?;
        // The locks are no logins.
        assert!(names(&host, &BTreeMap::new())?.is_empty());
        Ok(())
    }
}

//! The logins of this host, a file for each: `<base>/bridge/logins/<account>.toml`, over what
//! `[install.logins]` of the host file has from before (hgl-ai#5693). The bridge reads the
//! same files (`units/bridge/src/logins.rs`) and passes over a name that starts with a dot:
//! here the locks and what [`crate::managed::Managed::write`] has not renamed yet.
use crate::{
    client::{Host, Login},
    files::DirectoryLock,
};
use anyhow::{Context, Result, anyhow, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, settings};
use rustix::fs::{Dir, Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, path::PathBuf};

/// As the bridge has it.
const LIMIT: usize = 16 * 1024;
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
    host.base.join("bridge/logins")
}

fn file(host: &Host, account: &str) -> PathBuf {
    dir(host).join(format!("{account}.toml"))
}

/// The directory of the files, if there is one. A Mac has no `bridge` before its first use.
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

/// What is registered here.
pub struct Found {
    pub logins: BTreeMap<String, Login>,
    /// By file name, why a file is not used. The bridge starts without such a login.
    pub faults: BTreeMap<String, String>,
}

impl Found {
    /// The logins, where each file can be read.
    pub fn whole(self) -> Result<BTreeMap<String, Login>> {
        if let Some((name, why)) = self.faults.first_key_value() {
            anyhow::bail!("cannot read bridge/logins/{name}: {why}");
        }
        Ok(self.logins)
    }
}

fn said(host: &Host, account: &str) -> Result<Said> {
    let path = file(host, account);
    let Some(text) = host.managed.read(&path)? else {
        return Ok(Said::Nothing);
    };
    ensure!(text.len() <= LIMIT, "it has more than {LIMIT} bytes");
    let entry: Entry = settings::parse_at(&text, &path, "login")?;
    if entry.removed {
        ensure!(
            entry.runtime.is_none() && entry.user.is_none() && entry.login_dir.is_none(),
            "removed = true goes with no other key"
        );
        return Ok(Said::Removed);
    }
    Ok(Said::Login(Login {
        user: entry.user.context("missing key `user`")?,
        runtime: entry.runtime.context("missing key `runtime`")?,
        login_dir: entry.login_dir.context("missing key `login_dir`")?,
    }))
}

/// The logins in force: `base`, those of the host file, with the files over them.
pub fn read(host: &Host, base: &BTreeMap<String, Login>) -> Result<Found> {
    let mut found = Found {
        logins: base.clone(),
        faults: BTreeMap::new(),
    };
    let there = present(host).map_err(|e| anyhow!("cannot open bridge/logins: {e:#}"))?;
    let Some(dir) = there else {
        return Ok(found);
    };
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
            said(host, account)
        } else {
            Err(anyhow!("its name is no name of an account"))
        };
        match read {
            // Removed since the directory was read.
            Ok(Said::Nothing) => {}
            Ok(Said::Removed) => {
                found.logins.remove(account);
            }
            Ok(Said::Login(login)) => {
                found.logins.insert(account.to_owned(), login);
            }
            Err(e) => {
                found.logins.remove(account);
                found.faults.insert(name.to_string(), format!("{e:#}"));
            }
        }
    }
    Ok(found)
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
    let dir = create(host).map_err(|e| anyhow!("cannot use bridge/logins: {e:#}"))?;
    // No account has an `@` in its name. The lock files stay: once one is unlinked, two could
    // hold the same name.
    let shared = native.map(|(user, runtime)| format!("{runtime}@{user}"));
    let mut locks = vec![];
    for name in std::iter::once(account.to_owned()).chain(shared) {
        let lock = openat(
            &dir,
            format!(".{name}.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        let lock = DirectoryLock::acquire(File::from(lock))
            .with_context(|| format!("a sign-in or removal of {name} is in progress"))?;
        locks.push(lock);
    }
    Ok(Held {
        host,
        account,
        _locks: locks,
    })
}

impl Held<'_> {
    /// Refuse, before the person signs in, a file that [`Held::register`] could not replace.
    pub fn replaceable(&self) -> Result<()> {
        let old = self.host.managed.read(&file(self.host, self.account));
        old.map(drop)
            .map_err(|e| anyhow!("bridge/logins/{}.toml: {e:#}", self.account))
    }

    fn put(&self, text: &str) -> Result<()> {
        let path = file(self.host, self.account);
        let old = self.host.managed.read(&path)?;
        self.host.managed.write(&path, text, old.as_deref())
    }

    /// Also with the same content: by the new file the bridge knows of a new sign-in.
    pub fn register(&self, login: &Login) -> Result<()> {
        self.put(&toml::to_string(&Record { login })?)
    }

    /// Whether there was something to remove. `listed` says that the host file has it.
    fn remove(&self, listed: bool) -> Result<bool> {
        if listed {
            if matches!(said(self.host, self.account), Ok(Said::Removed)) {
                return Ok(false);
            }
            self.put(REMOVED)?;
            return Ok(true);
        }
        let path = file(self.host, self.account);
        let there = path.symlink_metadata().is_ok();
        if there {
            self.host.managed.remove_temp(&path)?;
        }
        Ok(there)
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
    use crate::files;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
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
        put("open.toml", REMOVED, 0o644)?;
        put("No.toml", REMOVED, 0o600)?;
        put("notes", "no login", 0o644)?;
        put(".hgl-v3-part", "[lo", 0o600)?;
        symlink(at("good.toml"), at("link.toml"))?;
        let found = read(&host, &base)?;
        assert_eq!(found.logins.keys().collect::<Vec<_>>(), ["good"]);
        let faults: Vec<_> = found.faults.keys().map(String::as_str).collect();
        let bad = ["No.toml", "bad.toml", "both.toml", "link.toml", "open.toml"];
        assert_eq!(faults, bad);
        assert!(found.faults["bad.toml"].contains("`user`"));
        assert!(found.whole().is_err());
        assert!(hold(&host, "open", None)?.replaceable().is_err());
        // Bad content can be signed in over, and each can be removed.
        hold(&host, "bad", None)?.replaceable()?;
        hold(&host, "bad", None)?.register(&login("codex"))?;
        for account in ["both", "open", "link"] {
            assert!(remove(&host, &base, account)?, "{account}");
        }
        fs::remove_file(at("No.toml"))?;
        assert_eq!(names(&host, &base)?, ["bad", "good"]);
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

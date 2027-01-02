//! The parts of `install console FILE` that need no root (hgl-ai#3931). The console has a
//! login of its own, under which no agent runs: only there does the owner's sign-in prove
//! who asks. That login makes and keeps the key. Root keeps its public half. The unit
//! release has the same (`crate::release`), and what takes a `name` serves both.
use crate::{
    client::Host,
    files, hub, linux,
    managed::Managed,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Check, Hub, UtcClock,
    hub::{cred::Credential, nats::NatsHub},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub const NAME: &str = "console";
/// The console's settings, in its login's home.
pub const HOST_FILE: &str = "host.toml";
/// The passkeys and the key of the sign-in cookies, there too.
const SIGN_IN: &str = "sign-in";

/// Its service, which is the host's own.
pub fn service(name: &str) -> String {
    format!("hgl-v3-{name}.service")
}

/// The key of the hub, in the home of the login of `name`.
pub fn key_file(name: &str) -> String {
    format!("{name}.cred")
}

/// For the hub's login: whose key it is, and its public half.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub login: String,
    pub key: String,
}

/// For the console's login.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    pub url: String,
    pub settings: toml::Table,
}

fn own(home: &Path) -> Result<Managed> {
    files::directory(home, false)?;
    Ok(Managed::new(home, unsafe { libc::geteuid() }))
}

fn load(home: &Path, name: &str) -> Result<Option<Credential>> {
    let file = key_file(name);
    let Some(text) = own(home)?.read(&home.join(&file))? else {
        return Ok(None);
    };
    let key = Credential::parse(&text).map_err(|_| anyhow::anyhow!("invalid {file}"))?;
    ensure!(key.identity == name, "{file} is another identity's");
    Ok(Some(key))
}

/// The public half of the key of `name`, which is made here once.
pub fn key(home: &Path, name: &str) -> Result<String> {
    if let Some(key) = load(home, name)? {
        return Ok(key.public_key());
    }
    let key = Credential::generate(name)?;
    own(home)?.write(&home.join(key_file(name)), &key.render(), None)?;
    Ok(key.public_key())
}

/// Root keeps the public half now: give up the key of the hub's login, whose service `name`
/// stops for good. `apply` then tells the hub.
pub fn hand_over(
    host: &Host,
    name: &str,
    given: &Handover,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<()> {
    let key = hub::public_key(&given.key)?;
    ensure!(
        hub::apart(&host.root, &host.home, name)? == Some(key),
        "root has not kept this key as the one of {name}"
    );
    // One that is pending began before this held the host, and is in no list yet.
    let _pending = crate::logins::no_sign_in_of(host, &given.login)?;
    if host.tables.contains_key("install") {
        let logins = crate::logins::read(host, &host.settings()?.logins)?.whole()?;
        let agent = logins.iter().find(|(_, login)| login.user == given.login);
        ensure!(
            agent.is_none(),
            "agents run under {}: it has the sign-in {}",
            given.login,
            agent.map_or("", |(account, _)| account)
        );
    }
    let service = &service(name);
    let state = || control(&["show", "-p", "ActiveState", "--value", service]);
    let stopped = |s: &str| matches!(s, "inactive" | "failed");
    if !stopped(&state()?) || control(&["is-enabled", service]).is_ok_and(|s| s == "enabled") {
        control(&["disable", "--now", service])?;
        report!("stopped the {name} of this login");
    }
    ensure!(stopped(&state()?), "the {name} of this login does not stop");
    let dir = host.credentials();
    let whole = dir.join(key_file(name));
    if host.managed.read(&whole)?.is_some() {
        host.managed.remove_temp(&whole)?;
        host.managed.dir(&dir)?.sync_all()?;
        report!("removed the earlier key of {name} from this login");
    }
    Ok(())
}

/// What the console reads. The command knows the hub and the places, not the owner's file.
fn settings(home: &Path, given: &Files) -> Result<toml::Table> {
    let text = |path: PathBuf| -> Result<toml::Value> {
        Ok(path.to_str().context("a path is not UTF-8")?.into())
    };
    let mut table = given.settings.clone();
    // Its key may send the requests named for the console in the contracts.
    let users = table.get("sign_in").and_then(|s| s.get("users"));
    let email = |user: &toml::Value| Some(user.get("email")?.as_str()?.to_owned());
    ensure!(
        users.and_then(|u| u.as_array()).is_some_and(|all| {
            !all.is_empty()
                && all
                    .iter()
                    .all(|u| email(u).is_some_and(|e| !e.trim().is_empty()))
        }),
        "settings.sign_in names no user, or one without an email: under a login of its own the console has a sign-in. \
         For a page that is only read, install stage takes it under the hub's login"
    );
    let mut hub = toml::Table::new();
    hub.insert("url".into(), given.url.clone().into());
    hub.insert("credential".into(), text(home.join(key_file(NAME)))?);
    let known = "this command works it out";
    ensure!(
        table.insert("hub".into(), hub.into()).is_none(),
        "settings may not name the hub: {known}"
    );
    let sign_in = table.get_mut("sign_in").and_then(|s| s.as_table_mut());
    let dir = text(home.join(SIGN_IN))?;
    ensure!(
        sign_in
            .context("no sign_in")?
            .insert("dir".into(), dir)
            .is_none(),
        "settings.sign_in may not have dir: {known}"
    );
    Ok(toml::Table::from_iter([(NAME.to_owned(), table.into())]))
}

/// The settings that the console would get. For the check before any change.
pub fn check(home: &Path, given: &Files) -> Result<()> {
    settings(home, given).map(drop)
}

/// Write the settings, and reach the hub with the console's key from its login.
pub async fn files(home: &Path, given: &Files) -> Result<()> {
    let table = settings(home, given)?;
    files::child_dir(&files::directory(home, false)?, &home.join(SIGN_IN), true)?;
    write(home, HOST_FILE, &toml::to_string(&table)?)?;
    reaches(home, NAME, &given.url).await
}

/// A file of this login alone.
pub fn write(home: &Path, name: &str, text: &str) -> Result<()> {
    let (managed, path) = (own(home)?, home.join(name));
    let old = managed.read(&path)?;
    if old.as_deref() != Some(text) {
        managed.write(&path, text, old.as_deref())?;
        report!("wrote {}", path.display());
    }
    Ok(())
}

/// Reach the hub with the key of `name` from its own login.
pub async fn reaches(home: &Path, name: &str, url: &str) -> Result<()> {
    let key = load(home, name)?.with_context(|| format!("{name} has no key"))?;
    let hub = NatsHub::connect_with(url, &key, Arc::new(UtcClock))
        .await
        .with_context(|| format!("the hub does not take the key of {name}"))?;
    hub.doc_get(&format!("doc.{name}.install-check"))
        .await
        .with_context(|| format!("the key of {name} cannot read its own bucket"))?;
    report!("the hub takes the key of {name} from its own login");
    Ok(())
}

/// Ask the service `name` for its health, as the operator.
pub async fn health(host: &Host, name: &str, wait: Duration) -> Result<()> {
    let settings = host.checked()?;
    let client = crate::start::operator(host, &settings).await?.1;
    let log = format!("journalctl -u {}", service(name));
    crate::start::healthy(&client, name, None, wait, &log).await
}

/// The login of `name` on this host, which no agent may have.
pub fn login(name: &str) -> Result<Option<String>> {
    let service = service(name);
    match fs::read_to_string(Path::new("/etc/systemd/system").join(&service)) {
        Ok(text) => Ok(user_of(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {service}")),
    }
}

pub fn user_of(unit: &str) -> Option<String> {
    let user = unit.lines().find_map(|l| l.strip_prefix("User="));
    user.map(str::to_owned)
}

/// The service names its login, and before there is one, the file of `root` does.
pub fn no_agent(root: &crate::refusal::Root, user: &str) -> Result<()> {
    for name in hub::APART {
        let own = [login(name)?, hub::login_apart(root, name)?];
        ensure!(
            !own.iter().flatten().any(|own| own == user),
            "{user} is the own login of {name}: no agent may run under it (hgl-ai#3931)"
        );
    }
    Ok(())
}

/// Whether the hub's login, and so any agent under it, is kept out of the console's files.
pub fn closed(sys: &dyn System, app: &str, me: &str) -> Check {
    let name = format!("{app} login");
    let fix = &format!("as root: install {app} FILE again");
    let shown = Cmd::new("/usr/bin/systemctl")
        .args(["show", "-p", "User,WorkingDirectory"])
        .arg(service(app))
        .bounded_output(1 << 16);
    let shown = sys.run(&shown).ok().filter(|o| o.ok());
    let text = shown.map(|o| o.stdout).unwrap_or_default();
    let home = text
        .lines()
        .find_map(|l| l.strip_prefix("WorkingDirectory="))
        .filter(|d| d.starts_with('/'));
    let (Some(user), Some(home)) = (user_of(&text).filter(|u| !u.is_empty()), home) else {
        return Check::fail(name, "its service names no login", fix);
    };
    if user == me || user == "root" {
        return Check::fail(name, format!("it runs as {user}"), fix);
    }
    match fs::read_dir(home) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Check::ok(name, format!("{user}, whose files are closed to {me}"))
        }
        Err(_) => Check::fail(name, format!("{home} is not there"), fix),
        Ok(_) => Check::fail(name, format!("{me} can open {home}"), fix),
    }
}

/// `systemctl --user` of the hub's login.
pub fn manager(host: &Host) -> impl Fn(&[&str]) -> Result<String> {
    |args| linux::control(&host.home, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::PermissionsExt;

    const USERS: &str = "[sign_in]\nusers = [{ email = 'o@example.com' }]\n";

    fn files(settings: &str) -> Files {
        Files {
            url: "nats://192.0.2.1:4222".into(),
            settings: toml::from_str(settings).unwrap(),
        }
    }

    #[test]
    fn the_places_of_the_key_and_the_sign_in_are_not_the_owners_to_name() {
        let home = Path::new("/var/lib/c");
        let table = settings(home, &files(&format!("port = 900\n{USERS}"))).unwrap();
        let of = &table["console"];
        assert_eq!(of["port"].as_integer(), Some(900));
        assert_eq!(
            of["hub"]["credential"].as_str(),
            Some("/var/lib/c/console.cred")
        );
        assert_eq!(of["sign_in"]["dir"].as_str(), Some("/var/lib/c/sign-in"));
        for bad in [
            &format!("{USERS}dir = '/home/agent'"),
            &format!("{USERS}[hub]\nurl = 'x'"),
            // Without a user nobody would be who asks.
            "port = 900",
            "sign_in = 1",
            "sign_in = { users = [] }",
            "sign_in = { users = [{ handle = 'x' }] }",
            "sign_in = { users = [{ email = '' }] }",
            "sign_in = { users = [{ email = 'o@example.com' }, { email = ' ' }] }",
        ] {
            assert!(check(home, &files(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn doctor_says_who_can_open_the_consoles_files() {
        struct Shown(String);
        impl System for Shown {
            fn run(&self, _: &Cmd) -> std::io::Result<Output> {
                Ok(Output::success(self.0.clone()))
            }
        }
        let level = |user: &str, dir: &str| {
            let sys = Shown(format!("User={user}\nWorkingDirectory={dir}\n"));
            closed(&sys, NAME, "svc").level
        };
        use hgl_ai_kit::Level;
        let made = OwnedDir::new("console-login").unwrap();
        let of = |name: &str| made.path().join(name).to_str().unwrap().to_owned();
        let (open, shut) = (of("open"), of("shut"));
        // Else nothing could remove it, also after a failed assertion.
        struct Opened<'a>(&'a str);
        impl Drop for Opened<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
            }
        }
        let _opened = Opened(&shut);
        for (dir, mode) in [(&open, 0o700), (&shut, 0o000)] {
            fs::create_dir(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        }
        // The one good answer: reading is refused.
        assert_eq!(level("own", &shut), Level::Ok);
        // This process can open it, so an agent beside it could too.
        assert_eq!(level("own", &open), Level::Fail);
        assert_eq!(level("own", &of("none")), Level::Fail);
        assert_eq!(level("own", ""), Level::Fail);
        for user in ["", "svc", "root"] {
            assert_eq!(level(user, &shut), Level::Fail, "{user}");
        }
    }
}

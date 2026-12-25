//! The unit's program: `src/main.rs` runs it as it is here.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};

use crate::{
    service,
    settings::{Live, OPEN_FIX},
    signin, way,
};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

/// The unit's commands.
pub struct Console {
    /// Where the look at who can change the host file begins ([`Live::below`]).
    top: PathBuf,
}

impl Console {
    /// The program: each directory on the way to the host file counts, from the root on.
    pub fn from_root() -> Self {
        Self::below(Path::new("/"))
    }

    /// For a test alone, as [`Live::below`]. No argument, setting or variable of the
    /// program leads here.
    #[doc(hidden)]
    pub fn below(top: &Path) -> Self {
        let top = top.to_owned();
        Self { top }
    }
}

/// What the program does with the hub.
enum Task {
    Serve,
    Override(way::Order),
    Sessions(signin::sessions::Ask),
}

/// `passkeys` lists the devices that can sign in, `passkeys remove ID` takes one off. It
/// needs no hub, and the service that runs no restart. It runs as the service's login, or
/// as root, with the service's host file.
fn passkeys(live: &Live, args: &[&str]) -> Result<command::Done> {
    let Some(dir) = live.now().sign_in.dir else {
        // Where others can change the file nothing of it was taken: name that directory.
        live.guarded()?;
        anyhow::bail!("set dir in [console.sign_in] of the host file");
    };
    let (value, rows) = match args {
        [] => {
            let all = signin::passkeys(&dir)?;
            (serde_json::to_value(&all)?, all)
        }
        ["remove", id] => {
            let gone = signin::remove_passkey(&dir, id)?;
            (serde_json::to_value(&gone)?, vec![gone])
        }
        _ => {
            return Err(command::Usage("usage: hgl-ai console passkeys [remove ID]".into()).into());
        }
    };
    let text = rows.iter().map(|p| {
        let used = p.last_used.as_deref().unwrap_or("never");
        let gone = if args.is_empty() { "" } else { "removed " };
        format!(
            "{gone}{}  {}  added {}  last used {used}\n",
            p.id, p.user, p.added_at
        )
    });
    Ok(command::Done::new(value, text.collect::<String>()))
}

/// Whether the file of `[console.hub]` can be read. Nothing of it is shown.
fn credential(host_file: &Path) -> Result<()> {
    let cfg = settings::load_from::<Settings>(host_file, "console")?.hub;
    let path = cfg.credential_path()?;
    let said = || format!("reading {}", path.display());
    // Looked at first: to open a pipe would wait for its writer.
    let file = std::fs::metadata(&path).with_context(said)?;
    anyhow::ensure!(file.is_file(), "{} is not a file", path.display());
    std::fs::read(&path).map(drop).with_context(said)
}

/// `[console.sign_in] dir` as it is now. The service makes one that is missing.
fn sign_in(live: &Live) -> Check {
    const NAME: &str = "sign-in";
    let set = live.now().sign_in;
    let Some(dir) = set.dir else {
        if set.users.is_empty() {
            return Check::ok(NAME, "off: [console.sign_in] has no dir and no users");
        }
        let why = "nobody can sign in: [console.sign_in] has users and no dir";
        return Check::warn(NAME, why, "set dir in [console.sign_in] of the host file");
    };
    if matches!(dir.try_exists(), Ok(false)) {
        return Check::warn(
            NAME,
            format!("{} does not exist", dir.display()),
            "correct dir in [console.sign_in], or start the console: it makes dir once there \
                are users",
        );
    }
    match signin::look(&dir) {
        Ok(keys) => Check::ok(NAME, format!("{keys} passkeys in {}", dir.display())),
        Err(e) => Check::fail(
            NAME,
            e.to_string(),
            "correct [console.sign_in] dir, or the owner and mode of the file that is named; \
                run this as the console's login",
        ),
    }
}

impl Console {
    /// `console health`: the kit takes `health` alone as its own word, and the front gives
    /// `console health`. Both print the same and end the same.
    fn health(&self, ctx: &command::Ctx) -> Result<command::Done> {
        use command::Command as _;
        let checks = self.checks(ctx);
        let value = hgl_ai_kit::way::health(self.unit(), self.version(), &checks);
        let lines: Vec<String> = checks.iter().map(Check::line).collect();
        let text = format!("{} {}\n{}", self.unit(), self.version(), lines.join("\n"));
        if hgl_ai_kit::way::any_fail(&checks) {
            let failed = anyhow::anyhow!("a check failed");
            return Err(command::WithValue::new(failed, value).text(text).into());
        }
        Ok(command::Done::new(value, text))
    }
}

impl command::Command for Console {
    fn unit(&self) -> &str {
        "console"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    /// What a start needs, as this login finds it. It reaches no hub and writes nothing. The
    /// service that runs answers `req.console.health` with its own state.
    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        const FIX: &str = "name a host file that this login can read, with a [console] table";
        let path = match ctx.host_file() {
            Ok(path) => path,
            Err(e) => return vec![Check::fail("settings", format!("{e:#}"), FIX)],
        };
        let live = Live::below(&self.top, path.clone());
        let read = settings::load_from::<toml::Table>(&path, "console");
        let settings = match &read {
            Ok(_) => live.check(),
            Err(e) => Check::fail("settings", e.to_string(), FIX),
        };
        let guarded = live.guarded();
        let safe = guarded.is_ok();
        let host_file = match guarded {
            Ok(()) => Check::ok(
                "host-file",
                format!("only root or this login can change {}", path.display()),
            ),
            Err(e) => {
                let fix = if e.open { OPEN_FIX } else { FIX };
                Check::fail("host-file", e.to_string(), fix)
            }
        };
        let mut checks = vec![settings, host_file];
        // The others rest on what the file says.
        if read.is_err() {
            return checks;
        }
        checks.push(match credential(&path) {
            Ok(()) => Check::ok("credential", "readable"),
            Err(e) => Check::fail(
                "credential",
                format!("{e:#}"),
                "correct [console.hub] in the host file, or let this login read the file",
            ),
        });
        checks.push(if safe {
            sign_in(&live)
        } else {
            Check::warn(
                "sign-in",
                "not checked: [console.sign_in] is not read from this host file",
                "mend what the check host-file names",
            )
        });
        checks
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["console"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let task = match args {
            [word @ ("health" | "override" | "passkeys" | "sessions"), ..]
                if ctx.request.is_some() =>
            {
                return Err(command::Usage(format!("{word} takes no --request")).into());
            }
            ["health"] => return self.health(ctx),
            ["passkeys", rest @ ..] => {
                return passkeys(&Live::below(&self.top, ctx.host_file()?), rest);
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Task::Override(way::parse(rest)?),
            ["sessions", rest @ ..] => Task::Sessions(signin::sessions::parse(rest)?),
            [] | ["serve"] => Task::Serve,
            _ => {
                let text = "usage: hgl-ai console serve | health | passkeys [remove ID] \
                    | sessions [--all] | sessions revoke <ID | --user USER | --all> | override";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`. The service has `[console.hub]`, and the sessions are its documents.
        let cfg: settings::HubSettings = match task {
            Task::Override(_) => settings::load_from(&path, "hub")?,
            Task::Serve | Task::Sessions(_) => {
                settings::load_from::<Settings>(&path, "console")?.hub
            }
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                let live = Arc::new(Live::below(&self.top, path));
                match task {
                    Task::Override(order) => return order.send(&hub).await,
                    Task::Sessions(ask) => return ask.run(&hub, &live).await,
                    Task::Serve => {}
                }
                let port = (live.now().port).context("set port in [console] of the host file")?;
                let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                let listener = tokio::net::TcpListener::bind(listen)
                    .await
                    .with_context(|| format!("listening on {listen}"))?;
                let address = listener.local_addr()?;
                println!("the page is at http://{address}/");
                let (running, page) = service::start(Arc::new(hub), live, address).await?;
                tokio::select! {
                    done = running.join() => done?,
                    done = page.run(listener) => {
                        done?;
                        anyhow::bail!("the page ended");
                    }
                }
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{Command as _, Ctx, Usage};

    #[test]
    fn sessions_are_refused_before_the_host_file_is_read() {
        let refused = |args: &[&str], request| {
            let ctx = Ctx {
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                request,
                ..Ctx::default()
            };
            let e = Console::from_root().run(&ctx).unwrap_err();
            assert!(e.is::<Usage>(), "{args:?}: {e}");
            e.to_string()
        };
        let id = "a".repeat(64);
        let request = Some(serde_json::json!({}));
        let said = refused(&["sessions", "revoke", &id], request);
        assert_eq!(said, "sessions takes no --request");
        refused(&["console", "sessions", "revoke", ""], None);
        refused(
            &["sessions", "revoke", "--all", "--user", "owner@example.com"],
            None,
        );
        refused(&["console", "sessions", "revoke", "--user", ""], None);
        let usage = refused(&["unknown"], None);
        assert!(usage.contains("sessions revoke <ID | --user USER | --all>"));
    }

    #[test]
    fn health_takes_no_other_word_and_no_request() {
        let ctx = |args: &[&str], request| Ctx {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            request,
            ..Ctx::default()
        };
        for ctx in [
            ctx(&["console", "health", "now"], None),
            ctx(&["console", "health"], Some(serde_json::json!({}))),
        ] {
            let e = Console::from_root().run(&ctx).unwrap_err();
            assert!(e.is::<Usage>(), "{ctx:?}: {e}");
        }
    }

    #[cfg(unix)]
    mod health {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        use hgl_ai_kit::{command, testing::schema::Schemas};
        use serde_json::Value;

        use super::*;

        /// A host file, its credential and its sign-in directory, all as they should be.
        struct Host {
            _open: tempfile::TempDir,
            top: PathBuf,
        }

        fn chmod(path: &Path, mode: u32) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        impl Host {
            fn new() -> Self {
                let (_open, top) = signin::below_open();
                let host = Self { _open, top };
                fs::create_dir(host.at("keys")).unwrap();
                chmod(&host.at("keys"), 0o700);
                host.write("console.nk", "SECRET-SEED");
                host.write("keys/passkeys.json", r#"{"users": []}"#);
                host.settings("port = 0");
                host
            }

            fn at(&self, name: &str) -> PathBuf {
                self.top.join(name)
            }

            fn write(&self, name: &str, text: &str) {
                fs::write(self.at(name), text).unwrap();
                chmod(&self.at(name), 0o600);
            }

            /// The host file, with `own` in `[console]`.
            fn settings(&self, own: &str) {
                let text = format!(
                    "[console]\n{own}\n[console.hub]\nurl = 'nats://127.0.0.1:1'\n\
                     credential = {:?}\n[console.sign_in]\ndir = {:?}\n",
                    self.at("console.nk"),
                    self.at("keys")
                );
                self.write("host.toml", &text);
            }

            /// The exit code and what is printed.
            fn ran(&self, words: &[&str]) -> (i32, String) {
                let file = self.at("host.toml").display().to_string();
                let args: Vec<String> = (words.iter().copied())
                    .chain(["--host-file", &file])
                    .map(String::from)
                    .collect();
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let console = Console::below(&self.top);
                let code = command::run(&console, &args, &mut std::io::empty(), &mut out, &mut err);
                (code, String::from_utf8(out).unwrap())
            }

            /// The exit code and each check as `NAME LEVEL`, the same by both ways to ask,
            /// with the JSON.
            fn health(&self) -> (i32, Vec<String>, Value) {
                let (code, text) = self.ran(&["console", "health", "--json"]);
                assert_eq!(self.ran(&["health", "--json"]), (code, text.clone()));
                assert!(!text.contains("SECRET-SEED"), "{text}");
                let value: Value = serde_json::from_str(&text).unwrap();
                let schema = Path::new("contracts/common/health.v1.schema.json");
                let wrong = Schemas::built().validate(schema, &value);
                assert_eq!(wrong, Vec::<String>::new(), "{value}");
                let checks = value["checks"].as_array().unwrap().iter();
                let word = |c: &Value, key: &str| c[key].as_str().unwrap().to_owned();
                let checks = checks.map(|c| format!("{} {}", word(c, "name"), word(c, "level")));
                (code, checks.collect(), value)
            }
        }

        #[test]
        fn a_host_that_is_right_passes_and_nothing_is_written() {
            let host = Host::new();
            let (code, checks, value) = host.health();
            assert_eq!(
                checks,
                ["settings ok", "host-file ok", "credential ok", "sign-in ok"],
                "{value}"
            );
            assert_eq!((code, &value["unit"]), (0, &Value::from("console")));
            // The cookie key is the service's to make.
            assert_eq!(fs::read_dir(host.at("keys")).unwrap().count(), 1);

            let (code, text) = host.ran(&["console", "health"]);
            assert_eq!((code, text.clone()), host.ran(&["health"]));
            assert_eq!(text.lines().count(), 5, "{text}");
            assert!(text.contains("\nok   credential: readable\n"), "{text}");
        }

        #[test]
        fn settings_that_are_bad_or_missing_are_named() {
            let host = Host::new();
            host.settings("port = 0\ntuning = { draw_ms = -1 }");
            let (code, checks, value) = host.health();
            assert_eq!((code, checks[0].as_str()), (0, "settings warn"), "{value}");
            let detail = value["checks"][0]["detail"].as_str().unwrap();
            assert!(detail.contains("draw_ms is -1"), "{detail}");

            host.write("host.toml", "[console");
            let (code, checks, value) = host.health();
            assert_eq!(
                (code, checks),
                (1, vec!["settings fail".into(), "host-file ok".into()]),
                "{value}"
            );

            fs::remove_file(host.at("host.toml")).unwrap();
            let (code, checks, value) = host.health();
            assert_eq!(
                (code, checks),
                (1, vec!["settings fail".into(), "host-file fail".into()]),
                "{value}"
            );
        }

        #[test]
        fn a_host_file_that_others_can_change_fails() {
            let host = Host::new();
            chmod(&host.at("host.toml"), 0o666);
            let (code, checks, value) = host.health();
            assert_eq!(code, 1);
            assert_eq!(
                checks,
                [
                    "settings warn",
                    "host-file fail",
                    "credential ok",
                    "sign-in warn"
                ],
                "{value}"
            );
        }

        #[test]
        fn a_missing_credential_fails() {
            let host = Host::new();
            fs::remove_file(host.at("console.nk")).unwrap();
            let (code, checks, value) = host.health();
            assert_eq!(
                (code, checks[2].as_str()),
                (1, "credential fail"),
                "{value}"
            );
            let detail = value["checks"][2]["detail"].as_str().unwrap();
            assert!(detail.contains("console.nk"), "{detail}");

            host.write("host.toml", "[console]\nport = 0\n");
            let (code, checks, value) = host.health();
            assert_eq!(
                (code, checks[2].as_str()),
                (1, "credential fail"),
                "{value}"
            );
        }

        #[test]
        fn the_sign_in_directory_is_looked_at() {
            let host = Host::new();
            let keys = host.at("keys");
            let sign_in = |code: i32, level: &str| {
                let (ended, checks, value) = host.health();
                let level = format!("sign-in {level}");
                assert_eq!((ended, &checks[3]), (code, &level), "{value}");
            };
            chmod(&keys, 0o755);
            sign_in(1, "fail");
            chmod(&keys, 0o700);
            for (name, bad) in [
                ("passkeys.json", "{"),
                ("signed-out.json", "{"),
                ("cookie.key", "no key"),
            ] {
                host.write(&format!("keys/{name}"), bad);
                sign_in(1, "fail");
                fs::remove_file(keys.join(name)).unwrap();
                sign_in(0, "ok");
            }
            // The service makes it, and this does not.
            fs::remove_dir(&keys).unwrap();
            sign_in(0, "warn");
            assert!(!keys.exists());
        }
    }
}

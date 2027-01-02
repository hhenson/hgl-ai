//! The installed program. With no words, or `serve`, it serves this host's
//! seats until a stop signal; `health` checks what a start needs. The others are the
//! operator's commands, which need no bridge on their host.
use super::*;
use kit::{Check, UtcClock, command, hub::nats::NatsHub};
use std::{
    ffi::OsStr,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};
use tokio::signal::unix::{Signal, SignalKind, signal};

const USAGE: &str = "bridge [serve] | bridge health | \
                     bridge status [--host HOST] [--seat SEAT] [--waiting] [--json] | \
                     bridge override [WAY ITEM ...] | bridge end turn|wait ...";

pub struct Program;

impl Program {
    pub fn main() -> std::process::ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if status_has_request(&args) {
            let mut stdin = std::io::stdin().lock();
            let code = run_args(
                &args,
                command::parse_process,
                &mut stdin,
                &mut command::stdout(),
                &mut std::io::stderr(),
            );
            return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
        command::main(&Self)
    }
}

/// Whether raw CLI arguments invoke `status` with `--request` (in either form).
/// Checked before `command::parse` reads and decodes the request payload, so
/// malformed or unreadable payloads still fail with `Usage` (exit 2).
fn status_has_request(args: &[String]) -> bool {
    let mut words = Vec::new();
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                if inline.is_none() {
                    it.next();
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let words = words.strip_prefix(&["bridge"]).unwrap_or(&words);
    has_request && matches!(words, ["status", ..])
}

fn run_args(
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn Read) -> Result<command::Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let parsed = if status_has_request(args) {
        Err(command::Usage(format!("status takes no --request\n{USAGE}")).into())
    } else {
        parse(args, stdin)
    };
    command::run_parsed(&Program, args, parsed, stdin, out, err)
}

impl command::Command for Program {
    fn unit(&self) -> &str {
        "bridge"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    /// What a start needs, without the hub. The running service answers
    /// `req.bridge.health` with its own state.
    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        let (mut checks, programs) = local_checks(ctx);
        if let Some(programs) = programs
            && programs.has_own_logins()
        {
            let formatter = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .map(|runtime| runtime.block_on(super::formatter::check()));
            checks.push(formatter.unwrap_or_else(super::formatter::unavailable));
        }
        checks
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        match args.strip_prefix(&["bridge"]).unwrap_or(&args) {
            [] | ["serve"] => {}
            ["override"] => return Ok(super::command::list()),
            ["override", rest @ ..] if ctx.request.is_none() => return way_out(ctx, rest),
            ["end", rest @ ..] if ctx.request.is_none() => return end(ctx, rest),
            ["status", ..] if ctx.request.is_some() => {
                return Err(command::Usage(format!("status takes no --request\n{USAGE}")).into());
            }
            ["status", rest @ ..] => {
                let filter = status::Filter::parse(rest)?;
                let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
                let local = tuning::local_host(ctx.host_file());
                return on_hub(ctx, async |hub: &Arc<dyn Hub>| {
                    status::look(hub, contracts, &filter, local.as_deref()).await
                });
            }
            _ => return Err(command::Usage(USAGE.into()).into()),
        }
        // Before the first worker's lock and the kit's service. Not by `tracing`, whose filter is `warn` for a service.
        eprintln!("{}", nofile::start());
        let opts = Options::load_from(&ctx.host_file()?)?;
        let (url, credential) = credential(&opts)?;
        // Kept across restarts of this process: a stopped drain is of a boot.
        let boot = kit::way::boot().context("cannot read when this host last started")?;
        let boot_id = kit::way::boot_id();
        let boot = service::Boot::new(boot, boot_id);
        // Dropped after the runtime, which ends the turns that a stop cut short.
        let mut locks = Locks::default();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let term = signal(SignalKind::terminate())?;
                let int = signal(SignalKind::interrupt())?;
                let next = |(mut term, mut int): (Signal, Signal)| async move {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                    Some(((), (term, int)))
                };
                let signals = futures::stream::unfold((term, int), next);
                tokio::pin!(signals);
                let hub = tokio::select! {
                    hub = NatsHub::connect(&url, &credential, Arc::new(UtcClock)) => hub?,
                    () = service::asked(&mut signals) => return Ok(()),
                };
                Bridge::serve_with(&mut locks, Arc::new(hub), opts, boot, signals).await
            })?;
        Ok(command::Done::new(Value::Null, ""))
    }
}

fn local_checks(ctx: &command::Ctx) -> (Vec<Check>, Option<Programs>) {
    let read = ctx
        .host_file()
        .and_then(|file| Ok(Options::load_from_with_warnings(&file)?));
    let (opts, login_warnings) = match read {
        Ok(both) => both,
        Err(error) => {
            return (
                vec![Check::fail(
                    "settings",
                    format!("{error:#}"),
                    "correct [bridge] in the host file",
                )],
                None,
            );
        }
    };
    let settings_check = if login_warnings.is_empty() {
        Check::ok("settings", format!("host {}, {}", opts.host, opts.tuning))
    } else {
        Check::warn(
            "settings",
            format!(
                "host {}, {}; {}",
                opts.host,
                opts.tuning,
                login_warnings.join("; ")
            ),
            "correct the login files in data_dir/logins",
        )
    };
    let mut checks = vec![settings_check];
    checks.push(match credential(&opts) {
        Ok(_) => Check::ok("credential", "readable"),
        Err(error) => Check::fail(
            "credential",
            format!("{error:#}"),
            "stage the bridge again with install",
        ),
    });
    let built = Contracts::built().and_then(|_| Senders::built());
    checks.push(match built {
        Ok(_) => Check::ok("contracts", "built into the program"),
        Err(error) => Check::fail("contracts", error, "stage the bridge again with install"),
    });
    let programs = Programs::of(&opts);
    checks.push(programs.check());
    (checks, Some(programs))
}

fn end(ctx: &command::Ctx, words: &[&str]) -> Result<command::Done> {
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    let end = ending::parse(words, &mut contracts)?;
    on_hub(ctx, async |hub: &Arc<dyn Hub>| {
        end.send(&**hub, &in_force(ctx, &**hub).await).await
    })
}

fn way_out(ctx: &command::Ctx, words: &[&str]) -> Result<command::Done> {
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    let order = super::command::parse(words, &mut contracts)?;
    on_hub(ctx, async |hub: &Arc<dyn Hub>| {
        order.send(&**hub, &in_force(ctx, &**hub).await).await
    })
}

/// The figures of this command: the host file's, and the live wait of the bridge's host
/// where the file names one.
async fn in_force(ctx: &command::Ctx, hub: &dyn Hub) -> tuning::InForce {
    let host = tuning::local_host(ctx.host_file());
    tuning::with_live_wait(hub, host.as_deref(), tuning::for_command(ctx.host_file())).await
}

/// The hub takes an override and an end from the operator, so a command goes with the
/// caller's own `[hub]`, never with the bridge's.
fn on_hub(
    ctx: &command::Ctx,
    ask: impl AsyncFnOnce(&Arc<dyn Hub>) -> Result<command::Done>,
) -> Result<command::Done> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let settings = || Ok(kit::settings::load_from(&ctx.host_file()?, "hub")?);
            let hub = command::hub(ctx, settings).await?;
            ask(&hub).await
        })
}

/// The hub's address and the bridge's credential file, which is there.
fn credential(opts: &Options) -> Result<(String, PathBuf)> {
    let hub = opts.hub.as_ref().context("no [bridge.hub]")?;
    let path = hub.credential_path()?;
    std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    Ok((hub.url.clone(), path))
}

/// The programs that this host's turns and sessions need. Refreshed on each
/// beat as effective logins change so live health stays current.
#[derive(Clone)]
pub(super) struct Programs(Arc<Mutex<ProgramsInner>>);

struct ProgramsInner {
    roles: PathBuf,
    /// By runtime, for each that a login of this user is of.
    adaptors: BTreeMap<String, PathBuf>,
    played: Option<PlayedCommand>,
}

impl ProgramsInner {
    fn of(opts: &Options) -> Self {
        let adaptor = |runtime: &str| {
            let set = opts.adaptors.get(runtime).cloned();
            set.unwrap_or_else(|| format!("seat-{runtime}").into())
        };
        // Another user's adaptor is found in that user's own files.
        let own = opts.own_user();
        let here = opts
            .logins
            .values()
            .filter(|login| Some(&login.user) == own.as_ref());
        let runtimes = here.map(|login| &login.runtime);
        Self {
            roles: opts.roles.clone(),
            adaptors: runtimes.map(|r| (r.clone(), adaptor(r))).collect(),
            played: opts.played_command.clone(),
        }
    }

    /// Without `roles` no turn runs. Without an adaptor its runtime alone is out.
    fn check(&self) -> Check {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if !runs(&self.roles, &path) {
            return Check::fail(
                "programs",
                format!("{} is not a program", self.roles.display()),
                "stage roles with install",
            );
        }
        let missing: Vec<_> = self
            .adaptors
            .values()
            .filter(|program| !runs(program, &path))
            .map(|program| program.display().to_string())
            .collect();
        if missing.is_empty() {
            Check::ok("programs", "roles and the adaptor of each own login")
        } else {
            Check::warn(
                "programs",
                format!("missing {}", missing.join(", ")),
                "stage the seat adaptors with install",
            )
        }
    }
}

impl Programs {
    pub fn of(opts: &Options) -> Self {
        Self(Arc::new(Mutex::new(ProgramsInner::of(opts))))
    }

    pub fn update(&self, opts: &Options) {
        *self.0.lock().unwrap() = ProgramsInner::of(opts);
    }

    pub fn check(&self) -> Check {
        self.0.lock().unwrap().check()
    }

    fn has_own_logins(&self) -> bool {
        !self.0.lock().unwrap().adaptors.is_empty()
    }

    pub async fn formatter(&self) -> Option<Check> {
        if !self.has_own_logins() {
            return None;
        }
        let played = self.0.lock().unwrap().played.clone();
        Some(match played {
            Some(played) => super::formatter::check_played(&played),
            None => super::formatter::check().await,
        })
    }
}

/// Whether `Command::new(program)` finds a program: a bare name is looked up.
fn runs(program: &Path, path: &OsStr) -> bool {
    let executable = |file: &Path| {
        file.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.components().count() > 1 {
        return executable(program);
    }
    std::env::split_paths(path).any(|dir| executable(&dir.join(program)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::command::Command as _;

    fn executable(path: &Path) {
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn health(dir: &Path, more: &str) -> Vec<String> {
        let file = dir.join("host.toml");
        let text = format!(
            "[bridge]\nhost = 'one'\nroles = '{0}/roles'\ndata_dir = '{0}/data'\n\
             contracts = '{0}/contracts'\n{more}",
            dir.display()
        );
        std::fs::write(&file, text).unwrap();
        let ctx = command::Ctx {
            host_file: Some(file),
            ..Default::default()
        };
        local_checks(&ctx).0.iter().map(Check::line).collect()
    }

    /// The host is known by its name alone: without the keys that only the service needs,
    /// and beside figures that are refused.
    #[tokio::test(start_paused = true)]
    async fn a_command_finds_its_live_wait_whatever_else_the_host_file_has() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let rules = json!({"bridge": {"override_wait_s": {"one": 20}}});
        p.connect("rules").doc_create(RULES, rules).await.unwrap();
        let hub = p.connect("operator");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let ctx = command::Ctx {
            host_file: Some(file.clone()),
            ..Default::default()
        };
        for (text, wait) in [
            ("[bridge]\nhost = 'one'\n", 20),
            ("[bridge]\nhost = 'one'\n[bridge.tuning]\nno_such = 1\n", 20),
            (
                "[bridge]\nhost = 'two'\n[bridge.tuning]\noverride_wait_s = 40\n",
                40,
            ),
            ("[bridge.tuning]\noverride_wait_s = 40\n", 40),
        ] {
            std::fs::write(&file, text).unwrap();
            let (tuning, wrong) = in_force(&ctx, &*hub).await;
            assert_eq!((tuning.override_wait_s, wrong), (wait, None), "{text}");
        }
    }

    /// The tables that install writes: its own beside the bridge's, and a
    /// login whose runtime has no program.
    #[test]
    fn health_reads_what_install_stages_and_names_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let hub = format!(
            "[bridge.hub]\nurl = 'nats://127.0.0.1:1'\ncredential = '{}/key'\n",
            dir.path().display()
        );
        let own = accounts::own_user().unwrap();
        let login = format!(
            "[bridge.logins.main]\nuser = '{own}'\nruntime = 'none-such'\nlogin_dir = true\n\
             [bridge.logins.far]\nuser = '{own}-2'\nruntime = 'no-such'\nlogin_dir = true\n\
             [install]\nbase = 'x'\n[seat-codex]\nhost = 'one'\n"
        );
        let all = format!("{hub}{login}");
        let lines = health(dir.path(), &all);
        assert!(lines[1].starts_with("FAIL credential"), "{lines:?}");
        assert!(lines[3].starts_with("FAIL programs"), "{lines:?}");

        std::fs::write(dir.path().join("key"), "").unwrap();
        executable(&dir.path().join("roles"));
        let lines = health(dir.path(), &all);
        assert!(lines[0].contains("host one"), "{lines:?}");
        assert!(lines[..3].iter().all(|l| l.starts_with("ok")), "{lines:?}");
        assert!(
            lines[3].starts_with("warn") && lines[3].contains("missing seat-none-such;"),
            "{lines:?}"
        );
        let adaptor = dir.path().join("adaptor");
        executable(&adaptor);
        let set = format!("[bridge.adaptors]\nnone-such = '{}'\n", adaptor.display());
        let lines = health(dir.path(), &format!("{set}{all}"));
        assert!(lines.iter().all(|l| l.starts_with("ok")), "{lines:?}");

        for bad in [
            "[bridge.hub]\nurl = 'x'\ncredential = 'y'\ntoken = 'z'\n",
            "[bridge.logins.main]\nuser = 'hgl'\nruntime = 'codex'\n",
            "[bridge.login.main]\nuser = 'hgl'\nruntime = 'codex'\nlogin_dir = true\n",
        ] {
            let lines = health(dir.path(), bad);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("FAIL settings"), "{lines:?}");
        }
    }

    #[test]
    fn health_reads_per_login_files_and_warns_without_leaking_secrets() {
        const MARKER: &str = "secret-health-4d2c";
        let dir = tempfile::tempdir().unwrap();
        let hub = format!(
            "[bridge.hub]\nurl = 'nats://127.0.0.1:1'\ncredential = '{}/key'\n",
            dir.path().display()
        );
        std::fs::write(dir.path().join("key"), "").unwrap();
        executable(&dir.path().join("roles"));
        let own = accounts::own_user().unwrap();
        let logins_dir = dir.path().join("data/logins");
        std::fs::create_dir_all(&logins_dir).unwrap();
        std::fs::write(
            logins_dir.join("added.toml"),
            format!("[login]\nuser = '{own}'\nruntime = 'none-such'\nlogin_dir = true\n"),
        )
        .unwrap();
        let lines = health(dir.path(), &hub);
        assert!(lines[0].starts_with("ok   settings"), "{lines:?}");
        assert!(
            lines[3].starts_with("warn") && lines[3].contains("missing seat-none-such;"),
            "{lines:?}"
        );

        std::fs::write(
            logins_dir.join("broken.toml"),
            format!("[login]\nuser = '{MARKER}\n"),
        )
        .unwrap();
        let lines = health(dir.path(), &hub);
        assert!(lines[0].starts_with("warn settings"), "{lines:?}");
        assert!(lines[0].contains("login broken"), "{lines:?}");
        assert!(!lines[0].contains(MARKER), "{lines:?}");
    }

    #[test]
    fn a_bare_name_is_looked_up_as_a_command_is() {
        let dir = tempfile::tempdir().unwrap();
        executable(&dir.path().join("seat-x"));
        std::fs::write(dir.path().join("seat-y"), "").unwrap();
        let path = dir.path().as_os_str();
        assert!(runs(Path::new("seat-x"), path));
        assert!(!runs(Path::new("seat-y"), path));
        assert!(!runs(Path::new("seat-x"), OsStr::new("/nonexistent")));
        assert!(runs(&dir.path().join("seat-x"), OsStr::new("")));
    }

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let mut input = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_args(&args, command::parse, &mut input, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    #[test]
    fn status_rejects_bad_flags_and_request_with_usage() {
        for args in [
            &["bridge", "status", "--unknown"][..],
            &["status", "--host"][..],
            &["bridge", "status", "--host="][..],
            &["bridge", "status", "--seat"][..],
            &["bridge", "status", "--seat=bad.key"][..],
            &["bridge", "status", "--waiting=true"][..],
            &["bridge", "status", "--host", "one", "--host", "two"][..],
            &["bridge", "status", "extra"][..],
        ] {
            let (code, out, _) = call(args, "");
            assert_eq!((code, out.as_str()), (command::EXIT_USAGE, ""), "{args:?}");
        }
        for (args, stdin) in [
            (&["bridge", "status", "--request", "-"][..], "{}"),
            (&["bridge", "status", "--request", "-"], "not json"),
            (&["status", "--request=-", "--json"], "{"),
            (&["bridge", "--request", "missing.json", "status"], ""),
            (&["--host-file", "h.toml", "status", "--request"], ""),
        ] {
            let (code, out, err) = call(args, stdin);
            assert_eq!((code, out.as_str()), (command::EXIT_USAGE, ""), "{args:?}");
            for part in [
                "status takes no --request",
                "--host HOST",
                "--seat SEAT",
                "--waiting",
            ] {
                assert!(err.contains(part), "{err}");
            }
        }
        let serve = ["--host-file", "status", "--request", "-", "serve"];
        let serve: Vec<String> = serve.into_iter().map(String::from).collect();
        assert!(!status_has_request(&serve));

        for args in [
            &["bridge", "status"][..],
            &["bridge", "status", "--waiting"][..],
        ] {
            let ctx = command::Ctx {
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                request: Some(json!({})),
                ..Default::default()
            };
            let error = Program.run(&ctx).unwrap_err();
            assert!(error.is::<command::Usage>(), "{args:?}: {error:#}");
            let text = error.to_string();
            for part in [
                "status takes no --request",
                "--host HOST",
                "--seat SEAT",
                "--waiting",
            ] {
                assert!(text.contains(part), "{text}");
            }
        }
    }
}

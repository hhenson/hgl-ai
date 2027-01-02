// Installation runs on the main thread. Buffer its progress for a single
// JSON response, keeping interactive challenges on stderr.
thread_local! {
    static MESSAGES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}
macro_rules! report {
    ($($args:tt)*) => {
        crate::MESSAGES.with_borrow_mut(|messages| match messages {
            Some(lines) => lines.push(format!($($args)*)),
            None => println!($($args)*),
        })
    };
}

mod access;
mod applications;
mod change;
mod client;
mod components;
mod conf;
mod console;
mod doctor;
mod files;
pub mod forge;
mod further;
mod hub;
mod isolation;
mod limits;
mod linux;
mod login;
mod logins;
mod mac_pairs;
mod maintenance;
mod managed;
mod owner;
mod pair;
mod places;
mod plan;
mod reader;
mod reads;
mod receiver;
mod refusal;
mod release;
mod requests;
mod rights;
mod start;
mod store;
mod sweep;
pub mod sys;
#[cfg(test)]
mod test_dirs;
#[cfg(test)]
use refusal::tests::root_of;
mod tools;
mod tty;
mod weight;
mod window;
mod worker;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    io::{Read, stdin},
    net::Ipv4Addr,
    path::PathBuf,
};

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    machine: String,
    account: String,
    uid: u32,
    home: PathBuf,
    host: String,
    listen: Ipv4Addr,
    loopback: Ipv4Addr,
    client: u16,
    local: u16,
    monitor: u16,
    memory_mib: u32,
    file_mib: u32,
    /// How many consumers a stream may have. The server's own default is 1000, and the
    /// bridge keeps one on `NOTE` for each worker (hgl-ai#5403).
    #[serde(default = "stream_consumers")]
    stream_consumers: u32,
    /// How long the hub may take to read its configuration again.
    #[serde(default = "reload_seconds")]
    reload_seconds: u32,
    /// How long the hub keeps a reply, and knows a request that is asked again. Without it
    /// a hub that is there keeps its own, so no command that applies the hub's own profile
    /// changes it, and a new one gets [`hub::REPLY_AGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_age_seconds: Option<u32>,
    /// How often it is asked in that time whether it has.
    #[serde(default = "reload_check_ms")]
    reload_check_ms: u32,
    #[serde(default)]
    other_hosts: Vec<String>,
    #[serde(default)]
    remove_hosts: Vec<String>,
    /// Those of `other_hosts` whose deploy agent gets a key of its own (hgl-ai#2777).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deploy_agents: Vec<String>,
    /// The hosts whose deploy agent loses its key, and nothing else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remove_deploy_agents: Vec<String>,
    /// How deletion markers leave the buckets. Without it a hub that is there keeps its own
    /// settings, and a new one has the defaults. Last, as it is a table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sweep: Option<sweep::Settings>,
}

const MEMORY_MIB: std::ops::RangeInclusive<u32> = 64..=4096;
/// Up to 4 TiB. What the disk holds is checked on the host ([`linux::store_fits`]).
const FILE_MIB: std::ops::RangeInclusive<u32> = 64..=4_194_304;

fn stream_consumers() -> u32 {
    10_000
}
fn reload_seconds() -> u32 {
    30
}
fn reload_check_ms() -> u32 {
    100
}

impl Profile {
    fn hosts(&self) -> Vec<String> {
        std::iter::once(self.host.clone())
            .chain(self.other_hosts.iter().cloned())
            .collect()
    }
    fn url(&self) -> String {
        hub::local_url(&self.listen.to_string(), self.client)
    }
    fn monitor_addr(&self) -> std::net::SocketAddrV4 {
        std::net::SocketAddrV4::new(self.loopback, self.monitor)
    }
    fn memory_bytes(&self) -> u64 {
        u64::from(self.memory_mib) << 20
    }
    fn file_bytes(&self) -> u64 {
        u64::from(self.file_mib) << 20
    }
    fn reply_age(&self) -> Option<std::time::Duration> {
        let age = self.reply_age_seconds?;
        Some(std::time::Duration::from_secs(age.into()))
    }
    fn ports(&self) -> [u16; 3] {
        [self.client, self.local, self.monitor]
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.uid != 0
                && !self.account.is_empty()
                && !self.account.starts_with('-')
                && self
                    .account
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c)),
            "invalid account"
        );
        let mut names = std::collections::BTreeSet::new();
        for host in self.hosts().into_iter().chain(self.remove_hosts.clone()) {
            ensure!(
                hgl_ai_kit::hub::is_host(&host) && names.insert(host),
                "invalid or repeated host"
            );
        }
        let mut agents = std::collections::BTreeSet::new();
        for host in &self.deploy_agents {
            ensure!(
                self.other_hosts.contains(host) && agents.insert(host),
                "deploy_agents names hosts of other_hosts, each once. The hub's own host has its agent already"
            );
        }
        for host in &self.remove_deploy_agents {
            ensure!(
                hgl_ai_kit::hub::is_host(host) && agents.insert(host),
                "remove_deploy_agents names hosts that deploy_agents does not, each once"
            );
        }
        let home = self.home.to_str().context("home")?;
        ensure!(
            self.home.is_absolute()
                && home.len() > 1
                && home
                    .split('/')
                    .skip(1)
                    .all(|part| !matches!(part, "" | "." | "..")
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
            "invalid home"
        );
        let [a, b, ..] = self.listen.octets();
        ensure!(
            self.listen.is_private() || (a == 100 && (64..128).contains(&b)),
            "private client address required"
        );
        ensure!(self.loopback.is_loopback(), "loopback address required");
        let mut ports = self.ports();
        ports.sort();
        ensure!(
            ports[0] >= 1024 && ports[0] != ports[1] && ports[1] != ports[2],
            "invalid or duplicate ports"
        );
        for (name, given, range) in [
            ("memory_mib", self.memory_mib, MEMORY_MIB),
            ("file_mib", self.file_mib, FILE_MIB),
        ] {
            ensure!(
                range.contains(&given),
                "{name} is {given} and must be {} to {}",
                range.start(),
                range.end()
            );
        }
        ensure!(
            (1000..=100_000).contains(&self.stream_consumers),
            "stream_consumers must be 1000 to 100000"
        );
        ensure!(
            (1..=3600).contains(&self.reload_seconds),
            "reload_seconds must be 1 to 3600"
        );
        ensure!(
            self.reply_age_seconds
                .is_none_or(|age| hub::REPLY_AGES.contains(&age)),
            "reply_age_seconds must be {} to {}",
            hub::REPLY_AGES.start(),
            hub::REPLY_AGES.end()
        );
        ensure!(
            (10..=10_000).contains(&self.reload_check_ms),
            "reload_check_ms must be 10 to 10000"
        );
        if let Some(sweep) = &self.sweep {
            sweep.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Prepare,
    Apply,
    Verify,
    Switch,
    RecoverRemoval,
    /// Change what units may do and nothing else, while they run.
    Rights,
}

use std::process::ExitCode;

fn offline(e: &anyhow::Error) -> bool {
    use async_nats::jetstream::context::{
        AccountError, AccountErrorKind, RequestError, RequestErrorKind,
    };
    // JetStream can wrap a core request failure or replace a timeout
    // with its own source-less account error. Server rejections stay failures.
    e.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<hgl_ai_kit::HubError>(),
            Some(hgl_ai_kit::HubError::Unreachable { .. })
        ) || cause.downcast_ref::<AccountError>().is_some_and(|e| {
            matches!(
                e.kind(),
                AccountErrorKind::TimedOut | AccountErrorKind::JetStreamUnavailable
            )
        }) || cause.downcast_ref::<RequestError>().is_some_and(|e| {
            matches!(
                e.kind(),
                RequestErrorKind::TimedOut | RequestErrorKind::NoResponders
            )
        }) || cause.is::<async_nats::RequestError>()
    })
}

fn error_exit(e: &anyhow::Error) -> ExitCode {
    if offline(e) {
        ExitCode::from(10)
    } else {
        ExitCode::FAILURE
    }
}

/// What a command says of its failure, with every cause. A cause that can hold a credential is
/// left out where the error is made, so none is left out here.
fn failure(e: &anyhow::Error, json: bool) -> String {
    if json {
        serde_json::json!({"ok":false,"error":format!("{e:#}")}).to_string()
    } else {
        format!("Error: {e:#}")
    }
}

fn main() -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    if exe.file_name() == Some(std::ffi::OsStr::new("hgl-v3-seat")) {
        return further::run();
    }
    cli()
}

#[tokio::main(flavor = "current_thread")]
async fn cli() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let json = args.iter().any(|a| a == "--json");
    let single = args.iter().any(|a| a == "--single-user");
    let args = args
        .iter()
        .map(String::as_str)
        .filter(|a| !matches!(*a, "--json" | "--single-user"))
        .collect::<Vec<_>>();
    match dispatch(&args, json, single).await {
        Ok(code) => code,
        Err(e) => {
            if json {
                println!("{}", failure(&e, json));
            } else {
                eprintln!("{}", failure(&e, json));
            }
            error_exit(&e)
        }
    }
}

async fn dispatch(args: &[&str], json: bool, single: bool) -> Result<ExitCode> {
    if args.first() == Some(&"doctor") {
        let (checks, unreachable) = match args {
            ["doctor"] if single => {
                let login = client::single_user::Login::here()?;
                let mut checks = login.layout();
                let mut unreachable = false;
                if !hgl_ai_kit::way::any_fail(&checks) {
                    let host = login.open()?;
                    let unstaged = login.unstaged(&host.system(), &host);
                    let (more, offline) = match unstaged {
                        Some(rows) => (rows, false),
                        None => doctor::run(&host).await?,
                    };
                    checks.extend(more);
                    unreachable = offline;
                }
                (checks, unreachable)
            }
            _ if single => anyhow::bail!("see help doctor"),
            ["doctor"] => doctor::run(&client::Host::open_to_diagnose()?).await?,
            ["doctor", "backup", src, pin, rest @ ..] => {
                use hgl_ai_kit::{Clock, UtcClock};
                let (mut limit, mut scratch) = (forge::backup::MAX_AGE_SECS, None);
                let mut rest = rest;
                loop {
                    rest = match rest {
                        [] => break,
                        ["--max-age-secs", secs, more @ ..] => {
                            limit = secs.parse()?;
                            more
                        }
                        ["--verify-restore", dir, more @ ..] => {
                            scratch = Some(*dir);
                            more
                        }
                        _ => anyhow::bail!("see help doctor"),
                    };
                }
                let mut checks = vec![forge::backup::doctor_check(
                    src.as_ref(),
                    pin,
                    UtcClock.now().timestamp(),
                    limit,
                )];
                if let Some(dir) = scratch {
                    checks.push(forge::backup::practise(src.as_ref(), pin, dir.as_ref()));
                }
                (checks, false)
            }
            _ => anyhow::bail!("see help doctor"),
        };
        if json {
            println!("{}", serde_json::to_string(&checks)?);
        } else {
            for c in &checks {
                println!("{}", c.line().replace(char::is_control, " "));
            }
        }
        return Ok(if unreachable {
            ExitCode::from(10)
        } else if hgl_ai_kit::way::any_fail(&checks) {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    if json {
        MESSAGES.set(Some(vec![]));
    }
    if args == ["install", "rights"] && !single {
        let request = rights::Request::read(stdin())?;
        let (_, profile) = plan::profile(&home()?)?;
        profile.validate()?;
        let host = linux::Host::open(&profile)?;
        let left = plan::give_rights(&profile, &host, request).await?;
        if let Some(messages) = MESSAGES.take() {
            let said = serde_json::json!({"ok": true, "messages": messages, "left_out": left});
            println!("{said}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let help = args.first() == Some(&"help") || args.contains(&"--help");
    if single && !help {
        single_user(args)?;
    } else {
        install(args).await?;
    }
    if let Some(messages) = MESSAGES.take() {
        println!("{}", serde_json::json!({"ok":true,"messages":messages}));
    }
    Ok(ExitCode::SUCCESS)
}

/// The commands of one person's own Mac. No other command takes `--single-user`.
fn single_user(args: &[&str]) -> Result<()> {
    let login = client::single_user::Login::here()?;
    match args {
        ["install"] | ["install", "prepare"] => login.prepare(&sys::RealSystem),
        ["install", "stage"] => login.open()?.stage(input()?),
        ["install", "apply", rest @ ..] if matches!(rest, [] | ["--bridge-exit-seconds", _]) => {
            let exit = rest
                .get(1)
                .map(|seconds| seconds.parse::<u32>())
                .transpose();
            let exit = exit.context("invalid --bridge-exit-seconds")?;
            let host = login.open()?;
            whole(login.apply(&host.system(), &host, &host.settings()?, exit))
        }
        ["install", "stop", names @ ..] => whole(login.stop(&sys::RealSystem, names)),
        ["install", "login", account, "--runtime", runtime, rest @ ..]
            if rest.iter().all(|a| matches!(*a, "--pasted" | "--reauth")) =>
        {
            let host = login.open_to_read()?;
            let user = host.settings()?.user;
            let pasted = rest.contains(&"--pasted") || *runtime == "claude";
            let reauth = rest.contains(&"--reauth");
            login::install(&host, account, runtime, &user, pasted, reauth)
        }
        ["install", "login", account, "--remove"] => {
            whole(login::remove(&login.open_to_read()?, account))
        }
        _ => anyhow::bail!("--single-user does not go with this command, see help install"),
    }
}

async fn install(args: &[&str]) -> Result<()> {
    let mode = match args {
        ["install", "programs", rest @ ..] => return whole(client::programs::run(rest)),
        ["install", "deploy-setup", rest @ ..] => return whole(client::deploy_setup::run(rest)),
        ["install", "check-forge", root] => return forge::adopt::check(root.as_ref(), input()?),
        ["install", "check-rights"] => return forge::check(input()?),
        ["install", "backup", src, dst] => {
            return forge::backup::transfer(src.as_ref(), dst.as_ref(), None);
        }
        ["install", "restore", src, dst, sha] => {
            return forge::backup::transfer(src.as_ref(), dst.as_ref(), Some(sha));
        }
        ["install", "restore", src, dst, sha, "--replace"] => {
            return forge::backup::replace(src.as_ref(), dst.as_ref(), sha);
        }
        ["install", "prune-backups", dir, "--keep", keep] => {
            return forge::backup::prune(dir.as_ref(), keep.parse()?);
        }
        ["install"] | ["install", "prepare"] => Mode::Prepare,
        ["install", "apply"] => Mode::Apply,
        ["install", "verify"] => Mode::Verify,
        ["install", "switch", "--quiesced", "--effects-settled"] => Mode::Switch,
        [
            "install",
            "recover-removal",
            "--quiesced",
            "--effects-settled",
        ] => Mode::RecoverRemoval,
        ["install", "landing", file, rest @ ..]
            if matches!(rest, [] | ["--undo"] | ["--policy"]) =>
        {
            let owner = owner::Owner {
                sys: &sys::RealSystem,
                uid: 0,
                base: "/".into(),
                installer: std::env::current_exe()?,
            };
            owner::stop_by_signals();
            if rest == ["--policy"] {
                return whole(owner.replace_policy(file.as_ref()));
            }
            return whole(owner.landing(file.as_ref(), !rest.is_empty()));
        }
        ["install", "console", file] => {
            let owner = owner::Owner {
                sys: &sys::RealSystem,
                uid: 0,
                base: "/".into(),
                installer: std::env::current_exe()?,
            };
            owner::stop_by_signals();
            return owner.console(file.as_ref());
        }
        ["install", "release", file] => {
            let owner = owner::Owner {
                sys: &sys::RealSystem,
                uid: 0,
                base: "/".into(),
                installer: std::env::current_exe()?,
            };
            owner::stop_by_signals();
            return whole(owner.release(file.as_ref()));
        }
        ["install", "window", file, rest @ ..] => {
            let words = window::Words::read(rest)?;
            let owner = owner::Owner {
                sys: &sys::RealSystem,
                uid: 0,
                base: "/".into(),
                installer: std::env::current_exe()?,
            };
            owner::stop_by_signals();
            return whole(owner.window(file.as_ref(), words));
        }
        // Its parts: two as the v3 user, and two as the forge's.
        ["install", "window-lander"] => {
            return whole(window::lander(&client::Host::open()?, &request()?).await);
        }
        ["install", "window-landed"] => {
            let started = tokio::time::Instant::now();
            let host = client::Host::open()?;
            return whole(window::landed(started, &host, &request()?).await);
        }
        ["install", "window-guard"] => return whole(receiver::guards(&request()?)),
        ["install", "window-forge"] => {
            let request: access::window::Request = request()?;
            return whole(request.run(&request.door.limits.system()));
        }
        ["install", "pairs", file] => {
            let owner = owner::Owner {
                sys: &sys::RealSystem,
                uid: 0,
                base: "/".into(),
                installer: std::env::current_exe()?,
            };
            owner::stop_by_signals();
            return whole(owner.pairs(file.as_ref()));
        }
        ["install", "pair", unit, rest @ ..]
            if matches!(rest, [] | ["--back"] | ["--release", _]) =>
        {
            let mut host = client::Host::open()?;
            let home = host.home.clone();
            let (root, io) = (&pair::root(&host)?, pair::Real(&home));
            if rest == ["--back"] {
                return whole(pair::back(root, &mut host, unit, &io));
            }
            return whole(pair::switch(
                root,
                &mut host,
                unit,
                rest.get(1).copied(),
                &io,
            ));
        }
        // The parts of `release` that `console` has not: as its login, or as the forge's user.
        ["install", "release-check"] => return whole(release::check(&home()?, &request()?)),
        ["install", "release-files"] => {
            return whole(release::files(&home()?, &request()?).await);
        }
        ["install", "release-forge"] => {
            let request: access::release::Request = request()?;
            return whole(request.run(&request.door.limits.system()));
        }
        ["install", "release-token", label] => {
            let request: access::release::Request = request()?;
            let (system, user) = (request.door.limits.system(), &request.user);
            let made = request
                .door
                .generate(&system, &user.name, label, &user.scopes);
            return whole(made.map(|token| print!("{token}")));
        }
        ["install", "release-token-lacks", path] => {
            let request: access::release::Request = request()?;
            let token = client::secret(&home()?, path.as_ref())?;
            let system = request.door.limits.system();
            for scope in request.door.lacks(&system, &request.user, &token)? {
                report!("{scope}");
            }
            return Ok(());
        }
        // The parts of both: the key as its own login, the rest as the hub's.
        ["install", part @ ("console-key" | "release-key")] => {
            let key = console::key(&home()?, own(part))?;
            report!("{key}");
            return Ok(());
        }
        ["install", "console-files"] => {
            return whole(console::files(&home()?, &request()?).await);
        }
        ["install", part @ ("console-handover" | "release-handover")] => {
            let host = client::Host::open()?;
            let manager = console::manager(&host);
            return whole(console::hand_over(&host, own(part), &request()?, manager));
        }
        [
            "install",
            part @ ("console-health" | "release-health"),
            wait,
        ] => {
            let wait = hgl_ai_kit::settings::parse_duration(wait).context("invalid wait")?;
            return whole(console::health(&client::Host::open()?, own(part), wait).await);
        }
        // The parts of `landing`, each run as the user whose files it handles.
        ["install", "profile"] => {
            let home = home()?;
            let (generation, profile) = plan::profile(&home)?;
            println!("# {generation}");
            // A reload changes what the hub has, and not its name.
            let now = plan::text_generation(&home)?;
            if now != generation {
                println!("# now {now}");
            }
            print!("{}", toml::to_string(&profile)?);
            return Ok(());
        }
        ["install", "buckets"] => {
            let home = home()?;
            print!("{}", plan::buckets(&home)?);
            return Ok(());
        }
        ["install", "first-event"] => {
            let home = home()?;
            let service = pair::label(&home, "lander");
            let service = ["is-enabled", &service];
            if linux::control(&home, &service).is_ok_and(|s| s == "enabled") {
                return Ok(());
            }
            let js = plan::admin(&plan::profile(&home)?.1).await?;
            return start::first_event_is_there(&js).await;
        }
        [
            "install",
            "maintain",
            "--coordinated",
            seconds,
            records,
            units @ ..,
        ] => {
            return maintenance::run(&home()?, seconds.parse()?, records.parse()?, units).await;
        }
        ["install", "sweep"] => return whole(sweep::run(&home()?).await),
        ["install", "hold-bucket", unit] => return maintenance::manual(&home()?, unit).await,
        ["install", "clear-reads"] => {
            let _held = maintenance::shared(&home()?)?;
            let js = plan::admin(&plan::profile(&home()?)?.1).await?;
            // Not `whole`, which would lose the exit code of an unreachable hub.
            return reads::run(&js).await;
        }
        ["install", "admission"] => {
            let stated = request()?;
            return whole(client::Host::open()?.check_admission(&stated).await);
        }
        ["install", "receiver-key"] => {
            let host = client::Host::open()?;
            print!(
                "{}",
                host.credential(receiver::NAME, receiver::NAME)?.render()
            );
            return Ok(());
        }
        ["install", "receiver"] => return whole(receiver::run(&request()?).await),
        ["install", "access"] => {
            let request: access::Request = request()?;
            return whole(request.run(&request.door.limits.system()));
        }
        ["install", "token", user, label] => {
            let request: access::Request = request()?;
            let made = request.issue(&request.door.limits.system(), user, label);
            return whole(made.map(|token| print!("{token}")));
        }
        ["install", "token-lacks", path] => {
            let request: access::Request = request()?;
            let token = client::secret(&home()?, path.as_ref())?;
            for scope in
                request
                    .door
                    .lacks(&request.door.limits.system(), &request.adaptor, &token)?
            {
                report!("{scope}");
            }
            return Ok(());
        }
        ["install", "token-lacks", path, "--git"] => {
            let request: access::Request = request()?;
            let user = &request.worker;
            let token = worker::token(&home()?, path.as_ref(), &request.door.api, &user.name)?;
            for scope in request
                .door
                .lacks(&request.door.limits.system(), user, &token)?
            {
                report!("{scope}");
            }
            return Ok(());
        }
        ["install", "git-login", path] => {
            let login: worker::Login = request()?;
            let held = worker::holds(&sys::RealSystem, &home()?, path.as_ref(), &login);
            return whole(held.map(|user| {
                if let Some(user) = user {
                    report!("{user}");
                }
            }));
        }
        ["install", "git-login", path, "--keep"] => {
            let login: worker::Login = request()?;
            let kept = worker::keep(&sys::RealSystem, &home()?, path.as_ref(), &login);
            return whole(kept);
        }
        ["install", "secret", path] => {
            return client::keep_secret(&home()?, path.as_ref(), &read_input()?, false);
        }
        ["install", "secret", path, "--replace"] => {
            return client::keep_secret(&home()?, path.as_ref(), &read_input()?, true);
        }
        ["install", "stop", name] => {
            anyhow::ensure!(hub::APPLICATIONS.contains(name), "{name} is no service");
            let home = home()?;
            let control = |args: &[&str]| linux::control(&home, args);
            control(&["stop", &pair::to_stop(&home, name, control)?])?;
            return Ok(());
        }
        ["install", "hub", verb @ ("free" | "stop" | "start")] => {
            let home = home()?;
            let control = |args: &[&str]| linux::control(&home, args);
            let apart = || components::busy_beside(&sys::RealSystem, &root_of(&home), &home);
            return start::hub(verb, control, apart);
        }
        ["install", "policy-pin"] => return whole(client::Host::open()?.repin(&request()?)),
        ["install", "readers", verb @ ("running" | "stop")] => {
            let host = client::Host::open()?;
            let settings = host.settings()?;
            let staged = |name: &str| settings.program.contains_key(name);
            let control = |args: &[&str]| linux::control(&host.home, args);
            let label = |name: &str| pair::to_stop(&host.home, name, control);
            for name in start::readers(verb, staged, label, control)? {
                report!("{name}");
            }
            return Ok(());
        }
        ["install", "start", rest @ ..] => {
            let (wait, names) = start::parse_args(rest)?;
            let host = client::Host::open()?;
            let control = |args: &[&str]| linux::control(&host.home, args);
            return whole(start::run(&host, &names, wait, control).await);
        }
        ["install", "migrate-workers"] => {
            return client::Host::open()?.migrate_workers(false).await;
        }
        [
            "install",
            "migrate-workers",
            "--quiesced",
            "--effects-settled",
        ] => {
            return client::Host::open()?.migrate_workers(true).await;
        }
        ["install", "host-file"] => {
            return whole(client::Host::open_to_repair()?.show_host_file());
        }
        ["install", "host-file", "--accept", reason] => {
            return whole(
                client::Host::open_to_repair()?
                    .repair_host_file(client::HostRepair::Accept, reason),
            );
        }
        ["install", "host-file", "--restore", reason] => {
            return whole(
                client::Host::open_to_repair()?
                    .repair_host_file(client::HostRepair::Restore, reason),
            );
        }
        ["install", "stage"] => {
            let mut host = client::Host::open()?;
            let stage = input()?;
            host.check_first(&stage).await?;
            return host.stage(stage);
        }
        ["install", "root", bridge, user] => return login::root_script(&home()?, bridge, user),
        ["install", "mac-budget", stage, headroom, share, jobs] => {
            return client::mac_budget::run(stage.as_ref(), headroom, share, jobs);
        }
        ["install", "mac-retired", lane, pid] => {
            use hgl_ai_kit::{Clock, UtcClock};
            return client::mac_host::retired(lane, pid, &read_input()?, UtcClock.now());
        }
        ["install", "mac-host"] => {
            let script = client::mac_host::script(input()?)?;
            report!("{}", script.trim_end());
            return Ok(());
        }
        ["install", "mac-build-check"] => return client::mac_host::build_check(),
        ["install", "mac-seat-check"] => return client::mac_host::seat_check(),
        ["install", "mac-pairs", "--build"] => {
            let part = mac_pairs::build_part(&client::Host::open()?)?;
            report!("{}", part.trim_end());
            return Ok(());
        }
        ["install", "mac-pairs"] => {
            let host = client::Host::open()?;
            let script = mac_pairs::script(&host, &input()?)?;
            report!("{}", script.trim_end());
            return Ok(());
        }
        [
            "install",
            "login",
            account,
            "--runtime",
            runtime,
            "--user",
            user,
            rest @ ..,
        ] if matches!(
            rest,
            [] | ["--pasted"] | ["--reauth"] | ["--pasted", "--reauth"] | ["--reauth", "--pasted"]
        ) =>
        {
            let host = client::Host::open_to_read()?;
            return login::install(
                &host,
                account,
                runtime,
                user,
                rest.contains(&"--pasted") || *runtime == "claude",
                rest.contains(&"--reauth"),
            );
        }
        ["install", "stopped", app] => {
            let (host, user) = (client::Host::open_to_read()?, client::login()?);
            return whole(client::mac::say_stopped(&host.system(), &host, &user, app));
        }
        ["install", "login", account, "--remove"] => {
            return whole(login::remove(&client::Host::open_to_read()?, account));
        }
        ["help", "install"] | ["install", "--help"] | ["help", "doctor"] => {
            report!("install programs [--root DIR] [--contracts] [--replace] [ROLE...]");
            report!(
                "install deploy-setup [--units A,B|none] [--observe C,D|none] [--repo NAME] [--root DIR] [--places DIR]"
            );
            report!(
                "install deploy-setup [--repo NAME] [--key KEY] [--build FILE] [--units A,B|none] [--root DIR] (in the seat home of a Mac)"
            );
            report!(
                "install prepare|apply|verify|stage < profile\ninstall host-file [--accept REASON|--restore REASON]\ninstall login ACCOUNT --runtime RUNTIME --user USER [--pasted] [--reauth]\ninstall login ACCOUNT --remove [--single-user]\ninstall root BRIDGE USER\ninstall mac-budget BUILD_STAGE HEADROOM_GIB V2_GIB V3_JOBS < V2_CONFIG\ninstall mac-host < PROFILE\ninstall mac-pairs < FILE\ninstall mac-pairs --build (in the build home, for that FILE)\ninstall stopped SERVICE (in a home of the Mac bootstrap)\ninstall landing FILE [--undo|--policy] (as root)\ninstall console FILE (as root)\ninstall release FILE (as root)\ninstall window FILE [--to v2|v3|none [--reconciled COMMIT] [--despite REASON]] (as root)\ninstall pairs FILE (as root)\ninstall pair UNIT [--release COMMIT.BUILD|--back]\ninstall start [--wait DUR] NAMES...\ninstall rights < request\ninstall recover-removal --quiesced --effects-settled < profile\ninstall migrate-workers [--quiesced --effects-settled]\ninstall clear-reads\ninstall maintain --coordinated SECONDS RECORDS UNIT...\ninstall sweep (the service of the hub's host)\ninstall hold-bucket UNIT\ninstall switch --quiesced --effects-settled < profile\ninstall prepare|stage|apply|stop --single-user (a person's own Mac: stage < FILE, apply [--bridge-exit-seconds N], stop [SERVICE...])\ninstall login ACCOUNT --runtime RUNTIME [--pasted] [--reauth] --single-user\ninstall check-forge DIR < profile\ninstall check-rights < report\ninstall backup SRC DEST\ninstall restore SRC DEST MANIFEST_SHA256 [--replace]\ninstall prune-backups DIR --keep COUNT\ndoctor [--single-user] [--json]\ndoctor backup SRC MANIFEST_SHA256 [--max-age-secs SECS] [--verify-restore DIR] [--json]"
            );
            return Ok(());
        }
        _ => anyhow::bail!("expected install or doctor, see help install"),
    };
    let profile: Profile = input()?;
    profile.validate()?;
    let host = linux::Host::open(&profile)?;
    plan::run(&profile, &host, mode).await
}

/// Whose part it is of those that the console and the release share.
fn own(part: &str) -> &str {
    part.split_once('-').map_or(part, |(name, _)| name)
}

/// With every cause: the owner sees only this line of a step's failure.
fn whole(result: Result<()>) -> Result<()> {
    result.map_err(|e| anyhow::anyhow!("{e:#}"))
}

fn home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("missing home")?;
    Ok(home.into())
}

fn read_input() -> Result<String> {
    let mut text = String::new();
    stdin().take(65537).read_to_string(&mut text)?;
    ensure!(text.len() <= 65536, "oversized request");
    Ok(text)
}

fn request<T: serde::de::DeserializeOwned>() -> Result<T> {
    serde_json::from_str(&read_input()?).map_err(|_| anyhow::anyhow!("invalid request"))
}

fn input<T: serde::de::DeserializeOwned>() -> Result<T> {
    let mut text = String::new();
    stdin().take(65537).read_to_string(&mut text)?;
    ensure!(text.len() <= 65536, "oversized profile");
    toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid profile"))
}

include!("../../../ci/v3-unit.rs");

//! The `hgl-ai` command line (docs/design.md §2). Each command group lives in
//! `cmd/<group>.rs` with its own arguments; this file only dispatches.

// Let libtest capture diagnostics. Direct stdout writes can split result lines.
#[cfg(not(test))]
#[macro_use]
extern crate hgl_ai_output;

mod cmd;

#[cfg(feature = "integration-tests")]
use std::io::{self, Write as _};

use clap::{Parser, Subcommand};

#[cfg(feature = "integration-tests")]
const CLOSED_WRITER_PROBE_ARG: &str = "__test-closed-writer";

/// Write once to a pipe whose read end is already closed: the process must see
/// `BrokenPipe` rather than die from SIGPIPE. The probe creates both ends itself
/// so no concurrently forked process can hold the read end open (hgl-ai#1772).
#[cfg(feature = "integration-tests")]
fn closed_writer_probe() -> i32 {
    use std::os::fd::FromRawFd as _;

    let mut pipe = [0; 2];
    // SAFETY: pipe initializes two new file descriptors on success.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
        eprintln!("closed writer probe: pipe: {}", io::Error::last_os_error());
        return 1;
    }
    // SAFETY: pipe[0] is an open read descriptor owned by this process.
    if unsafe { libc::close(pipe[0]) } != 0 {
        eprintln!("closed writer probe: close: {}", io::Error::last_os_error());
        return 1;
    }
    // SAFETY: pipe[1] is an open write descriptor owned by this process.
    let mut writer = unsafe { std::fs::File::from_raw_fd(pipe[1]) };
    match writer.write_all(b"probe") {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Ok(()) => {
            eprintln!("closed writer probe: write succeeded with no reader");
            1
        }
        Err(e) => {
            eprintln!(
                "closed writer probe: write failed: {e} (raw {:?})",
                e.raw_os_error()
            );
            1
        }
    }
}

fn version(commit: Option<&str>) -> String {
    let package = env!("CARGO_PKG_VERSION");
    match commit {
        Some(sha) => format!("{package} ({})", &sha[..12]),
        None => package.into(),
    }
}

static VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| version(hgl_ai_bus::upgrade::BUILD_COMMIT));

#[derive(Parser)]
#[command(
    name = "hgl-ai",
    version = VERSION.as_str(),
    about = "Coordination tooling for a mixed fleet of coding agents"
)]
struct Cli {
    /// Configuration file (default: $XDG_CONFIG_HOME/hgl-ai/config.toml).
    #[arg(long, global = true, env = "HGL_AI_CONFIG")]
    config: Option<std::path::PathBuf>,
    /// Print machine-readable JSON where a command supports it.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install and run the hub (NATS server) on this host.
    Server(cmd::server::Args),
    /// Install, provision and upgrade the fleet's internal forge on this host.
    Forge(cmd::forge::Args),
    /// Configure this host as a client of a hub.
    Client(cmd::client::Args),
    /// Check a configuration file against this binary's schema (hgl-ai#942).
    Config(cmd::config::Args),
    /// Provision the stream and buckets on the hub (idempotent).
    Init,
    /// Check configuration, hub, agent CLIs, skills, services and disk.
    Doctor {
        /// Read-only landing service checks, isolated from the general probes and fixes.
        #[arg(long, value_parser = hgl_ai_install::doctor::lander::modes(), conflicts_with_all = ["local", "builder_runtime", "fix", "landing_released"])]
        landing: Option<String>,
        /// Check for a landing lease or recovery work before switching runners.
        #[arg(long, value_name = "REPO", value_parser = cmd::repo_arg, conflicts_with_all = ["local", "builder_runtime", "fix"])]
        landing_released: Option<String>,
        /// With `--landing preflight`: check REPO as its switch would serve it, before the switch.
        #[arg(long, value_name = "REPO", value_parser = cmd::repo_arg, requires = "landing")]
        landing_candidate: Option<String>,
        /// Check readiness here, omitting remote builders and release preflight.
        #[arg(long, conflicts_with_all = ["builder_runtime", "fix"])]
        local: bool,
        /// Check the Linux Podman builder as hgl_build.
        #[arg(long, value_parser = ["podman"])]
        builder_runtime: Option<String>,
        /// Restore provision-owned forge differences and record each change on the hub.
        #[arg(long, conflicts_with = "builder_runtime")]
        fix: bool,
        /// Wait for forge-doctor scheduler ticks and restore differences for each one.
        #[arg(long, requires = "fix")]
        watch: bool,
    },
    /// Read hub events (`HGL_EVENTS`).
    Event(cmd::event::Args),
    /// Run the ticks-only scheduler service on the hub host.
    Scheduler(cmd::scheduler::Args),
    /// Manage and trigger registered schedules.
    Schedule(cmd::schedule::Args),
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    SeatbeltProbe {
        role: String,
        console_uid: u32,
        #[arg(long)]
        builder_pid: Option<u32>,
        /// The PATH builder steps and the fetch get; doctor passes the loaded builder job's.
        #[arg(long)]
        step_path: Option<std::ffi::OsString>,
    },
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    SeatbeltObserve {
        canary: std::path::PathBuf,
        keychain: std::path::PathBuf,
        peer: i32,
        console_uid: u32,
        /// The builder-step probe's file in a fetch run directory (hgl-ai#559 A6).
        staged: Option<std::path::PathBuf>,
    },
    /// The fetch profile's canaries (`seatbelt-probe fetch`, hgl-ai#559).
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    SeatbeltObserveFetch {
        canary: std::path::PathBuf,
        keychain: std::path::PathBuf,
        peer: i32,
        console_uid: u32,
        work: std::path::PathBuf,
        root: std::path::PathBuf,
        run_dir: std::path::PathBuf,
        other_run: std::path::PathBuf,
        control: std::path::PathBuf,
        link_source: std::path::PathBuf,
        net_host: String,
    },
    /// A recipe source's profile canaries (hgl-ai#636), run by the fetch probe.
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    SeatbeltObserveSource {
        run_dir: std::path::PathBuf,
        checkout: std::path::PathBuf,
        fetch_root: std::path::PathBuf,
        /// `download` (with network) or `extract`.
        phase: String,
    },
    /// Manage this host's seats.
    Seat(cmd::seat::Args),
    /// Start or attach an interactive agent session for a seat.
    Agent(cmd::agent::Args),
    /// Run the bridge daemon.
    Bridge(cmd::bridge::Args),
    /// Send, wait for and inspect notes.
    Note(cmd::note::Args),
    /// Read and write shared state.
    State(cmd::state::Args),
    /// Register ordered task items, bind their PRs, or read their landing status.
    Sequence(cmd::sequence::Args),
    /// Check fleet health and manage capability rows.
    Fleet(cmd::fleet::Args),
    /// List live hosts.
    Hosts,
    /// Run or probe the local host management agent.
    Host(cmd::host::Args),
    /// The dispatch hold: seats that get no notes and start no turns until it clears.
    Hold(cmd::hold::Args),
    /// List and remove task worktrees.
    Tree(cmd::tree::Args),
    /// Commit and push the running turn's tree, or show its state (`[bridge] work`).
    Work(cmd::work::Args),
    /// Run a command tree under a memory and time cap.
    Cap(cmd::cap::Args),
    /// GitHub services and gates.
    Gh(cmd::gh::Args),
    /// Check landing requests, submit owner instructions or serve the landing queue.
    Land(cmd::land::Args),
    /// Ask the owner a question; prints its id.
    Ask(Box<cmd::owner::AskArgs>),
    /// Manage owner threads or resolve a Forgejo review thread.
    Thread(cmd::owner::ThreadArgs),
    /// Status reports for the owner.
    Status(cmd::owner::StatusArgs),
    /// The controller's decision log.
    Decision(cmd::owner::DecisionArgs),
    /// Manage the controller screen's rules and inspect its decisions.
    Screen(cmd::screen::Args),
    /// Inspect coordinator routing decisions.
    Route(cmd::route::Args),
    /// The review policy: which review receipts let a change land (hgl-ai#2526).
    Review(cmd::review::Args),
    /// The controller's versioned runbook and fleet policy in hub state.
    Runbook(cmd::runbook::Args),
    /// The owner's web console.
    Console(cmd::console::Args),
    /// The Slack Socket Mode adapter for owner questions.
    Slack(cmd::slack::Args),
    /// Subscription usage per login: collect, show, label.
    Usage(cmd::usage::Args),
    /// Build and test by recipe, here or on a builder of another platform.
    Build(cmd::build::Args),
    /// Manage pre-check rules, record judgement runs and report results.
    Precheck(cmd::precheck::Args),
    /// Back-tests: replay recorded history to a model binding and score its answers.
    Backtest(cmd::backtest::Args),
    /// The builder service and the fleet's builders.
    Builder(cmd::builder::Args),
    /// Direct LAN paths to peers: resolve, and the ssh ProxyCommand.
    Lan(cmd::lan::Args),
}

fn main() {
    hgl_ai_bus::upgrade::started_at();
    // Internal entry points, before the command line is parsed and before any runtime
    // starts (hgl-ai#1445): the helper a proxy stages on a POSIX remote, and the probe
    // doctor runs inside the Podman builder; and (hgl-ai#1449) the lock a macOS install
    // script runs under.
    let mut args = std::env::args_os();
    match args.nth(1).as_deref().and_then(std::ffi::OsStr::to_str) {
        Some(hgl_ai_build::exec::remote_helper::ARG) => {
            std::process::exit(hgl_ai_build::exec::remote_helper::main(args))
        }
        Some(hgl_ai_install::client::macos::INSTALL_LOCK_ARG) => {
            std::process::exit(hgl_ai_install::client::macos::install_lock(args))
        }
        Some(hgl_ai_install::doctor::PODMAN_PROBE_ARG) => {
            std::process::exit(hgl_ai_install::doctor::podman_probe(args))
        }
        #[cfg(feature = "integration-tests")]
        Some(CLOSED_WRITER_PROBE_ARG) => std::process::exit(closed_writer_probe()),
        _ => {}
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let code = e.exit_code();
            let _ = e.print();
            std::process::exit(code);
        }
    };
    let notify_socket = if matches!(&cli.command, Command::Bridge(_) | Command::Builder(_)) {
        let socket = std::env::var_os("NOTIFY_SOCKET");
        for name in [
            "NOTIFY_SOCKET",
            "WATCHDOG_PID",
            "WATCHDOG_USEC",
            "LISTEN_PID",
            "LISTEN_PIDFDID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
        ] {
            // SAFETY: main has not started Tokio or any other threads. Clear the
            // service-only environment before any bridge subprocess can inherit it.
            unsafe { std::env::remove_var(name) };
        }
        socket
    } else {
        None
    };
    run(cli, notify_socket);
}

#[tokio::main]
async fn run(cli: Cli, notify_socket: Option<std::ffi::OsString>) {
    // Logs go to stderr; `HGL_AI_LOG` sets the filter. The defaults include GraphQL
    // usage, durable consumer updates, remote builder connections and takeover timings.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HGL_AI_LOG").unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new(concat!(
                    "warn,hgl_ai_gh::budget=info,hgl_ai_gh::meter=info,",
                    "hgl_ai_bus::inbox=info,",
                    "hgl_ai_build::exec::route=info,hgl_ai_build::takeover=info"
                ))
            }),
        )
        .init();
    hgl_ai_gh::meter::set_caller(&meter_caller());
    if matches!(&cli.command, Command::Bridge(_)) {
        // The bridge runs for days: report its GitHub use as it goes (hgl-ai#753).
        tokio::spawn(async {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
            tick.tick().await;
            loop {
                tick.tick().await;
                hgl_ai_gh::meter::log_report(12);
            }
        });
    }
    let ctx = cmd::Ctx {
        config_path: cli.config,
        json: cli.json,
    };
    let res = dispatch(&ctx, cli.command, notify_socket).await;
    // A short command reports its GitHub calls only when asked to.
    if std::env::var_os("HGL_AI_GH_METER").is_some() {
        for l in hgl_ai_gh::meter::take_report() {
            eprintln!(
                "gh-meter {} | {} | {} | {} | {}",
                l.caller, l.stage, l.call, l.outcome, l.count
            );
        }
    }
    let code = match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hgl-ai: {e:#}");
            cmd::exit_code_for(&e)
        }
    };
    std::process::exit(code);
}

/// What this process is, for the GitHub call counts (hgl-ai#753): the seat's role and the
/// command words (`implementor gh land`). Only names of commands and roles are used, never
/// an argument's value.
fn meter_caller() -> String {
    use clap::CommandFactory as _;
    const ROLES: [&str; 5] = [
        "controller",
        "implementor",
        "reviewer",
        "triage",
        "architect",
    ];
    let role = std::env::var("HGL_AI_ROLE")
        .ok()
        .and_then(|r| ROLES.into_iter().find(|k| *k == r))
        .unwrap_or("-");
    let mut words = vec![role.to_string()];
    // The parsed subcommand chain: an option's value that spells a command is not one, and
    // an argument that is not UTF-8 is no matter (`args_os`).
    if let Ok(matches) = Cli::command().try_get_matches_from(std::env::args_os()) {
        let mut node = &matches;
        while let Some((name, sub)) = node.subcommand() {
            words.push(name.to_string());
            node = sub;
        }
    }
    words.join(" ")
}

// Box each command before polling it. A single async match would carry
// the largest command future on the main thread throughout every command.
fn dispatch(
    ctx: &cmd::Ctx,
    command: Command,
    notify_socket: Option<std::ffi::OsString>,
) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<i32>> + '_>> {
    match command {
        Command::Server(a) => Box::pin(cmd::server::run(ctx, a)),
        Command::Forge(a) => Box::pin(cmd::forge::run(ctx, a)),
        Command::Client(a) => Box::pin(cmd::client::run(ctx, a)),
        Command::Config(a) => Box::pin(cmd::config::run(ctx, a)),
        Command::Init => Box::pin(cmd::state::init(ctx)),
        #[cfg(target_os = "macos")]
        Command::SeatbeltProbe {
            role,
            console_uid,
            builder_pid,
            step_path,
        } => Box::pin(async move {
            use hgl_ai_seatbelt::Role;
            let role = match role.as_str() {
                "seat" => Role::Seat,
                "builder-step" => Role::BuilderStep,
                "fetch" => Role::Fetch,
                _ => anyhow::bail!("unknown Seatbelt role"),
            };
            // The doctor's probe also requires a permitted connection (fetch only), on the
            // builder lane's current roots where it has them (BUILD-19).
            let cfg = ctx.load_config()?;
            let (roots, no_rust) = cmd::builder::fetch_probe_lane(Some(&cfg));
            let probe = hgl_ai_seatbelt::probe::FetchProbe {
                roots: roots.as_ref(),
                observer: None,
                no_rust,
                config: Some(&cfg),
            };
            let probed = hgl_ai_seatbelt::probe::run_on(
                role,
                console_uid,
                true,
                step_path.as_deref(),
                &probe,
            )?;
            println!("Seatbelt {} verified", role.name());
            if let Some(node) = probed.node {
                println!("{}", node.line());
            }
            if role == Role::BuilderStep {
                let dir = cfg.data_dir()?;
                let status = builder_pid
                    .and_then(|pid| cmd::builder::serving_mode(&dir, pid))
                    .unwrap_or_else(|| "serving step mode unavailable".to_owned());
                println!("{status}");
            }
            for line in probed.skipped {
                println!("{line}");
            }
            Ok(0)
        }),
        #[cfg(target_os = "macos")]
        Command::SeatbeltObserve {
            canary,
            keychain,
            peer,
            console_uid,
            staged,
        } => Box::pin(async move {
            hgl_ai_seatbelt::probe::observe(
                &canary,
                &keychain,
                peer,
                console_uid,
                staged.as_deref(),
            )?;
            Ok(0)
        }),
        #[cfg(target_os = "macos")]
        Command::SeatbeltObserveFetch {
            canary,
            keychain,
            peer,
            console_uid,
            work,
            root,
            run_dir,
            other_run,
            control,
            link_source,
            net_host,
        } => Box::pin(async move {
            hgl_ai_seatbelt::probe::observe_fetch(&hgl_ai_seatbelt::probe::FetchCanaries {
                canary,
                keychain,
                peer,
                uid: console_uid,
                work,
                root,
                run_dir,
                other_run,
                control,
                link_source,
                net_host,
            })?;
            Ok(0)
        }),
        #[cfg(target_os = "macos")]
        Command::SeatbeltObserveSource {
            run_dir,
            checkout,
            fetch_root,
            phase,
        } => Box::pin(async move {
            hgl_ai_seatbelt::probe::observe_source(&hgl_ai_seatbelt::probe::SourceCanaries {
                run_dir,
                checkout,
                fetch_root,
                network: phase == "download",
            })?;
            Ok(0)
        }),
        Command::Doctor {
            landing,
            landing_released,
            landing_candidate,
            local,
            builder_runtime,
            fix,
            watch,
        } => Box::pin(cmd::doctor::run(
            ctx,
            builder_runtime.is_some(),
            fix,
            watch,
            local,
            landing.map(|mode| (mode, landing_candidate)),
            landing_released,
        )),
        Command::Event(a) => Box::pin(cmd::event::run(ctx, a)),
        Command::Scheduler(a) => Box::pin(cmd::scheduler::run(ctx, a)),
        Command::Schedule(a) => Box::pin(cmd::schedule::run(ctx, a)),
        Command::Seat(a) => Box::pin(cmd::seat::run(ctx, a)),
        Command::Agent(a) => Box::pin(cmd::agent::run(ctx, a)),
        Command::Bridge(a) => Box::pin(cmd::bridge::run(ctx, a, notify_socket)),
        Command::Note(a) => Box::pin(cmd::note::run(ctx, a)),
        Command::State(a) => Box::pin(cmd::state::run(ctx, a)),
        Command::Sequence(a) => Box::pin(cmd::sequence::run(ctx, a)),
        Command::Fleet(a) => Box::pin(cmd::fleet::run(ctx, a)),
        Command::Host(a) => Box::pin(cmd::host::run(ctx, a)),
        Command::Hosts => Box::pin(cmd::state::hosts(ctx)),
        Command::Hold(a) => Box::pin(cmd::hold::run(ctx, a)),
        Command::Tree(a) => Box::pin(cmd::tree::run(ctx, a)),
        Command::Work(a) => Box::pin(cmd::work::run(ctx, a)),
        Command::Cap(a) => Box::pin(cmd::cap::run(ctx, a)),
        Command::Gh(a) => cmd::gh::run(ctx, a),
        Command::Land(a) => Box::pin(cmd::land::run(ctx, a)),
        Command::Ask(a) => Box::pin(cmd::owner::ask(ctx, *a)),
        Command::Thread(a) => Box::pin(cmd::owner::thread(ctx, a)),
        Command::Status(a) => Box::pin(cmd::owner::status(ctx, a)),
        Command::Decision(a) => Box::pin(cmd::owner::decision(ctx, a)),
        Command::Screen(a) => Box::pin(cmd::screen::run(ctx, a)),
        Command::Route(a) => Box::pin(cmd::route::run(ctx, a)),
        Command::Review(a) => Box::pin(cmd::review::run(ctx, a)),
        Command::Runbook(a) => Box::pin(cmd::runbook::run(ctx, a)),
        Command::Console(a) => Box::pin(cmd::console::run(ctx, a)),
        Command::Slack(a) => Box::pin(cmd::slack::run(ctx, a)),
        Command::Usage(a) => Box::pin(cmd::usage::run(ctx, a)),
        Command::Build(a) => Box::pin(cmd::build::run(ctx, a)),
        Command::Precheck(a) => Box::pin(cmd::precheck::run(ctx, a)),
        Command::Backtest(a) => Box::pin(cmd::backtest::run(ctx, a)),
        Command::Builder(a) => Box::pin(cmd::builder::run(ctx, a, notify_socket)),
        Command::Lan(a) => Box::pin(cmd::lan::run(ctx, a)),
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::{CommandFactory, Parser, error::ErrorKind};
    use hgl_ai_proto::Role;

    #[test]
    fn thread_resolve_takes_a_disposition_but_no_identity() {
        let head = "a".repeat(40);
        let args = [
            "hgl-ai",
            "thread",
            "resolve",
            "demo",
            "7",
            "42",
            &head,
            "--body-file",
            "-",
        ];
        assert!(Cli::try_parse_from(args).is_ok());
        assert!(Cli::try_parse_from(args.into_iter().chain(["--from", "controller"])).is_err());
    }

    #[test]
    fn lander_doctor_modes_exclude_general_probes_and_repairs() {
        for args in [
            ["--landing", "lander"],
            ["--landing", "coord"],
            ["--landing", "preflight"],
            ["--landing", "protection"],
            ["--landing-released", "one"],
        ] {
            let parse = |extra| {
                Cli::try_parse_from(["hgl-ai", "doctor"].into_iter().chain(args).chain(extra))
            };
            assert!(parse(None).is_ok());
            assert!(parse(Some("--fix")).is_err());
            assert!(parse(Some("--local")).is_err());
        }
    }

    #[test]
    fn owner_landing_requires_an_explicit_target_on_every_command() {
        let target = [
            "demo",
            "7",
            &"a".repeat(40),
            &"b".repeat(40),
            &"c".repeat(40),
            "--task",
            "42",
            "--author",
            "owner",
            "--family",
            "gpt",
            "--by",
            "Owner",
        ];
        for action in ["register", "request", "withdraw"] {
            let command = ["hgl-ai", "land", "owner", action];
            let parse = |registration: Option<&str>, args: &[&str]| {
                Cli::try_parse_from(
                    command
                        .into_iter()
                        .chain(registration)
                        .chain(args.iter().copied()),
                )
            };
            let registration = (action != "register").then_some("31");
            assert!(parse(registration, &target).is_ok(), "{action}");
            assert!(parse(registration, &target[..5]).is_err());
            if registration.is_some() {
                assert!(parse(None, &target).is_err());
            }
        }
    }

    #[test]
    fn version_only_abbreviates_a_stamped_build() {
        let package = env!("CARGO_PKG_VERSION");
        assert_eq!(super::version(None), package);
        assert_eq!(
            super::version(Some("0123456789abcdef0123456789abcdef01234567")),
            format!("{package} (0123456789ab)")
        );
        assert_eq!(
            Cli::command().render_version(),
            format!("hgl-ai {}\n", *super::VERSION)
        );
    }

    fn help(group: &str, command: &str) -> String {
        let mut cli = Cli::command();
        let group = cli.find_subcommand_mut(group).unwrap();
        let command = group.find_subcommand_mut(command).unwrap();
        command.render_long_help().to_string()
    }

    /// r6 on hgl-ai#726: the help still promised exit 1 for an absence.
    #[test]
    fn status_list_help_documents_the_periodic_outcomes() {
        let h = help("status", "list")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for needle in [
            "`found: …` or, a confirmed absence, `absent: …`; both exit 0",
            "exits non-zero and prints neither",
            "post only on `absent:`",
        ] {
            assert!(h.contains(needle), "missing {needle:?} in {h}");
        }
        assert!(!h.contains("exit status 1 when there is none"), "{h}");
    }

    #[test]
    fn help_names_accepted_values() {
        let roles: Vec<&str> = Role::ALL.iter().map(|r| r.as_str()).collect();
        let (last, rest) = roles.split_last().unwrap();
        let seat = help("seat", "add");
        assert!(
            seat.contains(&format!("{} or {last}", rest.join(", "))),
            "{seat}"
        );
        let server = help("server", "install");
        assert!(server.contains("--console-user <EMAIL=HANDLE>"), "{server}");
        assert!(server.contains("bare EMAIL"), "{server}");
    }

    #[test]
    fn verdict_text_arguments() {
        for command in ["approve", "sendback"] {
            let base = ["hgl-ai", "gh", command, "repo", "42", "head", "--to", "w1"];
            for text in [
                vec!["--body", "message"],
                vec!["--body-file", "message.txt"],
            ] {
                for no_comment in [false, true] {
                    let mut args = base.to_vec();
                    args.extend(&text);
                    if no_comment {
                        args.push("--no-comment");
                    }
                    assert!(Cli::try_parse_from(args).is_ok(), "{command}: {text:?}");
                }
            }
            assert_eq!(
                Cli::try_parse_from(base).err().unwrap().kind(),
                ErrorKind::MissingRequiredArgument
            );
            let mut both = base.to_vec();
            both.extend(["--body", "message", "--body-file", "message.txt"]);
            assert_eq!(
                Cli::try_parse_from(both).err().unwrap().kind(),
                ErrorKind::ArgumentConflict
            );
        }
    }
}

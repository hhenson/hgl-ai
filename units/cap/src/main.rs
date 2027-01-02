//! `hgl-ai cap`: run a command tree under a memory and time cap (docs/roles.md ROLE-17).

use clap::Parser;
#[cfg(target_os = "linux")]
use hgl_ai_cap::SLICE_ENV;
use hgl_ai_cap::{
    CapSpec, Method, POOLED_ENV, PREFIX, RunAdmission, SHARE_ENV, SoftLimits,
    host::{self, AdmitError, Host, Inside, Nested, Share, WaitNotice},
    sandbox::{self, Profile},
};
use hgl_ai_kit::cap::{Ask, DEFAULT_RANK};
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

#[derive(Parser)]
enum Cli {
    /// Run one command tree under memory and time limits.
    Cap(Box<Args>),
    /// Cap's own step inside the scope: confine this process, then become the command.
    #[cfg(target_os = "linux")]
    #[command(name = sandbox::STEP, hide = true)]
    Step {
        /// The inherited ruleset and the pipe that says why the command did not start.
        #[arg(long, allow_negative_numbers = true)]
        ruleset: i32,
        #[arg(long, allow_negative_numbers = true)]
        refused: i32,
        /// The line to the supervisor, which makes the calls the filter hands it: those
        /// that name a Unix socket or, with --no-network, that change a mode or times.
        #[arg(long)]
        supervisor: Option<i32>,
        /// Refuse every socket. Needs --supervisor.
        #[arg(long)]
        no_network: bool,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Scope projected read-only Git views to commands targeting their checkout.
    #[command(name = sandbox::GIT_SHIM, hide = true)]
    GitShim {
        #[arg(long)]
        map: PathBuf,
        #[arg(long)]
        git: PathBuf,
        #[arg(last = true)]
        args: Vec<OsString>,
    },
}

#[derive(clap::Args)]
#[command(trailing_var_arg = true)]
pub struct Args {
    /// Memory limit of the whole command tree, such as 16G or 512M.
    #[arg(value_name = "SIZE", value_parser = size)]
    size: u64,
    /// Expected held memory of the command tree (`cmd.cap.run.v3`); defaults to
    /// `count_percent` of `SIZE`, capped at `SIZE`.
    #[arg(long, value_name = "SIZE", value_parser = size)]
    expect: Option<u64>,
    /// Admission priority (`0..=255`, lower first; `cmd.cap.run.v3`).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_RANK)]
    rank: u8,
    /// Time limit (240, 90m, 2h): TERM to the tree, then KILL after --kill-after.
    #[arg(long, value_name = "DUR", value_parser = duration)]
    time: Option<Duration>,
    /// Grace between TERM and KILL.
    #[arg(long, value_name = "DUR", value_parser = duration, default_value = "10s")]
    kill_after: Duration,
    /// Without systemd: limit the tree by its sampled resident memory only, with no
    /// per-process address-space limit. For sanitizer builds (ASan, TSan), which reserve
    /// far more address space than they use.
    #[arg(long)]
    no_address_limit: bool,
    /// Warn once when resident memory reaches SIZE.
    #[arg(long, value_name = "SIZE", value_parser = soft_size)]
    soft: Option<(u64, String)>,
    /// Warn once after DUR.
    #[arg(long, value_name = "DUR", value_parser = soft_duration)]
    soft_time: Option<(Duration, String)>,
    /// Apply a sandbox, with no writable trees unless named.
    #[arg(long, value_name = "NAME")]
    profile: Option<Profile>,
    /// A writable directory. Repeat for the binding's own session.
    #[arg(long, value_name = "DIR")]
    writable: Vec<PathBuf>,
    /// A directory to read and never write. For fetch, a checkout.
    #[arg(long, value_name = "DIR")]
    readable: Vec<PathBuf>,
    /// A file to read and never write, as an absolute path. Missing files give no grant.
    #[arg(long, value_name = "FILE")]
    grant_read: Vec<PathBuf>,
    /// Allow named Unix sockets below this directory, which must be in a writable one.
    /// Without it a sandboxed run on Linux has none. Linux only.
    #[arg(long, value_name = "DIR")]
    sockets: Option<PathBuf>,
    /// Allow a sandboxed run on Linux pseudo-terminals. It then reaches every terminal of
    /// its account. Refused for source and fetch. On macOS it adds no terminal rights: the
    /// other profiles have them. Alone it selects the seat sandbox, on both systems.
    #[arg(long)]
    terminal: bool,
    /// Name the run's slice in this file before the command starts, as JSON. The command
    /// then runs in that slice or not at all. Linux only.
    #[arg(long, value_name = "PATH", conflicts_with = "dry_run")]
    slice_record: Option<PathBuf>,
    /// Validate flags, limits, admission, and sandbox plan without running the command.
    #[arg(long)]
    dry_run: bool,
    /// With --dry-run, emit the resolved plan as JSON on stdout.
    #[arg(long, requires = "dry_run")]
    json: bool,
    /// The command and its arguments.
    #[arg(value_name = "CMD", required = true, allow_hyphen_values = true, value_parser = clap::value_parser!(OsString))]
    command: Vec<OsString>,
}

fn size(s: &str) -> Result<u64, String> {
    hgl_ai_cap::parse_size(s).map_err(|e| e.to_string())
}

fn duration(s: &str) -> Result<Duration, String> {
    hgl_ai_kit::settings::parse_duration(s)
        .ok_or_else(|| format!("invalid duration {s:?}: use 30s, 5m, 2h or 3d"))
}

fn soft_size(s: &str) -> Result<(u64, String), String> {
    Ok((size(s)?, s.into()))
}

fn soft_duration(s: &str) -> Result<(Duration, String), String> {
    Ok((duration(s)?, s.into()))
}

/// The status when the host gave no share of its memory, so nothing ran (as `timeout` has it).
const NOT_ADMITTED: i32 = 125;

enum Admission {
    /// In a step that the pool of v2's builder admitted (`HGL_AI_STEP_POOLED`).
    Exempt,
    /// macOS host with `[cap] shares_dir` unset: admission is off.
    #[cfg(target_os = "macos")]
    Unset,
    /// In an admitted cap, which holds this one: its share too, unless a sandbox forbids it.
    Inside {
        _share: Option<Inside>,
    },
    Share(Share),
}

fn admit_with(
    host: Host,
    ask: Ask,
    share: Option<&str>,
    slice: Option<&str>,
) -> Result<(Admission, u64), AdmitError> {
    let mut say = |notice: &WaitNotice| {
        eprintln!("{}", hgl_ai_cap::waiting_line(notice));
    };
    let (nested, join_ms) = host.join_ask(share, slice, ask, &mut say)?;
    let add_wait = |err: AdmitError| match err {
        AdmitError::Refused { why, waited_ms } => AdmitError::Refused {
            why,
            waited_ms: join_ms.saturating_add(waited_ms),
        },
        AdmitError::Error(e) => AdmitError::Error(e),
    };
    match nested {
        Nested::Inside(inside) => Ok((
            Admission::Inside {
                _share: Some(inside),
            },
            join_ms,
        )),
        Nested::Loose => host
            .admit_ask_now(ask, &mut say)
            .map(|(s, ms)| (Admission::Share(s), join_ms.saturating_add(ms)))
            .map_err(add_wait),
        Nested::Outside => host
            .admit_ask(ask, &mut say)
            .map(|(s, ms)| (Admission::Share(s), join_ms.saturating_add(ms)))
            .map_err(add_wait),
    }
}

/// Wait for the host to have room (hgl-ai#3177, v2's hgl-ai#3051).
#[cfg(target_os = "linux")]
fn admit(ask: Ask) -> Result<(Admission, u64), AdmitError> {
    let var = |name| std::env::var(name).ok();
    if var(POOLED_ENV).is_some() {
        return Ok((Admission::Exempt, 0));
    }
    if host::confined() {
        host::in_sandbox_v3()?;
        return Ok((Admission::Inside { _share: None }, 0));
    }
    let (share, slice) = (var(SHARE_ENV), var(SLICE_ENV));
    let file = hgl_ai_kit::settings::default_path().ok();
    let (default, read) = host::host_settings(file);
    let host = Host::native(default, read).map_err(AdmitError::Error)?;
    admit_with(host, ask, share.as_deref(), slice.as_deref())
}

/// Wait for the host to have room on macOS when `[cap] shares_dir` is set; unset is as today.
#[cfg(target_os = "macos")]
fn admit(ask: Ask) -> Result<(Admission, u64), AdmitError> {
    let var = |name| std::env::var(name).ok();
    if var(POOLED_ENV).is_some() {
        return Ok((Admission::Exempt, 0));
    }
    let share = var(SHARE_ENV);
    let file = hgl_ai_kit::settings::default_path().ok();
    let dir = match host::macos_decision(
        false,
        host::shares_dir(file.as_deref()),
        host::confined(),
        host::confined_in,
        host::sandbox_admission(),
        share.as_deref(),
    ) {
        host::MacOsDecision::Pooled => return Ok((Admission::Exempt, 0)),
        host::MacOsDecision::Unset => return Ok((Admission::Unset, 0)),
        host::MacOsDecision::InsideSandbox => return Ok((Admission::Inside { _share: None }, 0)),
        host::MacOsDecision::SandboxRefused(why) => {
            return Err(AdmitError::Refused { why, waited_ms: 0 });
        }
        host::MacOsDecision::Invalid(why) => {
            return Err(AdmitError::Error(std::io::Error::other(why)));
        }
        host::MacOsDecision::Active(dir) => dir,
    };
    let (default, read) = host::host_settings(file);
    let host = Host::native_in(dir, default, read).map_err(AdmitError::Error)?;
    admit_with(host, ask, share.as_deref(), None)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn admit(_ask: Ask) -> Result<(Admission, u64), AdmitError> {
    Ok((Admission::Exempt, 0))
}

fn run(args: Args) -> std::io::Result<i32> {
    if cfg!(not(target_os = "linux")) && args.slice_record.is_some() {
        return Err(std::io::Error::other(
            "--slice-record needs Linux: this system has no slices; the command did not run",
        ));
    }
    let spec = CapSpec {
        mem_bytes: args.size,
        time: args.time,
        kill_after: args.kill_after,
        address_limit: !args.no_address_limit,
    };
    let soft = SoftLimits {
        memory: args.soft,
        time: args.soft_time,
    };
    let program = &args.command[0];
    // Check before systemd-run or sandbox-exec turns an exec error into
    // an ordinary command exit. A real command can itself exit 126 or 127.
    let executable = match sandbox::executable(program) {
        Ok(path) => path,
        Err(e) => {
            let (code, message) = if e.kind() == std::io::ErrorKind::NotFound {
                (127, "command not found")
            } else {
                (126, "permission denied")
            };
            eprintln!(
                "{PREFIX}: {}: {message}",
                program.to_string_lossy().escape_debug()
            );
            return Ok(code);
        }
    };
    if args.dry_run {
        let plan = hgl_ai_cap::dry_run::inspect(
            &spec,
            args.expect,
            &soft,
            hgl_ai_cap::dry_run::SandboxInput {
                profile: args.profile,
                writable: &args.writable,
                readable: &args.readable,
                grant_read: &args.grant_read,
                sockets: args.sockets.as_deref(),
                terminal: args.terminal,
            },
            &executable,
            &args.command,
        )?;
        let output = if args.json {
            plan.to_json()?
        } else {
            plan.format_human()
        };
        return match writeln!(std::io::stdout(), "{output}") {
            Ok(()) => Ok(0),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
            Err(e) => Err(e),
        };
    }
    #[allow(unused_mut)]
    let mut launch = sandbox::Launch::prepare(
        args.profile,
        &args.writable,
        &args.readable,
        &args.grant_read,
        args.sockets.as_deref(),
        args.terminal,
        &executable,
        &args.command[1..],
    )?;
    let ask = Ask {
        limit: args.size,
        expect: args.expect,
        rank: args.rank,
        time: args.time,
    };
    let _signals = hgl_ai_cap::catch_signals();
    // Held until the command and all that it started have ended.
    let (mut admission, waited_ms) = match admit(ask) {
        Ok(admitted) => admitted,
        Err(AdmitError::Refused { why, waited_ms }) => {
            eprintln!(
                "{}",
                hgl_ai_cap::not_admitted_line(spec.mem_bytes, waited_ms, &why)
            );
            return Ok(NOT_ADMITTED);
        }
        Err(AdmitError::Error(e)) => {
            let why = e.to_string();
            eprintln!("{PREFIX}: {}; the command did not run", why.escape_debug());
            return Ok(NOT_ADMITTED);
        }
    };
    #[cfg(target_os = "macos")]
    if let Some(l) = &mut launch {
        match &admission {
            Admission::Share(_) | Admission::Inside { .. } => {
                l.set_admission(host::SandboxAdmission::Held);
            }
            Admission::Unset => {
                l.set_admission(host::SandboxAdmission::Unset);
            }
            Admission::Exempt => {}
        }
    }
    let mut cmd = match &launch {
        Some(l) => l.command(&executable)?,
        None => Command::new(program),
    };
    cmd.args(&args.command[1..]);
    let share = match &mut admission {
        Admission::Share(share) => Some(share),
        Admission::Exempt | Admission::Inside { .. } => None,
        #[cfg(target_os = "macos")]
        Admission::Unset => None,
    };
    let method = Method::detect();
    if method == Method::Scope {
        hgl_ai_cap::set_scope_reporter(std::env::current_exe()?)?;
    }
    hgl_ai_cap::run_with_admission(
        &spec,
        method,
        &cmd,
        soft,
        launch.as_ref(),
        RunAdmission { share, waited_ms },
        args.slice_record.as_deref(),
    )
}

#[derive(Parser)]
#[command(
    name = "hgl-ai cap health",
    about = "Check cap settings, enforcement method and sandbox readiness."
)]
struct HealthArgs {
    /// Emit health.v1 JSON on stdout.
    #[arg(long, overrides_with = "json")]
    json: bool,
    /// Host configuration file (defaults to HGL_AI_HOST_FILE or XDG config).
    #[arg(long, value_name = "PATH", overrides_with = "host_file")]
    host_file: Option<PathBuf>,
    /// Check readiness for a specific sandbox profile.
    #[arg(long, value_name = "NAME", overrides_with = "profile")]
    profile: Option<Profile>,
}

/// Recognize `cap health ...`, `[--json] cap health ...`, `cap [--json] health ...`,
/// and `[--json] health ...` (with optional `--host-file` / `--profile` before or after
/// `health`) without disturbing `cap SIZE ...` or hidden subcommands.
fn extract_health_args(raw: &[OsString]) -> Option<Vec<OsString>> {
    let mut i = 0;
    let mut saw_cap = false;
    let mut prefix = Vec::new();
    while let Some(arg) = raw.get(i) {
        if arg == "cap" && !saw_cap {
            saw_cap = true;
            i += 1;
            continue;
        }
        if arg == "--json" {
            prefix.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--host-file" || arg == "--profile" {
            let value = raw.get(i + 1)?;
            prefix.push(arg.clone());
            prefix.push(value.clone());
            i += 2;
            continue;
        }
        if arg.as_bytes().starts_with(b"--host-file=") || arg.as_bytes().starts_with(b"--profile=")
        {
            prefix.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "health" {
            let mut out = Vec::with_capacity(1 + prefix.len() + (raw.len() - i - 1));
            out.push(OsString::from("hgl-ai cap health"));
            out.extend(prefix);
            out.extend_from_slice(&raw[i + 1..]);
            return Some(out);
        }
        return None;
    }
    None
}

fn run_health(args: HealthArgs) -> ExitCode {
    let host_file = args.host_file.as_deref();
    let checks = hgl_ai_cap::health::collect_for_profile(host_file, args.profile);
    let failed = hgl_ai_kit::way::any_fail(&checks);
    let output = if args.json {
        hgl_ai_cap::health::report(&checks).to_string()
    } else {
        hgl_ai_cap::health::format_human(&checks)
    };
    let code = if failed {
        eprintln!("{PREFIX}: a check failed");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    match writeln!(std::io::stdout(), "{output}") {
        Ok(()) => code,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => code,
        Err(e) => {
            eprintln!("{PREFIX}: {}", e.to_string().escape_debug());
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    // The installed direct launcher prepends the command group.
    let args = match raw.as_slice() {
        [group, rest @ ..] if group == "cap" => rest,
        args => args,
    };
    if let [name, command @ ..] = args
        && name == hgl_ai_cap::INNER
    {
        return ExitCode::from(hgl_ai_cap::scope_reporter(command) as u8);
    }
    if let [name, command @ ..] = args
        && name == hgl_ai_cap::INNER_RECORDED
    {
        return ExitCode::from(hgl_ai_cap::recorded_scope_reporter(command) as u8);
    }
    if let Some(health_args) = extract_health_args(&raw) {
        let args = match HealthArgs::try_parse_from(health_args) {
            Ok(args) => args,
            Err(e) if !e.use_stderr() => e.exit(),
            Err(e) => {
                eprintln!(
                    "{PREFIX}: {}",
                    e.to_string().lines().next().unwrap_or("invalid arguments")
                );
                return ExitCode::from(2);
            }
        };
        return run_health(args);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => e.exit(),
        Err(e) => {
            eprintln!(
                "{PREFIX}: {}",
                e.to_string().lines().next().unwrap_or("invalid arguments")
            );
            return ExitCode::from(2);
        }
    };
    let done = match cli {
        Cli::Cap(args) => run(*args),
        #[cfg(target_os = "linux")]
        Cli::Step {
            ruleset,
            refused,
            supervisor,
            no_network,
            command,
        } => {
            let status =
                sandbox::confine_and_exec(ruleset, refused, supervisor, no_network, &command);
            return ExitCode::from(status as u8);
        }
        Cli::GitShim { map, git, args } => {
            let status = sandbox::run_git_shim(&map, &git, &args);
            return ExitCode::from(status as u8);
        }
    };
    match done {
        Ok(status) => ExitCode::from(status as u8),
        Err(e) => {
            eprintln!("{PREFIX}: {}", e.to_string().escape_debug());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn extract_health_args_recognizes_profile_before_and_after_health() {
        let parse = |args: &[&str]| {
            let extracted = extract_health_args(&os(args)).unwrap();
            HealthArgs::try_parse_from(extracted).unwrap()
        };

        let plain = parse(&["cap", "health"]);
        assert!(!plain.json);
        assert!(plain.host_file.is_none());
        assert!(plain.profile.is_none());

        let after_split = parse(&["cap", "health", "--json", "--profile", "source"]);
        assert!(after_split.json);
        assert_eq!(after_split.profile, Some(Profile::Source));

        let after_inline = parse(&["cap", "health", "--profile=fetch"]);
        assert_eq!(after_inline.profile, Some(Profile::Fetch));

        let before_split = parse(&["cap", "--profile", "build", "health", "--json"]);
        assert!(before_split.json);
        assert_eq!(before_split.profile, Some(Profile::Build));

        let args = ["--profile=seat", "cap", "--host-file=host.toml", "health"];
        let before_inline = parse(&args);
        assert_eq!(before_inline.profile, Some(Profile::Seat));
        assert_eq!(before_inline.host_file, Some(PathBuf::from("host.toml")));

        let bare = parse(&["--profile", "reviewer", "health"]);
        assert_eq!(bare.profile, Some(Profile::Reviewer));

        // Alias support and last-flag-wins override semantics.
        let alias_args = ["cap", "--profile", "seat", "health", "--profile=builder"];
        let alias = parse(&alias_args);
        assert_eq!(alias.profile, Some(Profile::Build));
        let tester = parse(&["cap", "health", "--profile", "tester"]);
        assert_eq!(tester.profile, Some(Profile::Test));
    }

    #[test]
    fn extract_health_args_ignores_non_health_invocations() {
        for args in [
            &["cap", "1G", "--", "true"][..],
            &["cap", "--profile", "build", "1G", "--", "true"][..],
            &["cap", "--profile=build", "1G", "--", "health"][..],
            &["cap", "--profile", "health", "1G", "--", "true"][..],
            &["cap", "--profile", "health"][..],
            &["cap", "--profile"][..],
        ] {
            assert!(extract_health_args(&os(args)).is_none(), "{args:?}");
        }
    }

    #[test]
    fn health_args_rejects_invalid_and_missing_profile_names() {
        for args in [
            &["cap", "health", "--profile", "bogus"][..],
            &["cap", "health", "--profile=bogus"][..],
            &["cap", "--profile", "bogus", "health"][..],
            &["cap", "--profile", "health", "health"][..],
            &["cap", "health", "--profile"][..],
        ] {
            let extracted = extract_health_args(&os(args)).unwrap();
            let res = HealthArgs::try_parse_from(extracted);
            let err = res.err().unwrap();
            assert!(err.use_stderr(), "{args:?}: {err}");
        }
    }

    #[test]
    fn cli_parses_repeatable_grant_read_flags() {
        let cli = Cli::try_parse_from([
            "hgl-ai",
            "cap",
            "1G",
            "--grant-read",
            "/a/one",
            "--grant-read=/a/two",
            "--",
            "true",
        ])
        .unwrap();
        let Cli::Cap(args) = cli else {
            panic!("expected cap subcommand");
        };
        assert_eq!(
            args.grant_read,
            vec![PathBuf::from("/a/one"), PathBuf::from("/a/two")]
        );
        assert!(args.profile.is_none());
        assert!(args.writable.is_empty());
        assert!(args.readable.is_empty());
    }

    #[test]
    fn cli_parses_v3_expect_and_rank_flags() {
        let Cli::Cap(plain) = Cli::try_parse_from(["hgl-ai", "cap", "8G", "--", "true"]).unwrap()
        else {
            panic!("expected cap");
        };
        assert_eq!(plain.expect, None);
        assert_eq!(plain.rank, DEFAULT_RANK);

        let Cli::Cap(with_v3) = Cli::try_parse_from([
            "hgl-ai", "cap", "16G", "--expect", "6G", "--rank", "20", "--", "true",
        ])
        .unwrap() else {
            panic!("expected cap");
        };
        assert_eq!(with_v3.size, 16 << 30);
        assert_eq!(with_v3.expect, Some(6 << 30));
        assert_eq!(with_v3.rank, 20);

        for bad in [
            &["hgl-ai", "cap", "8G", "--expect", "0G", "--", "true"][..],
            &["hgl-ai", "cap", "8G", "--expect", "lots", "--", "true"][..],
            &["hgl-ai", "cap", "8G", "--rank", "256", "--", "true"][..],
            &["hgl-ai", "cap", "8G", "--rank", "-1", "--", "true"][..],
        ] {
            let err = Cli::try_parse_from(bad).err().unwrap();
            assert!(err.use_stderr(), "{bad:?}");
        }
    }
}

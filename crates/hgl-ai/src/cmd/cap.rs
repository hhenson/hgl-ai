//! `hgl-ai cap`: run a command tree under a memory and time cap (docs/roles.md ROLE-17).

use std::ffi::OsString;
use std::time::Duration;

use anyhow::Context as _;
use hgl_ai_cap::{CapSpec, Method};
#[cfg(target_os = "linux")]
use hgl_ai_cap::{
    PREFIX,
    admission::{Host, SHARE_ENV, Share},
};

use super::Ctx;
use super::note::duration;

#[derive(clap::Args)]
#[command(trailing_var_arg = true)]
pub struct Args {
    /// Memory limit of the whole command tree, such as 16G or 512M.
    #[arg(value_name = "SIZE", value_parser = size)]
    size: u64,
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
    /// The command and its arguments.
    #[arg(value_name = "CMD", required = true, allow_hyphen_values = true, value_parser = clap::value_parser!(OsString))]
    command: Vec<OsString>,
}

fn size(s: &str) -> Result<u64, String> {
    hgl_ai_cap::parse_size(s).map_err(|e| e.to_string())
}

/// The status when the host gave no share of its memory, so nothing ran (as `timeout` has it).
#[cfg(target_os = "linux")]
const NOT_ADMITTED: i32 = 125;

/// Exits with the command's status; 137 or 143 when a limit ended it.
pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let spec = CapSpec {
        mem_bytes: args.size,
        time: args.time,
        kill_after: args.kill_after,
        address_limit: !args.no_address_limit,
    };
    let argv = args.command;
    #[cfg(target_os = "linux")]
    let reserve = reserve(ctx);
    #[cfg(not(target_os = "linux"))]
    let _ = ctx;
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        let share = match admit(spec.mem_bytes, reserve) {
            Ok(share) => share,
            Err(e) => {
                eprintln!("{PREFIX}: {e}; the command did not run");
                return Ok(NOT_ADMITTED);
            }
        };
        #[cfg(target_os = "linux")]
        let env: Vec<_> = share.iter().map(|s| (SHARE_ENV, s.env())).collect();
        #[cfg(not(target_os = "linux"))]
        let env = [];
        hgl_ai_cap::run_env(&spec, Method::detect(), &argv, &env)
    })
    .await
    .context("the cap supervisor stopped")?
    .context("running the command")
}

/// `limits.cap_reserve_gib`, in bytes. A host without a configuration has the default,
/// and so has one whose configuration cannot be read: caps work without the rest of it.
#[cfg(target_os = "linux")]
fn reserve(ctx: &Ctx) -> Option<u64> {
    if !ctx.config_path().ok()?.exists() {
        return None;
    }
    match ctx.load_config() {
        Ok(c) => c.limits.cap_reserve_gib.map(|gib| u64::from(gib) << 30),
        Err(e) => {
            eprintln!("{PREFIX}: {e:#}; the default memory reserve holds");
            None
        }
    }
}

/// Wait for the host to have room (hgl-ai#3051). A build step's caps are in the memory the
/// builder admitted the step with, which the reserve covers: they take no share.
#[cfg(target_os = "linux")]
fn admit(bytes: u64, reserve: Option<u64>) -> std::io::Result<Option<Share>> {
    if std::env::var_os("HGL_AI_BUILD_ID").is_some() {
        return Ok(None);
    }
    let inside = std::env::var(SHARE_ENV).ok();
    Host::native(reserve)?
        .admit(bytes, inside.as_deref(), |line| {
            eprintln!("{PREFIX}: {line}")
        })
        .map(Some)
}

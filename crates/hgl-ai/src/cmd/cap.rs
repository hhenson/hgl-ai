//! `hgl-ai cap`: run a command tree under a memory and time cap (docs/roles.md ROLE-17).

#[cfg(target_os = "linux")]
use std::cell::Cell;
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::io::ErrorKind;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use hgl_ai_cap::CapSpec;
#[cfg(target_os = "linux")]
use hgl_ai_cap::{
    PREFIX, SHARE_ENV, SLICE_ENV,
    admission::{Host, Inside, Nested, Settings, Share},
};
#[cfg(target_os = "linux")]
use hgl_ai_config::{Config, ConfigError, cap::Cap, parse_duration};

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
    let read = settings(ctx.config_path().ok());
    #[cfg(not(target_os = "linux"))]
    let _ = ctx;
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        let _inside = match admit(spec.mem_bytes, read) {
            Ok(Admission::Exempt) => None,
            Ok(Admission::Inside(inside)) => Some(inside),
            Ok(Admission::Share(share)) => {
                return hgl_ai_cap::run_admitted(&spec, &argv, &share.admitted());
            }
            Err(e) => {
                eprintln!("{PREFIX}: {e}; the command did not run");
                return Ok(NOT_ADMITTED);
            }
        };
        hgl_ai_cap::run(&spec, &argv)
    })
    .await
    .context("the cap supervisor stopped")?
    .context("running the command")
}

/// Reads `[cap]`. A host without a configuration has the defaults. One that cannot be read,
/// or looked up, gives none, and says so once: caps work without the rest of it.
#[cfg(target_os = "linux")]
fn settings(path: Option<PathBuf>) -> impl Fn() -> Option<Settings> {
    let told = Cell::new(false);
    move || {
        let Some(path) = &path else {
            return Some(in_force(&Cap::default()));
        };
        match Config::load(path) {
            Ok(c) => {
                told.set(false);
                Some(in_force(&c.cap))
            }
            Err(ConfigError::Read { source, .. }) if source.kind() == ErrorKind::NotFound => {
                Some(in_force(&Cap::default()))
            }
            Err(e) => {
                if !told.replace(true) {
                    eprintln!(
                        "{PREFIX}: {}: {e}; the last good [cap] settings hold, else the defaults",
                        path.display()
                    );
                }
                None
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn in_force(cap: &Cap) -> Settings {
    let duration = |text: &str| parse_duration(text).expect("validated");
    Settings {
        total: u64::from(cap.total_gib) << 30,
        count_percent: cap.count_percent,
        reserve: u64::from(cap.reserve_gib) << 30,
        start_percent: cap.start_percent,
        block_for: duration(&cap.block_for),
        recheck: duration(&cap.recheck),
        report_every: duration(&cap.report_every),
        slice_wait: duration(&cap.slice_wait),
    }
}

#[cfg(target_os = "linux")]
enum Admission {
    /// In a step the builder's pool admitted.
    Exempt,
    /// In an admitted cap, whose share this holds too.
    Inside(Inside),
    Share(Share),
}

/// Wait for the host to have room (hgl-ai#3051). No share for a cap inside an admitted
/// one's slice, or inside a step the builder's pool admitted: each is held to that one's
/// limit.
#[cfg(target_os = "linux")]
fn admit(bytes: u64, read: impl Fn() -> Option<Settings> + 'static) -> std::io::Result<Admission> {
    let var = |name| std::env::var(name).ok();
    if var(hgl_ai_build::driver::POOLED_ENV).is_some() {
        return Ok(Admission::Exempt);
    }
    let host = Host::native(in_force(&Cap::default()), read)?;
    let say = |line| eprintln!("{PREFIX}: {line}");
    let (share, slice) = (var(SHARE_ENV), var(SLICE_ENV));
    match host.join(share.as_deref(), slice.as_deref(), say)? {
        Nested::Inside(inside) => Ok(Admission::Inside(inside)),
        Nested::Loose => host.admit_now(bytes, say).map(Admission::Share),
        Nested::Outside => host.admit(bytes, say).map(Admission::Share),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn the_settings_are_read_again_and_a_bad_file_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let read = settings(Some(path.clone()));
        assert_eq!(read(), Some(in_force(&Cap::default())));
        let mut config = Config::new("h");
        config.cap = Cap {
            total_gib: 300,
            count_percent: 50,
            reserve_gib: 48,
            start_percent: 10,
            block_for: "0".into(),
            recheck: "3s".into(),
            report_every: "4m".into(),
            slice_wait: "5s".into(),
        };
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let set = Settings {
            total: 300 << 30,
            count_percent: 50,
            reserve: 48 << 30,
            start_percent: 10,
            block_for: Duration::ZERO,
            recheck: Duration::from_secs(3),
            report_every: Duration::from_secs(240),
            slice_wait: Duration::from_secs(5),
        };
        assert_eq!(read(), Some(set));
        std::fs::write(&path, "[cap]\nrecheck = 1\n").unwrap();
        assert_eq!(read(), None);
        // The lookup fails, which does not say that there is no file.
        std::fs::write(&path, "").unwrap();
        assert_eq!(settings(Some(path.join("config.toml")))(), None);
    }
}

//! The `reboot` helper of `[deploy.agent]` on a Mac: a planned restart of the host, and
//! nothing else. It is a program of its own, with a grant of its own.
use super::{Mac, Place, System, enter};
use anyhow::Result;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

const SHUTDOWN: &str = "/sbin/shutdown";

pub fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let args: Option<Vec<_>> = args.iter().map(|a| a.to_str()).collect();
    if !asked(&args.unwrap_or_default()) {
        return ExitCode::from(2);
    }
    let done = enter().and_then(|(program, place)| run(&place, &program, &Mac(Instant::now())));
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("deploy reboot: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// The one call of the agent. A caller names no path, time or command.
pub(super) fn asked(args: &[&str]) -> bool {
    args == ["reboot"]
}

pub(super) fn run(place: &Place, program: &Path, sys: &dyn System) -> Result<()> {
    place.trusted(program, false)?;
    sys.order(SHUTDOWN, &["-r", "now"])
}

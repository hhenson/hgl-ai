//! This process's limit on open files (hgl-ai#7576). The bridge holds a lock file for each
//! worker in hand, and pipes and connections for each turn that runs. The soft limit that a
//! service gets, 256 from launchd, runs out long before the host's hard one.
//!
//! The kit reads and raises the limit. The bridge has its start line, and the programs that
//! it starts keep the soft limit that it was given ([`keep`]).
use hgl_ai_kit as kit;
pub(super) use kit::nofile::{Limits, limits, set};
use std::{io, sync::OnceLock};

/// The limits that this process was given, before anything in it raised them.
static GIVEN: OnceLock<Limits> = OnceLock::new();

/// Raise this process's soft limit to what the host allows. The hard limit stays.
fn raise() -> io::Result<()> {
    let given = limits()?;
    // Before the first try: also a raise that fails half-way is not for the programs.
    let _ = GIVEN.set(given);
    kit::nofile::raise(given).map(|_| ())
}

/// Raise the limit, and give the start line of the log with the one then in force. A
/// failure is said there and ends nothing. It comes before the kit's service starts: what that
/// raises too would else be taken for what the bridge was given.
pub(super) fn start() -> String {
    let raised = raise();
    line(raised, kit::nofile::in_force())
}

fn line(raised: io::Result<()>, limit: io::Result<libc::rlim_t>) -> String {
    let mut line = match limit {
        Ok(libc::RLIM_INFINITY) => "bridge: starting, with no limit on open files".to_owned(),
        Ok(limit) => format!("bridge: starting, with a limit of {limit} open files"),
        Err(error) => format!("bridge: starting, with an unknown limit on open files ({error})"),
    };
    if let Err(error) = raised {
        line += &format!("; it could not be raised: {error}");
    }
    line
}

/// Have `command` run under the soft limit that this process was given.
pub(super) fn keep(command: &mut tokio::process::Command) {
    let Some(given) = GIVEN.get().copied() else {
        return;
    };
    // SAFETY: the closure makes one async-signal-safe call and allocates nothing.
    unsafe { command.pre_exec(move || set(given)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_line_names_the_limit_in_force_and_a_failed_raise() {
        let refused = || io::Error::from_raw_os_error(libc::EPERM);
        assert_eq!(
            line(Ok(()), Ok(245_760)),
            "bridge: starting, with a limit of 245760 open files"
        );
        let failed = line(Err(refused()), Ok(256));
        assert!(failed.contains("a limit of 256 open files"), "{failed}");
        assert!(failed.contains("could not be raised"), "{failed}");
        assert!(line(Ok(()), Ok(libc::RLIM_INFINITY)).contains("no limit"));
        assert!(line(Ok(()), Err(refused())).contains("unknown limit"));
    }

    crate::integration_items!("src_nofile_tests.rs");
}

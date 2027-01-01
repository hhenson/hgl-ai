//! When a Windows job is empty, apart from the calls to Windows.
use crate::settings::Every;
use anyhow::{Context, Result};
use std::{io, path::PathBuf};
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;

/// Seconds without a packet before the job is looked at again, where the host file does not
/// say.
const DEFAULT: u64 = 1;

/// The most: a packet that got lost holds the step's end up for as long.
const MOST: u64 = 60;

/// `[kit] job_look_again` of the host `file` in milliseconds. By its bounds it is neither no
/// wait nor one without an end.
pub(crate) fn look_again_ms(file: Option<PathBuf>, timing: crate::settings::Timing) -> u32 {
    let mut wait = Every::new(file, "job_look_again", DEFAULT, MOST).with_timing(timing);
    if let Some(why) = wait.reread() {
        tracing::warn!(%why, "using the default wait for the end of a job");
    }
    wait.secs as u32 * 1000
}

/// Wait until `active` says that no process is left. `packet` waits for any packet of the
/// job, for a while. Windows does not promise each packet, and the end of a nested job can
/// look like that of the job around it, so no packet proves anything, and none at all is no
/// fault.
pub(crate) fn until_empty(
    mut active: impl FnMut() -> Result<u32>,
    mut packet: impl FnMut() -> io::Result<()>,
) -> Result<()> {
    while active()? != 0 {
        match packet() {
            Err(e) if e.raw_os_error() == Some(WAIT_TIMEOUT as i32) => {}
            end => end.context("wait for step descendants")?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    fn error(code: u32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(code as i32))
    }

    /// The end of a wait with these counts and packets, and how many it left of each.
    fn wait(counts: &[u32], packets: Vec<io::Result<()>>) -> (Result<()>, usize, usize) {
        let (mut counts, mut packets) = (counts.iter(), packets.into_iter());
        let end = until_empty(
            || counts.next().copied().context("no count"),
            || packets.next().expect("no more packets"),
        );
        (end, counts.len(), packets.len())
    }

    #[test]
    fn only_a_count_of_zero_ends_the_wait() {
        assert!(matches!(wait(&[0], vec![]), (Ok(()), 0, 0)));
        // The packets of a nested job and of single processes.
        let packets = vec![Ok(()), Ok(()), Ok(())];
        assert!(matches!(wait(&[3, 2, 2, 0], packets), (Ok(()), 0, 0)));
        let (end, ..) = wait(&[1], vec![Ok(())]);
        assert_eq!(end.unwrap_err().to_string(), "no count");
    }

    #[test]
    fn no_packet_in_time_counts_again_and_another_failure_ends_the_wait() {
        let late = || error(WAIT_TIMEOUT);
        // Lost packets: a look after the time finds the job empty.
        let end = wait(&[2, 2, 0], vec![late(), late()]);
        assert!(matches!(end, (Ok(()), 0, 0)), "{end:?}");
        // ERROR_INVALID_HANDLE
        let (end, counts, packets) = wait(&[2, 2, 0], vec![late(), error(6), late()]);
        let end = end.unwrap_err();
        assert_eq!(end.to_string(), "wait for step descendants");
        let cause = end.downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.raw_os_error(), Some(6));
        assert_eq!((counts, packets), (1, 1));
    }

    #[test]
    fn the_host_file_sets_a_bounded_wait() -> Result<()> {
        let dir = crate::testing::hub_process::OwnedDir::new("job-look-again")?;
        let file = dir.path().join("host.toml");
        assert_eq!(
            look_again_ms(None, crate::settings::Timing::default()),
            1000
        );
        assert_eq!(
            look_again_ms(Some(file.clone()), crate::settings::Timing::default()),
            1000
        );
        for (text, ms) in [
            ("1s", 1000),
            ("5s", 5000),
            ("60s", 60_000),
            // Refused: no wait, less than a second, too long, and what would wrap.
            ("0s", 1000),
            ("100ms", 1000),
            ("61s", 1000),
            ("4294967296s", 1000),
        ] {
            std::fs::write(&file, format!("[kit]\njob_look_again = {text:?}\n"))?;
            let got = look_again_ms(Some(file.clone()), crate::settings::Timing::default());
            if got != ms {
                bail!("{text}: {got}");
            }
        }
        Ok(())
    }
}

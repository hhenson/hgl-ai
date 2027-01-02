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

/// Bounded time between checks that a Windows job has drained.
/// Pass the whole seconds as a decimal argument to a separate owner process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrainInterval(u32);

impl DrainInterval {
    /// The interval in whole seconds.
    pub fn seconds(self) -> u32 {
        self.0
    }
}

impl std::str::FromStr for DrainInterval {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let seconds = text.parse::<u64>().context("invalid job drain interval")?;
        anyhow::ensure!(
            (1..=MOST).contains(&seconds),
            "job drain interval must be from 1s to {MOST}s"
        );
        Ok(Self(seconds as u32))
    }
}

pub(crate) fn resolve(file: Option<PathBuf>, timing: crate::settings::Timing) -> DrainInterval {
    let mut wait = Every::new(file, "job_look_again", DEFAULT, MOST).with_timing(timing);
    if let Some(why) = wait.reread() {
        tracing::warn!(%why, "using the default wait for the end of a job");
    }
    DrainInterval(wait.secs as u32)
}

/// Wait until `active` says that no process is left. `packet` waits for any packet of the
/// job, for a while. Windows does not promise each packet, and the end of a nested job can
/// look like that of the job around it, so no packet proves anything, and none at all is no
/// fault.
pub(crate) fn until_empty(
    mut active: impl FnMut() -> Result<u32>,
    interval: DrainInterval,
    mut packet: impl FnMut(u32) -> io::Result<()>,
) -> Result<()> {
    let seconds = interval.seconds();
    tracing::debug!("job drain looks again after {seconds}s");
    while active()? != 0 {
        match packet(seconds * 1000) {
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
            "1".parse().unwrap(),
            |_| packets.next().expect("no more packets"),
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
    fn an_owner_refuses_an_unbounded_interval() {
        for bad in ["", "0", "61", "4294967296", "1s"] {
            assert!(bad.parse::<DrainInterval>().is_err(), "{bad}");
        }
        assert_eq!("1".parse::<DrainInterval>().unwrap().seconds(), 1);
        assert_eq!("60".parse::<DrainInterval>().unwrap().seconds(), 60);
    }

    #[cfg(feature = "integration")]
    #[test]
    #[ignore = "invoked by the drain interval handoff test"]
    fn separate_owner_uses_the_passed_interval() {
        let interval: DrainInterval = std::env::var("HGL_AI_TEST_DRAIN_INTERVAL")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            resolve(None, crate::settings::Timing::default()).seconds(),
            1
        );
        let mut counts = [1, 0].into_iter();
        let mut waited = Vec::new();
        until_empty(
            || Ok(counts.next().unwrap()),
            interval,
            |milliseconds| {
                waited.push(milliseconds);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(waited, [5000]);
    }

    #[test]
    fn the_host_file_sets_a_bounded_wait() -> Result<()> {
        let dir = crate::testing::hub_process::OwnedDir::new("job-look-again")?;
        let file = dir.path().join("host.toml");
        assert_eq!(
            resolve(None, crate::settings::Timing::default()).seconds(),
            1
        );
        assert_eq!(
            resolve(Some(file.clone()), crate::settings::Timing::default()).seconds(),
            1
        );
        for (text, seconds) in [
            ("1s", 1),
            ("5s", 5),
            ("60s", 60),
            // Refused: no wait, less than a second, too long, and what would wrap.
            ("0s", 1),
            ("100ms", 1),
            ("61s", 1),
            ("4294967296s", 1),
        ] {
            std::fs::write(&file, format!("[kit]\njob_look_again = {text:?}\n"))?;
            let got = resolve(Some(file.clone()), crate::settings::Timing::default()).seconds();
            if got != seconds {
                bail!("{text}: {got}");
            }
        }
        Ok(())
    }
}

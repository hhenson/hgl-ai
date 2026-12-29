//! When a Windows job is empty, apart from the calls to Windows.

/// Wait until `active` says that no process is left. `wake` ends with any packet of the job,
/// or after a while without one. Windows does not promise each packet, and the end of a
/// nested job can look like that of the job around it, so no packet proves anything.
pub(crate) fn until_empty<E>(
    mut active: impl FnMut() -> Result<u32, E>,
    mut wake: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    while active()? != 0 {
        wake()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wakes of a wait for a job with these counts, one for each look.
    fn wakes(counts: &[Result<u32, &'static str>]) -> (Result<(), &'static str>, usize) {
        let (mut counts, mut wakes) = (counts.iter().copied(), 0);
        let end = until_empty(
            || counts.next().expect("no look after the end"),
            || {
                wakes += 1;
                Ok(())
            },
        );
        (end, wakes)
    }

    #[test]
    fn only_a_count_of_zero_ends_the_wait() {
        assert_eq!(wakes(&[Ok(0)]), (Ok(()), 0));
        // A lost packet: the look after the time finds the job empty.
        assert_eq!(wakes(&[Ok(2), Ok(0)]), (Ok(()), 1));
        // The packets of a nested job and of single processes.
        assert_eq!(wakes(&[Ok(3), Ok(2), Ok(2), Ok(0)]), (Ok(()), 3));
        assert_eq!(wakes(&[Ok(1), Err("no count")]), (Err("no count"), 1));
        let failed = until_empty(|| Ok(1), || Err("no port"));
        assert_eq!(failed, Err("no port"));
    }
}

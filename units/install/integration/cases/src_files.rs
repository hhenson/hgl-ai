#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    #[test]
    fn unlock_while_an_inherited_description_is_still_open() -> Result<()> {
        let root = hgl_ai_kit::testing::hub_process::OwnedDir::new("locks")?;
        let open = || File::open(root.path());
        let guard = DirectoryLock::acquire(open()?)?;
        let inherited = guard.try_clone()?;
        assert!(DirectoryLock::acquire(open()?).is_err());
        drop(guard);
        let _again = DirectoryLock::acquire(open()?)?;
        drop(inherited);
        Ok(())
    }

    #[test]
    fn a_command_waits_for_those_that_share_the_lock_and_for_no_other() -> Result<()> {
        use hgl_ai_kit::testing::hub_process::OwnedDir;
        let dir = OwnedDir::new("after-shared")?;
        let open = || File::open(dir.path());
        let (mut shared, mut paused) = (Some(DirectoryLock::shared(open()?)?), 0);
        // It goes only once the command has found it there, twice.
        let alone = DirectoryLock::after(open()?, Duration::from_secs(3600), || {
            paused += 1;
            if paused == 2 {
                shared = None;
            }
        })?;
        assert_eq!(paused, 2);
        assert!(DirectoryLock::after_shared(open()?).is_err());
        drop(alone);
        // At the limit it gives up, and leaves the lock to those that share it.
        let _shared = DirectoryLock::shared(open()?)?;
        let over = DirectoryLock::after(open()?, Duration::ZERO, || unreachable!());
        assert!(over.is_err());
        DirectoryLock::shared(open()?)?;
        Ok(())
    }
}

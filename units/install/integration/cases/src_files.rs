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
        let shared = DirectoryLock::shared(open()?)?;
        let file = open()?;
        let waits = std::thread::spawn(move || DirectoryLock::after_shared(file));
        drop(shared);
        let alone = waits.join().unwrap()?;
        assert!(DirectoryLock::after_shared(open()?).is_err());
        drop(alone);
        DirectoryLock::after_shared(open()?)?;
        Ok(())
    }
}

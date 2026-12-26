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
}

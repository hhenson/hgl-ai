use std::path::PathBuf;
pub struct Examples(tempfile::TempDir);

impl Examples {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
        for (name, data) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        std::fs::write(
            dir.path().join("unit.toml"),
            include_str!("../../unit.toml"),
        )
        .unwrap();
        Self::one_identity(dir.path());
        let examples = Self(dir);
        assert!(examples.manifest().is_file());
        examples
    }
    /// The builder of these tests has one identity, whichever the tree's rows give it
    /// (hgl-ai#2680). `service/tests/hosts.rs` has the tests of one for each host.
    fn one_identity(dir: &std::path::Path) {
        let file = dir.join("builder/hub.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace("per_host = true\n", "")).unwrap();
    }
    pub fn roots(&self) -> [PathBuf; 1] {
        [self.0.path().to_owned()]
    }
    pub fn manifest(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}

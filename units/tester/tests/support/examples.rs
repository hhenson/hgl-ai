use std::path::PathBuf;
pub struct Examples(tempfile::TempDir);

impl Examples {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::write(dir.path());
        Self(dir)
    }
    /// The contracts under `dir`, as a host's settings name them.
    pub fn write(dir: &std::path::Path) {
        let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
        for (name, data) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        std::fs::write(dir.join("unit.toml"), include_str!("../../unit.toml")).unwrap();
    }
    pub fn roots(&self) -> [PathBuf; 1] {
        [self.0.path().to_owned()]
    }
    pub fn manifest(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}

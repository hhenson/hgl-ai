//! The test programs run without a checkout, from a build's pack. They embed every contract
//! and example, as the kit's player reads the whole directory. The service needs none of
//! these: its schemas come with the kit.
use std::{collections::BTreeMap, env, fs, path::Path};

fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            collect(root, &path, files);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "toml")
        {
            assert!(kind.is_file(), "{}: not a regular file", path.display());
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            files.insert(name.into(), fs::read_to_string(&path).unwrap());
        }
    }
}

fn main() {
    let root = Path::new("../../contracts");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(
        Path::new(&out).join("contracts.json"),
        serde_json::to_vec(&files).unwrap(),
    )
    .unwrap();
}

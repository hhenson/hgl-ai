// Ship the reviewed hub contracts in the executable. No checkout on the hub.
use std::{env, fs, path::PathBuf};

fn main() {
    let root = PathBuf::from("../../contracts");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }
        let path = entry.path().join("hub.toml");
        if path.try_exists().unwrap() {
            files.push((
                path.display().to_string(),
                fs::read_to_string(path).unwrap(),
            ));
        }
    }
    files.sort();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("contracts.rs"), format!("&{files:?}")).unwrap();
}

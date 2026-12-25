// Ship the reviewed hub contracts in the executable. No checkout on the hub.
use std::{env, fs, path::PathBuf};

/// The text of the line `key = "text"` of `file`.
fn value(file: &str, key: &str) -> String {
    println!("cargo:rerun-if-changed={file}");
    let text = fs::read_to_string(file).unwrap_or_else(|e| panic!("{file}: {e}"));
    let line = text.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(" = \"")?;
        value.strip_suffix('"')
    });
    line.unwrap_or_else(|| panic!("{file}: no line {key} = \"...\""))
        .to_owned()
}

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
    // The Rust that the tree names, as ci/v3-gate.sh reads it, and the tree's repository.
    let series = value("../../rust-toolchain.toml", "channel");
    assert!(
        series.split('.').all(|n| n.parse::<u32>().is_ok()),
        "rust-toolchain.toml: the channel is no version"
    );
    println!("cargo:rustc-env=HGL_AI_RUST_SERIES={series}");
    println!(
        "cargo:rustc-env=HGL_AI_REPOSITORY={}",
        value("recipe.toml", "repo")
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("contracts.rs"), format!("&{files:?}")).unwrap();
}

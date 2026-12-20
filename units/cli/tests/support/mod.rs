use std::path::{Path, PathBuf};

use serde_json::json;

// Materialize the embedded examples as in the builder's test programs.
pub fn examples(root: &Path) -> [PathBuf; 1] {
    let dir = root.join("contracts");
    let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
    for (name, data) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    [dir]
}

pub fn install(root: &Path, name: &str, commands: &[&str]) -> PathBuf {
    let unit = root.join("units").join(name);
    std::fs::create_dir_all(unit.join("bin")).unwrap();
    let manifest = json!({
        "name":name, "job":format!("Job of {name}"), "platforms":["linux-x86_64", "macos-arm64"],
        "commands":commands, "version":"2026.12.2"
    });
    std::fs::write(unit.join("unit.toml"), toml::to_string(&manifest).unwrap()).unwrap();
    unit.join("bin").join(format!("hgl-ai-{name}"))
}

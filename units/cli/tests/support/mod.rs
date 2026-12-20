use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::contract;
use serde_json::json;

pub fn roots() -> [PathBuf; 2] {
    [
        contract::common(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/cli"),
    ]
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

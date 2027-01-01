//! Embed the fixtures needed by the contract tests in executable-only release packs.
use std::{collections::BTreeMap, env, fs, path::Path};

fn main() {
    let root = Path::new("../../contracts");
    println!("cargo:rerun-if-changed={}", root.display());

    let example_dirs = [
        "rules/doc.rules.v2.examples",
        "scheduler/doc.scheduler.heartbeat.v1.examples",
        "scheduler/evt.scheduler.tick.v1.examples",
        "scheduler/req.scheduler.trigger.v1.examples",
    ];
    let dirs = example_dirs
        .iter()
        .flat_map(|dir| [format!("{dir}/ok"), format!("{dir}/bad")])
        .chain(["common".into(), "scheduler".into()]);
    let mut files = BTreeMap::new();
    for dir in dirs {
        for entry in fs::read_dir(root.join(dir)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                let path = entry.path();
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                files.insert(name.to_owned(), fs::read_to_string(&path).unwrap());
            }
        }
    }
    for name in [
        "bridge/seat-parts.v1.schema.json",
        "rules/doc.rules.v2.schema.json",
        "rules/hub.toml",
    ] {
        files.insert(name.into(), fs::read_to_string(root.join(name)).unwrap());
    }

    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(
        Path::new(&out).join("contracts.json"),
        serde_json::to_vec(&files).unwrap(),
    )
    .unwrap();
}

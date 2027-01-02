//! Lists the files that the kit's tests read, for the test programs alone: from a pack they
//! refuse any others (`src/testing/data.rs`). And puts the contracts that a program reads
//! as it runs, the schemas and each `hub.toml`, into it (`src/contract/built.rs`). Unit test
//! binaries can also link the full fixture set through `src/testing/contract_fixtures.rs`.

use std::fmt::Write as _;
use std::path::Path;

#[path = "src/testing/data_list.rs"]
mod data_list;

#[allow(dead_code)]
#[path = "gen/src/lib.rs"]
mod kit_gen;

fn main() -> std::io::Result<()> {
    let kit = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it");
    let root = Path::new(&kit).parent().expect("a directory above it");
    let (mut text, mut built) = (String::new(), String::from("&[\n"));
    let mut fixtures = String::from("&[\n");
    // In the order of the paths, as `built::resolve` searches them.
    for (path, hash) in data_list::list(root)? {
        writeln!(text, "{hash} {path}").expect("a string takes it");
        let file = root.join(&path);
        if let Some(name) = path.strip_prefix("contracts/") {
            writeln!(fixtures, "({name:?}, include_str!({file:?})),").expect("a string takes it");
        }
        if data_list::is_built_in(&path) {
            writeln!(built, "({path:?}, include_str!({file:?})),").expect("a string takes it");
        }
    }
    fixtures.push_str("]\n");
    built.push_str("]\n");
    for path in data_list::DATA {
        println!("cargo:rerun-if-changed=../{path}");
    }
    println!("cargo:rerun-if-changed=gen/src");
    let out = std::env::var_os("OUT_DIR").expect("cargo sets it");
    let out = Path::new(&out);
    let vendors = root.join("contracts/seat/vendors.toml");
    println!("cargo:rerun-if-changed={}", vendors.display());
    std::fs::write(out.join("seat-vendors.toml"), std::fs::read(vendors)?)?;
    let contracts_dir = root.join("contracts");
    let generated = out.join("generated_contracts.rs");
    if contracts_dir.is_dir() {
        kit_gen::all_contracts(&contracts_dir, &generated)?;
    } else {
        std::fs::write(
            &generated,
            "#[allow(dead_code)]\npub fn roundtrip(_id: &str, _value: &serde_json::Value) -> Result<serde_json::Value, hgl_ai_kit::Refused> {\n    Err(hgl_ai_kit::Refused { id: \"unknown\", faults: vec![\"no contracts directory\".into()] })\n}\n",
        )?;
    }
    std::fs::write(out.join("contracts.rs"), built)?;
    std::fs::write(out.join("contract-fixtures.rs"), fixtures)?;
    std::fs::write(out.join("test-data"), text)
}

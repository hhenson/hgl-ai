//! The contract player reads a directory. Embed the unit's contract
//! examples in its test programs so the tester needs no checkout.
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

fn collect(root: &Path, dir: &Path, out: &mut fs::File) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        let ty = e.file_type()?;
        if ty.is_dir() {
            collect(root, &path, out)?;
        } else if ty.is_file()
            && matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("json" | "toml")
            )
        {
            writeln!(
                out,
                "({:?},include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"),\"/\",{:?}))),",
                path.strip_prefix(root).unwrap(),
                path
            )?;
        }
    }
    Ok(())
}
fn main() -> io::Result<()> {
    let root = Path::new("../../contracts");
    // Refuse any train input outside the receiver's by-sequence grants,
    // even on a hub with more permissive credentials.
    let rights: toml::Table = include_str!("../../contracts/receiver/hub.toml")
        .parse()
        .unwrap();
    let streams: Vec<_> = rights["access"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| {
            matches!(r["access"].as_str(), Some("r" | "rw"))
                && r["target"]["kind"].as_str() == Some("by-sequence")
        })
        .map(|r| r["target"]["stream"].as_str().unwrap())
        .collect();
    let output = env::var_os("OUT_DIR").unwrap();
    fs::write(
        Path::new(&output).join("streams.rs"),
        format!("&{streams:?}"),
    )?;
    let mut out =
        fs::File::create(Path::new(&env::var_os("OUT_DIR").unwrap()).join("examples.rs"))?;
    writeln!(out, "&[")?;
    for owner in [
        "bridge",
        "builder",
        "common",
        "coordinator",
        "forge",
        "lander",
        "owner",
        "release",
        "roles",
        "rules",
        "tester",
    ] {
        let dir = root.join(owner);
        println!("cargo:rerun-if-changed={}", dir.display());
        collect(root, &dir, &mut out)?;
    }
    writeln!(out, "]")?;

    // Match Layout::read's set of hub files in the integration binary.
    println!("cargo:rerun-if-changed={}", root.display());
    let mut layout =
        fs::File::create(Path::new(&env::var_os("OUT_DIR").unwrap()).join("layout.rs"))?;
    writeln!(layout, "&[")?;
    let mut owners = fs::read_dir(root)?.collect::<Result<Vec<_>, _>>()?;
    owners.sort_by_key(|e| e.file_name());
    for owner in owners {
        let path = owner.path().join("hub.toml");
        if owner.file_type()?.is_dir() && path.is_file() {
            writeln!(
                layout,
                "({:?}.into(),include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"),\"/\",{:?})).into()),",
                path.strip_prefix(root).unwrap(),
                path
            )?;
        }
    }
    writeln!(layout, "]")
}

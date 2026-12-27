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
// The kit suite re-execs its own binary with exact, crate-root test names.
// include! accepts items, so leave the kit crate's header behind.
#[cfg(feature = "integration")]
fn proc_suite(out: &Path) -> io::Result<()> {
    const SOURCE: &str = "../../kit/tests/proc.rs";
    println!("cargo:rerun-if-changed={SOURCE}");
    let source = fs::read_to_string(SOURCE)?;
    // Whatever else the gate asks for, such as Unix, it ends at its line.
    let (docs, rest) = source
        .split_once("#![cfg(")
        .expect("expected the kit process suite's integration gate");
    let (gate, items) = rest.split_once('\n').unwrap();
    assert!(gate.contains("feature = \"integration\"") && gate.ends_with(")]"));
    assert!(
        docs.lines()
            .all(|line| line.starts_with("//!") || line.is_empty())
    );
    fs::write(out.join("proc.rs"), items)
}

fn main() -> io::Result<()> {
    let root = Path::new("../../contracts");
    let dir = env::var_os("OUT_DIR").unwrap();
    let dir = Path::new(&dir);
    #[cfg(feature = "integration")]
    proc_suite(dir)?;
    let mut out = fs::File::create(dir.join("examples.rs"))?;
    writeln!(out, "&[")?;
    for owner in ["common", "seat", "bridge"] {
        let dir = root.join(owner);
        println!("cargo:rerun-if-changed={}", dir.display());
        collect(root, &dir, &mut out)?;
    }
    writeln!(out, "]")
}

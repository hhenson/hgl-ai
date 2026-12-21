//! A tester runs the test programs from an extracted pack, with no checkout. Embed
//! what they read from the repository: the contract examples the player reads as a
//! directory, and the repository's recipes, which `tests/git_units.rs` validates.
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

fn entry(out: &mut fs::File, root: &Path, path: &Path) -> io::Result<()> {
    writeln!(
        out,
        "({:?},include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"),\"/\",{:?}))),",
        path.strip_prefix(root).unwrap(),
        path
    )
}

fn sorted(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

fn data(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("json" | "toml")
    )
}

fn collect(root: &Path, dir: &Path, out: &mut fs::File) -> io::Result<()> {
    for e in sorted(dir)? {
        let path = e.path();
        let ty = e.file_type()?;
        if ty.is_dir() {
            collect(root, &path, out)?;
        } else if ty.is_file() && data(&path) {
            entry(out, root, &path)?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let out_dir = env::var_os("OUT_DIR").unwrap();
    let root = Path::new("../../contracts");
    let mut out = fs::File::create(Path::new(&out_dir).join("examples.rs"))?;
    writeln!(out, "&[")?;
    for owner in ["common", "checks"] {
        let dir = root.join(owner);
        println!("cargo:rerun-if-changed={}", dir.display());
        collect(root, &dir, &mut out)?;
    }
    writeln!(out, "]")?;

    // The recipes are the top-level `*.toml` files of `recipes/`, as the test reads them.
    let root = Path::new("../../recipes");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut out = fs::File::create(Path::new(&out_dir).join("recipes.rs"))?;
    writeln!(out, "&[")?;
    for e in sorted(root)? {
        let path = e.path();
        if e.file_type()?.is_file() && path.extension().is_some_and(|x| x == "toml") {
            entry(&mut out, root, &path)?;
        }
    }
    writeln!(out, "]")
}

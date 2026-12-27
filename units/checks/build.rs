//! A tester runs the test programs from an extracted pack, with no checkout. Embed
//! what they read from the repository: the contract examples the player reads as a
//! directory, the repository's recipes, which `integration/git_units.rs` validates, and the
//! list of default test sources, which `tests/contracts.rs` holds the release
//! tests to. `src/embed.rs` finds them and refuses a link.
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

#[path = "src/embed.rs"]
mod embed;
#[path = "src/link.rs"]
mod link;

fn list(out: &Path, name: &str, root: &Path, files: &[std::path::PathBuf]) -> io::Result<()> {
    let mut out = fs::File::create(out.join(name))?;
    writeln!(out, "&[")?;
    for path in files {
        writeln!(
            out,
            "({:?},include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"),\"/\",{:?}))),",
            embed::name(root, path)?,
            path
        )?;
    }
    writeln!(out, "]")
}

fn main() -> io::Result<()> {
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);

    let root = Path::new("../../contracts");
    let mut examples = Vec::new();
    for owner in ["common", "checks"] {
        let dir = root.join(owner);
        println!("cargo:rerun-if-changed={}", dir.display());
        examples.extend(embed::data_files(
            &dir,
            &["json", "toml"],
            owner == "checks",
        )?);
    }
    list(out, "examples.rs", root, &examples)?;

    // The recipes are the top-level `*.toml` files of `recipes/`, as the test reads them.
    let root = Path::new("../../recipes");
    println!("cargo:rerun-if-changed={}", root.display());
    list(
        out,
        "recipes.rs",
        root,
        &embed::data_files(root, &["toml"], false)?,
    )?;

    println!("cargo:rerun-if-changed=tests");
    let sources = embed::test_sources(Path::new("tests"))?;
    fs::write(out.join("test_sources.rs"), format!("&{sources:?}"))
}

//! Lists the files that the kit's tests read, for the test programs alone: from a pack they
//! refuse any others (`src/testing/data.rs`).

use std::fmt::Write as _;
use std::path::Path;

#[path = "src/testing/data_list.rs"]
mod data_list;

fn main() -> std::io::Result<()> {
    let mut text = String::new();
    for (path, hash) in data_list::list(Path::new(".."))? {
        writeln!(text, "{hash} {path}").expect("a string takes it");
    }
    for path in data_list::DATA {
        println!("cargo:rerun-if-changed=../{path}");
    }
    let out = std::env::var_os("OUT_DIR").expect("cargo sets it");
    std::fs::write(Path::new(&out).join("test-data"), text)
}

//! Exercise the private run code with the process fixture.
macro_rules! integration_case {
    () => {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/integration/run.rs"));
    };
}

#[path = "../src/codex/mod.rs"]
pub mod codex;

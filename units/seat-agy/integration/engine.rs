//! Exercise the private session code with the process fixture.
macro_rules! integration_case {
    () => {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/integration/session.rs"
        ));
    };
}

#[path = "../src/agy/mod.rs"]
pub mod agy;

// Run the CLI entry point in a subprocess with the fixture's kept keys.
#[cfg(not(test))]
const FIXTURE_KEPT_KEYS: bool = true;

include!("../src/main.rs");

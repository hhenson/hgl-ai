// Run the CLI entry point in a subprocess with the fixture's kept keys.
/// The fixture's root is its own login. The same checks run with these values, and a landing
/// policy is checked up to `/`.
#[cfg(not(test))]
fn root_of(home: &std::path::Path) -> refusal::Root {
    refusal::Root {
        uid: unsafe { libc::geteuid() },
        kept: home.join("by-root"),
        top: "/".into(),
    }
}

/// The clock of the sweep is ahead: each marker is old enough to it.
#[cfg(not(test))]
const SWEEP_CLOCK_AHEAD: bool = true;

include!("../src/main.rs");

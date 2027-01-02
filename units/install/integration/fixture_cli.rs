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

include!("../src/main.rs");

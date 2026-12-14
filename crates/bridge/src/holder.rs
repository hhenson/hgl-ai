//! Shared lease identity, also used by the builder.
pub use hgl_ai_bus::holder::*;

#[cfg(all(test, feature = "integration-tests"))]
mod tests {
    use super::*;

    #[test]
    fn dead_holders_of_this_host_only() {
        let me = std::process::id();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let h = |pid: u32, what: &str, id: &str| format!("lab1 pid {pid} ({what}) id {id}");
        assert!(dead_own(
            &h(dead, "note wait", "aa11bb22"),
            "lab1",
            "aa11bb22"
        ));
        assert!(dead_own(
            &h(dead, "note peek", "aa11bb22"),
            "lab1",
            "aa11bb22"
        ));
        assert!(dead_own(&h(dead, "bridge", "aa11bb22"), "lab1", "aa11bb22"));
        assert!(dead_own(&h(me, "bridge", "aa11bb22"), "lab1", "aa11bb22"));
        assert!(!dead_own(
            &h(me, "note wait", "aa11bb22"),
            "lab1",
            "aa11bb22"
        ));
        // Another machine with the same label: never ours.
        assert!(!dead_own(
            &h(dead, "bridge", "cc33dd44"),
            "lab1",
            "aa11bb22"
        ));
        assert!(!dead_own(
            &h(dead, "bridge", "aa11bb22"),
            "lab2",
            "aa11bb22"
        ));
        assert!(!dead_own(&h(dead, "land", "aa11bb22"), "lab1", "aa11bb22"));
        // An older holder without an id: by its label.
        assert!(dead_own(
            &format!("lab1 pid {dead} (note wait)"),
            "lab1",
            "aa11bb22"
        ));
        assert!(!dead_own("lab1 pid x (bridge)", "lab1", "aa11bb22"));
        assert_eq!(
            holder("lab1", "aa11bb22", "note wait"),
            format!("lab1 pid {me} (note wait) id aa11bb22")
        );
        // A builder's: dead, or an earlier lane of this process; never another host's.
        assert!(dead_own(
            &h(dead, "builder", "aa11bb22"),
            "lab1",
            "aa11bb22"
        ));
        assert!(dead_own(&h(me, "builder", "aa11bb22"), "lab1", "aa11bb22"));
        assert!(!dead_own(
            &h(dead, "builder", "cc33dd44"),
            "lab1",
            "aa11bb22"
        ));
        assert!(
            !dead_own(&h(1, "builder", "aa11bb22"), "lab1", "aa11bb22"),
            "pid 1 lives"
        );
    }
}

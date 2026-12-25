use std::{path::Path, process::Command};

/// Write a program that a test starts. A child writes it: one that another test forks could
/// hold a writer of this process, and a program that is open for writing does not start
/// (ETXTBSY). A rename would not help, as the file stays the same.
pub fn executable(path: &Path, script: &str) {
    let write = r#"printf %s "$1" > "$2" && chmod 755 "$2""#;
    let made = Command::new("/bin/sh")
        .args(["-c", write, "sh", script])
        .arg(path)
        .status();
    assert!(made.unwrap().success());
}

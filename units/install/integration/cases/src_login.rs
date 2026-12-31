#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;

    #[test]
    fn a_sign_in_whose_adaptor_stays_is_ended() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../../contracts/seat/cmd.seat.login.v1.examples/ok/device.json"
        ))
        .unwrap();
        let said = format!(
            "echo '{}'; echo '{}'",
            example["lines"][0], example["result"]
        );
        // It keeps its output open, or closes it and does not exit. With no time left,
        // nothing here waits.
        for stays in ["", "exec >&-; "] {
            let script = format!("{said}; {stays}exec tail -f /dev/null");
            let cmd = Cmd::new("/bin/sh").args(["-c", &script]);
            let error = interact(cmd, "claude-b", false, Duration::ZERO).unwrap_err();
            assert_eq!(
                error.to_string(),
                late(Duration::ZERO).to_string(),
                "{stays}"
            );
        }
    }
}

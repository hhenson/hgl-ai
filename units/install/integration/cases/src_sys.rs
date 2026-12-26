#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;

    #[test]
    fn a_command_at_its_limit_can_end_what_it_started() {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("limit").unwrap();
        let told = dir.path().join("told");
        // As `runuser` does: it passes the signal on, and ends after its child.
        let script = r#"trap 'kill $!; wait $!; echo "$?" >"$1"; exit' TERM; sleep 600 & wait"#;
        let cmd = Cmd::new("sh")
            .args(["-c", script, "sh"])
            .arg(told.to_str().unwrap())
            .time_limit(Some(Duration::from_secs(2)));
        assert!(RealSystem.run(&cmd).unwrap().timed_out);
        assert_eq!(std::fs::read_to_string(told).unwrap(), "143\n");
    }
}

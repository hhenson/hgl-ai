use super::*;

fn installed(dir: &Path) -> Fake {
    let f = fake(dir, Os::Linux, true);
    // The restricted config is already gone. The unit still needs teardown.
    f.present.borrow_mut().insert(lander_unit_path().into());
    f.on(|cmd| {
        if cmd.program == "systemctl" && cmd.args.last() == Some(&Service::Hub.unit()) {
            Output::success("LoadState=loaded\nActiveState=active\n")
        } else {
            Output::success("")
        }
    });
    f
}

#[test]
fn stop_orders_lander_before_hub_but_start_leaves_it_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let f = installed(dir.path());
    let script = control(&f, "stop", true).unwrap().unwrap();
    assert!(f.runs().is_empty());
    let stop = "sudo systemctl stop hgl-ai-lander.service";
    let hub = "sudo systemctl stop hgl-ai-hub.service";
    assert!(script.find(&format!("{stop} || exit 1")).unwrap() < script.find(hub).unwrap());
    control(&f, "stop", false).unwrap();
    assert_eq!(f.runs(), [stop, hub]);
    f.cmds.borrow_mut().clear();
    control(&f, "start", false).unwrap();
    assert_eq!(f.runs(), ["sudo systemctl start hgl-ai-hub.service"]);
}

#[test]
fn uninstall_disables_stops_and_removes_lander_before_hub_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let f = installed(dir.path());
    for purge in [false, true] {
        let (result, runs) = removed(&f, purge);
        result.unwrap();
        assert_eq!(runs[0], "systemctl disable --now hgl-ai-lander.service");
        assert_eq!(runs[1], "rm -f /etc/systemd/system/hgl-ai-lander.service");
        let hub = runs
            .iter()
            .position(|s| s == "systemctl disable --now hgl-ai-hub.service")
            .unwrap();
        let reload = runs
            .iter()
            .position(|s| s == "systemctl daemon-reload")
            .unwrap();
        assert!(1 < hub && hub < reload);
        assert_eq!(runs[reload + 1..].len(), if purge { 2 } else { 0 });
        if purge {
            assert!(runs[reload + 1].starts_with("rm -rf "));
            assert!(runs[reload + 2].starts_with("userdel "));
        }
    }
}

#[test]
fn printed_purge_stops_on_failed_teardown_before_removing_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let f = installed(dir.path());
    let su = hgl_ai_config::ServerUser {
        name: "fixture".into(),
        home: dir.path().display().to_string(),
        console_url: None,
        slack: false,
        client_user: None,
    };
    let script = uninstall(&f, &su, true, true).unwrap().unwrap();
    assert!(f.runs().is_empty());
    let positions = [
        "sudo systemctl disable --now hgl-ai-lander.service || exit 1",
        "sudo rm -f /etc/systemd/system/hgl-ai-lander.service || exit 1",
        "sudo systemctl disable --now hgl-ai-hub.service || exit 1",
        "sudo systemctl daemon-reload",
        "sudo rm -rf ",
        "sudo userdel fixture",
    ]
    .map(|step| script.find(step).expect(&script));
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn failed_lander_shutdown_preserves_the_hub_and_store() {
    let dir = tempfile::tempdir().unwrap();
    let f = installed(dir.path());
    f.on(|_| Output::failure(1, "stop refused"));
    assert!(control(&f, "stop", false).is_err());
    assert_eq!(f.runs(), ["sudo systemctl stop hgl-ai-lander.service"]);
    let (result, runs) = removed(&f, true);
    assert!(result.is_err());
    assert_eq!(runs, ["systemctl disable --now hgl-ai-lander.service"]);
}

#[test]
fn missing_lander_unit_needs_no_teardown() {
    let dir = tempfile::tempdir().unwrap();
    let f = fake(dir.path(), Os::Linux, true);
    control(&f, "stop", false).unwrap();
    assert!(f.runs().is_empty());
    let (result, runs) = removed(&f, true);
    result.unwrap();
    assert!(!runs.iter().any(|s| s.contains(LANDER_UNIT)));
}

//! Exercise the owner's one file without a real directory service, root or launchd.
use super::*;

const SCRIPT: &str = include_str!("../../mac-host.sh");
const SYSTEM: &str = r#"#!/bin/sh
set -eu
echo PRIVATE >&2
case "${0##*/} $*" in
    "uname -s") echo Darwin ;;
    "uname -m") echo arm64 ;;
    "sw_vers -productVersion") echo 27.1 ;;
    "sysctl -n hw.memsize") echo 68719476736 ;;
    "sysctl -n hw.ncpu") echo 12 ;;
    "sysctl -n kern."*) echo 5000 ;;
    "df -Pk "*) printf 'disk\nPRIVATE 12345 10000 2345 81%% PRIVATE\n' ;;
    "stat -f %u/%Lp "*) echo 0/755 ;;
    "dscl . -list /Users UniqueID")
        echo 'root 0'
        echo 'PRIVATE 502'
        echo '_previous 486'
        echo '_other 480'
        [ ! -e denied ] ;;
    "launchctl limit "*) echo "$2 256 unlimited" ;;
    "launchctl print-disabled system")
        [ ! -e denied ] || exit 1
        printf 'disabled services = {\n "example.builder" => disabled\n}\n' ;;
    "launchctl print system/example.builder")
        printf 'system/example.builder = {\n state = running\n environment = PRIVATE\n}\n' ;;
    "launchctl print system/org.hgl-ai.v3.tester-b")
        [ ! -e denied ] || exit 1
        echo 'state = not running' ;;
    "launchctl print system/"*) exit 113 ;;
    "plutil -extract UserName raw -o - "*) echo _previous ;;
    "xcode-select -p") echo "$PWD/developer" ;;
    "plutil -extract Version raw -o - "*) echo 27.1 ;;
    *) echo unexpected >> unexpected; exit 1 ;;
esac
"#;

#[test]
fn mac_host_inventory_is_read_only_and_reports_incomplete_reads() {
    let dir = OwnedDir::new("mac-host").unwrap();
    let root = dir.path().canonicalize().unwrap();
    let bin = root.join("bin");
    let jobs = root.join("Library/LaunchDaemons");
    let logs = root.join("Library/Logs/hgl-ai");
    let sdk = root.join("developer/SDKs/MacOSX.sdk");
    for place in [&bin, &jobs, &logs, &sdk] {
        fs::create_dir_all(place).unwrap();
    }
    write(&sdk.join("SDKSettings.plist"), "PRIVATE");
    write(&jobs.join("example.builder.plist"), "PRIVATE");
    write(&jobs.join("org.hgl-ai.v3.builder-a.pair.plist"), "PRIVATE");
    write(&logs.join("builder.slot"), "b\n");
    write(&logs.join("bridge.slot"), "a\nPRIVATE\n");
    write(&bin.join("double"), SYSTEM);
    fs::set_permissions(bin.join("double"), fs::Permissions::from_mode(0o700)).unwrap();
    for name in [
        "uname",
        "sw_vers",
        "sysctl",
        "df",
        "stat",
        "dscl",
        "launchctl",
        "plutil",
        "xcode-select",
        "sudo",
        "git",
        "cargo",
        "xcrun",
    ] {
        symlink("double", bin.join(name)).unwrap();
    }
    // Redirect only in the copy. Production never accepts an alternate PATH or root.
    let script = SCRIPT
        .replace("PATH=/usr/bin", "PATH=\"$PWD/bin\":/usr/bin")
        .replace("library=/Library", "library=\"$PWD/Library\"");
    write(&root.join("mac-host.sh"), &script);
    let run = |args: &[&str], success: bool| {
        let result = Command::new("/bin/sh")
            .current_dir(&root)
            .env_clear()
            .arg("mac-host.sh")
            .args(args)
            .output()
            .unwrap();
        let report = String::from_utf8(result.stdout).unwrap();
        assert_eq!(result.status.success(), success, "{report}");
        assert!(result.stderr.is_empty());
        assert!(
            !report.contains("PRIVATE") && !report.contains("_previous"),
            "{report}"
        );
        assert!(!root.join("unexpected").exists());
        report
    };
    for args in [&[][..], &["apply"], &["--check", "extra"]] {
        assert_eq!(run(args, false), "STOPPED at invocation\n");
    }
    let report = run(&["--check"], true);
    for row in [
        "macOS=27.1 arch=arm64 cpus=12 ram_bytes=68719476736",
        "free_KiB=2345 maxfiles=256/unlimited",
        "occupied_UIDs_450_499=480,486",
        "existing builder uid=486 state=running override=disabled",
        "builder selected=b",
        "bridge selected=unknown",
        "v3 builder-a state=absent override=default plist=yes",
        "v3 tester-b state=idle override=default plist=no",
        "macOS_SDK=27.1",
    ] {
        assert!(report.contains(row), "{row} in {report}");
    }
    assert!(!report.contains("incomplete"));
    assert_eq!(report, run(&["--check"], true));
    write(&root.join("denied"), "");
    let report = run(&["--check"], true);
    assert!(report.contains("occupied_UIDs_450_499=unknown"));
    assert!(report.contains("existing builder uid=unknown state=running override=unknown"));
    assert!(report.contains("v3 launchd inventory incomplete"));
    assert!(report.lines().last().unwrap().starts_with("DONE:"));
    assert_eq!(
        fs::read_to_string(logs.join("builder.slot")).unwrap(),
        "b\n"
    );
    assert_eq!(fs::read_dir(jobs).unwrap().count(), 2);
}

#[test]
fn mac_budget_reads_the_stage_and_keeps_the_v2_input_private() {
    let dir = OwnedDir::new("mac-budget").unwrap();
    let file = dir.path().join("build.toml");
    let plan = r#"
host="demo"
machine="fixture"
user="_test"
endpoint="nats://hub.invalid:1234"
[program."builder.demo"]
path="b"
manifest="manifest"
sha256="unused"
settings.resources={concurrency=2,step_pool_gib=1}
[program."tester.demo"]
path="t"
manifest="manifest"
sha256="unused"
settings.resources={concurrency=1,step_pool_gib=1}
"#;
    write(&file, plan);
    let ask = |share, input| {
        let args = [
            "install",
            "mac-budget",
            file.to_str().unwrap(),
            "1",
            share,
            "--json",
        ];
        let result = run(dir.path(), &args, input);
        let said = String::from_utf8(result.stdout).unwrap();
        assert!(
            !said.contains("PRIVATE") && result.stderr.is_empty(),
            "{said}"
        );
        let json: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(json["ok"], result.status.success());
        json
    };
    let old = "[builder]\nconcurrency=3\nstep_memory_gib=1\nsecret='PRIVATE'";
    let refused = ask("1", "[builder]\nstep_memory_gib='PRIVATE'");
    assert_eq!(refused["ok"], false);
    assert_eq!(ask("0", old)["ok"], false);
    assert_eq!(ask("1", "")["ok"], false);
    assert_eq!(ask("1", "PRIVATE = [")["ok"], false);
    // The real machine can be too small even for this plan. The exact-fit
    // and refusal boundaries use injected physical memory in the unit tests.
    let result = ask("1", old);
    if result["ok"] == true {
        assert!(
            result["messages"][0]
                .as_str()
                .unwrap()
                .starts_with("v2 3 places, pool 1 GiB")
        );
        assert_eq!(ask("0", "")["ok"], true);
    } else {
        assert!(
            result["error"].as_str().unwrap().contains("need 4 GiB"),
            "{result}"
        );
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), plan);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(ask("0", "")["ok"], false);
}

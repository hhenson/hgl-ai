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
settings.resources={concurrency=1,step_pool_gib=1,step_jobs=1,step_max_parallel=1}
[program."tester.demo"]
path="t"
manifest="manifest"
sha256="unused"
settings.resources={concurrency=1,step_pool_gib=1,step_jobs=1}
"#;
    write(&file, plan);
    let ask = |share, input| {
        let args = [
            "install",
            "mac-budget",
            file.to_str().unwrap(),
            "1",
            share,
            "2",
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
            ["need 4 GiB", "exceeds 1 processors"]
                .iter()
                .any(|s| result["error"].as_str().unwrap().contains(s)),
            "{result}"
        );
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), plan);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(ask("0", "")["ok"], false);
}

// Directory service, launchd and role commands are doubles. The installer,
// emitted shell, journals, digests and publications run on private real files.
const FRESH_DOUBLE: &str = r#"#!/bin/sh
set -eu
root=${0%/bin/*}
state=$root/state
case "${0##*/}" in
uname) case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; -n) echo fixture ;; esac ;;
dscl)
    case "$2" in
    -list)
        echo 'root 0'
        for user in _v3build _v3deploy; do
            if [ -f "$state/$user" ]; then echo "$user $(cat "$state/$user")"
            elif [ -f "$state/$user.uuid" ]; then echo "$user"; fi
        done ;;
    -create)
        case "$4" in
        GeneratedUID) echo "$5" > "$state/${3##*/}.uuid" ;;
        UniqueID) [ ! -f "$state/partial" ] || exit 1; echo "$5" > "$state/${3##*/}" ;;
        esac ;;
    -read)
        case "${4-}" in
        GeneratedUID|'') echo "GeneratedUID: $(cat "$state/${3##*/}.uuid")" ;;
        IsHidden) echo 'dsAttrTypeNative:IsHidden: 1' ;;
        UserShell) echo 'UserShell: /usr/bin/false' ;;
        NFSHomeDirectory) echo "NFSHomeDirectory: $root/Library/fixture-v3/${3##*_v3}" ;;
        esac ;;
    esac ;;
id)
    case "$*" in
    -u) echo 0 ;;
    '-u _old') echo 503 ;;
    '-un 503') echo _old ;;
    '-u '*) cat "$state/$2" ;;
    '-un 460') [ -e "$state/_v3build" ] && echo _v3build || exit 1 ;;
    '-un 461') [ -e "$state/_v3deploy" ] && echo _v3deploy || exit 1 ;;
    '-g '*) echo 20 ;;
    '-Gn '*) echo staff ;;
    *) exit 1 ;;
    esac ;;
stat)
    mode() { /usr/bin/stat -c %a "$3" 2>/dev/null || /usr/bin/stat -f %Lp "$3"; }
    case "$2" in
    %u) echo 0 ;;
    %Lp) mode "$@" ;;
    '%u %Lp') case "$3" in */build) echo '460 700' ;; */stage|*/deploy) echo '461 700' ;; *) exit 1 ;; esac ;;
    '%u %g %Lp') echo "$(cat "$state/shares-owner" 2>/dev/null || echo 0) $(cat "$state/shares-gid" 2>/dev/null || echo 20) $(mode "$@")" ;;
    '%u %Lp %l') echo "0 $(mode "$@") 1" ;;
    esac ;;
ls) if [ "$1" = -A ]; then /bin/ls -A "$2"; else echo listed; fi ;;
df) printf 'device\ndisk 2000 10 1990\n' ;;
sysctl) echo 8192 ;;
xcode-select) echo "$root/dev" ;;
shasum)
    if [ -x /usr/bin/sha256sum ]; then exec /usr/bin/sha256sum; fi
    exec /usr/bin/shasum -a 256 ;;
uuidgen) echo '11111111-2222-3333-4444-555555555555' ;;
chown|sync|lockf|sleep) ;;
plutil)
    case "$2" in
        Label) echo example.builder ;;
        UserName) echo _old ;;
        ProgramArguments.0) echo /opt/fixture ;;
        *) cat >/dev/null ;;
    esac ;;
visudo) cat >/dev/null ;;
launchctl)
    case "$1" in
    print-disabled)
        status=enabled
        if [ -f "$state/off.example.builder" ]; then status=disabled; fi
        printf 'disabled services = {\n "example.builder" => %s\n}\n' "$status" ;;
    enable) rm -f "$state/off.${2#system/}" ;;
    disable) : > "$state/off.${2#system/}" ;;
    limit) echo "$2 2048 unlimited" ;;
    print) [ -e "$state/${2#system/}" ] || exit 113; cat "$state/${2#system/}" ;;
    bootstrap)
        label=$(sed -n 's|.*<key>Label</key><string>\(.*\)</string>.*|\1|p' "$3")
        if [ -f "$state/interrupt" ] && [ "$label" = org.hgl-ai.v3.tester-a ]; then exit 1; fi
        program=$(sed -n 's|.*<array><string>\([^<]*\)</string>.*|\1|p' "$3")
        user=$(sed -n 's|.*<key>UserName</key><string>\([^<]*\)</string>.*|\1|p' "$3")
        pid="pid = 42"
        if [ "$label" = example.builder ]; then pid=; fi
        printf 'system/%s = {\npath = %s\nprogram = %s\nusername = %s\n%s\n}\n' \
            "$label" "$3" "$program" "$user" "$pid" > "$state/$label" ;;
    kickstart)
        [ "$2" = system/example.builder ] || exit 1
        sed '/^}/i\
pid = 52
' "$state/example.builder" > "$state/restart"
        mv "$state/restart" "$state/example.builder" ;;
    bootout)
        if [ -e "$state/refuse" ]; then exit 1; fi
        rm "$state/${2#system/}" ;;
    *) exit 1 ;;
    esac ;;
sudo)
    case "$4" in '#460'|'#461') ;; *) exit 1 ;; esac
    case "$*" in
        *'/bin/cat services/bin/'*|*'/bin/cat '*/services/bin/*) printf program ;;
        *'/bin/cat '*/services/builder.toml|*'/bin/cat '*/services/tester.toml)
            : <&7
            for last; do :; done
            cat "$last" ;;
        *'/bin/cat '*/services/deploy.toml) cat "$root/staged.toml" ;;
        *'/bin/cat '*) for last; do :; done; cat "$last" ;;
        *'install stage'*)
            cat >/dev/null
            if [ "$4" = '#460' ]; then
                services=$root/Library/fixture-v3/build/services
                mkdir -p "$services"
                cut=
                if [ -f "$state/fail-stage" ]; then cut=$(cat "$state/fail-stage"); fi
                [ "$cut" != services ] || exit 1
                for worker in builder tester; do
                    file=$services/$worker.toml
                    [ -f "$file" ] || cp "$root/$worker.toml" "$file"
                    [ "$cut" != "$worker" ] || exit 1
                done
            elif [ -f "$state/fail-deploy" ]; then exit 1
            fi ;;
        *'exec tar'*) cat >/dev/null ;;
        *'install mac-build-check'*)
            if [ -f "$state/age" ]; then echo stale > "$root/retired.json"; fi
            if [ -f "$state/restage" ]; then
                echo 'changed after preflight' > "$root/Library/fixture-v3/build/services/tester.toml"
            fi ;;
        *'command -v'*) ;;
        *) exit 1 ;;
    esac ;;
*) exit 1 ;;
esac
"#;

#[test]
fn fresh_pairs_refuse_conflicts_before_writes_resume_and_withdraw() {
    for mask in ["0002", "0022"] {
        check_fresh_pairs(mask);
    }
}

fn check_fresh_pairs(mask: &str) {
    let dir = OwnedDir::new("fresh-mac").unwrap();
    let root = dir.path().canonicalize().unwrap();
    for d in ["bin", "state", "dev/SDKs/MacOSX.sdk", "dev/usr/bin"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let created = Command::new("/bin/sh")
        .current_dir(&root)
        .args([
            "-ec",
            "umask \"$1\"; mkdir -p Library/LaunchDaemons sudoers.d",
            "sh",
            mask,
        ])
        .status()
        .unwrap();
    assert!(created.success(), "fixture directories under umask {mask}");
    for d in ["Library", "Library/LaunchDaemons", "sudoers.d"] {
        fs::set_permissions(root.join(d), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let executable = |path: &str, data: &str| {
        write(&root.join(path), data);
        fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o700)).unwrap();
    };
    executable("bin/mock", FRESH_DOUBLE);
    executable("dev/usr/bin/clang", "");
    for tool in [
        "uname",
        "dscl",
        "id",
        "stat",
        "ls",
        "df",
        "sysctl",
        "xcode-select",
        "shasum",
        "chown",
        "sync",
        "sleep",
        "lockf",
        "uuidgen",
        "plutil",
        "visudo",
        "launchctl",
        "sudo",
    ] {
        symlink("mock", root.join("bin").join(tool)).unwrap();
    }
    let helper = r#"#!/bin/sh
case $1 in
    status) awk '{print "installed " $2; print "previous " $4}' "${0%/*}/private/live/journal" ;;
    verify) echo 'ready to roll' ;;
    *) exit 1 ;;
esac
"#;
    let installer = r#"#!/bin/sh
case "$*" in
"install mac-budget build.toml 80 0 8") ;;
"install mac-retired demo 52") grep -qx idle ;;
*) exit 1 ;;
esac
"#;
    executable("install", installer);
    write(&root.join("helper"), helper);
    for name in ["reboot", "deploy.tar", "build.tar"] {
        write(&root.join(name), "fixture");
    }
    let sha = |s: &str| format!("{:x}", Sha256::digest(s));
    let mut plan = String::from(
        "parent='/Library/fixture-v3'\nbuild_uid=460\ndeploy_uid=461\nbridge=false\nheadroom_gib=80\nv2_gib=0\nv3_jobs=8\nv2_label='example.builder'\nmin_free_kib=100\nmin_files=1024\nmin_processes=128\nexit_seconds=3600\nverify_seconds=4\n[release]\n",
    );
    let plist = "<key>Label</key><string>example.builder</string>\n<key>UserName</key><string>_old</string>\n<array><string>/opt/fixture</string></array>\n";
    let retirement = format!(
        "[retire]\nlane='demo'\nuid=503\nuser='_old'\nplist_sha256='{}'\n",
        sha(plist)
    );
    let header = "host='demo'\nmachine='fixture'\nendpoint='nats://hub.invalid:1234'\n";
    let mut build = format!(
        "{header}user='_v3build'\n[tree]\nclone_url='https://forge.invalid/{{repo}}'\n[contracts]\npath='/fixture/contracts'\nsha256='{}'\n",
        sha("contracts")
    );
    let mut deploy = format!("{header}user='_v3deploy'\n");
    let program = |name: &str| {
        format!(
            "[program.\"{name}\"]\nmanifest='/fixture/m'\npath='/fixture/p'\nsha256='{}'\n",
            sha("program")
        )
    };
    for tool in ["cap", "tree", "checks"] {
        build.push_str(&program(tool));
    }
    for name in ["builder", "tester"] {
        build.push_str(&program(&format!("{name}.demo")));
        if name == "builder" {
            build.push_str("settings.toolchain='native'\n");
        } else {
            build.push_str("includes=['hgl-ai#3193']\n");
        }
        build.push_str("settings.resources={concurrency=1,step_pool_gib=24,step_jobs=4");
        if name == "builder" {
            build.push_str(",step_max_parallel=1");
        }
        build.push_str("}\n");
    }
    deploy.push_str(&program("deploy-agent.demo"));
    let key = nkeys::KeyPair::new_user().public_key();
    deploy.push_str(&format!(
        "settings.repo='demo'\nsettings.keys.install=['{key}']\n"
    ));
    deploy.push_str("[program.\"deploy-agent.demo\".settings.agent]\nplatform='macos-arm64'\nlock='/Library/fixture-v3/deploy/work/agent.lock'\nreboot='/Library/fixture-v3/units/deploy/hgl-ai-reboot'\n");
    let release = "0000000000000000000000000000000000000000.20260101-000000-abcdef";
    let unit = |name: &str| {
        let d = format!("/Library/fixture-v3/units/{name}");
        format!(
            "[program.\"deploy-agent.demo\".settings.agent.units.{name}]\nartifact='bin/{name}'\nhelper='{d}/hgl-ai-deploy'\nbinary='{d}/bin/{name}'\nstage='{d}/stage'\nservice={}\n",
            name != "deploy"
        )
    };
    for name in ["builder", "tester", "deploy"] {
        deploy.push_str(&unit(name));
        plan.push_str(&format!("{name}='{release}'\n"));
    }
    plan.push_str("[sha256]\n");
    for (name, data) in [
        ("install", installer),
        ("helper", helper),
        ("reboot", "fixture"),
        ("build.tar", "fixture"),
        ("deploy.tar", "fixture"),
    ] {
        plan.push_str(&format!("'{name}'='{}'\n", sha(data)));
    }
    plan.push_str(&retirement);
    write(&root.join("build.toml"), &build);
    let render = |profile: &str, seat: &str| {
        write(&root.join("deploy.toml"), seat);
        write(&root.join("profile"), profile);
        Command::new(binary())
            .current_dir(&root)
            .args(["install", "mac-host"])
            .stdin(fs::File::open(root.join("profile")).unwrap())
            .output()
            .unwrap()
    };
    let full = format!("{deploy}{}{}", unit("bridge"), program("bridge.demo"));
    assert!(!render(&plan, &full).status.success());
    assert!(
        !render(&plan.replace("460", "461"), &deploy)
            .status
            .success()
    );
    assert!(
        !render(&plan.replace("fixture-v3", "fixture-v3;bad"), &deploy)
            .status
            .success()
    );
    let seat_plan = plan
        .replace(&retirement, "")
        .replace("v2_gib=0", "v2_gib=1\nv2_config='/fixture/old'")
        .replace("bridge=false", "bridge=true")
        .replace("[release]", &format!("[release]\nbridge='{release}'"));
    let commands = format!("{full}{}{}", program("builder"), program("tester"));
    let seat = render(&seat_plan, &commands);
    let wrong_home = format!("{full}{}includes=['hgl-ai#3193']\n", program("tester.demo"));
    assert!(!render(&seat_plan, &wrong_home).status.success());
    assert!(
        !render(&seat_plan, &format!("{commands}includes=['hgl-ai#3193']\n"))
            .status
            .success()
    );
    for bad in [
        format!(
            "{deploy}\n[manifests.bad]\n'deploy/unit.toml'={{path='/fixture/deploy',sha256='{}'}}\n",
            sha("deploy")
        ),
        format!("{deploy}\n[limits]\nprogram_mib=0\n"),
        format!("{deploy}\n[load]\nvolumes=[{{name='invalid volume',path='/v'}}]\n"),
        format!("{deploy}\n[bridge.tuning]\nquiet_beats=0\n"),
    ] {
        assert!(!render(&plan, &bad).status.success());
    }
    assert!(
        !render(
            &plan.replace("verify_seconds=4", "verify_seconds=0"),
            &deploy
        )
        .status
        .success()
    );
    ok(&seat);
    assert!(
        String::from_utf8(seat.stdout)
            .unwrap()
            .contains("bridge/service-user) printf %s '_v3deploy 461")
    );
    write(
        &root.join("build.toml"),
        &build.replace("nats://", "wrong://"),
    );
    assert!(
        !render(&plan, &deploy.replace("nats://", "wrong://"))
            .status
            .success()
    );
    let smaller = build
        .replace("step_jobs=4", "step_jobs=2")
        .replace("step_pool_gib=24", "step_pool_gib=16");
    write(&root.join("build.toml"), &smaller);
    let smaller_plan = render(
        &plan
            .replace("v3_jobs=8", "v3_jobs=4")
            .replace("headroom_gib=80", "headroom_gib=64"),
        &deploy,
    );
    ok(&smaller_plan);
    let smaller_text = String::from_utf8(smaller_plan.stdout).unwrap();
    assert_eq!(smaller_text.matches("16 GiB, 2 default jobs").count(), 2);
    assert!(smaller_text.contains("Headroom 64 GiB"));
    for bad in [
        format!("{build}\n[build_home]\nread_seconds=0\n"),
        build.replace(
            "step_max_parallel=1",
            "step_max_parallel=1,jobs_by_step={'bad name'=2}",
        ),
        build.replace("step_jobs=4}", "step_jobs=4,jobs_by_step={'bad name'=2}}"),
        build.replace("includes=['hgl-ai#3193']", ""),
        build.replace("step_jobs=4", "step_jobs=8"),
        build.replace("settings.toolchain='native'", ""),
        build.replace("{repo}", "fixed"),
        format!("{build}{}", program("bridge.demo")),
    ] {
        write(&root.join("build.toml"), &bad);
        assert!(!render(&plan, &deploy).status.success());
    }
    write(&root.join("build.toml"), &build);
    let out = render(&plan, &deploy);
    ok(&out);
    let script = String::from_utf8(out.stdout).unwrap();
    assert!(!script.contains("bridge/service-user") && !script.contains("hub.invalid"));
    assert!(script.contains("<string>test</string><string>serve</string>"));
    assert!(script.contains("<string>builder</string><string>serve</string>"));
    assert!(script.contains("<key>HGL_AI_CAP</key>"));
    assert!(script.contains("$((4 + 3))"));
    // The real stage compares both digests in src_client_mac. The shell
    // rehearsal substitutes small, known files for both publications.
    let workers = ["builder", "tester"].map(|worker| {
        let contents = format!("[{worker}.resources]\nstep_pool_gib = 24\n");
        write(&root.join(format!("{worker}.toml")), &contents);
        (worker, sha(&contents))
    });
    // Supply the same agent configuration that staging would publish.
    let stage: toml::Table = toml::from_str(&deploy).unwrap();
    let mut agent = stage["program"]["deploy-agent.demo"]["settings"]
        .as_table()
        .unwrap()
        .clone();
    for (key, value) in [
        ("host", "demo"),
        ("contracts", "/Library/fixture-v3/deploy/contracts"),
        ("hub", "nats://hub.invalid:1234"),
        (
            "credential",
            "/Library/fixture-v3/deploy/credentials/deploy-agent.demo.cred",
        ),
        ("manifests", "/Library/fixture-v3/deploy/manifests"),
    ] {
        agent.insert(key.into(), value.into());
    }
    let staged = toml::Table::from_iter([("deploy".into(), agent.into())]);
    write(
        &root.join("staged.toml"),
        &toml::to_string(&staged).unwrap(),
    );
    executable("mac.sh", &script);
    let dry = Command::new("/bin/sh")
        .env_clear()
        .current_dir(&root)
        .args(["./mac.sh", "--dry-run"])
        .output()
        .unwrap();
    ok(&dry);
    let preview = String::from_utf8(dry.stdout).unwrap();
    assert!(preview.find("stage deploy.toml").unwrap() < preview.find("disable system/").unwrap());
    for part in [
        "cap-shares",
        "disable system/example.builder",
        "24 GiB",
        "4 default jobs",
        "builder-b",
        "tester-b",
        "--back",
        "DONE: plan only",
    ] {
        assert!(
            preview.to_lowercase().contains(&part.to_lowercase()),
            "{preview}"
        );
    }
    let base = root.to_str().unwrap();
    let played = |script: &str| {
        let mut played = script.to_owned();
        for (worker, fixture) in &workers {
            let label = format!("{worker}) hash=");
            let (_, rest) = script.split_once(&label).unwrap();
            let digest = rest.split_whitespace().next().unwrap();
            assert_eq!(digest.len(), 64);
            played = played.replace(digest, fixture);
        }
        played
            .replace("/Library", &format!("{base}/Library"))
            .replace(
                "while [ -n \"$above\" ]",
                &format!("while [ \"$above\" != {base} ]"),
            )
            .replace("PATH=/usr/bin", &format!("PATH={base}/bin:/usr/bin"))
            .replace("/private/etc/sudoers.d", &format!("{base}/sudoers.d"))
            .replace(
                "while [ -n \"$path\" ]",
                &format!("while [ \"$path\" != {base} ]"),
            )
    };
    executable("mac.sh", &played(&script));
    let run = |mode: &str, expected: &str| {
        let out = Command::new("/bin/sh")
            .env_clear()
            .current_dir(&root)
            .args(["./mac.sh", mode])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            out.status.success(),
            expected.starts_with("DONE"),
            "umask {mask}: {text} {:?}",
            out.stderr
        );
        assert!(text.contains(expected), "umask {mask}: {text}");
    };
    let old = root.join("state/example.builder");
    let parent = root.join("Library/fixture-v3");
    let definition = root.join("Library/LaunchDaemons/example.builder.plist");
    write(&definition, plist);
    let job = format!(
        "system/example.builder = {{\npath = {}\nprogram = /opt/fixture\nusername = _old\npid = 52\n}}\n",
        definition.display()
    );
    write(&old, "pid = 52");
    run("--apply", "STOPPED at v2");
    let idle_job = job.replace("pid = 52\n", "");
    write(&old, &idle_job);
    run("--apply", "STOPPED at v2 placement");
    write(&old, &job);
    write(&root.join("retired.json"), "busy");
    run("--apply", "STOPPED at v2 retirement");
    assert_eq!(fs::read_to_string(&old).unwrap(), job);
    assert!(!root.join("state/off.example.builder").exists());
    write(&root.join("retired.json"), "idle");
    write(&root.join("build.tar"), "bad");
    run("--apply", "STOPPED at reviewed kit");
    write(&root.join("build.tar"), "fixture");
    run("--check", "DONE: read-only");
    assert!(!parent.exists() && !root.join("state/_v3build").exists());
    let interrupt = root.join("state/interrupt");
    write(&interrupt, "");
    let untouched = || {
        assert_eq!(fs::read_to_string(&old).unwrap(), job);
        assert!(!root.join("state/off.example.builder").exists());
        assert!(!parent.join("v2.saved").exists() && !parent.join("units").exists());
    };
    let partial = root.join("state/partial");
    write(&partial, "");
    run("--apply", "STOPPED at build role");
    untouched();
    assert!(!root.join("state/_v3build").exists());
    let tag = root.join("state/_v3build.uuid");
    let ours = fs::read_to_string(&tag).unwrap();
    write(&tag, "foreign");
    run("--apply", "STOPPED at role identities");
    run("--back", "DONE: initial boot jobs");
    assert!(old.exists());
    write(&tag, &ours);
    fs::remove_file(partial).unwrap();
    let stage_error = root.join("state/fail-stage");
    write(&stage_error, "tester");
    run("--apply", "STOPPED at build role");
    untouched();
    assert!(root.join("state/_v3build").exists());
    write(&parent.join("build/kept"), "work");
    run("--retire-plan", "STOPPED at retire failed plan");
    run("--back", "DONE: initial boot jobs");
    assert!(old.exists());
    // Both files have been published but the marker was never written.
    // A later settings-only replacement must leave the restored v2 job alone.
    let services = parent.join("build/services");
    assert!(!parent.join("build.staged").exists());
    let published = services.join("builder.toml");
    let pin = fs::read_to_string(&published).unwrap();
    let running = fs::read_to_string(&old).unwrap();
    assert!(running.contains("pid = 52"));
    write(
        &published,
        &pin.replace("step_pool_gib = 24", "step_pool_gib = 64"),
    );
    run("--apply", "STOPPED at installed worker settings");
    assert_eq!(fs::read_to_string(&old).unwrap(), running);
    assert!(!root.join("state/off.example.builder").exists());
    assert!(
        fs::read_to_string(&published)
            .unwrap()
            .contains("step_pool_gib = 64")
    );
    let other = root.join("state/org.hgl-ai.v3.builder-b");
    write(&other, "another job");
    run("--retire-plan", "STOPPED at launchd");
    assert_eq!(fs::read_to_string(&other).unwrap(), "another job");
    fs::remove_file(other).unwrap();
    run("--retire-plan", "DONE: failed plan");
    let archive = fs::read_dir(&parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".retired.")
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(archive.join("build/kept")).unwrap(),
        "work"
    );
    assert!(archive.join("cap-shares").is_dir());
    assert!(!parent.join("cap-shares").exists());
    let corrected = render(&plan.replace(&sha("fixture"), &sha("corrected")), &deploy);
    ok(&corrected);
    let corrected = played(&String::from_utf8(corrected.stdout).unwrap());
    for name in ["reboot", "build.tar", "deploy.tar"] {
        write(&root.join(name), "corrected");
    }
    executable("mac.sh", &corrected);
    // Replay each publication boundary. Stop the next attempt one write later.
    let tester = services.join("tester.toml");
    let host = parent.join("build/host.toml");
    write(&stage_error, "services");
    run("--apply", "STOPPED at build role");
    assert!(services.is_dir() && !published.exists() && !tester.exists());
    run("--check", "DONE: read-only");
    assert!(!published.exists() && !tester.exists());
    let saved_dir = parent.join("build/saved");
    fs::rename(&services, &saved_dir).unwrap();
    symlink(&saved_dir, &services).unwrap();
    run("--check", "STOPPED at installed worker settings");
    fs::remove_file(&services).unwrap();
    fs::rename(saved_dir, &services).unwrap();
    write(&stage_error, "builder");
    run("--apply", "STOPPED at build role");
    assert_eq!(fs::read_to_string(&published).unwrap(), pin);
    assert!(!tester.exists() && !host.exists() && !parent.join("build.staged").exists());
    untouched();
    write(&published, "changed");
    for mode in ["--check", "--apply"] {
        run(mode, "STOPPED at installed worker settings");
        assert_eq!(fs::read_to_string(&published).unwrap(), "changed");
        assert!(!tester.exists());
        untouched();
    }
    fs::remove_file(&published).unwrap();
    symlink(root.join("builder.toml"), &published).unwrap();
    run("--check", "STOPPED at installed worker settings");
    fs::remove_file(&published).unwrap();
    write(&published, &pin);
    write(&host, "saved");
    run("--check", "STOPPED at installed worker settings");
    fs::remove_file(host).unwrap();
    run("--check", "DONE: read-only");
    assert!(!tester.exists());
    fs::remove_file(stage_error).unwrap();
    let deploy_error = root.join("state/fail-deploy");
    write(&deploy_error, "");
    run("--apply", "STOPPED at deploy role");
    untouched();
    assert!(parent.join("build.staged").exists() && !parent.join("deploy.staged").exists());
    assert_eq!(fs::read_to_string(&published).unwrap(), pin);
    fs::remove_file(deploy_error).unwrap();
    let restage = root.join("state/restage");
    let reviewed = fs::read_to_string(root.join("tester.toml")).unwrap();
    assert_eq!(fs::read_to_string(&tester).unwrap(), reviewed);
    write(&restage, "");
    run("--apply", "STOPPED at install and verify");
    untouched();
    assert!(!root.join("state/org.hgl-ai.v3.builder-a").exists());
    fs::remove_file(restage).unwrap();
    write(&tester, &reviewed);
    let age = root.join("state/age");
    write(&age, "");
    run("--apply", "STOPPED at install and verify");
    untouched();
    fs::remove_file(age).unwrap();
    write(&root.join("retired.json"), "idle");
    write(&root.join("state/refuse"), "refuse");
    run("--apply", "STOPPED at install and verify");
    assert!(old.exists() && root.join("state/off.example.builder").exists());
    assert!(parent.join("build.staged").exists() && parent.join("deploy.staged").exists());
    assert!(!parent.join("units").exists());
    fs::remove_file(root.join("state/refuse")).unwrap();
    write(&old, &idle_job);
    run("--back", "DONE: initial boot jobs");
    assert!(fs::read_to_string(&old).unwrap().contains("pid = 52"));
    write(&root.join("state/refuse"), "refuse");
    run("--apply", "STOPPED at install and verify");
    fs::remove_file(root.join("state/refuse")).unwrap();
    write(&old, &idle_job);
    run("--apply", "STOPPED at install and verify");
    assert!(!old.exists() && root.join("state/off.example.builder").exists());
    assert!(root.join("state/org.hgl-ai.v3.builder-a").exists());
    fs::remove_file(interrupt).unwrap();
    run("--apply", "DONE: initial pairs");
    run("--apply", "DONE: initial pairs");
    let shares = parent.join("cap-shares");
    assert!(shares.is_dir());
    assert_eq!(shares.metadata().unwrap().mode() & 0o7777, 0o1770);
    fs::set_permissions(&shares, fs::Permissions::from_mode(0o770)).unwrap();
    run("--check", "STOPPED at release ownership");
    fs::set_permissions(&shares, fs::Permissions::from_mode(0o1770)).unwrap();
    write(&root.join("state/shares-gid"), "99");
    run("--check", "STOPPED at release ownership");
    fs::remove_file(root.join("state/shares-gid")).unwrap();
    let grant = root.join("sudoers.d/hgl-v3-mac-units");
    let grants = fs::read_to_string(&grant).unwrap();
    assert!(!grants.contains("#460") && !grants.contains("/bridge/"));
    for name in ["builder", "tester"] {
        let unit = parent.join("units").join(name);
        assert_eq!(
            fs::read_to_string(unit.join("service-user")).unwrap(),
            "_v3build 460\n"
        );
        assert_eq!(
            fs::read_to_string(unit.join("private/slot")).unwrap(),
            "a\n"
        );
        assert!(
            fs::read_to_string(unit.join("profile"))
                .unwrap()
                .contains("hands_over yes")
        );
    }
    let loaded = root.join("state/org.hgl-ai.v3.builder-a");
    let saved = fs::read_to_string(&loaded).unwrap();
    write(&loaded, &saved.replace("_v3build", "other"));
    run("--back", "STOPPED at withdraw");
    assert!(grant.exists() && root.join("state/org.hgl-ai.v3.deploy-agent").exists());
    write(&loaded, &saved);
    let journal = parent.join("units/tester/private/live/journal");
    let initial = fs::read_to_string(&journal).unwrap();
    write(&journal, "install other over initial\n");
    run("--back", "STOPPED at withdraw");
    assert!(grant.exists() && root.join("state/org.hgl-ai.v3.deploy-agent").exists());
    write(&journal, &initial);
    run("--back", "DONE: initial boot jobs");
    assert!(!grant.exists());
    assert_eq!(
        fs::read_dir(root.join("Library/LaunchDaemons"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(fs::read_to_string(definition).unwrap(), plist);
    assert!(old.exists() && !root.join("state/off.example.builder").exists());
    assert!(parent.join("units/tester/private/live/journal").exists());
    for worker in ["builder", "tester"] {
        let config = services.join(format!("{worker}.toml"));
        let pinned = fs::read_to_string(&config).unwrap();
        assert!(pinned.contains("step_pool_gib = 24"));
        write(
            &config,
            &pinned.replace("step_pool_gib = 24", "step_pool_gib = 64"),
        );
        run("--apply", "STOPPED at installed worker settings");
        assert!(old.exists() && !root.join("state/off.example.builder").exists());
        assert!(!grant.exists());
        write(&config, &pinned);
    }
}

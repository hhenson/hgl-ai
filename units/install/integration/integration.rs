#![cfg(feature = "integration")]
#[cfg(not(target_os = "macos"))]
#[path = "../src/applications.rs"]
mod applications;
#[path = "live/backup.rs"]
mod backup;
#[path = "live/forge.rs"]
mod forge;
#[cfg(target_os = "linux")]
#[path = "live/kept.rs"]
mod kept;
#[path = "live/mac_bootstrap.rs"]
mod mac_bootstrap;
#[path = "live/mac_host.rs"]
mod mac_host;
#[cfg(target_os = "linux")]
#[path = "live/pairs.rs"]
mod pairs;
#[path = "../src/test_dirs.rs"]
mod test_dirs;
use hgl_ai_kit::{hub::cred::Credential, testing::hub_process::OwnedDir};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use test_dirs::{linux_host_dirs, private_dir};

fn binary() -> PathBuf {
    std::env::var_os("HGL_INSTALL_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_hgl-ai-install").into())
}
fn fixture_binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_hgl-ai-install-fixture"))
}
fn run(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = fixture_command(home)
        .args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}
fn fixture_command(home: &Path) -> Command {
    let mut command = Command::new(fixture_binary());
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin");
    command
}
fn identity(program: &str, arg: &str) -> String {
    let o = Command::new(program).arg(arg).output().unwrap();
    assert!(o.status.success());
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}
fn write(path: &Path, data: &str) {
    fs::write(path, data).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_helper_of_a_further_user_says_in_one_line_why_it_refuses() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let dir = OwnedDir::new("helper").unwrap();
    let helper = dir.path().join("hgl-v3-seat");
    // By a child: a sibling test's fork could hold a copy that this process writes open.
    let copied = Command::new("/bin/cp").arg(binary()).arg(&helper).output();
    ok(&copied.unwrap());
    let said = |last: &[u8]| {
        let out = Command::new(&helper)
            .env_clear()
            .args(["other", "places"])
            .arg(OsStr::from_bytes(last))
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
        String::from_utf8(out.stderr).unwrap()
    };
    // Whatever the home of this login is like, a call with no such runtime is refused.
    let line = said(b"s3cret");
    assert!(line.starts_with("hgl-v3-seat: refused "), "{line}");
    assert!(line.ends_with('\n') && line.lines().count() == 1, "{line}");
    assert!(!line.contains('/') && !line.contains("s3cret"), "{line}");
    let expected = if unsafe { libc::geteuid() } == 0 {
        "hgl-v3-seat: refused call root: the call: root may not make it\n"
    } else {
        "hgl-v3-seat: refused call encoding: the call: it has a word that is not UTF-8\n"
    };
    assert_eq!(said(b"s3cret\xff"), expected);
}

/// The faults are there before doctor starts.
#[test]
#[cfg(target_os = "macos")]
fn doctor_starts_with_a_refused_queue_and_names_it() {
    let row = |home: &Path, name: &str| -> String {
        let out = run(home, &["doctor", "--json"], "");
        assert_eq!(out.status.code(), Some(1));
        for text in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(text).contains("s3cret"));
        }
        let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
        let row = rows.as_array().unwrap().iter().find(|r| r["name"] == name);
        let detail = row.unwrap_or_else(|| panic!("no {name}: {rows}"))["detail"].as_str();
        detail.unwrap().to_owned()
    };
    let chmod = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let wrong = "state unsure: queue-bridge is refused: unsafe queue: its mode is 0750, not 0700";

    let f = Fixture::new();
    let queue = f.home.join("queue-bridge");
    chmod(&queue, 0o750);
    assert_eq!(row(&f.home, "bridge queue"), wrong);
    chmod(&queue, 0o700);
    let stage = f.stage("bridge", "#!/bin/sh\nexit 0\n");
    ok(&run(&f.home, &["install", "stage"], &stage));
    chmod(&queue, 0o750);
    assert_eq!(row(&f.home, "bridge service"), wrong);
    // A present but invalid queue-scheduler still shows on a staged seat with no scheduler.
    let scheduler = f.home.join("queue-scheduler");
    private_dir(&scheduler).unwrap();
    chmod(&scheduler, 0o750);
    assert_eq!(
        row(&f.home, "scheduler queue"),
        "state unsure: queue-scheduler is refused: unsafe queue: its mode is 0750, not 0700"
    );
    fs::remove_dir(&scheduler).unwrap();
    // A command that changes the home is refused as before.
    let out = run(&f.home, &["install", "stage"], &stage);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && said.contains("unsafe queue"),
        "{said}"
    );

    let dir = OwnedDir::new("build-home").unwrap();
    let home = dir.path().canonicalize().unwrap();
    chmod(&home, 0o700);
    for name in [
        "bin",
        "work",
        "logs",
        "cache",
        "credentials",
        "cargo",
        "toolchain",
        "queue-builder",
        "queue-tester",
    ] {
        private_dir(&home.join(name)).unwrap();
    }
    write(&home.join("queue-tester/s3cret"), "");
    assert_eq!(
        row(&home, "tester queue"),
        "state unsure: queue-tester is refused: it has an entry that is no request"
    );
}

#[test]
fn git_of_the_v3_user_reads_the_workers_login() {
    let dir = OwnedDir::new("git-login").unwrap();
    let home = dir.path().canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let file = home.join(".config/hgl-v3/worker.git");
    let ask = |user: &str, token: Option<&str>, more: &[&str]| -> Vec<String> {
        let input = serde_json::json!({
            "api": "http://forge.invalid/x/api/v1", "user": user, "token": token,
        });
        let mut args = vec!["--json", "install", "git-login", file.to_str().unwrap()];
        args.extend(more);
        let out = run(&home, &args, &input.to_string());
        ok(&out);
        let said = String::from_utf8(out.stdout).unwrap();
        assert!(!said.contains("tok"), "{said}");
        let said: Value = serde_json::from_str(&said).unwrap();
        serde_json::from_value(said["messages"].clone()).unwrap()
    };
    assert!(ask("v3-worker", None, &[]).is_empty());
    ask("hgl-bot", Some("tok1"), &["--keep"]);
    assert_eq!(ask("v3-worker", None, &[]), ["hgl-bot"]);
    ask("v3-worker", Some("tok2"), &["--keep"]);
    assert_eq!(ask("v3-worker", None, &[]), ["v3-worker"]);
    assert!(ask("v3-worker", None, &["--keep"]).is_empty());
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    // What Git itself sends to the forge, and to no other.
    let sends = |url: &str| {
        let mut git = Command::new("git");
        git.args(["config", "--get-urlmatch", "http.extraHeader", url]);
        git.env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin");
        let out = git.current_dir(&home).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(
        sends("http://forge.invalid/x/o/one.git"),
        "Authorization: Basic djMtd29ya2VyOnRvazI="
    );
    assert_eq!(sends("http://other.invalid/x/o/one.git"), "");
}

#[test]
fn root_steps_are_printed_not_run() {
    let dir = OwnedDir::new("owner").unwrap();
    let script = run(dir.path(), &["install", "root", "worker", "more"], "");
    ok(&script);
    let text = String::from_utf8(script.stdout).unwrap();
    assert!(
        text.contains("always_set_home") && text.contains("NOSETENV:") && !text.contains("$HOME")
    );
    assert!(text.contains("mktemp -d \"$rules/") && text.contains("publish \"$policy/rule\""));
    assert!(text.contains("worker ALL=(more)") && !text.contains("ALL=(root)"));
    let path = dir.path().join("plan");
    write(&path, &text);
    assert!(
        Command::new("sh")
            .arg("-n")
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
    for bad in ["owner;exit", "root", "-u", "worker"] {
        assert!(
            !run(dir.path(), &["install", "root", "worker", bad], "")
                .status
                .success()
        );
    }
}

// The name of a unit's program and key on host `one`.
fn role(unit: &str) -> String {
    let layout = hgl_ai_kit::testing::layout::Layout::read(Path::new("../../contracts")).unwrap();
    let per_host = |u: &hgl_ai_kit::testing::layout::UnitRights| u.unit == unit && u.per_host;
    match layout.units.iter().any(per_host) {
        true => format!("{unit}.one"),
        false => unit.to_owned(),
    }
}

struct Fixture {
    _dir: OwnedDir,
    home: PathBuf,
    base: PathBuf,
    file: PathBuf,
    user: String,
}
impl Fixture {
    fn new() -> Self {
        let dir = OwnedDir::new("install").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let home = dir.path().canonicalize().unwrap();
        let mac = cfg!(target_os = "macos");
        let base = if mac {
            for name in ["bin", "logins", "bridge", "nats"] {
                private_dir(&home.join(name)).unwrap();
            }
            home.clone()
        } else {
            linux_host_dirs(&home).unwrap()
        };
        let file = if mac {
            home.join("host.toml")
        } else {
            base.join("bridge/host.toml")
        };
        for name in [
            "queue-bridge",
            "build",
            "test",
            "contracts",
            "credentials",
            "nats/credentials",
        ] {
            private_dir(&base.join(name)).unwrap();
        }
        let creds = base.join(if mac {
            "credentials"
        } else {
            "nats/credentials"
        });
        let key = Credential::generate("bridge.one").unwrap();
        write(&creds.join("bridge.one.cred"), &key.render());
        if !mac {
            let units = home.join(".config/systemd/user");
            for name in [".config", ".config/systemd", ".config/systemd/user"] {
                private_dir(&home.join(name)).unwrap();
            }
            write(
                &units.join("hgl-v3-bridge.service"),
                include_str!("../tests/bridge.service"),
            );
            write(
                &file,
                &format!(
                    "[bridge]\nhost = \"one\"\nroles = \"{base}/bin/roles\"\ndata_dir = \"{base}/bridge\"\ncontracts = \"{base}/contracts\"\n",
                    base = base.display()
                ),
            );
            let admin = Credential::generate("admin").unwrap();
            write(&base.join("nats/admin.cred"), &admin.render());
            let mut layout =
                hgl_ai_kit::testing::layout::Layout::read(Path::new("../../contracts")).unwrap();
            let mut users = vec![];
            let (builder, tester) = (role("builder"), role("tester"));
            for role in [
                "operator",
                "rules",
                "state",
                "usage",
                "forge",
                "coordinator",
                "lander",
                &builder,
                &tester,
                "bridge.one",
                "deploy",
                "deploy-agent",
                "notifier",
                "console",
                "scheduler",
                "watcher",
                "owner",
                "receiver",
            ] {
                let id = if role == "deploy-agent" {
                    "deploy"
                } else {
                    role
                };
                let key = Credential::generate(id).unwrap();
                write(&creds.join(format!("{role}.cred")), &key.render());
                users.push((id.to_owned(), key.public_key()));
            }
            let render = |layout: &hgl_ai_kit::testing::layout::Layout| {
                let accounts = layout.render_accounts(&[admin.public_key()], &users);
                accounts.unwrap()
            };
            let full = render(&layout);
            // This fixture keeps the console key under the hub's login.
            for request in &mut layout.requests {
                request.senders.retain(|s| s != "console");
            }
            let less = render(&layout);
            let own = |text: &str| {
                let line = text.lines().find(|l| l.ends_with("  # console"));
                line.unwrap().to_owned()
            };
            let accounts = full.replace(&own(&full), &own(&less));
            assert_ne!(accounts, full);
            let body = format!("host: 127.0.0.1\nport: 0\nhttp: \"127.0.0.1:8323\"\n{accounts}");
            write(
                &base.join("nats/generation"),
                &format!("hgl-v3-{:x}", Sha256::digest(&body)),
            );
            write(
                &base.join("nats/nats.conf"),
                &format!("server_name: hgl-v3-{:x}\n{body}", Sha256::digest(&body)),
            );
        }
        Fixture {
            _dir: dir,
            home,
            base,
            file,
            user: identity("id", "-un"),
        }
    }

    fn stage(&self, unit: &str, script: &str) -> String {
        let role = role(unit);
        let src = self.home.join("entry");
        let manifest = self.home.join("manifest");
        write(&src, script);
        write(
            &manifest,
            &format!(
                "name='{unit}'\njob='played'\nplatforms=['linux-x86_64','linux-arm64','macos-arm64']\n"
            ),
        );
        format!(
            "host='one'\nuser='{}'\nmachine='{}'\nendpoint='nats://127.0.0.1:0'\n[program.'{role}']\nmanifest='{}'\npath='{}'\nsha256='{:x}'\n",
            self.user,
            identity("uname", "-n"),
            manifest.display(),
            src.display(),
            Sha256::digest(script)
        )
    }

    /// Stage these tables of settings, with no program.
    fn stage_tables(&self, tables: &str) -> Output {
        let text = format!(
            "host='one'\nuser='{}'\nmachine='{}'\nendpoint='nats://127.0.0.1:0'\n{tables}",
            self.user,
            identity("uname", "-n")
        );
        run(&self.home, &["install", "stage"], &text)
    }

    /// The host file as it is.
    fn host_tables(&self) -> toml::Table {
        toml::from_str(&fs::read_to_string(&self.file).unwrap()).unwrap()
    }

    fn adaptor(&self, runtime: &str) {
        let json = if runtime == "agy" {
            include_str!(
                "../../../contracts/seat/cmd.seat.describe.v1.examples/ok/not-available.json"
            )
        } else {
            include_str!("../../../contracts/seat/cmd.seat.describe.v1.examples/ok/available.json")
        };
        let mut desc: Value = serde_json::from_str(json).unwrap();
        desc["result"]["runtime"] = runtime.into();
        let login: Value = serde_json::from_str(include_str!(
            "../../../contracts/seat/cmd.seat.login.v1.examples/ok/pasted.json"
        ))
        .unwrap();
        let failed: Value = serde_json::from_str(include_str!(
            "../../../contracts/common/health.v1.examples/ok/a-failed-check.json"
        ))
        .unwrap();
        let usage = serde_json::json!({"runtime":runtime,"login":"claude-b","account":"7a3c9e1b2d44",
            "host":"one","observed_at":"20261218T160000Z","collected_at":"20261218T160004Z","source_age_s":4,"buckets":[]});
        let script = format!(
            r#"#!/bin/sh
set -eu
case "$1" in
describe) echo '{}' ;;
usage) [ ! -e "$HOME/signed-out" ] && echo '{usage}' ;;
health) echo '{}'; exit 1 ;;
login)
    [ "$2" = --request ] && [ "$4" = --json ]
    account=$(sed -n 's/.*"account":"\(claude-[bc]\)".*/\1/p' "$3")
    [ -n "$account" ] || exit 1
    echo '{}'
    if [ -e "$HOME/cancel" ]; then
        cat "$HOME/cancel"
        # With something said, stay until the input ends.
        [ ! -s "$HOME/cancel" ] || cat >/dev/null
        exit 1
    fi
    if grep -q pasted "$3"; then
        read -r answer
        case "$answer" in
        correct) ;;
        refused) echo '{{"error":"the account is locked","code":"refused"}}'; exit 1 ;;
        refused-with-0) echo '{{"error":"the account is locked"}}'; exit 0 ;;
        echoed-*) echo "{{\"error\":\"no such code: $answer\"}}"; exit 1 ;;
        *) echo secret-on-error >&2; exit 1 ;;
        esac
    fi
    echo '{}' | sed "s/claude-b/$account/" ;;
*) exit 1 ;;
esac
"#,
            desc["result"], failed, login["lines"][0], login["result"]
        );
        ok(&run(
            &self.home,
            &["install", "stage"],
            &self.stage(&format!("seat-{runtime}"), &script),
        ));
    }
    /// The file of a login.
    fn registered(&self, account: &str) -> PathBuf {
        self.base.join(format!("bridge/logins/{account}.toml"))
    }
    fn login(&self, runtime: &str, account: &str, input: &str) -> Output {
        run(
            &self.home,
            &[
                "install",
                "login",
                account,
                "--runtime",
                runtime,
                "--user",
                &self.user,
            ],
            input,
        )
    }
}

#[test]
fn stage_from_the_running_installers_package() {
    let f = Fixture::new();
    let root = f.home.join("package");
    let installer = root.join("units/install/bin/hgl-ai-install");
    let bridge = root.join("units/bridge/bin/hgl-ai-bridge");
    for path in [&installer, &bridge] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::copy(fixture_binary(), &installer).unwrap();
    write(
        &root.join("units/bridge/unit.toml"),
        &Archive::unit("bridge"),
    );
    write(&bridge, "#!/bin/sh\nexit 0\n");
    let programs = |args: &[&str]| {
        Command::new(&installer)
            .args(["install", "programs"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = programs(&["bridge.one"]);
    ok(&out);
    let tables = String::from_utf8(out.stdout).unwrap();
    let json = programs(&["--json", "bridge.one"]);
    ok(&json);
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(result["messages"][0], tables.trim_end());
    let bad = programs(&["--json", "bridge.one", "unknown"]);
    assert_eq!(bad.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(result["ok"], false);
    assert!(result["error"].as_str().unwrap().contains("unknown"));

    let profile = format!(
        "host='one'\nuser='{}'\nmachine='{}'\nendpoint='nats://127.0.0.1:0'\n{tables}",
        f.user,
        identity("uname", "-n")
    );
    ok(&run(&f.home, &["install", "stage"], &profile));
    assert!(f.base.join("bin/bridge.one").is_file());
}

#[test]
fn pinned_no_arg_entrypoints_are_idempotent_and_do_not_enable_any_job() {
    let f = Fixture::new();
    let script = "#!/bin/sh\n[ \"$#\" = 0 ]\n";
    let stage = f.stage("bridge", script);
    let args = ["install", "stage"];
    if cfg!(target_os = "linux") {
        let kept = f.home.join("by-root");
        fs::create_dir(&kept).unwrap();
        let record = kept.join("console-key.toml");
        write(&record, "");
        fs::set_permissions(&record, fs::Permissions::from_mode(0o666)).unwrap();
        let out = run(&f.home, &args, &stage);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("must be a plain file that only root can change"),
            "{stderr}"
        );
        fs::remove_file(&record).unwrap();
    }
    assert!(
        !run(&f.home, &args, &stage.replace("bridge.one", "bridge.other"))
            .status
            .success()
    );
    assert!(
        !run(&f.home, &args, &stage.replace("sha256='", "sha256='0"))
            .status
            .success()
    );
    let lock = fs::File::open(if cfg!(target_os = "macos") {
        f.base.clone()
    } else {
        f.base.join("nats")
    })
    .unwrap();
    lock.try_lock().unwrap();
    // A sibling test's fork copies this descriptor until its exec, and a
    // copy keeps the lock after a drop. Hold one, and unlock explicitly.
    let inherited = lock.try_clone().unwrap();
    let refused = run(&f.home, &args, &stage);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("installation in progress"));
    lock.unlock().unwrap();
    ok(&run(&f.home, &args, &stage));
    drop(inherited);
    let ino = f.file.metadata().unwrap().ino();
    ok(&run(&f.home, &args, &stage));
    assert_eq!(ino, f.file.metadata().unwrap().ino());
    for name in ["bridge", "bridge.one"] {
        let exe = f.base.join("bin").join(name);
        assert_eq!(exe.metadata().unwrap().mode() & 0o777, 0o700);
        ok(&Command::new(&exe).output().unwrap());
        assert!(!Command::new(&exe).arg("extra").status().unwrap().success());
        assert!(fs::read_to_string(exe).unwrap().contains("export PATH="));
    }
    assert!(!f.base.join("queue-bridge/ready").exists());
    assert!(!fs::read_to_string(&f.file).unwrap().contains("seed ="));
    let bin = f.base.join("bin/bridge");
    fs::remove_file(&bin).unwrap();
    symlink(f.base.join("bin/bridge.one"), bin).unwrap();
    assert!(!run(&f.home, &args, &stage).status.success());
}

struct Archive<'a>(&'a Fixture);
impl Archive<'_> {
    fn unit(name: &str) -> String {
        format!(
            "name='{name}'\njob='played'\nplatforms=['linux-x86_64','linux-arm64','macos-arm64']\n"
        )
    }
    // One reviewed file of a version, as profile text.
    fn entry(&self, name: &str, text: &str) -> String {
        let sha = format!("{:x}", Sha256::digest(text));
        let path = self.0.home.join(format!("reviewed-{sha}"));
        write(&path, text);
        format!("\"{name}\"={{path='{}',sha256='{sha}'}}\n", path.display())
    }
    fn profile(&self, version: &str, entries: &str) -> String {
        format!(
            "host='one'\nuser='{}'\nmachine='{}'\nendpoint='nats://127.0.0.1:0'\n[manifests.\"{version}\"]\n{entries}",
            self.0.user,
            identity("uname", "-n")
        )
    }
    fn stage(&self, profile: &str) -> Result<(), String> {
        let out = run(&self.0.home, &["install", "stage"], profile);
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8(out.stderr).unwrap())
        }
    }
}

#[test]
fn archived_manifests_are_reviewed_versioned_and_never_replaced() {
    let f = Fixture::new();
    let a = Archive(&f);
    let root = f.base.join("manifests");
    let version = "a".repeat(40);
    let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
    let release = a.entry("release/unit.toml", &Archive::unit("release"));
    for (version, entries, error) in [
        ("main", tree.clone(), "invalid manifest version"),
        ("../up", tree.clone(), "invalid manifest version"),
        (&version[1..], tree.clone(), "invalid manifest version"),
        (&version, String::new(), "invalid manifest version"),
        (
            &version,
            tree.replace("tree/unit", "cap/unit"),
            "does not match its unit",
        ),
        (
            &version,
            tree.replace("tree/unit", "../tree/unit"),
            "does not match its unit",
        ),
        (
            &version,
            tree.replace("sha256='", "sha256='0"),
            "digest mismatch",
        ),
        (
            &version,
            a.entry("tree/unit.toml", "name='tree'\n"),
            "invalid unit contract",
        ),
        (&version, release.clone(), "manifest and list together"),
        (
            &version,
            release.clone() + &a.entry("release/release.toml", "release=1\n"),
            "invalid release list",
        ),
    ] {
        let e = a.stage(&a.profile(version, &entries)).unwrap_err();
        assert!(e.contains(error), "{error}: {e}");
        assert!(!root.exists());
    }

    let list: toml::Table = serde_json::from_str(include_str!(
        "../../../contracts/release/file.release.release.v1.examples/ok/with-the-lists.json"
    ))
    .unwrap();
    let list = toml::to_string(&list).unwrap();
    let all = tree.clone() + &release + &a.entry("release/release.toml", &list);
    let profile = a.profile(&version, &all);
    a.stage(&profile).unwrap();
    let file = root.join(&version).join("tree/unit.toml");
    let before = file.metadata().unwrap();
    assert_eq!(before.mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&file).unwrap(), Archive::unit("tree"));
    assert_eq!(
        fs::read_to_string(root.join(&version).join("release/release.toml")).unwrap(),
        list
    );
    a.stage(&profile).unwrap();
    assert_eq!(before.ino(), file.metadata().unwrap().ino());

    // Another version is added beside it. A staged version never changes.
    let next = a.entry(
        "tree/unit.toml",
        &(Archive::unit("tree") + "commands=['tree']\n"),
    );
    a.stage(&a.profile(&"b".repeat(40), &next)).unwrap();
    let e = a.stage(&a.profile(&version, &next)).unwrap_err();
    assert!(e.contains("staged artifact changed"), "{e}");
    assert_eq!(fs::read_to_string(&file).unwrap(), Archive::unit("tree"));

    // No deploy role is staged, yet deploy would read this file.
    let doctor = || {
        let out = run(&f.home, &["doctor", "--json"], "");
        let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let row = checks.iter().find(|c| c["name"] == "deploy manifests");
        row.map(|c| c["level"].as_str().unwrap().to_owned())
    };
    assert_eq!(doctor().as_deref(), Some("ok"));
    let stray = root.join("c".repeat(40)).join("tree");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&stray)
        .unwrap();
    write(&stray.join("unit.toml"), &Archive::unit("tree"));
    assert_eq!(doctor().as_deref(), Some("fail"));
    fs::remove_file(stray.join("unit.toml")).unwrap();

    write(&file, "changed");
    assert!(a.stage(&profile).unwrap_err().contains("artifact drift"));
}

#[test]
fn the_adaptor_limit_is_staged_alone_and_a_bad_one_keeps_the_last() {
    let f = Fixture::new();
    f.adaptor("codex");
    let row = |name: &str| {
        let out = run(&f.home, &["doctor", "--json"], "");
        let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let row = checks.iter().find(|c| c["name"] == name);
        row.unwrap()["detail"].as_str().unwrap().to_owned()
    };
    let shown = || row("adaptor limit");
    let stage = |limits: &str| f.stage_tables(limits);
    assert_eq!(shown(), "300 s (limits.adaptor_seconds)");
    ok(&stage("[limits]\nadaptor_seconds=600\n"));
    assert_eq!(shown(), "600 s (limits.adaptor_seconds)");
    let before = fs::read_to_string(&f.file).unwrap();
    for bad in [
        "0",
        "1",
        "253",
        "-1",
        "1.5",
        "'600'",
        "4294967296",
        "600\nother=1",
    ] {
        let out = stage(&format!("[limits]\nadaptor_seconds={bad}\n"));
        assert!(!out.status.success(), "{bad}");
    }
    assert!(!stage("[limits]\n").status.success());
    assert!(!stage("").status.success());
    // Neither does a login file outside this home. A good one is recorded.
    let worker = |file: &str| {
        let own = format!(
            "[limits]\nadaptor_seconds=600\n[worker]\nuser='v3-worker'\nfile='{file}'\n\
             api='http://f/api/v1'\nmain='main'\nwrites=['o/one']\nreads=['o/two']\n"
        );
        stage(&own).status.success()
    };
    assert!(!worker("/etc/worker.git"));
    assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
    assert!(worker(f.home.join("worker.git").to_str().unwrap()));
    let before = fs::read_to_string(&f.file).unwrap();
    let own: toml::Table = toml::from_str(&before).unwrap();
    assert_eq!(own["install"]["worker"]["reads"][0].as_str(), Some("o/two"));
    // Another stage leaves it.
    f.adaptor("codex");
    assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
    // The others the same way. A refused one leaves the last in force.
    ok(&stage(
        "[limits]\ncommand_seconds=50\nusage_age_seconds=900\nprogram_mib=1\n",
    ));
    for bad in ["command_seconds=9", "usage_age_seconds=0", "program_mib=0"] {
        assert!(
            !stage(&format!("[limits]\n{bad}\n")).status.success(),
            "{bad}"
        );
    }
    assert_eq!(row("command limit"), "50 s (limits.command_seconds)");
    assert_eq!(row("usage age limit"), "900 s (limits.usage_age_seconds)");
    assert_eq!(row("program limit"), "1 MiB (limits.program_mib)");
    // A program over the limit is refused. The stage that raises it takes the program too.
    let large = f.stage(
        "seat-claude",
        &format!("#!/bin/sh\n#{}\n", "x".repeat(1 << 20)),
    );
    let out = run(&f.home, &["install", "stage"], &large);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("1 MiB (limits.program_mib)"), "{said}");
    let raised = large + "[limits]\nprogram_mib=512\ncommand_seconds=60\nusage_age_seconds=300\n";
    ok(&run(&f.home, &["install", "stage"], &raised));

    ok(&stage("[limits]\nadaptor_seconds=300\n"));
    assert!(
        !fs::read_to_string(&f.file)
            .unwrap()
            .contains("adaptor_seconds")
    );
}

// What the bridge reads of the hub's store (hgl-ai#4021).
#[test]
fn a_stage_of_the_limits_alone_changes_the_hubs_store_in_the_host_file() {
    let f = Fixture::new();
    f.adaptor("codex");
    let stage = |limits: &str| f.stage_tables(&format!("[limits]\n{limits}"));
    let store = || {
        let own: toml::Table = toml::from_str(&fs::read_to_string(&f.file).unwrap()).unwrap();
        own.get("hub_store").map(|t| {
            let figure = |key: &str| t[key].as_integer().unwrap();
            let monitor = t["monitor"].as_str().unwrap().to_owned();
            (monitor, figure("warn_percent"), figure("fail_percent"))
        })
    };
    let figures = "store_warn_percent=70\nstore_fail_percent=90\n";
    if cfg!(target_os = "macos") {
        assert!(!stage(figures).status.success());
        assert_eq!(store(), None);
        return;
    }
    let stated = |warn, fail| Some(("127.0.0.1:8323".to_owned(), warn, fail));
    assert_eq!(store(), stated(60, 85));
    ok(&stage(figures));
    assert_eq!(store(), stated(70, 90));
    assert!(!stage("store_warn_percent=90\n").status.success());
    assert_eq!(store(), stated(70, 90));
}

// The volumes that the bridge reports (hgl-ai#4151).
#[test]
fn a_stage_writes_the_volumes_and_every_later_one_keeps_them() {
    let f = Fixture::new();
    f.adaptor("codex");
    let stage = |tables: &str| f.stage_tables(tables);
    let load = || f.host_tables().get("load").cloned();
    assert_eq!(load(), None);
    let given = "[load]\nvolumes = [{ name = 'system', path = '/' }, \
                 { name = 'builds', path = '~/builds' }]\n";
    let out = stage(given);
    ok(&out);
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("system (/), builds (~/builds)"), "{said}");
    let wanted: toml::Table = toml::from_str(given).unwrap();
    assert_eq!(load().as_ref(), wanted.get("load"));
    // Another stage says nothing of them, and a bad list changes nothing.
    ok(&stage("[limits]\nadaptor_seconds=600\n"));
    f.adaptor("codex");
    assert_eq!(load().as_ref(), wanted.get("load"));
    let before = fs::read_to_string(&f.file).unwrap();
    for bad in [
        "volumes = [{ name = 'A', path = '/' }]",
        "volumes = [{ name = 'a', path = 'srv' }]",
        "volume = []",
        "",
    ] {
        assert!(
            !stage(&format!("[load]\n{bad}\n")).status.success(),
            "{bad}"
        );
    }
    assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
    ok(&stage("[load]\nvolumes = []\n"));
    let count = || load().unwrap()["volumes"].as_array().unwrap().len();
    assert_eq!(count(), 0);
    // The list is as long as the bridge of this host takes (hgl-ai#7191).
    let tune = |most: usize| format!("[bridge.tuning]\nload_volumes = {most}\n");
    let list = |n: usize| {
        let rows: Vec<_> = (0..n)
            .map(|i| format!("{{ name = 'v{i}', path = '/' }}"))
            .collect();
        format!("[load]\nvolumes = [{}]\n", rows.join(", "))
    };
    ok(&stage(&list(8)));
    assert!(!stage(&list(9)).status.success());
    assert_eq!(count(), 8);
    for most in [9, 64, 3] {
        ok(&stage(&(tune(most) + &list(most))));
        let before = fs::read_to_string(&f.file).unwrap();
        let out = stage(&list(most + 1));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            said.contains(&format!("more than {most} volumes")),
            "{said}"
        );
        assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
        assert_eq!(count(), most);
    }
}

// The bridge's figures (hgl-ai#7210).
#[test]
fn a_stage_sets_the_bridges_figures_and_every_later_one_keeps_them() {
    let f = Fixture::new();
    f.adaptor("codex");
    let stage = |tables: &str| f.stage_tables(tables);
    let bridge = || f.host_tables()["bridge"].as_table().unwrap().clone();
    let first = bridge();
    assert!(!first.contains_key("tuning"));
    let wanted = |tuning: &str| {
        let mut all = first.clone();
        let tuning: toml::Table = toml::from_str(tuning).unwrap();
        all.insert("tuning".into(), tuning.into());
        all
    };
    let out = stage("[bridge.tuning]\nload_volumes = 9\n");
    ok(&out);
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("bridge.tuning: load_volumes 9"), "{said}");
    assert_eq!(bridge(), wanted("load_volumes = 9"));
    // Another stage keeps them, also one of other figures.
    ok(&stage("[limits]\nadaptor_seconds=600\n"));
    f.adaptor("codex");
    ok(&stage("[bridge.tuning]\nquiet_beats = 3\n"));
    let both = wanted("load_volumes = 9\nquiet_beats = 3");
    assert_eq!(bridge(), both);
    let before = fs::read_to_string(&f.file).unwrap();
    for bad in [
        "[bridge.tuning]\nquiet_beats = 0\n",
        "[bridge.tuning]\nload_every_s = 601\n",
        "[bridge.tuning]\nquite_beats = 3\n",
        "[bridge.tuning]\n",
        "[bridge]\nhost = 'two'\n",
        "[bridge]\n",
    ] {
        assert!(!stage(bad).status.success(), "{bad}");
    }
    assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
}

#[test]
fn unreviewed_archive_files_are_refused_and_interrupted_ones_adopted() {
    let f = Fixture::new();
    let a = Archive(&f);
    let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
    let [first, stray, third] = ["a", "b", "c"].map(|c| c.repeat(40));
    let plant = |text: &str| {
        let mut dir = f.base.clone();
        for part in ["manifests", &stray, "tree"] {
            dir.push(part);
            if !dir.exists() {
                fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            }
        }
        write(&dir.join("unit.toml"), text);
        dir
    };
    // Valid but unreviewed. Deploy would accept an order for it.
    let dir = plant(&Archive::unit("tree"));
    let e = a.stage(&a.profile(&first, &tree)).unwrap_err();
    assert!(e.contains("unreviewed") && e.contains(&stray), "{e}");
    assert!(!f.base.join("manifests").join(&first).exists());
    // The same state after an interrupted write. Its own input completes it.
    write(&dir.join(".hgl-v3-partial"), "name=");
    a.stage(&a.profile(&stray, &tree)).unwrap();
    a.stage(&a.profile(&first, &tree)).unwrap();
    // Neither different bytes nor an extra file in a known version pass.
    fs::remove_file(dir.join("unit.toml")).unwrap();
    plant("changed");
    assert!(a.stage(&a.profile(&first, &tree)).is_err());
    plant(&Archive::unit("tree"));
    write(&dir.join("release.toml"), "release=[]");
    let e = a.stage(&a.profile(&third, &tree)).unwrap_err();
    assert!(e.contains("unreviewed"), "{e}");
}

#[test]
fn a_growing_archive_stays_within_a_fixed_descriptor_budget() {
    let f = Fixture::new();
    let a = Archive(&f);
    let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
    let limited = |args: &[&str], input: &str| {
        let mut child = Command::new("/bin/sh")
            .env_clear()
            .env("HOME", &f.home)
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\""])
            .arg(fixture_binary())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    };
    for batch in 0..3 {
        let mut profile = a.profile(&format!("{batch:x}{}", "f".repeat(39)), &tree);
        for n in 0..49 {
            profile += &format!("[manifests.\"{batch:x}{n:039x}\"]\n{tree}");
        }
        ok(&limited(&["install", "stage"], &profile));
    }
    assert_eq!(fs::read_dir(f.base.join("manifests")).unwrap().count(), 150);
    // One version with as many units, staged and then only reconciled.
    let units = (0..64)
        .map(|n| {
            let name = format!("unit{n}");
            a.entry(&format!("{name}/unit.toml"), &Archive::unit(&name))
        })
        .collect::<String>();
    let profile = a.profile(&"e".repeat(40), &units);
    ok(&limited(&["install", "stage"], &profile));
    ok(&limited(&["install", "stage"], &profile));
    let out = limited(&["doctor", "--json"], "");
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert!(checks.iter().any(|c| c["name"] == "disk"));
}

// The names of the hub's own host. A Mac has `deploy-agent.<host>` alone (#2777).
#[cfg(target_os = "linux")]
mod readers {
    use super::*;

    const PLAYED: &str = r#"#!/bin/sh
set -eu
[ "$*" = agent ] || [ "$*" = serve ]
root=$(sed -n 's/^manifests = "\(.*\)"$/\1/p' "$HGL_AI_HOST_FILE")
[ -n "$root" ] || { echo "no manifest location" >&2; exit 1; }
cat "$root/$VERSION/tree/unit.toml"
"#;

    // A complete program table of either role, and its service definition.
    pub fn profile(f: &Fixture, app: &str) -> String {
        write(
            &f.home
                .join(format!(".config/systemd/user/hgl-v3-{app}.service")),
            &include_str!("../tests/bridge.service")
                .replace(
                    "Environment=HGL_AI_HOST_FILE=%h/.local/share/hgl-v3/bridge/host.toml\n",
                    "",
                )
                .replace("bridge", app),
        );
        let base = f
            .stage("deploy", PLAYED)
            .replace("[program.'deploy']", &format!("[program.{app}]"));
        let settings = format!("[program.{app}.settings");
        let common = format!(
            "{settings}]\nrepo='example'\nkeys={{install=['{}'],restart=[]}}\n",
            Credential::generate("deploy").unwrap().public_key()
        );
        if app == "deploy" {
            return format!("{base}{common}signer='/fixture/signer'\n");
        }
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x86_64"
        };
        format!(
            "{base}{common}{settings}.agent]\nplatform='linux-{arch}'\nlock='/fixture/lock'\nreboot='/fixture/reboot'\n{settings}.agent.units.tree]\nhelper='/fixture/helper'\nstage='/fixture/stage'\nbinary='/fixture/tree'\nartifact='compile/hgl-ai-tree'\nservice=false\n"
        )
    }

    fn start(f: &Fixture, app: &str, version: &str) -> Output {
        Command::new(f.base.join("bin").join(app))
            .env_clear()
            .env("VERSION", version)
            .output()
            .unwrap()
    }

    fn doctor(f: &Fixture) -> String {
        let out = run(&f.home, &["doctor", "--json"], "");
        let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let row = checks.iter().find(|c| c["name"] == "deploy manifests");
        row.unwrap()["level"].as_str().unwrap().to_owned()
    }

    // The host as an installer without the archive left it.
    fn rewind(f: &Fixture, app: &str, location: Option<&str>) {
        let path = f.base.join(format!("services/{app}.toml"));
        let mut cfg: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let table = cfg["deploy"].as_table_mut().unwrap();
        table.remove("manifests").unwrap();
        if let Some(location) = location {
            table.insert("manifests".into(), location.into());
        }
        let text = toml::to_string(&cfg).unwrap();
        write(&path, &text);
        let mut host: toml::Table = toml::from_str(&fs::read_to_string(&f.file).unwrap()).unwrap();
        let files = host["install"]["files"].as_table_mut().unwrap();
        files.retain(|key, _| !key.contains("/manifests/"));
        let key = path.strip_prefix(&f.home).unwrap().to_str().unwrap();
        files[key]["sha"] = format!("{:x}", Sha256::digest(text)).into();
        let text = toml::to_string(&host).unwrap();
        write(&f.file, &text);
        write(
            &f.base.join(".host-generation"),
            &format!("{:x}", Sha256::digest(text)),
        );
        fs::remove_dir_all(f.base.join("manifests")).unwrap();
    }

    #[test]
    fn deploy_agent_starts_with_its_archived_manifests() {
        let f = Fixture::new();
        let a = Archive(&f);
        let agent = profile(&f, "deploy-agent");
        let version = "a".repeat(40);
        let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
        let archive = format!("[manifests.{version}]\n{tree}");
        let e = a
            .stage(&(agent.replace("platform='linux-", "platform='windows-") + &archive))
            .unwrap_err();
        assert!(e.contains("agent platform"), "{e}");
        assert!(!f.base.join("bin/deploy-agent").exists());
        // Deploy takes the files from the build records, so none has to be staged.
        a.stage(&agent).unwrap();
        assert_eq!(doctor(&f), "ok");
        fs::remove_dir(f.base.join("manifests")).unwrap();
        assert_eq!(doctor(&f), "fail");
        a.stage(&agent).unwrap();
        assert_eq!(doctor(&f), "ok");
        assert!(!start(&f, "deploy-agent", &version).status.success());
        a.stage(&(agent.clone() + &archive)).unwrap();
        let out = start(&f, "deploy-agent", &version);
        ok(&out);
        assert_eq!(out.stdout, Archive::unit("tree").as_bytes());
        // A version nobody staged stays unavailable until it is added.
        let next = "b".repeat(40);
        assert!(!start(&f, "deploy-agent", &next).status.success());
        a.stage(&a.profile(&next, &tree)).unwrap();
        ok(&start(&f, "deploy-agent", &next));
        // The agent's own retry needs no archive in the profile.
        a.stage(&agent).unwrap();
        let config = f.base.join("services/deploy-agent.toml");
        let deploy: toml::Table = hgl_ai_kit::settings::load_from(&config, "deploy").unwrap();
        assert!(
            deploy["credential"]
                .as_str()
                .unwrap()
                .ends_with("/deploy-agent.cred")
        );
        assert!(!deploy.contains_key("signer"));

        assert_eq!(doctor(&f), "ok");
        write(
            &f.base.join("manifests").join(&next).join("tree/other.toml"),
            "stray",
        );
        assert_eq!(doctor(&f), "fail");
    }

    // A printed table goes into stage as it is, also once more after the move of deploy.
    #[test]
    fn the_table_of_deploy_setup_passes_stage() {
        let f = Fixture::new();
        for app in ["deploy", "deploy-agent"] {
            profile(&f, app);
        }
        let top = f.home.join("by-root");
        for sub in [
            "",
            "units",
            "units/deploy",
            "units/deploy/bin",
            "release",
            "release/units",
            "release/units/deploy",
        ] {
            let dir = top.join(sub);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let put = |path: PathBuf, text: &str, mode: u32| {
            write(&path, text);
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let unit = top.join("units/deploy");
        let at = unit.display();
        let text = format!(
            "deploy_user {}\nbinary {at}/bin/deploy\nstage {at}/stage\n",
            f.user
        );
        put(unit.join("profile"), &text, 0o644);
        put(unit.join("bin/deploy"), PLAYED, 0o755);
        let release = top.join("release");
        put(
            release.join("units/deploy/unit.toml"),
            &(Archive::unit("deploy") + "commands=['deploy']\n"),
            0o644,
        );
        let units = top.join("units");
        let print = |more: &[&str]| {
            let mut args = vec![
                "install",
                "deploy-setup",
                "--units",
                units.to_str().unwrap(),
            ];
            args.extend(more);
            let out = run(&f.home, &args, "");
            ok(&out);
            String::from_utf8(out.stdout).unwrap()
        };
        let first = ["--repo", "example", "--root", release.to_str().unwrap()];
        let table = print(&first);
        let key = f.base.join("deploy/signer.cred");
        let made = fs::read(&key).unwrap();
        assert_eq!(key.metadata().unwrap().mode() & 0o7777, 0o600);
        assert_eq!(print(&first), table);
        ok(&run(&f.home, &["install", "stage"], &table));
        assert_eq!(doctor(&f), "ok");

        // As `install pair deploy` leaves it.
        let wants = f.home.join(".config/systemd/user/default.target.wants");
        private_dir(&wants).unwrap();
        for app in ["deploy", "deploy-agent"] {
            symlink("x", wants.join(format!("hgl-v3-{app}-a.service"))).unwrap();
        }
        // What it needs besides is staged now.
        let table = print(&["--units", "deploy"]);
        assert!(table.contains("agent.units.deploy]"), "{table}");
        ok(&run(&f.home, &["install", "stage"], &table));
        assert_eq!(print(&[]), table);
        assert_eq!(fs::read(&key).unwrap(), made);
        let config = f.base.join("services/deploy-agent.toml");
        let deploy: toml::Table = hgl_ai_kit::settings::load_from(&config, "deploy").unwrap();
        assert!(deploy["agent"]["units"].get("deploy").is_some());
        // The operator's file has what the client needs, with the operator's own key.
        let operator = f.base.join("operator.toml");
        let deploy: toml::Table = hgl_ai_kit::settings::load_from(&operator, "deploy").unwrap();
        assert_eq!(deploy["repo"].as_str(), Some("example"));
        let key = deploy["credential"].as_str().unwrap();
        assert!(key.ends_with("/operator.cred"), "{key}");
        assert!(!deploy.contains_key("signer"));
    }

    #[test]
    fn an_observed_unit_needs_its_program_and_a_deploy_that_knows_it() {
        let f = Fixture::new();
        let a = Archive(&f);
        let agent = profile(&f, "deploy-agent");
        let watched = f.home.join("roles");
        let observed = format!(
            "[program.deploy-agent.settings.agent.observed.roles]\nbinary='{}'\n",
            watched.display()
        );
        let e = a.stage(&(agent.clone() + &observed)).unwrap_err();
        assert!(e.contains("agent.observed.roles: no program that"), "{e}");
        let program = |path: &Path| {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        program(&f.home.join("entry"));
        write(&watched, "#!/bin/sh\n");
        program(&watched);
        // One from before hgl-ai#7281 says nothing of the unit.
        let e = a.stage(&(agent.clone() + &observed)).unwrap_err();
        assert!(e.contains("does not know agent.observed"), "{e}");
        assert!(!f.base.join("bin/deploy-agent").exists());

        // This one names what it was given, as deploy's health does.
        let knows = PLAYED.replace("set -eu\n", "case \"$*\" in *health) cat; exit 1 ;; esac\n");
        let (old, new) = [PLAYED, &knows]
            .map(|text| format!("{:x}", Sha256::digest(text)))
            .into();
        write(&f.home.join("entry"), &knows);
        program(&f.home.join("entry"));
        let known = agent.replace(&old, &new) + &observed;
        a.stage(&known).unwrap();
        a.stage(&known).unwrap();
    }

    #[test]
    fn the_program_of_a_unit_that_deploy_rolls_is_not_exchanged_by_hand() {
        let f = Fixture::new();
        let a = Archive(&f);
        let tree = |text: &str| {
            let table = f.stage("tree", text) + "replace=true\n";
            let manifest = f.home.join("manifest");
            let text = fs::read_to_string(&manifest).unwrap() + "commands=['tree']\n";
            write(&manifest, &text);
            a.stage(&table)
        };
        tree("#!/bin/sh\nexit 1\n").unwrap();
        // The agent has no unit yet.
        tree("#!/bin/sh\nexit 2\n").unwrap();
        a.stage(&profile(&f, "deploy-agent")).unwrap();
        let e = tree("#!/bin/sh\nexit 3\n").unwrap_err();
        assert!(e.contains("deploy override roll tree@"), "{e}");
        assert!(e.contains("take tree out of the units"), "{e}");
        // The same program is no exchange.
        tree("#!/bin/sh\nexit 2\n").unwrap();
    }

    #[test]
    fn incomplete_deploy_profiles_are_refused_before_they_are_pinned() {
        for app in ["deploy", "deploy-agent"] {
            let f = Fixture::new();
            let a = Archive(&f);
            let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
            let complete = format!("{}[manifests.{}]\n{tree}", profile(&f, app), "a".repeat(40));
            let key = complete
                .split("install=['")
                .nth(1)
                .unwrap()
                .split('\'')
                .next()
                .unwrap()
                .to_owned();
            let typo = format!(
                "{}{}",
                &key[..55],
                if key.ends_with('A') { 'B' } else { 'A' }
            );
            for (setting, change, reason) in [
                ("repo=", None, "deploy setting repo"),
                ("keys=", None, "deploy setting keys.install"),
                (
                    "keys=",
                    Some((key.as_str(), typo.as_str())),
                    "public user keys",
                ),
                (
                    "keys=",
                    Some(("restart=", "restarts=")),
                    "install and restart only",
                ),
            ] {
                let cut = complete
                    .lines()
                    .filter_map(|line| match change {
                        _ if !line.starts_with(setting) => Some(line.to_owned()),
                        Some((from, to)) => Some(line.replace(from, to)),
                        None => None,
                    })
                    .map(|line| format!("{line}\n"))
                    .collect::<String>();
                assert_ne!(cut, complete);
                let e = a.stage(&cut).unwrap_err();
                assert!(e.contains(reason), "{e}");
                assert!(!f.base.join(format!("services/{app}.toml")).exists());
            }
            a.stage(&complete).unwrap();
        }
    }

    // Moving a reader to an archive with no versions would take away the
    // manifests it finds today.
    #[test]
    fn a_program_retry_before_the_first_archive_keeps_the_reader() {
        for (app, location) in [
            ("deploy", None),
            ("deploy", Some("/elsewhere")),
            ("deploy-agent", None),
        ] {
            let f = Fixture::new();
            let a = Archive(&f);
            let version = "a".repeat(40);
            let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
            let program = profile(&f, app);
            let both = format!("{program}[manifests.{version}]\n{tree}");
            a.stage(&both).unwrap();
            rewind(&f, app, location);
            let config = f.base.join(format!("services/{app}.toml"));
            let before = fs::read_to_string(&config).unwrap();
            // The operator's file follows what the reader has now, so its pin alone may move.
            let pins = || {
                let mut host = f.host_tables();
                let files = host["install"]["files"].as_table_mut().unwrap();
                let operator = files.keys().find(|key| key.ends_with("/operator.toml"));
                let operator = operator.unwrap().clone();
                files.remove(&operator);
                host
            };
            let host = pins();
            let result = a.stage(&program);
            match (app, location) {
                (_, None) => result.unwrap(),
                _ => {
                    let e = result.unwrap_err();
                    assert!(e.contains("supply the reviewed manifests"), "{e}");
                }
            }
            assert_eq!(fs::read_to_string(&config).unwrap(), before);
            assert_eq!(pins(), host);
            if location.is_none() {
                let operator = f.base.join("operator.toml");
                let deploy: toml::Table =
                    hgl_ai_kit::settings::load_from(&operator, "deploy").unwrap();
                assert!(!deploy.contains_key("manifests"));
                let taken = deploy["taken"].as_str().unwrap();
                assert!(taken.ends_with("/services/manifests-taken"), "{taken}");
            }
            assert_eq!(doctor(&f), "fail");
            a.stage(&both).unwrap();
            ok(&start(&f, app, &version));
        }
    }

    #[test]
    fn readers_staged_before_the_archive_receive_its_location() {
        for app in ["deploy", "deploy-agent"] {
            let f = Fixture::new();
            let a = Archive(&f);
            let version = "a".repeat(40);
            let tree = a.entry("tree/unit.toml", &Archive::unit("tree"));
            let archive = a.profile(&version, &tree);
            let program = profile(&f, app);
            let both = format!("{program}[manifests.{version}]\n{tree}");
            a.stage(&both).unwrap();

            rewind(&f, app, None);
            assert_eq!(doctor(&f), "fail");
            assert!(!start(&f, app, &version).status.success());
            a.stage(&archive).unwrap();
            ok(&start(&f, app, &version));
            assert_eq!(doctor(&f), "ok");

            rewind(&f, app, None);
            a.stage(&both).unwrap();
            ok(&start(&f, app, &version));

            // Moving a location chosen by hand takes the program's profile.
            rewind(&f, app, Some("/elsewhere"));
            let e = a.stage(&archive).unwrap_err();
            assert!(e.contains("reads manifests elsewhere"), "{e}");
            let changed = both.replace("repo='example'", "repo='other'");
            assert!(a.stage(&changed).unwrap_err().contains("artifact changed"));
            a.stage(&both).unwrap();
            ok(&start(&f, app, &version));
        }
    }
}

#[test]
fn login_is_private_before_registration_and_doctor_keeps_failing_checks() {
    let f = Fixture::new();
    f.adaptor("claude");
    let bridge = || hgl_ai_kit::settings::load_from::<toml::Table>(&f.file, "bridge").unwrap();
    let before = fs::read(&f.file).unwrap();
    let out = f.login("claude", "claude-b", "bad-paste\n");
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret-on-error"));
    // The adaptor's reason is shown, but not with a wrong exit or with the code in it.
    for (code, said) in [
        ("refused", "Error: login refused: the account is locked"),
        ("refused-with-0", "Error: login refused"),
        ("echoed-0f3a77", "Error: login refused"),
    ] {
        let out = f.login("claude", "claude-b", &format!("{code}\n"));
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.lines().last(), Some(said), "{code}");
    }
    assert_eq!(fs::read(&f.file).unwrap(), before);
    assert!(bridge()["logins"].as_table().unwrap().is_empty());
    let own = f.registered("claude-b");
    assert!(!own.exists());
    ok(&f.login("claude", "claude-b", "correct\n"));
    // Held open, so that no later file has its number.
    let first = fs::File::open(&own).unwrap();
    let number = |m: fs::Metadata| m.ino();
    let ino = || number(own.metadata().unwrap());
    ok(&f.login("claude", "claude-b", ""));
    assert_eq!(ino(), number(first.metadata().unwrap()));
    write(&f.home.join("signed-out"), "yes");
    let out = f.login("claude", "claude-b", "correct\n");
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("--reauth"));
    ok(&run(
        &f.home,
        &[
            "install",
            "login",
            "claude-b",
            "--runtime",
            "claude",
            "--user",
            &f.user,
            "--reauth",
        ],
        "correct\n",
    ));
    // The bridge knows a new sign-in by the new file.
    assert_ne!(ino(), number(first.metadata().unwrap()));
    assert_eq!(fs::read(&f.file).unwrap(), before);
    assert_eq!(own.metadata().unwrap().mode() & 0o777, 0o600);
    let row: toml::Table = hgl_ai_kit::settings::load_from(&own, "login").unwrap();
    assert_eq!(row.len(), 3);
    assert_eq!(row["runtime"].as_str(), Some("claude"));
    assert_eq!(row["user"].as_str(), Some(f.user.as_str()));
    assert_eq!(row["login_dir"].as_bool(), Some(true));
    let stage = f.stage("bridge", "#!/bin/sh\nexit 0\n");
    ok(&run(&f.home, &["install", "stage"], &stage));
    let saved = fs::read(&f.file).unwrap();
    ok(&run(&f.home, &["install", "stage"], &stage));
    assert_eq!(fs::read(&f.file).unwrap(), saved);
    let table = bridge();
    assert!(table["logins"].as_table().unwrap().is_empty());
    assert_eq!(table["host"].as_str(), Some("one"));
    assert_eq!(table["roles"].as_str(), f.base.join("bin/roles").to_str());
    let hub: hgl_ai_kit::settings::HubSettings = table["hub"].clone().try_into().unwrap();
    assert_eq!(hub.url, "nats://127.0.0.1:0");
    assert!(hub.credential.ends_with("/bridge.one.cred"));
    let seat: toml::Table = hgl_ai_kit::settings::load_from(&f.file, "seat-claude").unwrap();
    assert_eq!(seat["host"].as_str(), Some("one"));
    assert_eq!(seat["logins"].as_str(), f.base.join("logins").to_str());
    let text = fs::read_to_string(&f.file).unwrap();
    assert!(!text.contains("correct"));
    assert!(!text.contains("claude-b"));
    assert_eq!(
        f.base.join("logins/claude-b").metadata().unwrap().mode() & 0o777,
        0o700
    );
    assert!(!f.login("claude", "../other", "").status.success());
    // No connection leaves this fixture, including on a host with NATS installed.
    if cfg!(target_os = "linux") {
        fs::remove_file(f.base.join("nats/admin.cred")).unwrap();
    }
    let out = run(&f.home, &["doctor", "--json"], "");
    assert!(!out.status.success());
    let checks: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        checks
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "seat-claude forge" && c["level"] == "fail")
    );
    // Doctor reads the login from its file, and names a file that it cannot read.
    let named = |checks: &Value, name: &str| {
        let mut rows = checks.as_array().unwrap().iter();
        rows.any(|c| c["name"] == name)
    };
    assert!(named(&checks, "claude-b usage"));
    write(&own, "[login]\nruntime = 1\n");
    let out = run(&f.home, &["doctor", "--json"], "");
    let checks: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(named(&checks, "bridge/logins/claude-b.toml"));
    assert!(!named(&checks, "claude-b usage"));
}

#[test]
fn sign_ins_go_on_beside_each_other_and_a_login_can_be_removed() {
    use std::io::{BufRead, BufReader};
    let f = Fixture::new();
    f.adaptor("claude");
    let words = ["install", "login", "claude-b", "--runtime", "claude"];
    let mut first = fixture_command(&f.home)
        .args(words)
        .args(["--user", &f.user])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(first.stderr.take().unwrap()).lines();
    // From here on it waits for the code.
    assert!(said.any(|line| line.unwrap().starts_with("Open ")));
    let remove = |account: &str| run(&f.home, &["install", "login", account, "--remove"], "");
    for out in [
        f.login("claude", "claude-b", "correct\n"),
        remove("claude-b"),
    ] {
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("of claude-b is in progress"), "{stderr}");
    }
    ok(&f.login("claude", "claude-c", "correct\n"));
    // A stage is not held up either, and what it saves stays.
    let stage = f.stage("bridge", "#!/bin/sh\nexit 0\n");
    ok(&run(&f.home, &["install", "stage"], &stage));
    let saved = fs::read(&f.file).unwrap();
    // One that replaces the adaptor of the pending sign-in waits for it.
    let stage = f.stage("seat-claude", "#!/bin/sh\nexit 1\n") + "replace = true\n";
    let refused = run(&f.home, &["install", "stage"], &stage);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && stderr.contains("with seat-claude is in progress"),
        "{stderr}"
    );
    assert_eq!(fs::read(&f.file).unwrap(), saved);
    assert!(!f.registered("claude-b").exists());
    let mut code = first.stdin.take().unwrap();
    code.write_all(b"correct\n").unwrap();
    drop(code);
    assert!(first.wait().unwrap().success());
    for account in ["claude-b", "claude-c"] {
        assert!(f.registered(account).is_file(), "{account}");
    }

    ok(&remove("claude-b"));
    assert!(!f.registered("claude-b").exists());
    assert!(f.registered("claude-c").is_file());
    assert!(f.base.join("logins/claude-b").is_dir());
    let again = remove("claude-b");
    ok(&again);
    assert!(String::from_utf8_lossy(&again.stdout).contains("not registered"));
    assert_eq!(fs::read(&f.file).unwrap(), saved);
    ok(&run(&f.home, &["install", "stage"], &stage));
}

#[test]
fn a_native_login_is_unique_for_the_user_and_runtime() {
    let f = Fixture::new();
    f.adaptor("agy");
    ok(&f.login("agy", "claude-b", ""));
    assert!(!f.login("agy", "other", "").status.success());
    assert!(!f.base.join("logins/other").exists());
    let own = f.registered("claude-b");
    let row: toml::Table = hgl_ai_kit::settings::load_from(&own, "login").unwrap();
    assert_eq!(row["login_dir"].as_bool(), Some(false));
}

// As seat-kimi: one native login, and a sign-in by a device code (hgl-ai#8025).
#[test]
fn a_seat_with_settings_of_its_own_is_staged_and_signs_in() {
    let f = Fixture::new();
    let describe: Value = serde_json::from_str(include_str!(
        "../../../contracts/seat/cmd.seat.describe.v1.examples/ok/not-available.json"
    ))
    .unwrap();
    let mut describe = describe["result"].clone();
    describe["runtime"] = "kimi".into();
    let device: Value = serde_json::from_str(include_str!(
        "../../../contracts/seat/cmd.seat.login.v1.examples/ok/device.json"
    ))
    .unwrap();
    // It signs in the account of its own table alone, as the real one does.
    let script = format!(
        r#"#!/bin/sh
set -eu
case "$1" in
describe) echo '{describe}' ;;
login)
    account=$(sed -n 's/.*"account":"\([a-z0-9-]*\)".*/\1/p' "$3")
    grep -q '"by":"device"' "$3"
    if ! grep -qx "account = \"$account\"" '{}'; then
        echo '{{"error":"not the account of this user"}}'
        exit 1
    fi
    echo '{}'
    echo secret-on-stderr >&2
    echo '{}' | sed "s/claude-b/$account/" ;;
*) exit 1 ;;
esac
"#,
        f.file.display(),
        device["lines"][0],
        device["result"]
    );
    let table = f.stage("seat-kimi", &script);
    let manifest = f.home.join("manifest");
    let bare = fs::read_to_string(&manifest).unwrap();
    let settings = "[program.seat-kimi.settings]\naccount='kimi-1'\n\
                    [program.seat-kimi.settings.usage]\nmanaged='managed:kimi-code'\n\
                    default_region='mainland'\n\
                    regions=[{name='mainland',base='https://one.example/v1'},\
                    {name='global',base='https://two.example/v1',oauth_host='https://auth.example'}]\n";
    let stage = |settings: &str| {
        run(
            &f.home,
            &["install", "stage"],
            &format!("{table}{settings}"),
        )
    };
    let refused = |out: Output, why: &str| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && stderr.contains(why), "{stderr}");
    };
    // A Mac's home has no host file before its first stage.
    let host_file = || match fs::read(&f.file) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("cannot read the host file: {e}"),
    };
    let before = host_file();
    assert_eq!(before.is_none(), cfg!(target_os = "macos"));
    // A manifest that declares nothing, then one that declares these two.
    refused(stage(settings), "unexpected program settings");
    assert_eq!(host_file(), before);
    write(&manifest, &format!("{bare}settings=['account','usage']\n"));
    refused(
        stage("[program.seat-kimi.settings]\nprogram='/bin/sh'\n"),
        "declares no setting \"program\"",
    );
    assert_eq!(host_file(), before);

    ok(&stage(settings));
    assert_ne!(host_file(), before);
    let own = || f.host_tables()["seat-kimi"].clone();
    let staged = own();
    assert_eq!(staged["account"].as_str(), Some("kimi-1"));
    assert_eq!(staged["host"].as_str(), Some("one"));
    assert_eq!(staged["logins"].as_str(), f.base.join("logins").to_str());
    let usage = &staged["usage"];
    assert_eq!(usage["managed"].as_str(), Some("managed:kimi-code"));
    assert_eq!(
        usage["regions"][1]["oauth_host"].as_str(),
        Some("https://auth.example")
    );
    // A later stage keeps them without the table.
    ok(&stage(""));
    assert_eq!(own(), staged);

    refused(
        f.login("kimi", "kimi-2", ""),
        "login refused: not the account of this user",
    );
    assert!(!f.registered("kimi-2").exists());
    let out = f.login("kimi", "kimi-1", "");
    ok(&out);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("Open https://login.example/device\n"),
        "{said}"
    );
    assert!(said.contains("Enter ABCD-EFGH\n"), "{said}");
    for text in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(text).contains("secret-on-stderr"));
    }
    let row: toml::Table =
        hgl_ai_kit::settings::load_from(&f.registered("kimi-1"), "login").unwrap();
    assert_eq!(row["runtime"].as_str(), Some("kimi"));
    assert_eq!(row["login_dir"].as_bool(), Some(false));
    // The code is in no file that install keeps.
    for file in [&f.file, &f.registered("kimi-1")] {
        assert!(!fs::read_to_string(file).unwrap().contains("ABCD-EFGH"));
    }
}

// Install names this seat nowhere, and the layout has no row for it.
#[test]
fn a_seat_that_install_does_not_know_is_staged_with_its_settings() {
    let f = Fixture::new();
    let table = f.stage("seat-next", "#!/bin/sh\nexit 0\n");
    let manifest = f.home.join("manifest");
    let bare = fs::read_to_string(&manifest).unwrap();
    write(&manifest, &format!("{bare}settings=['region']\n"));
    let stage = |settings: &str| {
        let text = format!("{table}[program.seat-next.settings]\n{settings}\n");
        run(&f.home, &["install", "stage"], &text)
    };
    let out = stage("other='x'");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("declares no setting \"other\""),
        "{stderr}"
    );
    ok(&stage("region='one'"));
    let own = &f.host_tables()["seat-next"];
    assert_eq!(own["region"].as_str(), Some("one"));
    assert_eq!(own["host"].as_str(), Some("one"));
    assert!(f.home.join(".local/bin/v3/bin/seat-next").is_file());
    // Any other unit has to be in the layout.
    let out = run(
        &f.home,
        &["install", "stage"],
        &f.stage("next", "#!/bin/sh\nexit 0\n"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("unknown unit"),
        "{stderr}"
    );
}

#[test]
fn no_sign_in_begins_under_a_login_that_root_has_set_apart() {
    let f = Fixture::new();
    f.adaptor("claude");
    let by_root = f.home.join("by-root");
    fs::DirBuilder::new().mode(0o755).create(&by_root).unwrap();
    let apart = by_root.join("console-login");
    // No service names it yet.
    write(&apart, &format!("{}\n", f.user));
    let out = f.login("claude", "claude-b", "correct\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && stderr.contains("no agent may run under it"));
    assert!(!f.registered("claude-b").exists());
    write(&apart, "page\n");
    ok(&f.login("claude", "claude-b", "correct\n"));
}

// The built adaptor with the stand-in for its vendor's CLI (hgl-ai#3863).
#[test]
#[ignore = "needs the program of seat-agy: sh real.sh"]
fn the_real_agy_adaptor_signs_in_the_selected_account_alone() {
    let bin = PathBuf::from(std::env::var_os("HGL_V3_PROGRAMS").expect("use real.sh"));
    let f = Fixture::new();
    let private = |from: &str, to: &Path| {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(to.parent().unwrap())
            .unwrap();
        fs::copy(bin.join(from), to).unwrap();
        fs::set_permissions(to, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let program = f.home.join("reviewed-agy");
    private("seat-agy", &program);
    private("agy", &f.home.join(".local/bin/agy"));
    private("usage.json", &f.home.join("usage.json"));
    let stage = |settings: &str| {
        let text = format!(
            "host='one'\nuser='{}'\nmachine='{}'\nendpoint='nats://127.0.0.1:0'\n\
             [program.seat-agy]\nmanifest='{}'\npath='{}'\nsha256='{:x}'\n{settings}",
            f.user,
            identity("uname", "-n"),
            fs::canonicalize("../seat-agy/unit.toml").unwrap().display(),
            program.display(),
            Sha256::digest(fs::read(&program).unwrap())
        );
        run(&f.home, &["install", "stage"], &text)
    };
    let login = |account: &str, code: &str| {
        let words = ["install", "login", account, "--runtime", "agy", "--user"];
        let args = [&words[..], &[&f.user, "--pasted"]].concat();
        run(&f.home, &args, code)
    };
    let file = || fs::read_to_string(&f.file).unwrap();
    let table = || toml::from_str::<toml::Table>(&file()).unwrap();
    let refused = |out: Output| {
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("pasted-code"));
    };
    let good = "pasted-code-0f3a\n";

    // With no selection the adaptor refuses, and nothing is registered.
    ok(&stage(""));
    let before = file();
    refused(login("agy-a", good));
    assert_eq!(file(), before);

    let select = "[program.seat-agy.settings]\naccount='agy-a'\n";
    ok(&stage(select));
    let selected = file();
    assert_eq!(table()["seat-agy"]["account"].as_str(), Some("agy-a"));
    let registered = || f.registered("agy-a").is_file();
    assert!(!registered());
    refused(login("agy-b", good));
    refused(login("agy-a", "another-code\n"));
    assert_eq!(file(), selected);
    ok(&login("agy-a", good));
    assert!(registered());

    // Again, with the selection and without it. Another account changes nothing.
    let signed_in = file();
    ok(&stage(select));
    ok(&stage(""));
    refused(stage(&select.replace("agy-a", "agy-b")));
    refused(stage("[program.seat-agy.settings]\nprogram='/bin/sh'\n"));
    assert_eq!(file(), signed_in);

    // Another runtime signs in beside it, by a device code.
    f.adaptor("codex");
    ok(&f.login("codex", "claude-b", ""));
    assert!(registered());
    assert_eq!(table()["seat-agy"]["account"].as_str(), Some("agy-a"));
}

#[test]
fn cli_dispatch_layout_is_private_and_repeatable() {
    let f = Fixture::new();
    let script = "#!/bin/sh\nexit 0\n";
    let stage = f.stage("install", script);
    write(&f.home.join("manifest"), include_str!("../unit.toml"));
    let args = ["install", "stage"];
    ok(&run(&f.home, &args, &stage));
    let unit = f.home.join(".local/bin/v3/units/install");
    let program = unit.join("bin/hgl-ai-install");
    assert_eq!(fs::read_to_string(&program).unwrap(), script);
    let before = program.metadata().unwrap();
    assert_eq!(before.mode() & 0o777, 0o700);
    let manifest = unit.join("unit.toml");
    assert_eq!(manifest.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::read_to_string(manifest).unwrap(),
        include_str!("../unit.toml")
    );
    ok(&run(&f.home, &args, &stage));
    assert_eq!(before.ino(), program.metadata().unwrap().ino());
}

#[test]
fn a_staged_command_is_replaced_only_where_its_table_says_so() {
    let f = Fixture::new();
    let stage = |script: &str, more: &str| {
        let profile = f.stage("cap", script) + more;
        let manifest = f.home.join("manifest");
        let text = fs::read_to_string(&manifest).unwrap();
        write(&manifest, &format!("{text}commands=['cap']\n"));
        run(&f.home, &["install", "stage"], &profile)
    };
    let program = f.home.join(".local/bin/v3/units/cap/bin/hgl-ai-cap");
    let staged = || fs::read_to_string(&program).unwrap();
    let (old, new) = ("#!/bin/sh\necho old\n", "#!/bin/sh\necho new\n");
    ok(&stage(old, ""));
    let out = stage(new, "");
    assert!(!out.status.success());
    let e = String::from_utf8_lossy(&out.stderr);
    assert!(e.contains("say replace = true"), "{e}");
    assert_eq!(staged(), old);
    // The new program is the staged one from then on.
    for more in ["replace=true\n", ""] {
        ok(&stage(new, more));
        assert_eq!(staged(), new);
    }
    let front = f.home.join(".local/bin/v3/bin/cap");
    let out = Command::new(front).output().unwrap();
    ok(&out);
    assert_eq!(out.stdout, b"new\n");
}

#[test]
fn cli_cap_tree_and_checks_receive_the_exact_caller_argv() {
    let f = Fixture::new();
    let command_root = f.home.join(".local/bin/v3");
    for (unit, words) in [
        ("cli", "help"),
        ("tree", "tree list --json"),
        ("cap", "cap 2G -- true"),
        ("checks", "change --json"),
    ] {
        let script = format!("#!/bin/sh\nset -eu\n[ \"$*\" = '{words}' ] || exit 1\necho {unit}\n");
        let mut stage = f.stage(unit, &script);
        if unit != "cli" {
            let manifest = f.home.join("manifest");
            let original = fs::read_to_string(&manifest).unwrap();
            write(&manifest, &format!("{original}commands=['{unit}']\n"));
        } else {
            let skill = f.home.join("guide");
            write(&skill, "guide");
            stage += &format!(
                "[skills.worker]\npath='{}'\nsha256='{:x}'\n",
                skill.display(),
                Sha256::digest("guide")
            );
        }
        ok(&run(&f.home, &["install", "stage"], &stage));
        ok(&run(&f.home, &["install", "stage"], &stage));
        let name = if unit == "cli" { "hgl-ai" } else { unit };
        let direct = command_root.join("bin").join(name);
        let args = words
            .strip_prefix("cap ")
            .or_else(|| words.strip_prefix("tree "))
            .unwrap_or(words);
        let check = |path: &Path, args: &str| {
            let output = Command::new(path)
                .args(args.split_whitespace())
                .output()
                .unwrap();
            ok(&output);
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), unit);
        };
        check(&direct, args);
        if unit == "cli" {
            check(&f.base.join("bin/hgl-ai"), words);
        } else {
            check(
                &command_root.join(format!("units/{unit}/bin/hgl-ai-{unit}")),
                words,
            );
        }
    }
    assert_eq!(
        fs::read_to_string(command_root.join("skills/worker/SKILL.md")).unwrap(),
        "guide"
    );
    assert!(!command_root.join("services").exists());
    assert!(!command_root.join("credentials").exists());
    let old = fs::read_to_string(&f.file).unwrap();
    let stage = f.stage("another", "#!/bin/sh\nexit 0\n");
    write(&f.file, &format!("{old}\n[unexpected]\n"));
    let result = run(&f.home, &["install", "stage"], &stage);
    assert!(String::from_utf8_lossy(&result.stderr).contains("host file drift"));
    write(&f.file, &old);
    write(&command_root.join("skills/worker/SKILL.md"), "changed");
    let result = run(&f.home, &["install", "stage"], &stage);
    assert!(String::from_utf8_lossy(&result.stderr).contains("artifact drift"));
}

#[test]
fn cancellation_during_paste_releases_the_lock_of_the_login() {
    let f = Fixture::new();
    f.adaptor("claude");
    for (reason, said) in [
        ("", "adaptor cancelled login"),
        (
            "{\"error\":\"the sign-in was not done in time\",\"code\":\"timed-out\"}\n",
            "login refused: the sign-in was not done in time",
        ),
        // A part of a line, and no more of it.
        ("{\"error\":\"the sign", "invalid adaptor output"),
    ] {
        write(&f.home.join("cancel"), reason);
        let mut child = fixture_command(&f.home)
            .args([
                "install",
                "login",
                "claude-b",
                "--runtime",
                "claude",
                "--user",
                &f.user,
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _hold = child.stdin.take().unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(said));
    }
    fs::remove_file(f.home.join("cancel")).unwrap();
    ok(&f.login("claude", "claude-b", "correct\n"));
}

#[test]
fn contract_failures_precede_publication_and_interaction() {
    let f = Fixture::new();
    let profile = f.stage("tree", "#!/bin/sh\nexit 0\n");
    let m = f.home.join("manifest");
    write(
        &m,
        &format!(
            "{}commands=['tree']\nprovides=['broken']\n",
            fs::read_to_string(&m).unwrap()
        ),
    );
    let out = run(&f.home, &["install", "stage", "--json"], &profile);
    assert!(!out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"],
        "invalid unit contract"
    );
    assert!(!f.base.join("bin/tree").exists());
    let bad: Value = serde_json::from_str(include_str!(
        "../../../contracts/seat/cmd.seat.describe.v1.examples/bad/task-only-listed.json"
    ))
    .unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = describe ]; then echo '{}'; else touch \"$HOME/started\"; fi\n",
        bad["result"]
    );
    ok(&run(
        &f.home,
        &["install", "stage"],
        &f.stage("seat-claude", &script),
    ));
    assert!(!f.login("claude", "claude-b", "").status.success());
    assert!(!f.home.join("started").exists());
    let out = run(
        &f.home,
        &["install", "stage"],
        &f.stage("coordinator", "#!/bin/sh\nexit 0\n"),
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(if cfg!(target_os = "macos") {
            "host-specific issuance"
        } else {
            "does not support the shared landing policy"
        })
    );
}

// Each refusal comes before anything is published.
#[cfg(target_os = "linux")]
#[test]
fn a_first_start_condition_is_stated_before_the_program_is_staged() {
    let f = Fixture::new();
    let stage = |unit: &str, manifest: &str, includes: &str| {
        let profile = f.stage(unit, "#!/bin/sh\nexit 0\n") + includes;
        let path = f.home.join("manifest");
        let text = fs::read_to_string(&path).unwrap() + manifest;
        write(&path, &text);
        let before = fs::read(&f.file).unwrap();
        let out = run(&f.home, &["install", "stage"], &profile);
        assert_eq!(fs::read(&f.file).unwrap(), before);
        assert!(!f.base.join("bin").join(role(unit)).exists());
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    for includes in ["", "includes=['hgl-ai#3192']\n"] {
        let (code, e) = stage("tester", "", includes);
        assert!(e.contains("includes = [\"hgl-ai#3193\"]"), "{e}");
        assert_eq!(code, Some(1));
    }
    // Stated, the hub's record comes first, and this fixture has no hub. On
    // macOS it gets as far as its next missing input.
    let (code, e) = stage("tester", "", "includes=['hgl-ai#3193']\n");
    assert!(!e.contains("includes"), "{e}");
    let mac = cfg!(target_os = "macos");
    assert_eq!(code, Some(if mac { 1 } else { 10 }), "{e}");

    // The lander provides the settings that the coordinator consumes.
    let id = "file.lander.landing.v1";
    let (_, e) = stage("lander", &format!("provides=['{id}']\n"), "");
    assert!(e.contains("missing reviewed landing policy"), "{e}");
    for manifest in [String::new(), format!("consumes=['{id}']\n")] {
        let (_, e) = stage("lander", &manifest, "");
        assert!(e.contains("does not support"), "{e}");
    }
}

// The first step beside v2: the hub is applied and nothing is staged.
#[cfg(not(target_os = "macos"))]
#[test]
fn doctor_reads_the_bootstrap_stub_before_the_first_stage() {
    let f = Fixture::new();
    let doctor = || run(&f.home, &["doctor", "--json"], "");
    let before = fs::read(&f.file).unwrap();
    let out = doctor();
    // No hub runs here.
    assert_eq!(out.status.code(), Some(10));
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let services: Vec<_> = rows
        .iter()
        .filter(|r| r["name"].as_str().unwrap().ends_with(" service"))
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect();
    let expected: Vec<_> = applications::APPLICATIONS
        .iter()
        .map(|unit| format!("{unit} service"))
        .collect();
    // A user manager that answers adds the stopped sweep after the applications.
    let mut swept = expected.clone();
    swept.push("sweep service".to_owned());
    assert!(services == expected || services == swept, "{services:?}");
    assert_eq!(fs::read(&f.file).unwrap(), before);
    // Only the stub that apply wrote is read.
    write(&f.file, "[bridge]\nhost = 'one'\n");
    assert_eq!(doctor().status.code(), Some(1));
}

#[test]
fn staged_bridge_roles_and_command_front() {
    let f = Fixture::new();
    let stage = |unit: &str, script: &str| {
        let mut profile = f.stage(unit, script);
        let manifest = f.home.join("manifest");
        if matches!(unit, "tree" | "cap") {
            write(
                &manifest,
                &format!(
                    "{}commands=['{unit}']\n",
                    fs::read_to_string(&manifest).unwrap()
                ),
            );
        }
        if unit == "roles" {
            assert!(
                !run(&f.home, &["install", "stage"], &profile)
                    .status
                    .success()
            );
            profile += "[tree]\nclone_url='https://example.invalid/{repo}'\n";
            let skill = f.home.join("guide");
            write(&skill, "v3 skill\n");
            profile += &format!(
                "[skills.worker]\npath='{}'\nsha256='{:x}'\n",
                skill.display(),
                Sha256::digest("v3 skill\n")
            );
        }
        let out = run(&f.home, &["install", "stage", "--json"], &profile);
        ok(&out);
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap()["ok"],
            true
        );
    };
    // Played peers at the installed paths. The install group runs the real binary.
    stage(
        "cli",
        r#"#!/bin/sh
set -eu
case "$1" in
--json) [ "$2" = help ]
    if [ -f "$HOME/empty" ]; then echo '{"groups":[],"conflicts":[]}'
    else echo '{"groups":[{"group":"cap","unit":"cap"},{"group":"tree","unit":"tree"},{"group":"install","unit":"install"},{"group":"doctor","unit":"install"}]}'
    fi ;;
tree) exec "$(dirname "$0")/../units/tree/bin/hgl-ai-tree" "$@" ;;
install|doctor) exec "$(dirname "$0")/../units/install/bin/hgl-ai-install" "$@" ;;
*) exit 1 ;;
esac
"#,
    );
    stage(
        "seat-claude",
        "#!/bin/sh\n[ \"$*\" = 'describe --json' ] || exit 1\necho seat\n",
    );
    stage(
        "tree",
        r#"#!/bin/sh
set -eu
[ "$*" = "tree make --json" ]
grep -q '^\[tree\]' "$HGL_AI_HOST_FILE"
echo tree
"#,
    );
    stage(
        "roles",
        r#"#!/bin/sh
set -eu
[ "$1" = turn ]
hgl-ai tree make --json
if [ -n "${AUDITED_GIT-}" ]; then [ "$(command -v git)" = "$AUDITED_GIT/git" ]; fi
seat-claude describe --json
# The skills beside the command that the turn finds.
cat "$(dirname "$(command -v hgl-ai)")/../skills/worker/SKILL.md"
"#,
    );
    stage(
        "cap",
        r#"#!/bin/sh
[ "$*" = "cap 2G --time 45s -- /bin/sh -c exit 0" ]
"#,
    );
    stage("bridge", "#!/bin/sh\nexec \"$ROLE\" turn\n");
    assert!(!f.base.join("bin/cli").exists());
    let git = f.home.join("git-tools");
    fs::create_dir(&git).unwrap();
    write(&git.join("git"), "#!/bin/sh\nexit 0\n");
    fs::set_permissions(git.join("git"), fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(f.base.join("bin/bridge"))
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", git.display()),
        )
        .env(
            "AUDITED_GIT",
            if cfg!(target_os = "macos") {
                git.to_str().unwrap()
            } else {
                ""
            },
        )
        .env("ROLE", f.base.join("bin/roles"))
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(out.stdout, b"tree\nseat\nv3 skill\n");
    // v2's commands, first on the caller's path, and its skill beside them
    // stay out of a v3 turn. A played command leaves a mark if it runs.
    let v2 = f.home.join("v2");
    let files = ["bin/hgl-ai", "bin/seat-claude", "skills/worker/SKILL.md"].map(|p| v2.join(p));
    let command = "#!/bin/sh\ntouch \"$0.ran\"\necho v2\n";
    for path in &files {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(path, command);
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let out = Command::new(f.base.join("bin/bridge"))
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", v2.join("bin").display()),
        )
        .env("ROLE", f.base.join("bin/roles"))
        .output()
        .unwrap();
    ok(&out);
    assert_eq!(out.stdout, b"tree\nseat\nv3 skill\n");
    assert_eq!(fs::read_dir(v2.join("bin")).unwrap().count(), 2);
    for path in &files {
        assert_eq!(fs::read_to_string(path).unwrap(), command);
    }
    let tree: toml::Table = hgl_ai_kit::settings::load_from(&f.file, "tree").unwrap();
    assert_eq!(tree["host"].as_str(), Some("one"));
    assert_eq!(
        tree["clone_url"].as_str(),
        Some("https://example.invalid/{repo}")
    );
    let work = f.home.join(if cfg!(target_os = "macos") {
        "work"
    } else {
        "work/hgl-v3"
    });
    assert_eq!(tree["work_root"].as_str(), work.to_str());
    assert!(
        !fs::read_to_string(&f.file)
            .unwrap()
            .contains("credentials/builder")
    );

    let p = f.stage("install", "#!/bin/sh\nexec \"$INSTALL_BINARY\" \"$@\"\n");
    write(&f.home.join("manifest"), include_str!("../unit.toml"));
    ok(&run(&f.home, &["install", "stage"], &p));
    let front = |args: &[&str]| {
        Command::new(f.base.join("bin/hgl-ai"))
            .env_clear()
            .env("HOME", &f.home)
            .env("INSTALL_BINARY", fixture_binary().canonicalize().unwrap())
            .env("PATH", "/usr/bin:/bin")
            .args(args)
            .output()
            .unwrap()
    };
    let out = front(&["install", "root", "worker", "more", "--json"]);
    ok(&out);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["messages"][0]
            .as_str()
            .unwrap()
            .contains("worker ALL=(more)")
    );
    // This fixture uses port zero so doctor cannot reach a live service.
    let out = front(&["doctor", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(if cfg!(target_os = "linux") { 10 } else { 1 })
    );
    let checks: Value = serde_json::from_slice(&out.stdout).unwrap();
    for unit in ["cli", "cap"] {
        assert!(
            checks
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == unit && row["level"] == "warn"),
            "{checks}"
        );
    }
    write(&f.home.join("empty"), "omit groups");
    let out = front(&["doctor", "--json"]);
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        checks
            .iter()
            .any(|row| row["name"] == "cli" && row["level"] == "fail")
    );
}

mod revision;

#[cfg(unix)]
#[test]
fn installed_program_reads_a_unit_recipe() {
    let exe = std::path::Path::new("bin/hgl-ai-builder");
    let exe = if exe.is_file() {
        exe
    } else {
        std::path::Path::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("recipe.toml");
    std::fs::write(&file, include_str!("../recipe.toml")).unwrap();
    let out = std::process::Command::new(exe)
        .args(["build", "recipe"])
        .arg(file)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let recipe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(recipe["unit"], "builder");
    assert_eq!(recipe["step"][2]["name"], "compile");
}

#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
#[test]
fn build_one_compiles_offline_and_returns_the_compiler_failure() {
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    for (name, source, code) in [
        ("working tree", "fn main() {}", 0),
        (
            "broken tree",
            r#"compile_error!("broken fixture"); fn main() {}"#,
            101,
        ),
    ] {
        let tree = dir.path().join(name);
        let project = tree.join("tiny crate");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("src/main.rs"), source).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = 'tiny'\nversion = '0.1.0'\nedition = '2021'\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            tree.join("recipe.toml"),
            r#"
repo = "tiny"
env = { RECIPE_VAR = "one & two", STEP_VAR = "old" }
[[step]]
name = "skip"
run = "exit 40"
[[step]]
name = "compile"
arch = ["x86_64"]
cwd = "tiny crate"
env = { STEP_VAR = "$RECIPE_VAR's value" }
run.default = "exit 41"
run.windows = '''
if ($env:RECIPE_VAR -cne 'one & two' -or $env:STEP_VAR -cne "one & two's value") { exit 42 }
cargo build --offline --target x86_64-pc-windows-msvc --target-dir out
Write-Output 'finished'
'''
"#,
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .arg("build-one")
            .arg(&tree)
            .arg("compile")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let exe = project.join("out/x86_64-pc-windows-msvc/debug/tiny.exe");
        if code == 0 {
            assert!(fs::read(exe).unwrap().starts_with(b"MZ"));
        } else {
            assert!(!exe.exists());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("broken fixture"),
                "{out:?}"
            );
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
mod windows {
    mod prepared;

    use hgl_ai_builder::windows::{BuilderRoot, Checkout};
    use std::{
        fs, io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::{Command, Stdio},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{HANDLE, STILL_ACTIVE, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
        },
    };

    // The step exits on request. Its child reports both PIDs and blocks
    // independently, even after the step exits. Only test cleanup releases it.
    const RECIPE: &str = r#"
repo = "tiny"
[[step]]
name = "hold"
run.windows = '''
$ErrorActionPreference = 'Stop'
$finish = [Threading.EventWaitHandle]::OpenExisting($env:EVENTS + '-finish')
$env:STEP_PID = $PID
$start = [Diagnostics.ProcessStartInfo]::new()
$start.FileName = "$PSHOME\powershell.exe"
$start.UseShellExecute = $false
$start.Arguments = "-NoProfile -NonInteractive -EncodedCommand $env:DESCENDANT"
$null = [Diagnostics.Process]::Start($start)
$null = $finish.WaitOne()
exit 37
'''
"#;

    const DESCENDANT: &str = r#"
$ErrorActionPreference = 'Stop'
$rescue = [Threading.EventWaitHandle]::OpenExisting($env:EVENTS + '-rescue')
[IO.File]::WriteAllText($env:PID_FILE, "$env:STEP_PID $PID")
$null = [Threading.EventWaitHandle]::OpenExisting($env:EVENTS + '-ready').Set()
$null = $rescue.WaitOne()
"#;

    struct Event(OwnedHandle);

    impl Event {
        fn new(prefix: &str, suffix: &str) -> Self {
            let name: Vec<u16> = format!("{prefix}-{suffix}\0").encode_utf16().collect();
            // SAFETY: a NUL-terminated name and default security attributes.
            Self(unsafe { owned(CreateEventW(ptr::null(), 1, 0, name.as_ptr())) })
        }

        fn signal(&self) {
            // SAFETY: the event handle stays open through the call.
            unsafe { SetEvent(self.0.as_raw_handle()) };
        }
    }

    impl Drop for Event {
        fn drop(&mut self) {
            // Release the fixture on assertion failure, even without containment.
            self.signal();
        }
    }

    unsafe fn owned(handle: HANDLE) -> OwnedHandle {
        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: callers transfer a new event or process handle on success.
        unsafe { OwnedHandle::from_raw_handle(handle) }
    }

    fn exit_code(process: &OwnedHandle) -> u32 {
        let mut code = 0;
        // SAFETY: the process handle and output buffer live through the call.
        assert_ne!(
            unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) },
            0
        );
        code
    }

    fn live_process(pid: &str) -> OwnedHandle {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: OpenProcess returns a new handle or NULL.
        let process = unsafe { owned(OpenProcess(access, 0, pid.parse().unwrap())) };
        assert_eq!(
            exit_code(&process),
            STILL_ACTIVE as u32,
            "fixture {pid} exited early"
        );
        process
    }

    fn wait_for_first(handles: &[&dyn AsRawHandle], what: &str) {
        let raw: Vec<_> = handles.iter().map(|h| h.as_raw_handle()).collect();
        // SAFETY: the borrowed events and processes stay open throughout the wait.
        // test-sleeps: exception: hang guard for fixture readiness and process exit
        let result = unsafe { WaitForMultipleObjects(raw.len() as u32, raw.as_ptr(), 0, 120_000) };
        assert_eq!(result, WAIT_OBJECT_0, "waiting for {what}");
    }

    fn acquired(waiter: std::thread::JoinHandle<()>) {
        wait_for_first(&[&waiter], "contender to acquire the lock");
        waiter.join().unwrap();
    }

    fn check_cleanup(kill_builder: bool) {
        let tree = tempfile::tempdir().unwrap();
        fs::write(tree.path().join("recipe.toml"), RECIPE).unwrap();
        let pids = tree.path().join("pids");
        let prefix = format!(r"Local\builder-{}-{kill_builder}", std::process::id());
        let ready = Event::new(&prefix, "ready");
        let finish = Event::new(&prefix, "finish");
        let _rescue = Event::new(&prefix, "rescue");
        let mut builder = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .arg("build-one")
            .arg(tree.path())
            .arg("hold")
            .env("EVENTS", &prefix)
            .env("PID_FILE", &pids)
            .env(
                "DESCENDANT",
                hgl_ai_builder::powershell::encode_ps(DESCENDANT),
            )
            .spawn()
            .unwrap();

        wait_for_first(
            &[&ready.0, &builder],
            "descendant to start before builder exit",
        );
        // Keep handles across shutdown so PID reuse cannot satisfy the waits.
        let pids = fs::read_to_string(pids).unwrap();
        let (step, child) = pids.split_once(' ').unwrap();
        let step = live_process(step);
        let child = live_process(child);
        let waiting = Event::new(&prefix, "waiting");
        let path = tree.path().to_owned();
        let contender = std::thread::spawn(move || {
            assert!(Checkout::try_open(&path).unwrap().is_none());
            Event::new(&prefix, "waiting").signal();
            let _checkout = Checkout::open(&path).unwrap();
            // Check at acquisition, before the test waits on either process.
            assert_ne!(
                exit_code(&child),
                STILL_ACTIVE as u32,
                "descendant still running"
            );
            assert_ne!(exit_code(&step), STILL_ACTIVE as u32, "step still running");
        });
        wait_for_first(&[&waiting.0, &contender], "checkout contention");
        if kill_builder {
            builder.kill().unwrap();
        } else {
            finish.signal();
        }
        wait_for_first(&[&builder], "builder exit");
        let status = builder.wait().unwrap();
        if kill_builder {
            assert!(!status.success());
        } else {
            assert_eq!(status.code(), Some(37));
        }
        acquired(contender);
    }

    #[test]
    fn step_exit_preserves_status_and_ends_descendants() {
        check_cleanup(false);
    }

    #[test]
    fn killing_builder_ends_step_and_descendants() {
        check_cleanup(true);
    }

    #[test]
    fn root_and_build_locks_end_with_the_owner() {
        const ID: &str = "20261227-123456-abc123";
        const OWNER: &str = "HGL_TEST_BUILDER_LOCK_OWNER";
        if let Some(prefix) = std::env::var_os(OWNER) {
            let root = BuilderRoot::open(std::path::Path::new(".")).unwrap();
            let _lead = root.try_lead().unwrap().unwrap();
            let _build = root.try_build(ID).unwrap().unwrap();
            Event::new(prefix.to_str().unwrap(), "locked").signal();
            // EOF also frees the fixture if the parent fails an assertion.
            io::stdin().read_line(&mut String::new()).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let prefix = format!(r"Local\root-{}", std::process::id());
        let locked = Event::new(&prefix, "locked");
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows::root_and_build_locks_end_with_the_owner",
            ])
            .current_dir(dir.path())
            .env(OWNER, prefix)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_first(&[&locked.0, &owner], "owner to take both locks");
        let root = BuilderRoot::open(dir.path()).unwrap();
        assert!(root.try_lead().unwrap().is_none());
        assert!(root.try_build(ID).unwrap().is_none());
        owner.kill().unwrap();
        wait_for_first(&[&owner], "owner exit");
        assert!(!owner.wait().unwrap().success());
        acquired(std::thread::spawn(move || {
            let _lead = root.lead().unwrap();
            let _build = root.build(ID).unwrap();
        }));
    }

    #[test]
    fn junctions_cannot_redirect_root_checkout_or_step() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let outside = base.join("outside");
        let tree = base.join("tree");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::create_dir(&tree).unwrap();
        for link in ["alias", r"tree\link", "live"] {
            let out = Command::new("cmd.exe")
                .current_dir(base)
                .args(["/d", "/c", "mklink", "/J", link, "outside"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        assert!(BuilderRoot::open(&base.join("alias/new")).is_err());
        assert!(BuilderRoot::open(base).is_err());
        assert!(Checkout::try_open(&base.join("alias/sub")).is_err());
        assert!(!outside.join("new").exists());
        assert!(!outside.join("sub/.hgl-ai-checkout.lock").exists());

        fs::write(
            tree.join("recipe.toml"),
            r#"
repo = "tiny"
[[step]]
name = "redirect"
cwd = "link/sub"
run.windows = "Set-Content escaped yes"
"#,
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_hgl-ai-builder"))
            .arg("build-one")
            .arg(&tree)
            .arg("redirect")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unsafe Windows path"),
            "{out:?}"
        );
        assert!(!outside.join("sub/escaped").exists());
        acquired(std::thread::spawn(move || {
            let _checkout = Checkout::open(&tree).unwrap();
        }));
    }
}

//! Remote commands that outlive their SSH session, with the real executor, the real
//! remote scripts and helper, and a stand-in for ssh (hgl-ai#3014).
#![cfg(all(feature = "integration", target_os = "linux"))]
use hgl_ai_builder::{
    build::Platform,
    container::nonce_carriers,
    exec::{
        Again, ArtifactTarget, Cancel, Executor, HostError, Lines, Spent, StepRun, StepSpec,
        Workspace,
        ssh::{Conn, Dialect, Ssh, set_helper_source},
    },
    lane::Lane,
    service::Worker,
    waits::Live,
};
use hgl_ai_kit::Clock as _;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs,
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
#[path = "../tests/support/examples.rs"]
#[allow(dead_code)]
mod examples;
#[path = "../tests/support/program.rs"]
mod program;
use program::executable;

const ID: &str = "20261222-120000-4c2a25";
const KEY: &str = "host-a=demo=31";

struct Remote {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    place: PathBuf,
}

impl Remote {
    fn new() -> Self {
        let exe = Path::new("bin/hgl-ai-builder");
        set_helper_source(if exe.is_file() {
            exe.canonicalize().unwrap()
        } else {
            env!("CARGO_BIN_EXE_hgl-ai-builder").into()
        });
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let place = root.join("place");
        for dir in ["src", "build", "tmp"] {
            fs::create_dir_all(place.join(dir)).unwrap();
        }
        for name in ["tree", "checks", "cap"] {
            std::os::unix::fs::symlink(support(name), root.join(name)).unwrap();
        }
        mkfifo(&root.join("never"));
        fs::write(root.join("host.toml"), waits("1s")).unwrap();
        Self {
            _tmp: tmp,
            root,
            place,
        }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().into()
    }

    /// Its steps wait for one second for the output that a lost command holds open.
    fn unowned(&self) -> Ssh {
        self.unowned_with(Live::of(self.root.join("host.toml")))
    }

    fn unowned_with(&self, waits: Live) -> Ssh {
        self.unrecorded(waits).recorded()
    }

    fn unrecorded(&self, waits: Live) -> Ssh {
        let proxy = self.root.join("proxy");
        let alias = self.root.to_str().unwrap();
        let conn = Conn::direct(
            "host-a",
            alias,
            support("session-ssh"),
            &proxy,
            Dialect::Posix,
        )
        .unwrap();
        assert!(conn.check());
        Ssh::new(
            Platform::Linux,
            Dialect::Posix,
            alias,
            Default::default(),
            conn,
        )
        .with_cap(&self.path("cap"))
        .with_waits(waits)
    }

    fn ssh(&self, owner: i128) -> Ssh {
        Self::owned(self.unowned(), owner)
    }

    fn owned(ssh: Ssh, owner: i128) -> Ssh {
        ssh.set_owner(owner, 1).unwrap();
        ssh.take_over(&Cancel::default()).unwrap();
        ssh
    }

    fn settings(&self) -> hgl_ai_builder::lane::Settings {
        let cfg = json!({"host":"host-a","root":self.root.join("proxy"),"tree":"unused","checks":"unused","toolchain":"example","remote":{
                "alias":self.root,"root":self.root,"platform":"linux","arch":"x86_64",
                "dialect":"sh","ssh":support("session-ssh"),"tree":self.path("tree"),
                "checks":self.path("checks"),"cap":self.path("cap")}});
        serde_json::from_value(cfg).unwrap()
    }

    async fn lane(&self) -> Lane {
        let lane = Lane::new(self.settings()).await.unwrap();
        let write = |name: &str, value: Value| {
            fs::write(self.root.join(name), value.to_string()).unwrap();
        };
        write("response.json", json!({"key":KEY,"dir":self.place}));
        write("free.json", json!({"key":KEY,"freed":true}));
        write(
            "list.json",
            json!([{"key":KEY,"host":"host-a","path":self.place,
                "user":{"kind":"build","build":ID}}]),
        );
        lane
    }

    fn workspace(&self) -> Workspace {
        let dir = |name: &str| self.place.join(name).to_str().unwrap().to_owned();
        Workspace {
            src: dir("src"),
            build: dir("build"),
            tmp: dir("tmp"),
            job: Some(self.place.to_str().unwrap().into()),
            clone: None,
            base_sha: None,
            slot: true,
        }
    }

    /// A command that names itself, then waits for ever.
    fn blocked(&self) -> String {
        format!(
            "echo $HGL_AI_RECORD $$ > {}; read -r _ < {}",
            self.path("started"),
            self.path("never")
        )
    }

    /// Each fetch of `src` waits for ever.
    fn block_fetch(&self, src: &Path) {
        let block = self.root.join("upload-pack");
        executable(&block, &format!("#!/bin/sh\n{}\n", self.blocked()));
        let block = block.to_str().unwrap();
        git(src, &["config", "remote.origin.uploadpack", block]);
    }

    /// tree lists no checkout, and each make waits for ever.
    fn block_make(&self) {
        self.set("list.json", "[]");
        self.unset("tree");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = make ]; then {}; fi\n. {}\n",
            self.blocked(),
            support("tree").display()
        );
        executable(&self.root.join("tree"), &script);
    }

    /// Do `work`, which lasts as long as its command. That names itself (see
    /// [`Remote::blocked`]), and `then` gets its nonce and pid.
    fn during<T: std::fmt::Debug + Send>(
        &self,
        work: impl FnOnce() -> T + Send,
        then: impl FnOnce(&str, u32),
    ) -> (String, T) {
        // Both ends are open before the work starts. If it ends without a command, also by
        // a panic, the reader gets its result or the end of the file.
        // The pipe is new each time: a child that another test forks can hold the last one
        // open for a while, with the result of the work before (hgl-ai#3302).
        let path = self.root.join("started");
        let _ = fs::remove_file(&path);
        mkfifo(&path);
        let mut both = fs::File::options();
        let hold = both.read(true).write(true).open(&path).unwrap();
        let events = fs::File::open(&path).unwrap();
        let mut end = fs::File::options().write(true).open(&path).unwrap();
        drop(hold);
        let released = RefCell::default();
        std::thread::scope(|s| {
            // The scope waits for the work, which must also end if a check here fails.
            let _release = ReleaseOnPanic(self, &released);
            let work = s.spawn(move || {
                let done = work();
                // With a command that has started nobody reads this.
                let _ = writeln!(end, "{:.4000}", format!("{done:?}"));
                done
            });
            let mut line = String::new();
            BufReader::new(&events).read_line(&mut line).unwrap();
            let words: Vec<_> = line.split_whitespace().collect();
            let pid = words.get(1).and_then(|pid| pid.parse().ok());
            let (&[nonce, _], Some(pid)) = (&words[..], pid) else {
                let log = fs::read_to_string(self.root.join("step.log"));
                panic!("no command started: {line} {log:?}");
            };
            then(nonce, pid);
            (nonce.into(), work.join().unwrap())
        })
    }

    /// A step that waits for ever.
    fn waiting_step(&self) -> StepSpec {
        StepSpec {
            name: "wait".into(),
            script: self.blocked(),
            cwd: ".".into(),
            env: vec![],
            scratch: None,
            time: Duration::from_secs(600),
            mem_bytes: 1 << 30,
            address_limit: false,
            pooled: false,
            macos_debug: false,
            cargo: None,
            track_profile: false,
            cxx_seed: None,
            limit_slice: false,
            slice: None,
        }
    }

    /// Run a step that waits for ever. `then` gets its nonce and pid, and the cancel.
    fn step(
        &self,
        exec: &dyn Executor,
        then: impl FnOnce(&str, u32, &Cancel),
    ) -> (String, StepRun) {
        let step = self.waiting_step();
        let cancel = Cancel::default();
        let log = self.root.join("step.log");
        self.during(
            || exec.run_step(&self.workspace(), &step, &log, &cancel),
            |nonce, pid| then(nonce, pid, &cancel),
        )
    }

    /// The checkout has a repository, whose main is fetched from itself. Its head.
    fn repo(&self) -> String {
        let src = self.place.join("src");
        git(&src, &["init", "--quiet", "-b", "main"]);
        git(&src, &["commit", "--quiet", "--allow-empty", "-m", "base"]);
        git(&src, &["remote", "add", "origin", "."]);
        git(&src, &["rev-parse", "HEAD"])
    }

    fn set(&self, name: &str, text: &str) {
        fs::write(self.root.join(name), text).unwrap();
    }
    fn has(&self, name: &str) -> bool {
        self.root.join(name).exists()
    }

    fn unset(&self, name: &str) {
        fs::remove_file(self.root.join(name)).unwrap();
    }
    /// How often a kill was asked for since the last look.
    fn kills(&self) -> usize {
        let path = self.root.join("kills");
        let count = fs::read_to_string(&path).map_or(0, |text| text.lines().count());
        let _ = fs::remove_file(path);
        count
    }
    fn freed(&self) -> bool {
        self.root.join("freed").exists()
    }
}

/// If the test fails, ends each wait of its commands, also of one that starts later: they
/// read a line from a pipe that stays open in the list.
struct ReleaseOnPanic<'a>(&'a Remote, &'a RefCell<Vec<fs::File>>);

impl Drop for ReleaseOnPanic<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for name in ["never", "cleanup-hangs"] {
            let mut both = fs::File::options();
            let pipe = both.read(true).write(true).open(self.0.root.join(name));
            if let Ok(mut pipe) = pipe {
                let _ = pipe.write_all(&[b'\n'; 1024]);
                self.1.borrow_mut().push(pipe);
            }
        }
    }
}

/// End what a failed assertion left running.
impl Drop for Remote {
    fn drop(&mut self) {
        for owner in fs::read_dir(self.root.join("records"))
            .into_iter()
            .flatten()
        {
            for record in fs::read_dir(owner.unwrap().path()).unwrap() {
                let path = record.unwrap().path();
                if let Some(nonce) = path.file_stem().and_then(|n| n.to_str()) {
                    hgl_ai_builder::container::kill_carriers(nonce);
                }
            }
        }
    }
}

/// The running build `ID`, which takes the checkout `KEY`.
fn build(head: &str) -> Value {
    json!({"v":1,"id":ID,"host":"host-a","repo":"demo","unit":"demo","issue":31,
        "head":head,"purpose":"iterate","platform":"linux","arch":"x86_64","executor":"ssh",
        "started_at":"20261222T120000Z","steps":[],"log_dir":"","status":"running",
        "taking_tree":true,"asked":{"request":{"body":{"head":head},
        "env":{"about":{"repo":"demo","issue":31}}}}})
}

fn mkfifo(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// A host file whose steps wait this long for the rest of their output.
fn waits(step_output: &str) -> String {
    format!("[builder.waits]\nstep_output = '{step_output}'\n")
}

fn support(name: &str) -> PathBuf {
    Path::new("tests/support")
        .join(name)
        .canonicalize()
        .unwrap()
}

/// Of this run alone: a kill by nonce looks at every process of the host.
fn new_nonce() -> String {
    let uuid = fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap();
    uuid.trim().replace('-', "")
}

fn runs(nonce: &str) -> bool {
    !nonce_carriers(nonce).is_empty()
}

fn stat(pid: u32, field: usize) -> u32 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    rest.split_whitespace().nth(field).unwrap().parse().unwrap()
}

/// Kill the helper that waits for the session of `pid`, but nothing in the session.
fn kill_waiting_helper(pid: u32) {
    let leader = stat(pid, 3);
    let helper = stat(leader, 1);
    let line = fs::read_to_string(format!("/proc/{helper}/cmdline")).unwrap();
    assert!(line.contains("__remote-helper\0session"), "{line}");
    let killed = Command::new("kill")
        .args(["-KILL", &helper.to_string()])
        .status();
    assert!(killed.unwrap().success());
}

fn git(src: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Example",
            "-c",
            "user.email=e@example.invalid",
        ])
        .args(args)
        .current_dir(src)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// hgl-ai#3146: the first command after a new connection copies the helper.
#[test]
fn a_stop_or_the_time_limit_ends_the_setup_of_a_step() {
    let remote = Remote::new();
    let ssh = remote.unowned();
    ssh.set_owner(1, 1).unwrap();
    remote.set("upload-hangs", "");
    let (what, run) = remote.step(&ssh, |_, _, cancel| cancel.cancel());
    assert_eq!(what, "upload-hangs");
    assert!(run.stopped && !run.unreachable, "{run:?}");
    assert!(run.launched.is_none() && run.exit.is_none() && run.error.is_none());

    // Its time has run out: no copy starts, which would wait for ever.
    let step = StepSpec {
        time: Duration::ZERO,
        ..remote.waiting_step()
    };
    let log = remote.root.join("step.log");
    let run = ssh.run_step(&remote.workspace(), &step, &log, &Cancel::default());
    assert_eq!((run.limit, run.stopped), (Some("time"), false), "{run:?}");
    assert!(run.launched.is_none() && run.error.is_none());

    // The connection still serves.
    remote.unset("upload-hangs");
    ssh.take_over(&Cancel::default()).unwrap();
    // The helper is there now, so the setup asks nothing: the step does not start either.
    let run = ssh.run_step(&remote.workspace(), &step, &log, &Cancel::default());
    assert_eq!((run.limit, run.stopped), (Some("time"), false), "{run:?}");
    assert!(run.launched.is_none() && run.error.is_none());
    let (nonce, run) = remote.step(&ssh, |_, _, cancel| cancel.cancel());
    assert!(run.stopped && run.launched.is_some() && !runs(&nonce));
}

#[test]
fn an_unrecorded_step_cannot_start_unless_ssh_delivers_its_pid() {
    let remote = Remote::new();
    let ssh = remote.unrecorded(Live::of(remote.root.join("host.toml")));
    let ws = remote.workspace();
    let log = remote.root.join("unrecorded-step.log");
    let step = StepSpec {
        script: "touch ../build/ran; exit 23".into(),
        ..remote.waiting_step()
    };
    for fault in ["step-start-fails", "step-hide-pid"] {
        remote.set(fault, "");
        let run = ssh.run_step(&ws, &step, &log, &Cancel::default());
        remote.unset(fault);
        assert!(run.unreachable, "{fault}: {run:?}");
        assert_eq!(fs::read_dir(&ws.tmp).unwrap().count(), 0);
        assert!(!Path::new(&ws.build).join("ran").exists());
        ssh.settle(None).unwrap();
        assert!(!ssh.unsettled());
    }
    assert!(
        fs::read_to_string(remote.root.join("hidden-pid"))
            .unwrap()
            .starts_with("hgl-ai-pid ")
    );
}

#[test]
fn a_step_whose_kill_fails_stays_tracked() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let settled = || ssh.settle(remote.place.to_str());

    // The runner scratch exists before cancellation and goes with the stopped command.
    let scratch = |nonce: &str| {
        remote
            .place
            .join("tmp")
            .join(format!(".step-runner-{nonce}"))
    };
    let (nonce, run) = remote.step(&ssh, |nonce, _, cancel| {
        assert!(scratch(nonce).is_dir());
        cancel.cancel();
    });
    assert!(run.stopped && !runs(&nonce), "{run:?}");
    assert!(!scratch(&nonce).exists());
    settled().unwrap();

    remote.set("kill-fails", "all\n");
    let (nonce, run) = remote.step(&ssh, |_, _, cancel| cancel.cancel());
    assert!(run.stopped && runs(&nonce), "{run:?}");
    assert!(matches!(settled(), Err(HostError::Failed(_))));
    assert!(ssh.cleanup(&remote.workspace()).is_err() && runs(&nonce));
    // Another checkout does not wait for it, not even for one try.
    assert_ne!(remote.kills(), 0);
    ssh.settle(Some("/another/place")).unwrap();
    assert_eq!(remote.kills(), 0);
    remote.unset("kill-fails");
    settled().unwrap();
    assert!(!runs(&nonce) && !scratch(&nonce).exists());
}

#[test]
fn a_successor_recovers_step_scratch_after_the_former_owner_cannot_remove_it() {
    let remote = Remote::new();
    let old = Remote::owned(
        remote
            .unowned()
            .with_journal(remote.root.join("old-journal")),
        1,
    );
    let tools = remote.root.join("step-cleanup-tools");
    fs::create_dir(&tools).unwrap();
    executable(
        &tools.join("rm"),
        r#"#!/bin/sh
for arg do case "$arg" in */.step-runner-*) exit 1 ;; esac; done
exec /bin/rm "$@"
"#,
    );

    let ws = remote.workspace();
    let step = StepSpec {
        script: "exit 23".into(),
        ..remote.waiting_step()
    };
    let log = remote.root.join("completed-step.log");
    remote.set("step-exit-lost", "");
    let run = old.run_step(&ws, &step, &log, &Cancel::default());
    remote.unset("step-exit-lost");
    assert_eq!(run.exit, Some(23), "{run:?}");
    let (cancelled, run) = remote.step(&old, |_, _, cancel| cancel.cancel());
    assert!(run.stopped && !runs(&cancelled), "{run:?}");

    let records = remote.root.join("records/1.1");
    let scratch = Path::new(&ws.tmp);
    let runner_dirs = || {
        fs::read_dir(scratch)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".step-runner-")
            })
            .count()
    };
    let command_records = || {
        fs::read_dir(&records).map_or_else(
            |e| {
                assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
                0
            },
            |files| {
                files
                    .filter(|entry| {
                        entry
                            .as_ref()
                            .unwrap()
                            .path()
                            .extension()
                            .is_some_and(|ext| ext == "json")
                    })
                    .count()
            },
        )
    };
    assert_eq!((runner_dirs(), command_records()), (2, 2));
    fs::remove_dir_all(tools).unwrap();
    let _successor = remote.ssh(2);
    assert_eq!((runner_dirs(), command_records()), (0, 0));
    assert!(old.unsettled());
    old.settle(None).unwrap();
    assert!(!old.unsettled());
}

#[test]
fn a_step_whose_kill_does_not_answer_stays_tracked() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    remote.set("kill-hangs", "");
    let (nonce, _) = remote.step(&ssh, |_, _, cancel| {
        ssh.expire_commands(true);
        cancel.cancel();
    });
    assert!(runs(&nonce) && ssh.settle(None).is_err());
    ssh.expire_commands(false);
    remote.unset("kill-hangs");
    ssh.settle(None).unwrap();
    assert!(!runs(&nonce));
}

#[test]
fn a_step_whose_session_is_lost_on_a_healthy_connection_stays_tracked() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let (nonce, run) = remote.step(&ssh, |_, pid, _| kill_waiting_helper(pid));
    assert!(run.unreachable && runs(&nonce), "{run:?}");
    ssh.settle(None).unwrap();
    assert!(!runs(&nonce));
}

/// hgl-ai#5004: the session is lost, and the question whether the remote answers hangs.
#[test]
fn a_stop_ends_the_question_whether_a_steps_connection_is_lost() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let (nonce, run) = remote.step(&ssh, |_, pid, cancel| {
        // Open before the question can start, so its word is not missed.
        let events = fs::File::open(remote.root.join("started")).unwrap();
        remote.set("answer-hangs", "");
        kill_waiting_helper(pid);
        let mut line = String::new();
        BufReader::new(events).read_line(&mut line).unwrap();
        assert!(line.starts_with("answer-hangs "), "{line}");
        cancel.cancel();
    });
    assert!(run.stopped && !run.unreachable, "{run:?}");
    assert!(run.error.is_none() && run.limit.is_none(), "{run:?}");
    assert_eq!(run.exit, Some(143));
    assert!(runs(&nonce));
    // It stayed tracked, and the connection was not marked down: that would refuse this.
    remote.unset("answer-hangs");
    ssh.settle(None).unwrap();
    assert!(!runs(&nonce));
}

/// The limit is the host file's, also after a change while the builder runs.
#[test]
fn a_step_whose_output_stays_open_names_the_limit_in_force() {
    let remote = Remote::new();
    let live = Live::of(remote.root.join("host.toml"));
    let ssh = Remote::owned(remote.unowned_with(live.clone()), 1);
    for limit in ["1s", "2s"] {
        remote.set("host.toml", &waits(limit));
        live.reread();
        let (_, run) = remote.step(&ssh, |_, pid, _| kill_waiting_helper(pid));
        let error = run.error.unwrap();
        let named = format!("still open after {limit} (waits.step_output)");
        assert!(run.unreachable && error.contains(&named), "{error}");
    }
    ssh.settle(None).unwrap();
}

#[test]
fn a_failed_kill_does_not_stop_the_next_one() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let (first, _) = remote.step(&ssh, |_, pid, _| kill_waiting_helper(pid));
    let (second, _) = remote.step(&ssh, |_, pid, _| kill_waiting_helper(pid));
    assert!(runs(&first) && runs(&second));
    remote.set("kill-fails", &format!("{first}\n"));
    assert!(ssh.settle(None).is_err() && runs(&first) && !runs(&second));
    remote.unset("kill-fails");
    ssh.settle(None).unwrap();
    assert!(!runs(&first));
}

#[test]
fn a_recorded_command_over_its_time_limit_is_ended() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let alias = format!("alias.wait=!{}", remote.blocked());
    let (nonce, out) = remote.during(
        || ssh.git(remote.place.to_str().unwrap(), &["-c", &alias, "wait"]),
        |_, _| ssh.expire_commands(true),
    );
    assert!(matches!(out, Err(HostError::Failed(_))));
    ssh.expire_commands(false);
    assert!(runs(&nonce));
    ssh.clean_all(&Default::default()).unwrap();
    assert!(!runs(&nonce));
}

/// hgl-ai#3017
#[test]
fn a_cancel_ends_the_remote_fetch_of_main() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let src = remote.place.join("src");
    git(&src, &["init", "--quiet", "-b", "main"]);
    git(&src, &["remote", "add", "origin", "."]);
    remote.block_fetch(&src);
    let cancel = Cancel::default();
    // A fetch that the cancel does not reach ends at `fetch_main`, with another reason.
    let (nonce, fetched) = remote.during(
        || ssh.fetch_main(src.to_str().unwrap(), "demo", &cancel),
        |_, _| cancel.cancel(),
    );
    let stopped = matches!(&fetched, Err(HostError::Failed(why)) if why == "stopped");
    assert!(stopped && !runs(&nonce), "{fetched:?}");
    // So for the fetch of another repository's main (hgl-ai#4140).
    let cancel = Cancel::default();
    let (nonce, fetched) = remote.during(
        || ssh.git_until(src.to_str().unwrap(), &["fetch", "origin"], &cancel),
        |_, _| cancel.cancel(),
    );
    let stopped = matches!(&fetched, Err(HostError::Failed(why)) if why == "stopped");
    assert!(stopped && !runs(&nonce), "{fetched:?}");
    // Nothing is left for the next cleanup, and the connection still serves.
    ssh.settle(None).unwrap();
    assert!(ssh.git(src.to_str().unwrap(), &["status"]).unwrap().ok);
}

/// hgl-ai#3209: two worktrees of one clone write the same refs.
#[test]
fn a_lost_fetch_ends_before_another_worktree_of_its_clone_is_fetched() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    remote.repo();
    let first = remote.place.join("src");
    let second = remote.root.join("second");
    let second = second.to_str().unwrap();
    git(&first, &["worktree", "add", "--quiet", "--detach", second]);
    let cancel = Cancel::default();
    let fetch = |src: &str| ssh.fetch_main(src, "demo", &cancel);

    remote.block_fetch(&first);
    let (nonce, lost) = remote.during(|| fetch(second), |_, pid| kill_waiting_helper(pid));
    assert!(lost.is_err() && runs(&nonce));
    git(&first, &["config", "--unset", "remote.origin.uploadpack"]);
    remote.set("kill-fails", "all\n");
    // tree makes no checkout in the clone, so one of another repository does not wait.
    remote.kills();
    ssh.settle_outside(&[second.to_owned()]).unwrap();
    assert_eq!(remote.kills(), 0);
    let first = first.to_str().unwrap();
    let refused = fetch(first);
    assert!(refused.is_err() && runs(&nonce), "{refused:?}");
    remote.unset("kill-fails");
    fetch(first).unwrap();
    assert!(!runs(&nonce));
}

/// hgl-ai#3209: the builder and a `build shell` are two processes with one proxy root.
#[test]
fn a_fetch_that_the_builder_or_a_shell_lost_ends_before_the_other_fetches() {
    let remote = Remote::new();
    remote.repo();
    let src = remote.place.join("src");
    let at = src.to_str().unwrap();
    let noted = || {
        let journal = remote.root.join("proxy/remote-commands");
        remote.unowned().with_journal(journal)
    };
    assert!(noted().following().is_err(), "no builder yet");
    let builder = Remote::owned(noted(), 1);
    let cancel = Cancel::default();
    for shell_loses in [true, false] {
        let shell = noted().following().unwrap();
        let (loser, other) = match shell_loses {
            true => (&shell, &builder),
            false => (&builder, &shell),
        };
        remote.block_fetch(&src);
        let (nonce, lost) = remote.during(
            || loser.fetch_main(at, "demo", &cancel),
            |_, pid| {
                // It is no lost one while its process waits for it.
                assert!(!other.unsettled());
                kill_waiting_helper(pid);
            },
        );
        assert!(lost.is_err() && runs(&nonce));
        git(&src, &["config", "--unset", "remote.origin.uploadpack"]);
        remote.set("kill-fails", "all\n");
        assert!(other.fetch_main(at, "demo", &cancel).is_err() && runs(&nonce));
        remote.unset("kill-fails");
        other.fetch_main(at, "demo", &cancel).unwrap();
        assert!(!runs(&nonce) && !other.unsettled());
        loser.settle(None).unwrap();
    }
    // One that a former builder left is ended under the marker of the next.
    remote.block_fetch(&src);
    let (nonce, _) = remote.during(
        || builder.fetch_main(at, "demo", &cancel),
        |_, pid| kill_waiting_helper(pid),
    );
    let next = noted();
    next.set_owner(2, 1).unwrap();
    next.take_over(&cancel).unwrap();
    assert!(!runs(&nonce) && next.unsettled());
    next.settle(None).unwrap();
    assert!(!next.unsettled());
}

/// hgl-ai#3209: a new owner has its marker, and has not yet ended what the former one left.
#[test]
fn a_lost_fetch_stays_noted_until_a_takeover_has_ended_it() {
    let remote = Remote::new();
    remote.repo();
    let src = remote.place.join("src");
    let at = src.to_str().unwrap();
    let noted = || {
        let journal = remote.root.join("proxy/remote-commands");
        remote.unowned().with_journal(journal)
    };
    let old = Remote::owned(noted(), 1);
    let shell = noted().following().unwrap();
    let cancel = Cancel::default();
    remote.block_fetch(&src);
    let (nonce, _) = remote.during(
        || old.fetch_main(at, "demo", &cancel),
        |_, pid| kill_waiting_helper(pid),
    );
    git(&src, &["config", "--unset", "remote.origin.uploadpack"]);
    remote.set("owner/2.1", "a start that stalls\n");
    for former in [&old, &shell] {
        assert!(former.settle(None).is_err() && former.superseded());
        assert!(former.unsettled() && runs(&nonce));
    }
    assert!(noted().following().is_err());

    // A directory that cannot be read, or not be searched, says nothing of its records.
    for dir in ["records", "records/1.1"] {
        let allow = |mode: u32| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            fs::set_permissions(remote.root.join(dir), mode).unwrap();
        };
        for mode in [0o000, 0o400, 0o100] {
            allow(mode);
            let refused = old.settle(None).is_err() && noted().following().is_err();
            allow(0o700);
            assert!(refused && old.unsettled(), "{dir} {mode:o}");
        }
    }

    let _next = Remote::owned(noted(), 3);
    assert!(!runs(&nonce));
    let late = noted().following().unwrap();
    assert!(late.unsettled());
    late.fetch_main(at, "demo", &cancel).unwrap();
    assert!(!late.unsettled());
    old.settle(None).unwrap();
}

/// hgl-ai#3209: a command that ends by itself leaves nothing in another session.
#[test]
fn a_process_that_left_the_session_ends_with_its_command() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let apart = remote.root.join("apart");
    executable(&apart, &format!("#!/bin/sh\n{}\n", remote.blocked()));
    mkfifo(&remote.root.join("go"));
    // The command itself ends once the other one runs.
    let alias = format!(
        "alias.leave=!setsid {} < /dev/null > /dev/null 2>&1 & read -r _ < {}; :",
        apart.display(),
        remote.path("go")
    );
    let (nonce, out) = remote.during(
        || ssh.git(remote.place.to_str().unwrap(), &["-c", &alias, "leave"]),
        |_, _| fs::write(remote.root.join("go"), "\n").unwrap(),
    );
    let left = runs(&nonce);
    hgl_ai_builder::container::kill_carriers(&nonce);
    assert!(out.unwrap().ok && !left);
    ssh.settle(None).unwrap();
}

#[test]
fn a_newer_owner_ends_the_tracking_and_the_command() {
    let remote = Remote::new();
    let old = remote.ssh(1);
    remote.set("kill-fails", "all\n");
    let (nonce, _) = remote.step(&old, |_, _, cancel| cancel.cancel());
    assert!(old.settle(None).is_err());
    remote.unset("kill-fails");
    let _new = remote.ssh(2);
    assert!(!runs(&nonce));
    old.settle(None).unwrap();
}

#[test]
fn an_owner_that_cannot_be_read_does_not_end_the_tracking() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let (nonce, _) = remote.step(&ssh, |_, pid, _| kill_waiting_helper(pid));
    let owner = remote.root.join("owner");
    let away = remote.root.join("owner-away");
    fs::rename(&owner, &away).unwrap();
    assert!(ssh.settle(None).is_err() && runs(&nonce));
    fs::rename(&away, &owner).unwrap();
    assert!(runs(&nonce));
    ssh.settle(None).unwrap();
    assert!(!runs(&nonce));
}

/// Its checkout has no build that a restart or a retry could find.
#[tokio::test(flavor = "multi_thread")]
async fn a_recipe_activation_that_does_not_end_gives_its_checkout_back_later() {
    let remote = Remote::new();
    let src = remote.place.join("src");
    remote.repo();
    remote.block_fetch(&src);
    let lane = remote.lane().await;
    lane.exec.set_owner(1, 1).unwrap();
    lane.exec.take_over(&Cancel::default()).unwrap();
    remote.set("kill-fails", "all\n");
    let activate = || lane.refresh_recipe("hgl-ai", "demo");
    let (nonce, done) = remote.during(activate, |_, pid| {
        let made = fs::read_to_string(remote.root.join("make.json")).unwrap();
        let made: Value = serde_json::from_str(&made).unwrap();
        let row = json!([{"key":"host-a=hgl-ai","host":"host-a","path":remote.place,
            "user":made["user"]}]);
        remote.set("list.json", &row.to_string());
        kill_waiting_helper(pid);
    });
    done.unwrap_err();
    assert!(runs(&nonce) && !remote.freed());
    // The main checkout of another repository does not wait for its kill.
    remote.kills();
    lane.reclaim_shells(Some("demo")).unwrap();
    assert_eq!(remote.kills(), 0);
    lane.reclaim_shells(Some("hgl-ai")).unwrap();
    assert_ne!(remote.kills(), 0);
    assert!(runs(&nonce) && !remote.freed());

    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let worker = Worker::new(lane);
    worker.reconcile_runs(hub.clone()).await.unwrap();
    assert!(runs(&nonce) && !remote.freed());
    remote.unset("kill-fails");
    remote.set(
        "free.json",
        &json!({"key":"host-a=hgl-ai","freed":true}).to_string(),
    );
    worker.reconcile_runs(hub.clone()).await.unwrap();
    assert!(!runs(&nonce) && remote.freed());
    remote.unset("freed");
    worker.reconcile_runs(hub.clone()).await.unwrap();
    assert!(!remote.freed());
    worker.shutdown_remote().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_does_not_take_over_shows_no_waits() {
    let remote = Remote::new();
    drop(remote.ssh(i128::from(i64::MAX)));
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let worker = Worker::new(remote.lane().await);
    let Err(error) = worker.start(hub.clone()).await else {
        panic!("took over")
    };
    assert!(error.to_string().contains("ownership lost"), "{error}");
    let shown = hub.doc_get("doc.builder.waits.host-a").await.unwrap();
    assert!(shown.is_none());
    worker.shutdown_remote().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_is_freed_only_after_its_commands_end() {
    let remote = Remote::new();
    let src = remote.place.join("src");
    let head = remote.repo();
    let lane = remote.lane().await;
    lane.exec.set_owner(1, 1).unwrap();
    lane.exec.take_over(&Cancel::default()).unwrap();
    let mut record = build(&head);

    // The fetch of main outlives a failed `take`, before a workspace exists.
    remote.block_fetch(&src);
    let take = || lane.take(&record, &Cancel::default()).map(|_| ());
    let (nonce, taken) = remote.during(take, |_, pid| kill_waiting_helper(pid));
    taken.unwrap_err();
    remote.set("kill-fails", "all\n");
    remote.kills();
    assert!(!lane.free_owned(ID).unwrap());
    assert!(runs(&nonce) && !remote.freed());
    assert_eq!(remote.kills(), 1);
    remote.unset("kill-fails");
    assert!(lane.free_owned(ID).unwrap());
    assert!(!runs(&nonce) && remote.freed());
    remote.unset("freed");
    git(&src, &["config", "--unset", "remote.origin.uploadpack"]);

    // The build gets its answer at once; the checkout stays its own until the step is
    // gone, also after a restart.
    lane.take(&record, &Cancel::default()).unwrap();
    let exec = lane.exec.clone();
    remote.set("kill-fails", "all\n");
    let (nonce, _) = remote.step(&*exec, |_, _, cancel| cancel.cancel());
    remote.unset("make.json");
    let why = lane
        .take(&record, &Cancel::default())
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert!(why.starts_with("the checkout is not free"), "{why}");
    // tree was not asked to move it.
    assert!(!remote.has("make.json"));
    remote.kills();
    assert!(!lane.free(KEY, ID).unwrap());
    assert_eq!(remote.kills(), 1);
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let name = format!("doc.builder.build.{ID}");
    record["asked"]["request"]["body"]["repo"] = "demo".into();
    hub.doc_create(&name, record).await.unwrap();
    let worker = Worker::new(lane);
    worker.reconcile_runs(hub.clone()).await.unwrap();
    let row = hub.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(
        (&row["status"], &row["taking_tree"]),
        (&"not-run".into(), &true.into())
    );
    assert!(runs(&nonce) && !remote.freed());
    remote.unset("kill-fails");
    worker.reconcile_runs(hub.clone()).await.unwrap();
    let row = hub.doc_get(&name).await.unwrap().unwrap().value;
    assert!(row["taking_tree"].is_null() && !runs(&nonce) && remote.freed());
    worker.shutdown_remote().await;
}

/// hgl-ai#8061: a recorded command reads what has no room in a command line.
#[test]
fn a_recorded_command_reads_the_questions_of_a_large_group() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let src = remote.place.join("src");
    let head = remote.repo();
    let src = src.to_str().unwrap();
    let pairs = format!("{head} {head}\n").repeat(120);
    assert!(pairs.len() > 8000);
    let args = ["diff-tree", "--stdin", "--always"];
    let out = ssh.git_input(src, &args, Lines::Read(&pairs)).unwrap();
    assert_eq!(
        (out.ok, out.stdout),
        (true, format!("{head}\n").repeat(120))
    );
    let merges = vec![(&*head, &*head); 120];
    let out = ssh.merge_trees(src, "hgl-ai", &merges).unwrap();
    let tree = git(Path::new(src), &["rev-parse", "HEAD^{tree}"]);
    assert_eq!(
        (out.ok, out.stdout),
        (true, format!("{tree}\n").repeat(120))
    );
}

/// hgl-ai#3209: tree lists the checkout only after the reply was lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_make_ends_before_its_build_counts_as_without_a_checkout() {
    let remote = Remote::new();
    let head = remote.repo();
    let lane = remote.lane().await;
    lane.exec.set_owner(1, 1).unwrap();
    lane.exec.take_over(&Cancel::default()).unwrap();
    remote.block_make();
    let record = build(&head);
    let take = || lane.take(&record, &Cancel::default()).map(|_| ());
    let (nonce, taken) = remote.during(take, |_, pid| kill_waiting_helper(pid));
    taken.unwrap_err();
    remote.set("kill-fails", "all\n");
    assert!(!lane.free_owned(ID).unwrap() && runs(&nonce));
    remote.unset("kill-fails");
    assert!(lane.free_owned(ID).unwrap() && !runs(&nonce));
    lane.disconnect().await;
}

/// hgl-ai#3209: the shell has ended, and only its marker and its lost make are left.
#[tokio::test(flavor = "multi_thread")]
async fn a_builder_keeps_the_marker_of_a_shell_until_its_lost_make_has_ended() {
    let remote = Remote::new();
    let head = remote.repo();
    let lane = remote.lane().await;
    lane.exec.set_owner(1, 1).unwrap();
    lane.exec.take_over(&Cancel::default()).unwrap();
    let shell = Lane::for_shell(remote.settings()).await.unwrap();
    remote.block_make();
    let (marker, held) = shell.hold_shell_marker(ID).unwrap();
    let record = build(&head);
    let take = || shell.take(&record, &Cancel::default()).map(|_| ());
    let (nonce, taken) = remote.during(take, |_, pid| kill_waiting_helper(pid));
    taken.unwrap_err();
    remote.set("kill-fails", "all\n");
    assert!(!shell.free_owned(ID).unwrap());
    drop((shell, held));
    lane.reclaim_shells(None).unwrap();
    assert!(marker.exists() && runs(&nonce));
    remote.unset("kill-fails");
    lane.reclaim_shells(None).unwrap();
    assert!(!marker.exists() && !runs(&nonce));
    lane.disconnect().await;
}

/// hgl-ai#3209: a restart has only the row of the ended build. On one thread, so that the
/// yield below lets the started worker reach its waits.
#[tokio::test]
async fn a_restarted_builder_frees_a_kept_checkout_when_its_retry_is_due() {
    use futures::StreamExt as _;
    let remote = Remote::new();
    let head = remote.repo();
    let old = remote.ssh(1);
    let (nonce, _) = remote.step(&old, |_, pid, _| kill_waiting_helper(pid));
    assert!(runs(&nonce));
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let mut record = build(&head);
    record["asked"]["request"]["body"]["repo"] = "demo".into();
    record["status"] = "not-run".into();
    record["reason"] = "ended".into();
    record["not_run_cause"] = "ended".into();
    record["ended_at"] = "20261222T120100Z".into();
    record["published"] = true.into();
    let name = format!("doc.builder.build.{ID}");
    hub.doc_create(&name, record).await.unwrap();

    let worker = Worker::new(remote.lane().await);
    let free = fs::read_to_string(remote.root.join("free.json")).unwrap();
    remote.set("free.json", &json!({"error":"busy"}).to_string());
    remote.set("free.exit", "1");
    // The look at the landings comes after that at the checkouts.
    let looked = player.hub.gate("newest:doc.builder.landing.");
    let mut running = worker.start(hub.clone()).await.unwrap();
    tokio::select! {
        () = looked.reached() => {}
        ended = &mut running => panic!("the worker ended before looking at landings: {ended:?}"),
    }
    // The takeover has ended the command, but tree has not taken the checkout back.
    let row = hub.doc_get(&name).await.unwrap().unwrap().value;
    assert!(!runs(&nonce) && row["taking_tree"] == true && remote.freed());

    remote.unset("free.exit");
    remote.set("free.json", &free);
    remote.unset("freed");
    let mut rows = hub.doc_watch(&name).await.unwrap();
    // Keep the first look held while the owner task reaches its retry wait.
    tokio::task::yield_now().await;
    assert!(!remote.freed());
    player.clock.advance(chrono::Duration::seconds(30));
    looked.open();
    tokio::select! {
        () = async {
            while !rows.next().await.unwrap().unwrap().value["taking_tree"].is_null() {}
        } => {}
        ended = &mut running => panic!("the worker ended before freeing the checkout: {ended:?}"),
    }
    assert!(remote.freed());
    running.abort();
    worker.shutdown_remote().await;
}

/// End each wait at the FIFO `reply`, as the runtime of a failed test waits for its threads.
/// `open` may not have begun: both ends stay open until it has returned, and whoever comes
/// later finds a plain file.
async fn let_go(reply: &Path, open: Option<tokio::task::JoinHandle<fs::File>>) {
    let both = fs::File::options().read(true).write(true).open(reply);
    let _ = fs::remove_file(reply);
    let _ = fs::write(reply, "{}");
    if let Some(open) = open {
        let _ = open.await;
    }
    drop(both);
}

/// hgl-ai#3028, item 2: the new owner has the same remote root, and so the same tree.
#[tokio::test(flavor = "multi_thread")]
async fn a_displaced_builder_leaves_its_checkout_to_the_new_owner_of_the_root() {
    use futures::StreamExt as _;
    // Write directly to stderr so the release log names the handoff wait
    // the test reached if it is cut off before libtest reports a result.
    let checkpoint = |event: &str| {
        writeln!(std::io::stderr(), "remote checkout handoff: {event}").unwrap();
    };
    checkpoint("setting up the remote fixture");
    let remote = Remote::new();
    let head = remote.repo();
    let lane = remote.lane().await;
    let exec = lane.exec.clone();
    let reply = remote.root.join("response.json");
    fs::remove_file(&reply).unwrap();
    mkfifo(&reply);
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let mut record = build(&head);
    record["status"] = "queued".into();
    record.as_object_mut().unwrap().remove("taking_tree");
    let name = format!("doc.builder.build.{ID}");
    hub.doc_create(&name, record).await.unwrap();
    let worker = Worker::new(lane);
    // Without a TEST slot the build would stay queued and never ask tree (hgl-ai#6137).
    let rules = player.connect("rules");
    let slots = json!({"builder":{"test_slots":{"host-a":{"demo":1}}}});
    rules.doc_create("doc.rules.rules", slots).await.unwrap();
    worker.follow_resources(hub.clone()).await.abort();
    let mut rows = hub.doc_watch(&name).await.unwrap();
    checkpoint("starting the worker");
    let mut ownership = match worker.start(hub.clone()).await {
        Ok(ownership) => ownership,
        Err(error) => {
            let_go(&reply, None).await;
            panic!("the worker did not start: {error:#}");
        }
    };
    // It opens once tree has the request for the checkout.
    checkpoint("waiting for tree to open the checkout response FIFO");
    let fifo = reply.clone();
    let open = move || fs::File::options().write(true).open(fifo).unwrap();
    let mut open = tokio::task::spawn_blocking(open);
    // Nothing else runs here, so a build that waits or has ended never gets to tree.
    let stuck = async {
        while let Some(row) = rows.next().await {
            let row = match row {
                Ok(d) => d.value,
                Err(error) => return error.to_string(),
            };
            let goes_on = matches!(row["status"].as_str(), Some("queued" | "running"));
            // The start looks at the checkouts first. Then it is this build's turn.
            let passes = |why: &str| {
                why.starts_with("waits until host-a has looked at its checkouts")
                    || why.starts_with("waits for its turn")
            };
            let waits = row["reason"].as_str().is_some_and(|why| !passes(why));
            if !goes_on || waits {
                return row.to_string();
            }
        }
        "the watch of its record ended".to_owned()
    };
    let asked = tokio::select! {
        asked = &mut open => asked.map_err(|error| format!("no FIFO to open: {error}")),
        ended = &mut ownership => Err(format!("the worker ended: {ended:?}")),
        row = stuck => Err(format!("the build does not ask tree: {row}")),
    };
    let asked = match asked {
        Ok(asked) => asked,
        Err(why) => {
            let_go(&reply, (!open.is_finished()).then_some(open)).await;
            panic!("{why}");
        }
    };
    checkpoint("checkout response FIFO opened");
    assert!(!exec.superseded());

    let owner = "doc.builder.owner.host-a";
    let old = hub.doc_get(owner).await.unwrap().unwrap();
    hub.doc_update(owner, json!({"epoch":i64::MAX}), old.revision)
        .await
        .unwrap();
    checkpoint("waiting for the ownership task to report takeover");
    let error = ownership.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "successor took over");
    // It ends the request, and refuses each later command of the former owner.
    checkpoint("taking over the remote root");
    drop(remote.ssh(i128::from(i64::MAX)));
    drop(asked);
    worker.quiesce();
    checkpoint("checkout response FIFO closed, waiting for the worker to drain");
    worker.drained().await;
    checkpoint("worker drained, checking the checkout and late notice");
    assert!(exec.superseded() && !remote.freed());
    let told = hub.doc_get("doc.builder.late.host-a").await.unwrap();
    assert!(told.is_some());
    checkpoint("waiting for remote shutdown");
    worker.shutdown_remote().await;
    checkpoint("remote shutdown finished");
}

/// Before the second try, and only then, the file is removed.
struct Repair(Option<PathBuf>);
impl Again for Repair {
    fn again(&mut self, _: &Cancel) -> bool {
        self.0.take().is_some_and(|fault| {
            fs::remove_file(fault).unwrap();
            true
        })
    }
}

/// hgl-ai#4038: the connection fails while the files are listed or copied.
#[test]
fn a_copy_that_the_connection_fails_is_tried_again() {
    let remote = Remote::new();
    let ssh = remote.unowned();
    let src = remote.place.join("src");
    fs::write(src.join("a.txt"), "whole").unwrap();
    let closed = src.join("closed.log");
    fs::write(&closed, "secret").unwrap();
    fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(0o0)).unwrap();
    let dir = remote.root.join("collected");
    let collect = |pattern: &str, again: &mut Repair| {
        let target = ArtifactTarget {
            dir: &dir,
            below: &[],
            kept: &[],
            spent: &mut Default::default(),
            seen: &mut Default::default(),
            limit: 256,
            again,
        };
        let cancel = Cancel::default();
        ssh.collect(
            &remote.workspace(),
            ".",
            &[pattern.into()],
            &[],
            target,
            &cancel,
        )
    };
    for (marker, part) in [
        ("down", "could not be listed"),
        ("copy-fails", "the remote copy"),
    ] {
        let marker = remote.root.join(marker);
        fs::write(&marker, "").unwrap();
        let got = collect("a.*", &mut Repair(None));
        assert_eq!((got.files.len(), got.left_out.len()), (0, 0));
        let why = got.fault().unwrap().to_string();
        assert!(why.contains(part), "{why}");
        let got = collect("a.*", &mut Repair(Some(marker)));
        assert_eq!(got.files, [dir.join("a.txt")]);
        assert_eq!(fs::read(&got.files[0]).unwrap(), b"whole");
        assert!(got.fault().is_none() && got.left_out.is_empty());
    }
    // The step made this one so. Root can read it.
    if fs::File::open(&closed).is_err() {
        let got = collect("closed.*", &mut Repair(None));
        assert_eq!(got.left_out, ["closed.log could not be opened"]);
        assert!(got.fault().is_none());
    }
}

/// hgl-ai#3009: a copy that a later one replaced was still charged once, and at its size.
#[test]
fn a_replaced_copy_is_charged_once_over_both_passes() {
    let remote = Remote::new();
    let ssh = remote.unowned();
    let src = remote.place.join("src");
    for (name, size) in [("a/report.bin", 1), ("b/report.bin", 140), ("notes.txt", 8)] {
        let file = src.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, vec![b'x'; size]).unwrap();
    }
    let dir = remote.root.join("collected");
    let mut spent = Spent::default();
    let mut collect = |names: &[&str], kept: &[PathBuf]| {
        let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
        let target = ArtifactTarget {
            dir: &dir,
            below: &[],
            kept,
            spent: &mut spent,
            seen: &mut Default::default(),
            limit: 256,
            again: &mut Repair(None),
        };
        ssh.collect(
            &remote.workspace(),
            ".",
            &names,
            &[],
            target,
            &Cancel::default(),
        )
    };
    let report = dir.join("report.bin");
    let first = collect(&["a/report.bin", "b/report.bin"], &[]).files;
    assert_eq!(first, [report.clone(), report]);
    let got = collect(&["notes.txt"], &first);
    assert_eq!(got.files, [dir.join("notes.txt")]);
    assert_eq!(got.left_out, Vec::<String>::new());
    // hgl-ai#3897: what does not fit, and what is no file, is named.
    fs::write(src.join("rest.bin"), [b'x'; 200]).unwrap();
    fs::create_dir(src.join("rest.dir")).unwrap();
    std::os::unix::fs::symlink("notes.txt", src.join("rest.link")).unwrap();
    let got = collect(&["rest.*", "none.*"], &[]);
    assert_eq!(got.files, Vec::<PathBuf>::new());
    assert_eq!(
        got.left_out,
        [
            "rest.bin (200): a step keeps 256 of artifacts (step_artifacts_mib), 149 used",
            "rest.dir is not a regular file",
            "rest.link is not a regular file",
        ]
    );
    assert_eq!((spent.files, spent.bytes), (3, 149));
}

/// hgl-ai#8610: of two files with one path below their roots, the second is left out.
#[test]
fn a_remote_file_with_the_path_of_another_one_is_left_out() {
    let remote = Remote::new();
    let ssh = remote.unowned();
    let ws = remote.workspace();
    for root in [&ws.src, &ws.build] {
        let bin = Path::new(root).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("tool"), root).unwrap();
    }
    let dir = remote.root.join("collected");
    let target = ArtifactTarget {
        dir: &dir,
        below: &[ws.src.clone(), ws.build.clone()],
        kept: &[],
        spent: &mut Default::default(),
        seen: &mut Default::default(),
        limit: 4096,
        again: &mut Repair(None),
    };
    let patterns = ["bin/*".to_owned(), format!("{}/bin/*", ws.build)];
    let got = ssh.collect(&ws, ".", &patterns, &[], target, &Cancel::default());
    assert_eq!(got.files, [dir.join("bin/tool")]);
    assert_eq!(
        got.left_out,
        ["tool has the path of another artifact, bin/tool"]
    );
    assert_eq!(fs::read(&got.files[0]).unwrap(), ws.src.as_bytes());
}

/// The background retry and the next build's preparation can free one build at a time. The
/// second must not clean a checkout that the next build already has.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_is_cleaned_once_before_the_next_build_has_it() {
    let remote = Remote::new();
    let head = remote.repo();
    let lane = remote.lane().await;
    lane.exec.set_owner(1, 1).unwrap();
    lane.exec.take_over(&Cancel::default()).unwrap();
    lane.take(&build(&head), &Cancel::default()).unwrap();
    let held = remote.root.join("cleanup-hangs");
    mkfifo(&held);
    // It keeps the cleanup waiting.
    let hold = fs::File::options().read(true).write(true).open(&held);
    let hold = hold.unwrap();
    std::thread::scope(|s| {
        let mut second = None;
        let (_, first) = remote.during(
            || lane.free(KEY, ID),
            |_, _| {
                let (waits, waiting) = std::sync::mpsc::channel();
                let lane = &lane;
                second =
                    Some(s.spawn(move || lane.free_told(KEY, ID, move || waits.send(()).unwrap())));
                // It has found the checkout held by the first.
                waiting.recv().unwrap();
                let early = remote.freed();
                fs::remove_file(&held).unwrap();
                drop(hold);
                assert!(!early);
            },
        );
        assert!(first.unwrap());
        assert!(second.unwrap().join().unwrap().unwrap());
    });
    let cleanups = fs::read_to_string(remote.root.join("cleanups")).unwrap();
    assert_eq!(cleanups.lines().count(), 1);
    lane.disconnect().await;
}

#[test]
#[should_panic(expected = "no command started: \"refused\"")]
fn a_command_that_does_not_start_fails_its_test() {
    Remote::new().during(|| "refused", |_, _| {});
}

/// hgl-ai#3302: the scope waited for a command that nothing ended.
#[test]
#[should_panic(expected = "no command started: other words here")]
fn a_command_that_does_not_name_itself_is_ended() {
    let remote = Remote::new();
    let script = format!(
        "echo other words here > {}; read -r _ < {}",
        remote.path("started"),
        remote.path("never")
    );
    let live = || Command::new("/bin/sh").args(["-c", &script]).status();
    let _ = remote.during(live, |_, _| {});
}

/// hgl-ai#3302: a child that another test had forked held the pipe of the first command.
#[test]
fn a_result_left_in_a_held_pipe_is_not_the_next_commands() {
    let remote = Remote::new();
    let mut held = vec![];
    for nonce in [new_nonce(), new_nonce()] {
        let live = || {
            let mut live = Command::new("/bin/sh");
            live.args(["-c", &remote.blocked()]);
            live.env("HGL_AI_RECORD", &nonce).status().unwrap()
        };
        let (named, _) = remote.during(live, |nonce, _| {
            let mut both = fs::File::options();
            let pipe = both.read(true).write(true).open(remote.path("started"));
            held.push(pipe.unwrap());
            hgl_ai_builder::container::kill_carriers(nonce);
        });
        assert_eq!(named, nonce);
    }
}

#[test]
#[should_panic(expected = "a failed check")]
fn a_failed_check_ends_the_command_that_its_test_waits_for() {
    let remote = Remote::new();
    let nonce = new_nonce();
    let live = || {
        let mut live = Command::new("/bin/sh");
        live.args(["-c", &remote.blocked()]);
        live.env("HGL_AI_RECORD", &nonce);
        live.status()
    };
    let _ = remote.during(live, |_, _| panic!("a failed check"));
}

/// hgl-ai#3015: the first start ran on a clock that was two hours fast.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_after_the_clock_went_back_takes_the_remote_over() {
    let remote = Remote::new();
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let first = remote.lane().await;
    let old = first.exec.clone();
    let first = Worker::new(first);
    let ended = first.start(hub.clone()).await.unwrap();
    old.clean_all(&Default::default()).unwrap();

    player
        .clock
        .set(player.clock.now() - chrono::Duration::hours(2));
    let second = remote.lane().await;
    let new = second.exec.clone();
    let second = Worker::new(second);
    let running = second.start(hub.clone()).await.unwrap();
    new.clean_all(&Default::default()).unwrap();
    assert!(old.clean_all(&Default::default()).is_err());
    ended.await.unwrap().unwrap_err();
    running.abort();
    first.shutdown_remote().await;
    second.shutdown_remote().await;
}

/// hgl-ai#3209: the hub has lost the owner's record too, so only the remote knows its epoch.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_on_a_rebuilt_hub_takes_over_from_an_owner_ahead_of_the_clock() {
    let remote = Remote::new();
    let examples = examples::Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let hub = player.connect("builder");
    let ahead = player.clock.now() + chrono::Duration::hours(2);
    let ahead = ahead.timestamp_nanos_opt().unwrap();
    let old = remote.ssh(ahead.into());
    let worker = Worker::new(remote.lane().await);
    let running = worker.start(hub.clone()).await.unwrap();
    let owner = hub.doc_get("doc.builder.owner.host-a").await.unwrap();
    assert_eq!(owner.unwrap().value["epoch"], ahead + 1);
    assert!(old.clean_all(&Default::default()).is_err());
    running.abort();
    worker.shutdown_remote().await;
}

/// hgl-ai#3016: what a power loss can leave of a former owner's record.
#[test]
fn a_start_drains_a_record_that_is_empty_or_cut_off() {
    let remote = Remote::new();
    drop(remote.ssh(1));
    let dir = remote.root.join("records/1.1");
    fs::create_dir_all(&dir).unwrap();
    let (empty, cut) = (new_nonce(), new_nonce());
    let (empty, cut) = (empty.as_str(), cut.as_str());
    let record = |nonce: &str| dir.join(format!("{nonce}.json"));
    fs::write(record(empty), "").unwrap();
    fs::write(record(cut), "{\"nonce\":\"f123").unwrap();
    // One of the two commands still runs.
    let live = || {
        let mut live = Command::new("/bin/sh");
        live.args(["-c", &remote.blocked()]);
        live.env("HGL_AI_RECORD", cut).status().unwrap()
    };
    let ssh = remote.unowned();
    ssh.set_owner(2, 1).unwrap();
    let (_, ended) = remote.during(live, |nonce, _| {
        assert_eq!(nonce, cut);
        let found = ssh.take_over(&Cancel::default()).unwrap();
        assert_eq!((found.records, found.killed), (2, 1));
    });
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(ended.signal(), Some(libc::SIGKILL));
    assert!(!dir.exists());

    // A name that is no nonce proves nothing: the error says which file it is.
    let dir = remote.root.join("records/2.1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("other.json"), "").unwrap();
    let ssh = remote.unowned();
    ssh.set_owner(3, 1).unwrap();
    let Err(HostError::Failed(why)) = ssh.take_over(&Cancel::default()) else {
        panic!("took over")
    };
    assert!(
        why.contains(dir.join("other.json").to_str().unwrap()),
        "{why}"
    );
}

#[test]
fn an_own_record_that_names_no_session_does_not_keep_its_checkout() {
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    for text in ["", "{\"nonce\":", "{}", "null"] {
        let mut leads = false;
        let (nonce, _) = remote.step(&ssh, |nonce, pid, _| {
            let record = remote.root.join(format!("records/1.1/{nonce}.json"));
            assert!(record.is_file());
            fs::write(record, text).unwrap();
            // The wrapper can be found before it has started its command.
            let leader = stat(pid, 3);
            leads = nonce_carriers(nonce).iter().any(|p| p.pid() == leader);
            kill_waiting_helper(pid);
        });
        assert!(leads && runs(&nonce), "{text}");
        ssh.settle(None).unwrap();
        assert!(!runs(&nonce), "{text}");
    }
}

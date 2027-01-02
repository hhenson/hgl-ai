#[cfg(all(test, feature = "integration"))]
#[test]
fn remote_requires_healthy_commands_and_runs_checks_through_cap_in_the_given_tree() {
    use crate::exec::Lines;
    use serde_json::{Value, json};
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote root");
    let proxy = tmp.path().join("proxy");
    fs::create_dir_all(&remote).unwrap();
    fs::create_dir_all(&proxy).unwrap();
    let support = Path::new("tests/support").canonicalize().unwrap();
    let program = |name: &str| {
        let path = remote.join(name);
        std::os::unix::fs::symlink(support.join(name), &path).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let tree = program("tree");
    let checks = program("checks");
    let cap = program("cap");
    let root = remote.to_str().unwrap();
    let conn = Conn::direct(
        "host-a",
        root,
        support.join("fake-ssh"),
        &proxy,
        Dialect::Posix,
    )
    .unwrap();
    assert!(conn.check());
    let ssh = Ssh::new(
        Platform::Linux,
        Dialect::Posix,
        root,
        Default::default(),
        conn,
    )
    .with_cap(&cap);
    let missing = ssh.check_commands(&tree, "/missing/checks").unwrap_err();
    assert!(missing.to_string().ends_with("failed for checks"));
    ssh.check_commands(&tree, &checks).unwrap();
    let digest = |path: &Path| {
        hex::encode(sha2::Digest::finalize(
            <sha2::Sha256 as sha2::Digest>::new_with_prefix(fs::read(path).unwrap()),
        ))
    };
    let (sum, version) = ssh.inspect_program(&checks).unwrap();
    assert_eq!(sum, digest(Path::new(&checks)));
    assert_eq!(version.as_deref(), Some("1"));
    assert!(ssh.inspect_program("/missing/checks").is_err());
    // A failed check of its health: the version is known, and it is not taken into service.
    let failing = remote.join("failing");
    let says = json!({"unit":"checks","version":"2","checks":[]});
    crate::program::executable(&failing, &format!("#!/bin/sh\necho '{says}'\nexit 1\n"));
    let failing_path = failing.to_str().unwrap();
    assert_eq!(ssh.version(failing_path).as_deref(), Some("2"));
    assert_eq!(
        ssh.inspect_program(failing_path).unwrap(),
        (digest(&failing), Some("2".into()))
    );
    assert!(ssh.check_commands(&tree, failing_path).is_err());
    assert!(fs::read_dir(&remote).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("checks-")
    }));
    // The copy stays as it is while the program is written in place.
    let source = remote.join("source");
    let dir = remote.join("copies");
    let copy = || ssh.copy_program(source.to_str().unwrap(), dir.to_str().unwrap(), "checks");
    fs::write(&source, "first").unwrap();
    let sum = copy().unwrap();
    assert_eq!(sum, digest(&source));
    fs::write(&source, "second").unwrap();
    assert_eq!(fs::read(dir.join("checks")).unwrap(), b"first");
    assert_ne!(copy().unwrap(), sum);
    fs::remove_file(&source).unwrap();
    assert!(copy().is_err());

    let id = "20261218-163500-4c2a25";
    let key = "host-a=demo=31=gate";
    let request = json!({"user":{"kind":"build","build":id},"task":{"repo":"demo","issue":31},
        "purpose":"gate","merge":{"head":"1".repeat(40),"base":"2".repeat(40)}});
    let dir = remote.join("demo-gate");
    // Tree's layout: a linked worktree of the shared clone.
    let clone = remote.join("clones/demo");
    fs::create_dir_all(&clone).unwrap();
    let git = crate::integration::git;
    git(&clone, &["init", "--quiet", "--bare"]);
    let empty = git(&clone, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&clone, &["commit-tree", "-m", "empty", &empty]);
    let src = dir.join("src");
    let add = ["worktree", "add", "--quiet", "--detach"];
    git(
        &clone,
        &[&add[..], &[src.to_str().unwrap(), &commit]].concat(),
    );
    let grants = remote.join("cap.grants");
    let ssh = ssh.with_checks(&checks);
    fs::write(&grants, "").unwrap();
    fs::write(
        remote.join("response.json"),
        json!({"key":key,"dir":dir}).to_string(),
    )
    .unwrap();
    let result = ssh
        .unit_command("tree", &tree, "copy", &[], Some(&request))
        .unwrap();
    assert!(result.ok, "{}", result.stderr);
    let result: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(remote.join("copy.json")).unwrap()).unwrap(),
        request
    );
    let place = result["dir"].as_str().unwrap();
    let ws = Workspace {
        src: format!("{place}/src"),
        tmp: format!("{place}/tmp/{id}"),
        build: format!("{place}/build"),
        job: Some(place.into()),
        clone: None,
        base_sha: None,
        slot: true,
    };
    ssh.prepare_tree(&ws.build, &ws.tmp).unwrap();
    // One remote command reads many lines, and one asks for many changes (hgl-ai#8061).
    let read = |args: &[&str], lines: Lines<'_>| {
        let out = ssh.git_input(&ws.src, args, lines).unwrap();
        (out.ok, out.stdout)
    };
    let objects = format!("{commit}\n{empty}");
    let types = read(
        &["cat-file", "--batch-check=%(objecttype)"],
        Lines::Read(&objects),
    );
    assert_eq!(types, (true, "commit\ntree\n".into()));
    let each = format!("-t {commit}\n-t {empty}\n");
    let types = read(&["cat-file"], Lines::Each(&each));
    assert_eq!(types, (true, "commit\ntree\n".into()));
    // One that fails is the end.
    let each = format!("-t {commit}\n-t missing\n-t {empty}\n");
    let types = read(&["cat-file"], Lines::Each(&each));
    assert_eq!(types, (false, "commit\n".into()));
    let change = |path: &str| json!({"base":{},"tree":{path:"after"}});
    let changes = format!("{}\n{}\n", change("kit/a"), change("units/b/a"));
    let asked = ssh.checks_each(&checks, &changes).unwrap();
    assert!(asked.ok);
    assert_eq!(
        asked.stdout,
        "{\"areas\":[\"kit\"],\"findings\":[]}\n\u{0}0\u{0}\
         {\"areas\":[\"units/b\"],\"findings\":[]}\n\u{0}0\u{0}"
    );
    // A request of the largest size arrives as it is, also before another one.
    let size = remote.join("size");
    crate::program::executable(&size, "#!/bin/sh\nwc -c | tr -d ' '\n");
    let most = hgl_ai_kit::command::MAX_REQUEST_BYTES;
    let empty_change = change("").to_string().len();
    let largest = change(&"a".repeat(most - empty_change)).to_string();
    let asked = ssh
        .checks_each(size.to_str().unwrap(), &format!("{largest}\n{{}}\n"))
        .unwrap();
    assert!(asked.ok);
    assert_eq!(asked.stdout, format!("{most}\n\00\02\n\00\0"));
    // What a step left in the Cargo home goes, and no link of it is followed.
    let (home, kept) = (dir.join("build/cargo-home"), remote.join("kept"));
    let renew = || {
        let left = ["config.toml", "bin", "registry/src"];
        ssh.renew_cargo_home(home.to_str().unwrap(), &left).unwrap();
        assert!(kept.join("src/own").exists());
        assert!(home.symlink_metadata().unwrap().is_dir());
    };
    fs::create_dir_all(kept.join("src")).unwrap();
    fs::write(kept.join("src/own"), "").unwrap();
    std::os::unix::fs::symlink(&kept, &home).unwrap();
    renew();
    std::os::unix::fs::symlink(&kept, home.join("registry")).unwrap();
    fs::create_dir(home.join("bin")).unwrap();
    fs::write(home.join("config.toml"), "").unwrap();
    renew();
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    fs::create_dir_all(home.join("registry/cache")).unwrap();
    std::os::unix::fs::symlink(kept.join("src"), home.join("registry/src")).unwrap();
    renew();
    assert_eq!(fs::read_dir(home.join("registry")).unwrap().count(), 1);
    let runner_path = dir.join("build/runner-path");
    let cap_wrapper = remote.join("observe-cap");
    fs::write(
        &cap_wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$TMPDIR\" > {} || exit 1\nexec {} \"$@\"\n",
            Dialect::Posix.quote(runner_path.to_str().unwrap()),
            Dialect::Posix.quote(&cap),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&cap_wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let ssh = ssh.with_cap(cap_wrapper.to_str().unwrap());
    let log = proxy.join("step.log");
    let step = StepSpec {
        name: "checks-units".into(),
        script: format!(
            "printf '%s\\n' \"$TMPDIR\" > \"$HGL_AI_BUILD_DIR/recipe-path\"\n\
             echo '{{\"cap\":\"result\"}}' >&2\n{} units",
            Dialect::Posix.quote(&checks)
        ),
        cwd: ".".into(),
        env: crate::driver::build_env(id, &ws),
        scratch: Some(ws.tmp.clone()),
        time: Duration::from_secs(60),
        mem_bytes: 1 << 30,
        address_limit: false,
        pooled: false,
        macos_debug: false,
        cargo: None,
        track_profile: false,
        cxx_seed: None,
        limit_slice: false,
        slice: None,
    };
    let run = ssh.run_step(&ws, &step, &log, &Cancel::default());
    assert_eq!(
        run.exit,
        Some(0),
        "{run:?} {}",
        fs::read_to_string(&log).unwrap()
    );
    assert_eq!(run.cap, Some(step.mem_bytes));
    let runner = fs::read_to_string(runner_path).unwrap();
    let runner = Path::new(runner.trim());
    let scratch = Path::new(&ws.tmp).canonicalize().unwrap();
    assert_eq!(runner.parent(), Some(scratch.as_path()));
    assert!(
        runner
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".step-runner-")
    );
    assert!(!runner.exists());
    let recipe = fs::read_to_string(dir.join("build/recipe-path")).unwrap();
    assert_eq!(Path::new(recipe.trim()).canonicalize().unwrap(), scratch);
    assert_eq!(
        fs::read_to_string(dir.join("build/checked")).unwrap(),
        "units\n"
    );
    let programs = format!(
        "{}\n{}\n",
        remote.canonicalize().unwrap().display(),
        support.display()
    );
    let clone = clone.canonicalize().unwrap();
    let src = src.canonicalize().unwrap();
    assert_eq!(
        fs::read_to_string(&grants).unwrap(),
        format!("{}\n{}\n{programs}", src.display(), clone.display())
    );
    // Only tree's clone, with a registration that names this checkout, is granted.
    let pointer = src.join(".git");
    let own = fs::read_to_string(&pointer).unwrap();
    let registration = PathBuf::from(own.trim_end().strip_prefix("gitdir: ").unwrap());
    let other = remote.join("other");
    let foreign = remote.join("clones/foreign");
    for repo in [&other, &foreign] {
        fs::create_dir(repo).unwrap();
        git(repo, &["init", "--quiet", "--bare"]);
    }
    let empty = git(&foreign, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&foreign, &["commit-tree", "-m", "empty", &empty]);
    let theirs = remote.join("foreign-gate/src");
    git(
        &foreign,
        &[&add[..], &[theirs.to_str().unwrap(), &commit]].concat(),
    );
    let theirs = fs::read_to_string(theirs.join(".git")).unwrap();
    let granted = |what: &str| {
        fs::write(&grants, "").unwrap();
        let run = ssh.run_step(&ws, &step, &log, &Cancel::default());
        assert_eq!(run.exit, Some(0), "{what}: {run:?}");
        let text = fs::read_to_string(&grants).unwrap();
        let rest = text.strip_prefix(&format!("{}\n", src.display())).unwrap();
        rest.strip_suffix(&programs).unwrap().to_owned()
    };
    for (what, text) in [
        (
            "another repository",
            format!("gitdir: {}\n", other.display()),
        ),
        ("another clone", format!("gitdir: {}\n", foreign.display())),
        ("another clone's checkout", theirs),
        ("no pointer", String::new()),
    ] {
        fs::write(&pointer, text).unwrap();
        assert_eq!(granted(what), "", "{what}");
    }
    fs::write(&pointer, &own).unwrap();
    for (name, text) in [
        ("gitdir", format!("{}\n", dir.join("moved/.git").display())),
        ("commondir", format!("{}\n", foreign.display())),
    ] {
        let file = registration.join(name);
        let saved = fs::read(&file).unwrap();
        fs::write(&file, text).unwrap();
        assert_eq!(granted(name), "", "{name}");
        fs::write(&file, saved).unwrap();
    }
    assert_eq!(granted("restored"), format!("{}\n", clone.display()));
    let commands = fs::read_to_string(remote.join("log")).unwrap();
    assert!(commands.contains("--profile build") && commands.contains("--no-address-limit"));
    assert!(!commands.contains(proxy.to_str().unwrap()));
    ssh.cleanup(&ws).unwrap();
    assert!(dir.join("src").exists() && !Path::new(&ws.tmp).exists());
}

#[cfg(all(test, feature = "integration", target_os = "linux"))]
#[test]
fn recorded_inspect_program_cleans_up_after_cancellation_and_retains_failed_removals() {
    use crate::exec::{BUILD_STOP, BuildStop};
    use crate::remote::Remote;
    use std::fs;
    let remote = Remote::new();
    let ssh = remote.ssh(1);
    let never = remote.root.join("never");
    let checks_dirs = || {
        fs::read_dir(&remote.root)
            .unwrap()
            .filter_map(|e| {
                let entry = e.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                (entry.file_type().unwrap().is_dir() && name.starts_with("checks-")).then_some(name)
            })
            .collect::<Vec<_>>()
    };
    let make_checks = |name: &str, started: &Path| {
        let path = remote.root.join(name);
        crate::program::executable(
            &path,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = health ]; then echo started > {}; cat < {}; fi\n",
                Dialect::Posix.quote(started.to_str().unwrap()),
                Dialect::Posix.quote(never.to_str().unwrap()),
            ),
        );
        path.to_str().unwrap().to_owned()
    };

    // Cancelling a recorded lookup after copying stops health and removes work_dir/checks-*
    // independently of the cancelled build stop.
    let started = remote.root.join("started-1");
    let checks = make_checks("prog-1", &started);
    let build = BuildStop::default();
    let (line, res) = crate::integration::during(
        &started,
        || BUILD_STOP.sync_scope(build.clone(), || ssh.inspect_program(&checks)),
        |_| {
            assert_eq!(checks_dirs().len(), 1);
            build.stop.cancel();
        },
    );
    assert_eq!(line, "started");
    assert!(res.is_err(), "{res:?}");
    assert!(checks_dirs().is_empty(), "{:?}", checks_dirs());
    assert!(!ssh.unsettled());

    // When cleanup fails after copying (host unreachable), both the unsettled writer and the
    // scratch directory stay queued and settle removes the directory after stopping the writer.
    let started2 = remote.root.join("started-2");
    let checks2 = make_checks("prog-2", &started2);
    let build2 = BuildStop::default();
    let (line, res) = crate::integration::during(
        &started2,
        || BUILD_STOP.sync_scope(build2.clone(), || ssh.inspect_program(&checks2)),
        |_| {
            assert_eq!(checks_dirs().len(), 1);
            ssh.conn().mark_down("lost");
            build2.stop.cancel();
        },
    );
    assert_eq!(line, "started");
    assert!(res.is_err(), "{res:?}");
    assert_eq!(checks_dirs().len(), 1);
    assert!(ssh.unsettled());

    assert!(ssh.conn().check());
    ssh.settle(None).unwrap();
    assert!(checks_dirs().is_empty(), "{:?}", checks_dirs());
    assert!(!ssh.unsettled());
}

#[cfg(all(test, feature = "integration", target_os = "linux"))]
fn init_checks_repo(src: &Path, commits: &[&str]) -> Vec<String> {
    use std::fs;
    let git = crate::integration::git;
    git(src, &["init", "--quiet"]);
    git(src, &["config", "user.email", "test@example.com"]);
    git(src, &["config", "user.name", "Test"]);
    fs::create_dir_all(src.join("units/checks/src")).unwrap();
    commits
        .iter()
        .map(|body| {
            fs::write(src.join("units/checks/src/rules.txt"), body).unwrap();
            git(src, &["add", "."]);
            git(src, &["commit", "--quiet", "-m", "checks"]);
            git(src, &["rev-parse", "HEAD"])
        })
        .collect()
}

#[cfg(all(test, feature = "integration", target_os = "linux"))]
async fn remote_judge_lane(
    remote: &crate::remote::Remote,
    build: &str,
    version: &str,
    landed_text: &str,
    installed_text: &str,
) -> (crate::lane::Lane, crate::lane::Landed, PathBuf) {
    use crate::{
        lane::{Landed, Lane},
        unit::HOME,
    };
    use std::fs;

    let bin = remote.root.join("ssh-bin");
    fs::create_dir_all(&bin).unwrap();
    let ssh_bin = bin.join("session-ssh");
    std::os::unix::fs::symlink(crate::remote::support("session-ssh"), &ssh_bin).unwrap();
    crate::program::executable(
        &bin.join("scp"),
        "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\ncp -- \"$1\" \"${2#*:}\"\n",
    );
    let ssh = Arc::new(remote.ssh_program(1, ssh_bin));
    let mut cfg = remote.settings();
    cfg.judge_repository = Some(HOME.into());
    let remote_cfg = cfg.remote.take();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.cfg.remote = remote_cfg;
    lane.exec = ssh.clone();
    let lane = lane.proxy_of(ssh);

    let landed = Landed {
        version: version.into(),
        build: build.into(),
    };
    let packed = lane
        .cfg
        .root
        .join("artifacts")
        .join(build)
        .join("pack/bin/hgl-ai-checks");
    fs::create_dir_all(packed.parent().unwrap()).unwrap();
    crate::program::executable(&packed, landed_text);

    // Replace the checks symlink with a real installed file.
    let installed = remote.root.join("checks");
    fs::remove_file(&installed).unwrap();
    crate::program::executable(&installed, installed_text);
    (lane, landed, installed)
}

/// hgl-ai#8601: a lost SSH copy reply with a live delayed copy must not fall back to uploading
/// a competing landed artifact into the same judge directory.
#[cfg(all(test, feature = "integration", target_os = "linux"))]
#[tokio::test]
async fn lost_copy_reply_with_delayed_copy_does_not_fall_back_to_competing_artifact() {
    use crate::{
        exec::JUDGE_DIR,
        remote::{Remote, mkfifo},
        unit::HOME,
    };
    use std::{
        fs,
        io::{BufRead as _, BufReader},
        process::Command,
    };
    let remote = Remote::new();
    let main = init_checks_repo(&remote.place.join("src"), &["rule\n"])
        .pop()
        .unwrap();
    let landed_text = "#!/bin/sh\necho landed\n";
    let (lane, landed, installed) = remote_judge_lane(
        &remote,
        "20261218-163500-4c2a30",
        &main,
        landed_text,
        "#!/bin/sh\necho installed\n",
    )
    .await;

    // Wrap `cp` so the copy blocks after starting, while session-ssh drops the reply (exit 255)
    // and leaves the remote session running while the connection still answers.
    let real_cp = String::from_utf8(
        Command::new("/bin/sh")
            .args(["-c", "command -v cp"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let real_cp = real_cp.trim();
    let started = remote.root.join("copy-started");
    let release = remote.root.join("copy-release");
    mkfifo(&started);
    mkfifo(&release);
    let _hold_started = fs::File::options()
        .read(true)
        .write(true)
        .open(&started)
        .unwrap();
    let events = fs::File::open(&started).unwrap();
    let tools = remote.root.join("step-cleanup-tools");
    fs::create_dir_all(&tools).unwrap();
    crate::program::executable(
        &tools.join("cp"),
        &format!(
            "#!/bin/sh\necho started > {}\nread -r _ < {}\nexec {} \"$@\"\n",
            Dialect::Posix.quote(started.to_str().unwrap()),
            Dialect::Posix.quote(release.to_str().unwrap()),
            Dialect::Posix.quote(real_cp),
        ),
    );
    fs::write(remote.root.join("copy-reply-lost"), "").unwrap();

    let ws = remote.workspace();
    let judge_dir = format!("{}/{JUDGE_DIR}", ws.tmp);
    let judge_copy = Path::new(&judge_dir).join("hgl-ai-checks");

    let err = lane
        .judge(HOME, &ws, &main, std::slice::from_ref(&landed))
        .err()
        .expect("lost copy reply must fail instead of falling back");
    assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");
    assert!(lane.exec.unsettled());

    // Confirm the delayed copy is still live in its recorded session and nothing was uploaded.
    // If the detached command exits before reaching `cp`, session-ssh writes `exited <code>`
    // to the same FIFO so this read never hangs.
    let mut line = String::new();
    BufReader::new(events).read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "started");
    assert!(!judge_copy.exists());

    // Settling the judge directory kills the delayed copy cleanly.
    lane.exec.settle(Some(&judge_dir)).unwrap();
    assert!(!lane.exec.unsettled());
    assert!(!judge_copy.exists());

    // Once the installed file is genuinely absent (clean non-zero exit), the competing
    // landed artifact is selected and uploaded cleanly.
    fs::remove_file(remote.root.join("copy-reply-lost")).unwrap();
    fs::remove_dir_all(&tools).unwrap();
    fs::remove_file(&installed).unwrap();
    let (judge, seen) = lane
        .judge(HOME, &ws, &main, std::slice::from_ref(&landed))
        .unwrap()
        .unwrap();
    assert_eq!(judge.program.as_ref(), Some(&landed));
    assert_eq!(judge.outdated, None);
    assert!(seen.is_none());
    assert_eq!(fs::read_to_string(&judge_copy).unwrap(), landed_text);
}

/// hgl-ai#8806: a failed checks snapshot (SSH `sha256sum` exit 1, SSH copy failure on an
/// existing path, or local launcher `cp` failure on an existing path) must not be treated
/// as absence of the installed program and fall back to an older landed artifact.
#[cfg(all(test, feature = "integration", target_os = "linux"))]
#[tokio::test]
async fn failed_checks_snapshot_does_not_fall_back_to_older_artifact() {
    use crate::{
        cap::Method,
        exec::{JUDGE_DIR, local::Local},
        git::Git,
        lane::Lane,
        remote::Remote,
        unit::HOME,
    };
    use std::fs;

    let remote = Remote::new();
    let commits = init_checks_repo(&remote.place.join("src"), &["old\n", "new\n"]);
    let (older, main) = (&commits[0], &commits[1]);
    let build = "20261218-163500-4c2a31";
    let landed_text = "#!/bin/sh\necho older-landed\n";
    let installed_text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then echo '{{\"unit\":\"checks\",\"version\":\"1 ({main:.12})\",\"checks\":[]}}'; exit 0; fi\n"
    );
    let (lane, landed, installed) =
        remote_judge_lane(&remote, build, older, landed_text, &installed_text).await;

    let ws = remote.workspace();
    let judge_copy = Path::new(&format!("{}/{JUDGE_DIR}", ws.tmp)).join("hgl-ai-checks");

    // 1a. SSH: `cp` succeeds, but `sha256sum` exits 1. Must fail rather than pick older landed.
    let tools = remote.root.join("step-cleanup-tools");
    fs::create_dir_all(&tools).unwrap();
    crate::program::executable(&tools.join("sha256sum"), "#!/bin/sh\nexit 1\n");
    let err = lane
        .judge(HOME, &ws, main, std::slice::from_ref(&landed))
        .err()
        .expect("SSH sha256sum failure must not fall back to an older landed artifact");
    assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");
    fs::remove_dir_all(&tools).unwrap();

    // 1b. SSH: `cp` fails on an existing path (a directory). Must fail rather than fall back.
    fs::remove_file(&installed).unwrap();
    fs::create_dir(&installed).unwrap();
    let err = lane
        .judge(HOME, &ws, main, std::slice::from_ref(&landed))
        .err()
        .expect("SSH copy failure on an existing path must not fall back to an older artifact");
    assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");

    // 1c. SSH: `checks` is a symlink whose target lies inside an unreadable directory
    // (`EACCES`), or a symlink loop (`ELOOP`). Must fail rather than classify as absent.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let locked = remote.root.join("locked-checks");
        fs::create_dir(&locked).unwrap();
        let target = locked.join("hgl-ai-checks");
        crate::program::executable(&target, &installed_text);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::remove_dir(&installed).unwrap();
        std::os::unix::fs::symlink(&target, &installed).unwrap();
        let res = lane.judge(HOME, &ws, main, std::slice::from_ref(&landed));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let err = res
            .err()
            .expect("SSH symlink to unreadable target must not fall back to an older artifact");
        assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");

        fs::remove_file(&installed).unwrap();
        std::os::unix::fs::symlink(&installed, &installed).unwrap();
        let err = lane
            .judge(HOME, &ws, main, std::slice::from_ref(&landed))
            .err()
            .expect("SSH symlink loop must not fall back to an older artifact");
        assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");
        fs::remove_file(&installed).unwrap();
    }

    // 1d. SSH: once genuinely absent, the older landed artifact is chosen.
    let (judge, seen) = lane
        .judge(HOME, &ws, main, std::slice::from_ref(&landed))
        .unwrap()
        .unwrap();
    assert_eq!(judge.program.as_ref(), Some(&landed));
    assert_eq!(judge.outdated.as_deref(), Some(main.as_str()));
    assert!(seen.is_none());
    assert_eq!(fs::read_to_string(&judge_copy).unwrap(), landed_text);

    // 2. Local launcher: `cp` fails on an existing path (a directory). Must fail rather than
    // fall back to an older landed artifact; genuine absence still falls back.
    let local_root = remote.root.join("local-lane");
    fs::create_dir_all(&local_root).unwrap();
    let local_installed = local_root.join("checks-dir");
    fs::create_dir(&local_installed).unwrap();
    let mut local_cfg = remote.settings();
    local_cfg.remote = None;
    local_cfg.root = local_root.clone();
    local_cfg.checks = local_installed.clone();
    local_cfg.judge_repository = Some(HOME.into());
    let local_exec = Arc::new(
        Local::new(local_root.clone(), Default::default(), Git::default())
            .recorded_with(Method::Rlimit)
            .unwrap(),
    );
    let mut local_lane = Lane::for_shell(local_cfg).await.unwrap();
    local_lane.exec = local_exec;
    let local_packed = local_root
        .join("artifacts")
        .join(build)
        .join("pack/bin/hgl-ai-checks");
    fs::create_dir_all(local_packed.parent().unwrap()).unwrap();
    crate::program::executable(&local_packed, landed_text);
    let local_tmp = local_root.join("tmp");
    fs::create_dir_all(&local_tmp).unwrap();
    let local_ws = Workspace {
        src: ws.src.clone(),
        tmp: local_tmp.to_str().unwrap().to_owned(),
        build: local_root.join("build").to_str().unwrap().to_owned(),
        job: None,
        clone: None,
        base_sha: None,
        slot: true,
    };

    let err = local_lane
        .judge(HOME, &local_ws, main, std::slice::from_ref(&landed))
        .err()
        .expect("local launcher copy failure on an existing path must not fall back");
    assert!(!err.is::<crate::lane::WrongTarget>(), "{err:#}");

    fs::remove_dir(&local_installed).unwrap();
    let (judge, seen) = local_lane
        .judge(HOME, &local_ws, main, std::slice::from_ref(&landed))
        .unwrap()
        .unwrap();
    assert_eq!(judge.program.as_ref(), Some(&landed));
    assert_eq!(judge.outdated.as_deref(), Some(main.as_str()));
    assert!(seen.is_none());
}

//! The `seat`, `tree` and `bridge` commands, run as the binary. The bridge test runs
//! against a live `nats-server -js` (skipped in the unit tier, failed in the integration
//! tier when absent from `PATH`) with a fake `codex` first on `PATH` and a local bare
//! "remote".

#![cfg(feature = "integration-tests")]

use std::path::{Path, PathBuf};
#[cfg(feature = "integration-tests")]
use std::process::Child;
use std::process::{Command, Output, Stdio};
use std::time::Duration;
#[cfg(feature = "integration-tests")]
use std::time::Instant;

use async_nats::jetstream::{self, kv};
use futures::StreamExt;
use hgl_ai_config::Config;
#[cfg(feature = "integration-tests")]
use hgl_ai_config::{Binding, SeatConfig};
#[cfg(feature = "integration-tests")]
use hgl_ai_proto::{Kind, Note, Role, Tier};
use hgl_ai_proto::{Runtime, Seat, TaskKey};
use hgl_ai_tree::testing::{git, remote};
use hgl_ai_tree::{Create, Trees};

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/handover.rs"]
mod handover;

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/isolation.rs"]
mod isolation;

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/precheck.rs"]
mod precheck;

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/relabel.rs"]
mod relabel;

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/sequence.rs"]
mod sequence;

#[cfg(feature = "integration-tests")]
#[path = "bridge_cli/review_recipe.rs"]
mod review_recipe;

#[path = "bridge_cli/work.rs"]
mod work;

/// A scratch directory under cargo's target tmp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        // A process-wide counter keeps concurrent tests apart (hgl-ai#306): a
        // wall-clock stamp and the pid can coincide for two tests in the same tick.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "bridge-cli-{tag}-{}-{stamp}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hgl(config: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hgl-ai"));
    c.arg("--config")
        .arg(config)
        .args(args)
        .env("XDG_CONFIG_HOME", config.parent().unwrap().join("xdg"))
        .env("OPENAI_API_KEY", "fixture")
        .env("ANTHROPIC_API_KEY", "fixture")
        .env("GH_TOKEN", "fixture")
        .env_remove("HGL_AI_SEAT")
        .env_remove("HGL_AI_CONFIG")
        .env_remove("HGL_AI_HUB_CREDENTIAL")
        // These tests are the tool outside a bridge turn, even when the suite runs inside
        // one (hgl-ai#475).
        .env_remove("HGL_AI_TURN")
        .env_remove("HGL_AI_NOTE_ENDPOINT")
        .env_remove("HGL_AI_NOTE_TOKEN")
        .env_remove("HGL_AI_TASK_DIR")
        .env_remove("HGL_AI_ROLE")
        .env("CODEX_HOME", codex_home(config.parent().unwrap()))
        .env("HGL_AI_USAGE_CLAUDE", config.with_extension("claude-usage"))
        .env("HGL_AI_USAGE_AGY", config.with_extension("agy-usage"))
        .env(hgl_ai_config::install::TEST_BUNDLED_PROFILE, "1")
        .stdin(Stdio::null());
    c
}

/// [`Trees::new`] without the host's install profile (hgl-ai#1871).
fn trees_of(cfg: &Config, git: hgl_ai_tree::Git) -> Trees {
    let layout = hgl_ai_tree::Layout::new(cfg.work_root().unwrap()).unwrap();
    Trees::with(layout, &cfg.host, &cfg.github, git)
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A configuration in `dir`: work root, data dir, and clone URLs pointing into it. The
/// free-disk gate is off, so the result does not depend on the machine's free space.
/// Synthetic tier models for fixtures; never live deployment names (hgl-ai#850).
fn models() -> std::collections::BTreeMap<hgl_ai_proto::Family, hgl_ai_config::TierModels> {
    let m = |f: &str, b: &str, s: &str| hgl_ai_config::TierModels {
        frontier: f.into(),
        balanced: b.into(),
        fast: s.into(),
    };
    std::collections::BTreeMap::from([
        (
            hgl_ai_proto::Family::Claude,
            m(
                "claude-test-frontier",
                "claude-test-balanced",
                "claude-test-fast",
            ),
        ),
        (
            hgl_ai_proto::Family::Gpt,
            m("gpt-test-frontier", "gpt-test-balanced", "gpt-test-fast"),
        ),
        (
            hgl_ai_proto::Family::Gemini,
            m(
                "gemini-test-frontier",
                "gemini-test-balanced",
                "gemini-test-fast",
            ),
        ),
        (
            hgl_ai_proto::Family::Kimi,
            m("kimi-test/frontier", "kimi-test/balanced", "kimi-test/fast"),
        ),
    ])
}

fn config(dir: &Path, hub_url: &str, token_file: &Path) -> (Config, PathBuf) {
    let mut cfg = Config::new("test-host");
    cfg.models = models();
    cfg.hub.url = hub_url.into();
    cfg.hub.token_file = token_file.display().to_string();
    cfg.paths.work_root = dir.join("work").display().to_string();
    cfg.paths.data_dir = dir.join("data").display().to_string();
    cfg.limits.min_free_gb = 0;
    cfg.github.controller = "claude".into();
    cfg.github.clone_url = format!("{}/{{repo}}.git", dir.display());
    let p = dir.join("config.toml");
    cfg.save(&p).unwrap();
    (cfg, p)
}

fn codex_home(host: &Path) -> PathBuf {
    host.join("config.codex-home")
}

/// The confined fake agent reads its response and writes turn markers in its own CLI state.
#[cfg(feature = "integration-tests")]
fn fake_codex(host: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let state = codex_home(host);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("ok.jsonl"),
        include_bytes!("../../seats/fixtures/codex-ok.jsonl"),
    )
    .unwrap();
    let bin = host.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let codex = bin.join("codex");
    let script = format!(
        "#!/bin/sh\nset -e\npwd >> \"$CODEX_HOME/calls\"\n{body}\ncat \"$CODEX_HOME/ok.jsonl\"\n"
    );
    std::fs::write(&codex, script).unwrap();
    std::fs::set_permissions(codex, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(feature = "integration-tests")]
fn fake_gh(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        r###"#!/bin/sh
# A plain GET: the runner may add `--include` and `-H`; the path is last.
for path; do :; done
case "$1 $path" in
  'api repos/'*'/pulls'|'api repos/'*'/pulls?'*) echo '[]';;
  'api repos/'*'/issues/'*) printf '{"number":%s,"state":"open"}\n' "${path##*/}";;
  *) exit 1;;
esac
"###,
    )
    .unwrap();
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn isolate(c: &mut Command, dir: &Path) {
    c.env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1");
}

#[cfg(feature = "integration-tests")]
fn isolate_runtime(c: &mut Command, dir: &Path) {
    // An empty runtime directory avoids shared host systemd-run / user.control contention
    // across concurrent Linux integration builds (hgl-ai#1301).
    let runtime = dir.join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    c.env("XDG_RUNTIME_DIR", runtime);
}

#[test]
fn seat_add_rejects_invalid_profiles_without_writing_config() {
    let d = Scratch::new("profile-seat");
    let (mut cfg, path) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    cfg.profile.insert(
        "vendor".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: Some("vendor".parse().unwrap()),
            env_file: Some("/missing.env".into()),
            config_dir: None,
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    cfg.save(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    for args in [
        vec![
            "--runtime",
            "claude",
            "--profile",
            "missing",
            "--model",
            "m",
        ],
        vec!["--runtime", "codex", "--profile", "vendor", "--model", "m"],
        vec![
            "--runtime",
            "claude",
            "--profile",
            "vendor",
            "--tier",
            "frontier",
        ],
    ] {
        let mut cmd = vec!["seat", "add", "w1", "--role", "implementor"];
        cmd.extend(args);
        let output = hgl(&path, &cmd).output().unwrap();
        assert!(!output.status.success());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    let output = hgl(
        &path,
        &[
            "seat",
            "add",
            "w1",
            "--role",
            "implementor",
            "--runtime",
            "claude",
            "--profile",
            "vendor",
            "--model",
            "m",
        ],
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{}", err(&output));
    assert_eq!(
        Config::load(&path).unwrap().seats[0]
            .binding
            .profile
            .as_deref(),
        Some("vendor")
    );
}

/// hgl-ai#2453, hgl-ai#2433: a codex login profile binds a codex seat once its directory
/// is signed in; `seat add` and `config check` refuse it before then. The bridge's
/// `OPENAI_API_KEY` never counts as the profile's login.
#[cfg(target_os = "linux")]
#[test]
fn codex_login_profile_is_refused_until_signed_in() {
    use std::os::unix::fs::PermissionsExt;
    let d = Scratch::new("codex-profile");
    let (mut cfg, path) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    let login = d.0.join("codex-b");
    cfg.profile.insert(
        "codex-b".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Codex,
            family: None,
            env_file: None,
            config_dir: Some(login.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    cfg.save(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let add = || {
        hgl(
            &path,
            &[
                "seat",
                "add",
                "w1",
                "--role",
                "implementor",
                "--runtime",
                "codex",
                "--profile",
                "codex-b",
                "--model",
                "gpt-test",
            ],
        )
        .output()
        .unwrap()
    };
    let o = add();
    assert!(!o.status.success());
    assert!(err(&o).contains("mkdir -m 700"), "{}", err(&o));
    std::fs::create_dir(&login).unwrap();
    std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o700)).unwrap();
    let o = add();
    assert!(!o.status.success());
    assert!(err(&o).contains("is not signed in"), "{}", err(&o));
    assert!(err(&o).contains("codex login --device-auth"), "{}", err(&o));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::write(
        login.join("auth.json"),
        r#"{"tokens":{"refresh_token":"fixture"}}"#,
    )
    .unwrap();
    let o = add();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("w1 implementor codex@codex-b gpt/gpt-test"),
        "{}",
        out(&o)
    );
    let path_arg = path.display().to_string();
    let check = || {
        hgl(&path, &["config", "check", &path_arg])
            .output()
            .unwrap()
    };
    let o = check();
    assert!(!out(&o).contains("profile codex-b"), "{}", out(&o));
    // `usage collect` reads the profile's directory as its own account row.
    let usage = Path::new(env!("CARGO_MANIFEST_DIR")).join("../usage/fixtures");
    let day = login.join("sessions/2026/11/27");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::copy(
        usage.join("codex-auth.synthetic.json"),
        login.join("auth.json"),
    )
    .unwrap();
    std::fs::copy(
        usage.join("codex-rollout.jsonl"),
        day.join("rollout-2026-11-27T21-00-34-a.jsonl"),
    )
    .unwrap();
    let o = hgl(
        &path,
        &["usage", "collect", "--runtime", "codex", "--dry-run"],
    )
    .env("HOME", d.0.join("home"))
    .env_remove("CODEX_HOME")
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    // Every codex binding uses the profile: the native codex login is not read.
    assert!(!err(&o).contains("codex skipped"), "{}", err(&o));
    assert_eq!(out(&o).lines().count(), 1, "{}", out(&o));
    let row: serde_json::Value = out(&o)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|r| r["profile"] == "codex-b")
        .unwrap_or_else(|| panic!("{}\n{}", out(&o), err(&o)));
    assert_eq!(row["runtime"], "codex");
    assert_eq!(
        row["account"],
        hgl_ai_proto::account_fingerprint("acct-fixture-0001")
    );
    std::fs::remove_file(login.join("auth.json")).unwrap();
    let o = check();
    assert!(!o.status.success());
    assert!(
        out(&o).contains("FAIL profile codex-b: the codex login at"),
        "{}",
        out(&o)
    );
}

#[test]
fn seats_are_added_listed_and_removed() {
    let d = Scratch::new("seat");
    let (_, p) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    let add = |args: &[&str]| {
        hgl(&p, &[&["seat", "add"], args].concat())
            .output()
            .unwrap()
    };
    let o = add(&[
        "w1",
        "--role",
        "implementor",
        "--runtime",
        "codex",
        "--tier",
        "frontier",
        "--effort",
        "high",
        "--fallback",
        "agy:claude:frontier:high",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o).trim(),
        "added w1 implementor codex gpt/gpt-test-frontier effort high; fallback agy claude/claude-test-frontier effort high. Running bridges reload seat edits automatically. Changes to the bridge role or other configuration may require `hgl-ai bridge handover`."
    );
    let o = add(&[
        "w1",
        "--role",
        "implementor",
        "--runtime",
        "codex",
        "--tier",
        "fast",
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("exists"));
    let o = add(&[
        "r1",
        "--role",
        "reviewer",
        "--runtime",
        "codex",
        "--family",
        "claude",
        "--tier",
        "fast",
    ]);
    assert_eq!(o.status.code(), Some(1), "codex cannot run a claude model");
    let o = add(&[
        "r1",
        "--role",
        "reviewer",
        "--runtime",
        "claude",
        "--tier",
        "fast",
        "--model",
        "x",
    ]);
    assert_eq!(o.status.code(), Some(2), "tier and model are exclusive");
    let o = add(&[
        "r1",
        "--role",
        "reviewer",
        "--runtime",
        "claude",
        "--model",
        "claude-opus-5-5",
        "--effort",
        "xhigh",
    ]);
    assert!(o.status.success(), "{}", err(&o));

    let o = hgl(&p, &["--json", "seat", "list"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v[0]["seat"], "w1");
    assert_eq!(v[0]["model"], "gpt-test-frontier");
    assert_eq!(v[0]["fallback"][0]["model"], "claude-test-frontier");
    assert_eq!(v[1]["family"], "claude");
    assert_eq!(Config::load(&p).unwrap().seats.len(), 2);

    let o = hgl(&p, &["seat", "remove", "w1"]).output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        hgl(&p, &["seat", "remove", "w1"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    let o = hgl(&p, &["seat", "list"]).output().unwrap();
    assert!(
        out(&o).starts_with("r1 reviewer claude claude/claude-opus-5-5 effort xhigh"),
        "{}",
        out(&o)
    );
}

#[test]
fn trees_are_listed_and_removed_on_this_host() {
    let d = Scratch::new("tree");
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let (cfg, p) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    let trees = trees_of(&cfg, g.clone());
    let w1 = Seat::new("w1").unwrap();
    let t3 = TaskKey {
        repo: "demo".into(),
        issue: 3,
    };
    let t4 = TaskKey {
        repo: "demo".into(),
        issue: 4,
    };
    let c3 = trees
        .create(
            &w1,
            &t3,
            &Create::Implement {
                title: "Three".into(),
                base: None,
            },
        )
        .unwrap();
    let c4 = trees
        .create(
            &w1,
            &t4,
            &Create::Implement {
                title: "Four".into(),
                base: None,
            },
        )
        .unwrap();
    std::fs::write(c3.dir.join("src/wip.txt"), "wip\n").unwrap();

    let o = hgl(&p, &["--json", "tree", "list", "--local"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
    assert_eq!(v[0]["branch"], "codex/q3-three");
    assert!(v[0]["size_bytes"].as_u64().unwrap() > 0);

    // Not stale: young, and closed-ness unknown without `gh`.
    let o = hgl(&p, &["tree", "list", "--local", "--stale"])
        .env("PATH", d.0.join("nobin"))
        .output()
        .unwrap();
    assert!(o.status.success() && out(&o).is_empty(), "{}", err(&o));

    let mut rm = hgl(&p, &["tree", "remove", "w1", "demo", "3"]);
    isolate(&mut rm, &d.0);
    let o = rm.output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("salvage: ") && !out(&o).contains("salvage: none"),
        "{}",
        out(&o)
    );
    assert!(
        err(&o).contains("still registered"),
        "hub unreachable: {}",
        err(&o)
    );
    assert!(!c3.dir.exists());
    assert_eq!(
        std::fs::read_dir(d.0.join("work/salvage")).unwrap().count(),
        1
    );
    let mut again = hgl(&p, &["tree", "remove", "w1", "demo", "3"]);
    isolate(&mut again, &d.0);
    assert_eq!(again.output().unwrap().status.code(), Some(1));

    // A tree whose turn lock is held (a running turn) is not removed.
    let lock = hgl_ai_bridge::lock::FileLock::try_turn(trees.layout().root(), &c4.dir)
        .unwrap()
        .unwrap();
    let mut busy = hgl(&p, &["tree", "remove", "w1", "demo", "4"]);
    isolate(&mut busy, &d.0);
    let o = busy.output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("a turn is running"), "{}", err(&o));
    assert!(c4.dir.exists());
    drop(lock);
}

#[cfg(unix)]
#[tokio::test]
async fn tree_remove_waits_for_the_registry_lock() {
    let d = Scratch::new("tree-registry-lock");
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let (cfg, p) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("none.token"));
    let trees = trees_of(&cfg, g);
    let seat = Seat::new("w1").unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 3,
    };
    let tree = trees
        .create(
            &seat,
            &task,
            &Create::Implement {
                title: "Three".into(),
                base: None,
            },
        )
        .unwrap();
    let key = hgl_ai_proto::tree_key(&cfg.host, &seat, &task, false);
    let held = hgl_ai_bridge::lock::FileLock::registry(trees.layout().root(), &key)
        .await
        .unwrap();
    let mut command = hgl(&p, &["tree", "remove", "w1", "demo", "3"]);
    isolate(&mut command, &d.0);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waiting = child.try_wait().unwrap().is_none() && tree.dir.exists();
    drop(held);
    let output = child.wait_with_output().unwrap();
    assert!(
        waiting,
        "tree removal proceeded while the registry lock was held: {}",
        err(&output)
    );
    assert!(output.status.success(), "{}", err(&output));
    assert!(!tree.dir.exists());
}

/// `hgl-ai tree set-branch` (hgl-ai#1121): another host's tree, a running turn and a
/// branch the checkout is not on are all refused with `task.json` and the `HGL_TREES`
/// record unchanged; naming the branch the checkout is on rewrites both.
#[cfg(feature = "integration-tests")]
#[test]
fn tree_set_branch_refuses_until_it_names_the_checked_out_branch() {
    let d = Scratch::new("tree-set-branch");
    let Some(hub) = Hub::start(&d.0) else { return };
    let token = d.0.join("hub.token");
    std::fs::write(&token, &hub.token).unwrap();
    let (cfg, p) = config(&d.0, &hub.url, &token);
    // The hub's KV buckets, as every live-hub CLI case needs (hgl-ai#938).
    let init = hgl(&p, &["init"]).output().unwrap();
    assert!(init.status.success(), "{}", err(&init));
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let trees = trees_of(&cfg, g.clone());
    let seat = Seat::new("w1").unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 3,
    };
    let tree = trees
        .create(
            &seat,
            &task,
            &Create::Implement {
                title: "Three".into(),
                base: None,
            },
        )
        .unwrap();
    // The recorded branch `B` and the one the checkout will move to `C`.
    let (key, recorded) = (tree.record.key(), tree.record.branch.clone().unwrap());
    let moved = "codex/q3-next";
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bus = rt
        .block_on(hgl_ai_bus::Bus::connect_with(
            &hub.url,
            hgl_ai_bus::read_credential(&token).unwrap(),
        ))
        .unwrap();
    rt.block_on(bus.tree_put(&tree.record)).unwrap();
    let registered = || rt.block_on(bus.trees()).unwrap();
    let refused = |args: &[&str]| {
        let mut c = hgl(&p, &[&["tree", "set-branch"], args].concat());
        isolate(&mut c, &d.0);
        let o = c.output().unwrap();
        assert_eq!(o.status.code(), Some(1), "stdout: {}", out(&o));
        o
    };

    // A key HGL_TREES does not hold, and a tree another host holds: refused.
    let o = refused(&["test-host.w1.demo-404", moved]);
    assert!(err(&o).contains("no tree"), "{}", err(&o));
    let mut foreign = tree.record.clone();
    foreign.host = "other-host".into();
    rt.block_on(bus.tree_put(&foreign)).unwrap();
    let o = refused(&[foreign.key().as_str(), moved]);
    assert!(err(&o).contains("is on host other-host"), "{}", err(&o));
    rt.block_on(bus.tree_del(&foreign.key())).unwrap();
    let before = registered();
    assert_eq!(before.len(), 1);

    // A turn holds the tree's lock: refused, and the record kept.
    let lock = hgl_ai_bridge::lock::FileLock::try_turn(trees.layout().root(), &tree.dir)
        .unwrap()
        .unwrap();
    let prompt = lock.path().to_owned();
    std::fs::write(&prompt, "previous prompt").unwrap();
    let o = refused(&[key.as_str(), moved]);
    assert!(err(&o).contains("a turn is running"), "{}", err(&o));
    drop(lock);
    let legacy = std::fs::File::create(tree.dir.join("turn.lock")).unwrap();
    legacy.try_lock().unwrap();
    let o = refused(&[key.as_str(), moved]);
    assert!(err(&o).contains("before the lock moved"), "{}", err(&o));
    drop(legacy);
    assert_eq!(registered(), before);

    // The stale tree: the checkout moves to its own pushed branch (record B, checkout C),
    // so naming B is refused and leaves the record and `task.json` as they were.
    let src = tree.dir.join("src");
    g.run(&src, ["checkout", "-q", "-b", moved]).unwrap();
    g.run(&src, ["push", "-q", "-u", "origin", moved]).unwrap();
    let o = refused(&[key.as_str(), recorded.as_str()]);
    assert!(err(&o).contains("the checkout is not on"), "{}", err(&o));
    assert_eq!(registered(), before);
    assert_eq!(
        hgl_ai_tree::read_task(&tree.dir).unwrap().branch.as_deref(),
        Some(recorded.as_str())
    );

    // Naming C rewrites `task.json` and the record.
    let mut ok = hgl(&p, &["--json", "tree", "set-branch", key.as_str(), moved]);
    isolate(&mut ok, &d.0);
    let o = ok.output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["key"], key.as_str());
    assert_eq!(v["branch"], moved);
    let file = hgl_ai_tree::read_task(&tree.dir).unwrap();
    assert_eq!(file.local(), Some(moved));
    assert_eq!(file.local_branch, None);
    let mut expected = before;
    for r in &mut expected {
        r.branch = Some(moved.into());
    }
    assert_eq!(registered(), expected);
    assert_eq!(std::fs::read_to_string(prompt).unwrap(), "previous prompt");

    // A detached checkout may only restore its registered branch. Exercise the
    // operator command against the same durable record and its real turn lock.
    g.run(&src, ["switch", "--detach", "HEAD"]).unwrap();
    refused(&[key.as_str(), recorded.as_str()]);
    assert_eq!(
        g.output(&src, ["symbolic-ref", "-q", "HEAD"]).unwrap().code,
        Some(1)
    );
    let mut again = hgl(&p, &["tree", "set-branch", key.as_str(), moved]);
    isolate(&mut again, &d.0);
    let o = again.output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains(&format!("{key} is on branch {moved}")),
        "{}",
        out(&o)
    );
    assert_eq!(
        g.run(&src, ["symbolic-ref", "--short", "HEAD"])
            .unwrap()
            .trim(),
        moved
    );
    assert_eq!(registered(), expected);
}

#[cfg(feature = "integration-tests")]
struct Hub {
    inner: hgl_ai_test_hub::TestHub,
    url: String,
    token: String,
}

#[cfg(feature = "integration-tests")]
impl Hub {
    /// Use the private hub even when the parent seat has a credential override.
    async fn bus(&self) -> hgl_ai_bus::Bus {
        hgl_ai_bus::Bus::connect_url(&self.url, Some(self.token.clone()))
            .await
            .unwrap()
    }

    /// Only lifecycle tests that dispatch ordinary assignments have a
    /// coordinator observation. Leave refusal fixtures unseeded.
    fn enable_demo_intake(&self) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let bus = self.bus().await;
                let row = serde_json::json!({
                    "feature_intake": true, "observed": chrono::Utc::now().timestamp(),
                    "cadence_secs": 300, "through": 0, "pending": [],
                    "repos": {"demo": {"count": 0, "pulls": [], "tasks": []}}
                });
                bus.state_put("caps", &row.to_string()).await.unwrap();
            });
    }

    fn start(dir: &Path) -> Option<Hub> {
        let token = format!("br{}", std::process::id());
        let inner = hgl_ai_test_hub::HubOptions::flags()
            .dir(dir)
            .auth_token(&token)
            .log_file(dir.join("nats-test.log"))
            .require(cfg!(feature = "integration-tests"))
            .try_start()?;
        let url = inner.url().to_string();
        Some(Hub { inner, url, token })
    }

    #[cfg(feature = "integration-tests")]
    fn start_conf(dir: &Path, conf: String, token: String) -> Option<Hub> {
        let inner = hgl_ai_test_hub::HubOptions::conf(conf)
            .dir(dir)
            .log_file(dir.join("nats-test.log"))
            .require(cfg!(feature = "integration-tests"))
            .try_start()?;
        let url = inner.url().to_string();
        Some(Hub { inner, url, token })
    }

    fn pid(&self) -> u32 {
        self.inner.pid()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }
}

#[cfg(feature = "integration-tests")]
struct Daemon(Child);

#[cfg(feature = "integration-tests")]
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Arm before spawning the bridge. Startup can publish several partial seat lists
/// and can refresh the trees before the last seat is advertised.
async fn watch_bucket(js: &jetstream::Context, bucket: &str) -> kv::Watch {
    js.get_key_value(bucket)
        .await
        .unwrap()
        .watch_all()
        .await
        .unwrap()
}

async fn wait_for_update(
    mut changes: kv::Watch,
    what: &str,
    secs: u64,
    log: &dyn Fn() -> String,
    mut ready: impl AsyncFnMut() -> bool,
) {
    tokio::time::timeout(Duration::from_secs(secs), async {
        while let Some(change) = changes.next().await {
            change.unwrap();
            if ready().await {
                return;
            }
        }
        panic!("watch ended waiting for {what}\n{}", log());
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}\n{}", log()));
}

#[cfg(feature = "integration-tests")]
fn until(what: &str, secs: u64, log: &dyn Fn() -> String, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(
            Instant::now() < end,
            "timed out waiting for: {what}\nbridge log:\n{}",
            log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether `log` records a finished turn for `seat` whose batch contains `seq`. The bridge
/// hands one turn every note pending when it starts, so the target can share a turn with
/// others (`seqs=[1, 3]`); only the singleton form `seqs=[3]` must not be required.
#[cfg(feature = "integration-tests")]
fn turn_ended_with(log: &str, seat: &str, seq: u64) -> bool {
    let start = format!("turn ended seat={seat} seqs=[");
    log.lines().any(|line| {
        line.split_once(&start).is_some_and(|(_, rest)| {
            rest.split_once(']')
                .is_some_and(|(batch, _)| batch.split(',').any(|s| s.trim().parse() == Ok(seq)))
        })
    })
}

#[cfg(feature = "integration-tests")]
#[test]
fn turn_ended_with_matches_a_batched_target_but_not_a_dropped_one() {
    let log = "INFO hgl_ai_bridge: turn ended seat=claude seqs=[1, 3] target=inbox";
    assert!(turn_ended_with(log, "claude", 3), "target inside a batch");
    assert!(
        !turn_ended_with(log, "claude", 2),
        "a dropped target never matches"
    );
    assert!(
        !turn_ended_with(log, "w1", 3),
        "another seat's turn does not match"
    );
    assert!(
        !turn_ended_with("turn ended seat=claude seqs=[13]", "claude", 3),
        "a batch entry sharing digits is not the target"
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn the_bridge_serves_a_seat_against_a_live_hub() {
    let d = Scratch::new("live");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (mut cfg, p) = config(&d.0, &hub.url, &token);
    cfg.seats.push(SeatConfig {
        name: Seat::new("w1").unwrap(),
        role: Role::Implementor,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: Some(4),
        headless: false,
    });
    cfg.save(&p).unwrap();
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());

    let state = codex_home(&d.0);
    std::fs::create_dir_all(state.join("sessions")).unwrap();
    std::fs::write(
        state.join("auth.json"),
        include_str!("../../usage/fixtures/codex-auth.synthetic.json"),
    )
    .unwrap();
    std::fs::write(
        state.join("sessions/rollout-test.jsonl"),
        include_str!("../../usage/fixtures/codex-rollout.jsonl"),
    )
    .unwrap();

    // A fake `codex`: records its working directory, prints a real capture.
    let bin = d.0.join("bin");
    let calls = codex_home(&d.0).join("calls");
    let build: hgl_ai_proto::build::Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "20991207-180003-cccccc", "repo": "demo", "host": cfg.host,
        "platform": hgl_ai_proto::build::Platform::current().unwrap(),
        "executor": "local", "requester": "w1", "status": "running",
        "started_at": "20991207T180003Z", "log_dir": "", "steps": []
    }))
    .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let bus = runtime.block_on(hgl_ai_bus::Bus::connect(&cfg)).unwrap();
    runtime
        .block_on(hgl_ai_build::store::run_put(&bus, &build))
        .unwrap();
    fake_codex(
        &d.0,
        &format!(
            r#"logs="$HGL_AI_TASK_DIR/build-logs/{}"
mkdir -p "$logs"
printf '%s\n' '{}' > "$logs/status.json"
printf '%s\n' "$$" > "$logs/pid""#,
            build.id,
            serde_json::to_string(&build).unwrap()
        ),
    );
    fake_gh(&bin);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let mut bridge = hgl(&p, &["bridge", "run", "--seat", "w1"]);
    isolate(&mut bridge, &d.0);
    let log = std::fs::File::create(d.0.join("bridge.log")).unwrap();
    let daemon = Daemon(
        bridge
            .env("PATH", &path)
            .env("HGL_AI_LOG", "info")
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let bridge_log = || std::fs::read_to_string(d.0.join("bridge.log")).unwrap_or_default();

    until("the host record lists w1", 20, &bridge_log, || {
        out(&hgl(&p, &["hosts"]).output().unwrap()).contains("w1 implementor/codex")
    });
    let send = |kind: &str, body: &str| {
        let o = hgl(
            &p,
            &[
                "note", "send", "--from", "claude", "--to", "w1", "--kind", kind, "--repo", "demo",
                "--issue", "7", "--body", body,
            ],
        )
        .output()
        .unwrap();
        assert!(o.status.success(), "{}", err(&o));
    };
    hub.enable_demo_intake();
    send("assign", "[claude] Assign: demo#7 Seven");
    let src = d.0.join("work/w1/demo-7/src");
    let stopped = runtime
        .block_on(bus.wait_run(&build.id, |run| {
            run.status == hgl_ai_proto::build::BuildStatus::Stopped
        }))
        .unwrap();
    assert!(hgl_ai_build::orphan::is_orphan_stop(&stopped));
    assert!(src.exists(), "turn-end reconciliation keeps the tree");
    until("the turn ran in the tree", 30, &bridge_log, || {
        std::fs::read_to_string(&calls).is_ok_and(|c| c.trim() == src.display().to_string())
    });
    until(
        "the bridge published the Codex observation",
        20,
        &bridge_log,
        || {
            let o = hgl(&p, &["--json", "usage", "show", "--all"])
                .output()
                .unwrap();
            serde_json::from_slice::<hgl_ai_proto::UsageRecord>(&o.stdout).is_ok_and(|rec| {
                rec.runtime == Runtime::Codex && rec.host == "test-host" && !rec.buckets.is_empty()
            })
        },
    );
    until(
        "the tree is registered in HGL_TREES",
        20,
        &bridge_log,
        || {
            let o = hgl(&p, &["--json", "tree", "list"]).output().unwrap();
            let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap_or_default();
            v.as_array().is_some_and(|a| {
                a.iter().any(|r| {
                    r["seat"] == "w1" && r["task"]["issue"] == 7 && r["host"] == "test-host"
                })
            })
        },
    );
    let o = hgl(&p, &["note", "wait", "w1", "--timeout", "1s"])
        .output()
        .unwrap();
    assert!(
        err(&o).contains("served by the bridge on host test-host"),
        "PROTO-6: {}",
        err(&o)
    );

    let task = hgl_ai_tree::read_task(&d.0.join("work/w1/demo-7")).unwrap();
    let branch = task.branch.unwrap();
    let other = hgl(
        &p,
        &[
            "note",
            "send",
            "--from",
            "claude",
            "--to",
            "w1",
            "--kind",
            "landed",
            "--repo",
            "demo",
            "--issue",
            "7",
            "--branch",
            "codex/q7-other",
            "--body",
            "[claude] Landed: demo#8",
        ],
    )
    .output()
    .unwrap();
    assert!(other.status.success(), "{}", err(&other));
    send("question", "[claude] Question: continue demo#7");
    until(
        "the note after the unrelated landing ran",
        30,
        &bridge_log,
        || std::fs::read_to_string(&calls).is_ok_and(|c| c.lines().count() == 2),
    );
    assert!(
        d.0.join("work/w1/demo-7/src").exists(),
        "another PR's tree remains"
    );
    let o = hgl(
        &p,
        &[
            "note",
            "send",
            "--from",
            "claude",
            "--to",
            "w1",
            "--kind",
            "landed",
            "--repo",
            "demo",
            "--issue",
            "7",
            "--branch",
            &branch,
            "--body",
            "[claude] Landed: demo#7",
        ],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let mut seen = String::new();
    until("a cleanup receipt reaches claude", 30, &bridge_log, || {
        let o = hgl(&p, &["note", "wait", "claude", "--timeout", "2s"])
            .output()
            .unwrap();
        seen.push_str(&out(&o));
        seen.contains("Cleanup: demo#7 on test-host/w1")
    });
    assert!(
        seen.contains("work_root uses"),
        "the start-up report: {seen}"
    );
    assert!(!d.0.join("work/w1/demo-7").exists());
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap().lines().count(),
        2,
        "no turn for `landed`\n{}",
        bridge_log()
    );

    let mut daemon = daemon;
    // SIGTERM: a graceful stop removes the host record.
    let pid = daemon.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let end = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(s) = daemon.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < end,
            "the bridge did not stop\n{}",
            bridge_log()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success(), "{}", bridge_log());
    let o = hgl(&p, &["hosts"]).output().unwrap();
    assert!(!out(&o).contains("test-host"), "{}", out(&o));
    drop(hub);
}

/// Two bridges (two hosts) configured for one seat, started together against one hub:
/// both find the seat unadvertised, and the seat lease lets only one serve it (PROTO-6).
#[cfg(feature = "integration-tests")]
#[test]
fn two_bridges_for_one_seat_only_one_serves() {
    let d = Scratch::new("two");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let mut hosts = Vec::new();
    for name in ["host-a", "host-b"] {
        let dir = d.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut cfg, p) = config(&dir, &hub.url, &token);
        cfg.host = name.into();
        cfg.github.clone_url = format!("{}/{{repo}}.git", d.0.display());
        cfg.seats.push(SeatConfig {
            name: Seat::new("w1").unwrap(),
            role: Role::Implementor,
            binding: Binding {
                profile: None,
                runtime: Runtime::Codex,
                family: None,
                tier: Some(Tier::Fast),
                model: None,
                effort: None,
            },
            cost: None,
            qualities: Vec::new(),
            fallback: vec![],
            memcap_gb: Some(4),
            headless: false,
        });
        cfg.save(&p).unwrap();
        fake_codex(&dir, "");
        hosts.push((name, dir, p));
    }
    assert!(
        hgl(&hosts[0].2, &["init"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut daemons = Vec::new();
    for (_, dir, p) in &hosts {
        fake_gh(&dir.join("bin"));
        let path = format!(
            "{}:{}",
            dir.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut bridge = hgl(p, &["bridge", "run", "--seat", "w1"]);
        isolate(&mut bridge, &d.0);
        let log = std::fs::File::create(dir.join("bridge.log")).unwrap();
        daemons.push(Daemon(
            bridge
                .env("PATH", &path)
                .env("HGL_AI_LOG", "info")
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        ));
    }
    let log_of =
        |i: usize| std::fs::read_to_string(hosts[i].1.join("bridge.log")).unwrap_or_default();
    let logs = || format!("host-a:\n{}\nhost-b:\n{}", log_of(0), log_of(1));
    let serving = || -> Vec<String> {
        out(&hgl(&hosts[0].2, &["hosts"]).output().unwrap())
            .lines()
            .filter(|l| l.contains("w1 implementor/codex"))
            .map(String::from)
            .collect()
    };
    until("a host lists w1", 20, &logs, || !serving().is_empty());
    let winner = if serving()[0].starts_with("host-a ") {
        0
    } else {
        1
    };
    let loser = 1 - winner;
    until(
        "the other bridge waits on the seat lease",
        20,
        &logs,
        || {
            log_of(loser).contains(&format!(
                "the seat lease seat.w1 is held by {} pid",
                hosts[winner].0
            ))
        },
    );
    // Both have beaten several times since: still one.
    std::thread::sleep(Duration::from_secs(2));
    let now = serving();
    assert_eq!(now.len(), 1, "{now:?}\n{}", logs());
    assert!(now[0].starts_with(hosts[winner].0), "{now:?}");

    hub.enable_demo_intake();
    let o = hgl(
        &hosts[loser].2,
        &[
            "note",
            "send",
            "--from",
            "claude",
            "--to",
            "w1",
            "--kind",
            "assign",
            "--repo",
            "demo",
            "--issue",
            "9",
            "--body",
            "[claude] Assign: demo#9 Nine",
        ],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let src = hosts[winner].1.join("work/w1/demo-9/src");
    until("the serving bridge ran the turn", 30, &logs, || {
        std::fs::read_to_string(codex_home(&hosts[winner].1).join("calls"))
            .is_ok_and(|c| c.trim() == src.display().to_string())
    });
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !codex_home(&hosts[loser].1).join("calls").exists(),
        "the other bridge ran a turn\n{}",
        logs()
    );
    assert!(!hosts[loser].1.join("work/w1").exists());
    drop(daemons);
    drop(hub);
}

/// A host `name` under `root` on the hub: seat `w1` and a fake `codex` running `body`.
/// Returns its directory and configuration file.
#[cfg(feature = "integration-tests")]
fn seat_host(root: &Path, hub: &Hub, token: &Path, name: &str, body: &str) -> (PathBuf, PathBuf) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let (mut cfg, p) = config(&dir, &hub.url, token);
    cfg.host = name.into();
    cfg.github.clone_url = format!("{}/{{repo}}.git", root.display());
    cfg.seats.push(SeatConfig {
        name: Seat::new("w1").unwrap(),
        role: Role::Implementor,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: Some(4),
        headless: false,
    });
    cfg.save(&p).unwrap();
    fake_codex(&dir, body);
    (dir, p)
}

/// `hgl-ai bridge run --seat w1` for the host in `dir`, logging to `dir/bridge.log`.
#[cfg(feature = "integration-tests")]
fn start_bridge(root: &Path, dir: &Path, p: &Path) -> Daemon {
    start_bridge_with(root, dir, p, &["--seat", "w1"])
}

#[cfg(feature = "integration-tests")]
fn bridge_command_with(root: &Path, dir: &Path, p: &Path, args: &[&str]) -> Command {
    // PATH only prepends `dir/bin`: without the fake runtime there, a host `codex` stands
    // in for it, and a host without one alerts the controller at startup (hgl-ai#1098).
    assert!(
        dir.join("bin/codex").is_file(),
        "fake_codex before starting a bridge in {}",
        dir.display()
    );
    fake_gh(&dir.join("bin"));
    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut bridge = hgl(p, &[&["bridge", "run"], args].concat());
    // A replacement bridge uses the old configuration with its own fake runtime.
    bridge.env("CODEX_HOME", codex_home(dir));
    isolate(&mut bridge, root);
    let log = std::fs::File::create(dir.join("bridge.log")).unwrap();
    bridge
        .env("PATH", &path)
        .env("HGL_AI_LOG", "info")
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(log);
    bridge
}

#[cfg(feature = "integration-tests")]
fn start_bridge_with(root: &Path, dir: &Path, p: &Path, args: &[&str]) -> Daemon {
    Daemon(bridge_command_with(root, dir, p, args).spawn().unwrap())
}

fn start_isolated_bridge(root: &Path, dir: &Path, p: &Path, args: &[&str]) -> Daemon {
    let mut bridge = bridge_command_with(root, dir, p, args);
    isolate_runtime(&mut bridge, dir);
    Daemon(bridge.spawn().unwrap())
}

/// SIGTERM the bridge and wait for its clean exit.
#[cfg(feature = "integration-tests")]
fn stop_bridge(mut daemon: Daemon, log: &dyn Fn() -> String) {
    let pid = daemon.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let end = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = daemon.0.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < end, "the bridge did not stop\n{}", log());
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success(), "{}", log());
}

#[cfg(feature = "integration-tests")]
fn send_w1(p: &Path, kind: &str, issue: &str, body: &str) {
    let o = hgl(
        p,
        &[
            "note", "send", "--from", "claude", "--to", "w1", "--kind", kind, "--repo", "demo",
            "--issue", issue, "--body", body,
        ],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
}

#[cfg(feature = "integration-tests")]
fn call_count(host: &Path) -> usize {
    std::fs::read_to_string(codex_home(host).join("calls")).map_or(0, |c| c.lines().count())
}

/// The seat moves from host-a to host-b after its task ended there: host-b's bridge finds
/// the end in `HGL_ENDED` and acks the assignment sent before it without a turn
/// (PROTO-14). Host-a's cleanup recorded the end; hgl-ai#1023 settles a failed run, so
/// the end is seeded here as that cleanup wrote it and neither note was settled.
#[cfg(feature = "integration-tests")]
#[test]
fn a_seat_moved_to_another_host_keeps_its_ended_tasks() {
    let d = Scratch::new("moved");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (b_dir, b_cfg) = seat_host(&d.0, &hub, &token, "host-b", "");
    let log_of = |dir: &Path| std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let logs = || format!("host-b:\n{}", log_of(&b_dir));

    // The assignment and the closed note wait in the inbox; the end is recorded in
    // `HGL_ENDED` at the closed note's sequence, so the assignment is before it.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt.block_on(async {
        let bus = hub.bus().await;
        bus.provision().await.unwrap();
        bus
    });
    let from = Seat::new("claude").unwrap();
    let w1 = Seat::new("w1").unwrap();
    let task = TaskKey {
        repo: "demo".into(),
        issue: 5,
    };
    let mut assign = Note::new(
        from.clone(),
        w1.clone(),
        Kind::Assign,
        "[claude] Assign: demo#5 Five",
    );
    assign.repo = Some("demo".into());
    assign.issue = 5;
    let a = rt.block_on(bus.send(&assign)).unwrap().seq;
    let mut closed = Note::new(from, w1.clone(), Kind::Closed, "[claude] Closed: demo#5");
    closed.repo = Some("demo".into());
    closed.issue = 5;
    let c = rt.block_on(bus.send(&closed)).unwrap().seq;
    assert!(a < c, "the assignment was sent before the end");
    rt.block_on(bus.ended_put(&w1, &task, c)).unwrap();

    let b = start_bridge(&d.0, &b_dir, &b_cfg);
    until("host-b acks the redelivered assignment", 60, &logs, || {
        log_of(&b_dir).contains("a note of an ended task sent before its end; acked")
    });
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(call_count(&b_dir), 0, "a turn on host-b\n{}", logs());
    assert!(!b_dir.join("work/w1/demo-5").exists());
    assert!(!b_dir.join("data/bridge/ended/w1.json").exists());
    // A new assignment, sent after the end, runs on host-b.
    hub.enable_demo_intake();
    send_w1(&b_cfg, "assign", "5", "[claude] Assign: demo#5 Five again");
    until("host-b runs the new assignment", 30, &logs, || {
        call_count(&b_dir) == 1
    });
    stop_bridge(b, &logs);
    drop(hub);
}

/// A bridge started while `note wait` receives for the seat does not serve it until the
/// wait returns: the wait holds the seat lease (PROTO-6).
#[cfg(feature = "integration-tests")]
#[test]
fn a_bridge_does_not_serve_a_seat_note_wait_holds() {
    let d = Scratch::new("held");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (dir, p) = seat_host(&d.0, &hub, &token, "host-a", "");
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();

    let waiting = hgl(&p, &["note", "wait", "w1", "--timeout", "120s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let holder = format!("host-a pid {} (note wait) id ", waiting.id());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt.block_on(hub.bus());
    until("the wait holds the seat lease", 20, &log, || {
        rt.block_on(bus.lock_get("seat.w1"))
            .unwrap()
            .is_some_and(|r| r.holder.starts_with(&holder))
    });
    let bridge = start_bridge(&d.0, &dir, &p);
    // The wait holds the seat's lock on this host as well as its lease (PROTO-6).
    until("the bridge waits on the seat lock", 20, &log, || {
        log().contains(&format!(
            "seat is served elsewhere on this host (holder Some({})",
            waiting.id()
        ))
    });
    std::thread::sleep(Duration::from_secs(2));
    let serving = || out(&hgl(&p, &["hosts"]).output().unwrap()).contains("w1 implementor/codex");
    assert!(!serving(), "served while `note wait` holds the seat");

    // The note goes to the wait, not to a turn; then the bridge takes the seat.
    send_w1(
        &p,
        "note",
        "5",
        "[claude] Note: for the interactive session",
    );
    let done = waiting.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(0), "{}", err(&done));
    assert!(out(&done).contains("for the interactive session"));
    until("the bridge serves the seat", 60, &log, serving);
    assert_eq!(call_count(&dir), 0, "no turn for the note");
    assert!(
        !log().contains("taking over the seat lease"),
        "released, not taken over\n{}",
        log()
    );
    stop_bridge(bridge, &log);
    drop(hub);
}

/// Carbon's probe of hgl-ai PR 1: a turn capped at 128M runs `hgl-ai cap 512M`, which
/// allocates 250M. The inner cap's scope is in the turn's slice, so the turn's limit holds
/// and the allocation is killed; its report file stays in the turn's `TMPDIR`. It goes
/// over a cap on purpose, so it runs only with `HGL_AI_OOM_TESTS=1` (CI sets it).
#[test]
fn a_cap_inside_a_turn_is_held_to_the_turn_cap() {
    use hgl_ai_bridge::proc::{self, CmdSpec, Ended, Limits, Stop};
    use hgl_ai_cap::Method;
    if Method::detect() != Method::Scope {
        eprintln!("skipped: systemd-run --user --scope is not available here");
        return;
    }
    if !std::env::var_os("HGL_AI_OOM_TESTS").is_some_and(|v| v == "1") {
        eprintln!(
            "skipped: a_cap_inside_a_turn_is_held_to_the_turn_cap goes over a memory cap on purpose; set HGL_AI_OOM_TESTS=1 to run it"
        );
        return;
    }
    let d = Scratch::new("nested-cap");
    // The default 20 GiB host reserve can refuse admission (125) on a small
    // runner before the nested command starts. Keep the real cap limits.
    let mut cfg = Config::new("test-host");
    cfg.cap.reserve_gib = 0;
    cfg.save(&d.0.join("cap.toml")).unwrap();
    let tmp = d.0.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    // The turn slice can have a limit even when its child scope has no
    // memory controller. A memory.max of "max" must still test the kill.
    let script = r#"
cg=$(sed -n 's/^0:://p' /proc/self/cgroup) || exit 1
case "$cg" in
    /*.slice/*.scope) ;;
    *) echo "cannot identify the turn's cgroup v2 scope: $cg" >&2; exit 1 ;;
esac
scope=/sys/fs/cgroup$cg
slice=${scope%/*}
if [ ! -r "$scope/cgroup.controllers" ] || [ ! -r "$slice/cgroup.controllers" ]; then
    echo "cannot resolve the turn's cgroup v2 scope and slice: $cg" >&2
    exit 1
fi
if [ ! -e "$slice/memory.max" ] && [ ! -e "$scope/memory.max" ]; then
    exit 77
fi
"$HGL" --config cap.toml cap 512M -- sh -c 'ls "$TMPDIR"; exec dd if=/dev/zero of=/dev/null bs=250M count=1 iflag=fullblock' > out.ls
echo $? > out
"#;
    let spec = CmdSpec {
        isolated: false,
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: vec![
            ("HGL".into(), env!("CARGO_BIN_EXE_hgl-ai").into()),
            ("TMPDIR".into(), tmp.clone().into()),
        ],
        cwd: d.0.clone(),
        input: Vec::new(),
    };
    let limits = Limits {
        mem_bytes: 128 << 20,
        cpus: None,
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
        kill_grace: Duration::from_secs(1),
        max_line: 1 << 20,
        method: Some(Method::Scope),
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let marker = format!("nested-cap-{}", std::process::id());
    let r = rt.block_on(proc::run(
        &spec,
        limits,
        tokio::sync::watch::channel(Stop::None).1,
        None,
        &marker,
        None,
        |_| {},
        None,
        None,
    ));
    assert!(r.reaped);
    if r.ended == Ended::Exited(77) {
        eprintln!("skipped: neither the turn slice nor its scope has cgroup v2 memory.max");
        return;
    }
    assert_eq!(r.ended, Ended::Exited(0), "{}", r.stderr_tail);
    assert_eq!(
        std::fs::read_to_string(d.0.join("out")).unwrap().trim(),
        "137",
        "the 250M allocation is killed under the turn's 128M: {}",
        r.stderr_tail
    );
    let listing = std::fs::read_to_string(d.0.join("out.ls")).unwrap();
    assert_eq!(
        listing
            .lines()
            .filter(|l| l.starts_with("hgl-ai-cap-"))
            .count(),
        2,
        "both caps' report files in the turn's TMPDIR: {listing:?}"
    );
}

/// The bot's P1 (hgl-ai PR 1) against a live hub with a short lease `max_age` (10 s): the
/// hub stops answering (SIGSTOP, a partition), and the bridge stops the seat's turn before
/// its lease could expire for another host to take.
#[cfg(feature = "integration-tests")]
#[test]
fn a_partitioned_bridge_stops_its_seat_before_the_lease_expires() {
    let d = Scratch::new("partition");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let pid = codex_home(&d.0.join("host-a")).join("agent.pid");
    let (dir, p) = seat_host(
        &d.0,
        &hub,
        &token,
        "host-a",
        r#"p="$CODEX_HOME/agent.pid"
if [ ! -e "$p" ]; then echo $$ > "$p.new" && mv "$p.new" "$p"; exec sleep 120; fi"#,
    );
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let max_age = Duration::from_secs(10);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bus = hub.bus().await;
        bus.provision_with(hgl_ai_bus::ProvisionOptions {
            locks_max_age: max_age,
        })
        .await
        .unwrap();
    });
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let bridge = start_bridge(&d.0, &dir, &p);
    hub.enable_demo_intake();
    send_w1(&p, "assign", "70", "[claude] Assign: demo#70 Seventy");
    until("the turn runs", 60, &log, || pid.exists());
    let agent: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let signal = |sig: &str, pid: u32| {
        assert!(
            Command::new("kill")
                .args([sig, &pid.to_string()])
                .status()
                .unwrap()
                .success()
        )
    };
    signal("-STOP", hub.pid());
    let cut = Instant::now();
    let stopped = loop {
        if !running(agent) {
            break cut.elapsed();
        }
        if cut.elapsed() > Duration::from_secs(30) {
            signal("-CONT", hub.pid());
            panic!("the turn outlived the partition\n{}", log());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    signal("-CONT", hub.pid());
    // The last confirmed refresh was at most a sixth of max_age before the cut.
    assert!(
        stopped < max_age - max_age / 6,
        "stopped after {stopped:?}, when the lease could have expired\n{}",
        log()
    );
    until("the bridge says why", 30, &log, || {
        log().contains("was not refreshed for")
    });
    stop_bridge(bridge, &log);
    drop(hub);
}

/// hgl-ai#475: inside a turn, `hgl-ai note send` submits to the bridge's private endpoint;
/// a task turn stamps the sender, repository, issue and head from the task record even
/// when the caller passes conflicting legacy flags, with one warning. Linux only: the
/// macOS seat profile grants the agent program and not a second binary inside the turn.
#[cfg(feature = "integration-tests")]
#[cfg(target_os = "linux")]
#[test]
fn an_in_turn_note_send_is_stamped_by_the_bridge() {
    let d = Scratch::new("note-endpoint");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let bin = env!("CARGO_BIN_EXE_hgl-ai");
    let host = d.0.join("host-a");
    let marker = codex_home(&host).join("sent");
    let warn = codex_home(&host).join("warn");
    let out = codex_home(&host).join("stdout");
    let wrong = "a".repeat(40);
    let body = format!(
        r#""{bin}" --config "{cfg}" note send --to claude --kind done --repo wrong \
--issue 99 --head {wrong} --body "[gpt] Done" > "{out}" 2> "{warn}"
date > "{marker}""#,
        cfg = host.join("config.toml").display(),
        warn = warn.display(),
        out = out.display(),
        marker = marker.display(),
    );
    let (dir, p) = seat_host(&d.0, &hub, &token, "host-a", &body);
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let bridge = start_bridge(&d.0, &dir, &p);
    hub.enable_demo_intake();
    send_w1(&p, "assign", "70", "[claude] Assign: demo#70 Seventy");
    until("the in-turn send ran", 60, &log, || marker.exists());

    let tree = dir.join("work/w1/demo-70");
    let task = hgl_ai_tree::read_task(&tree).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let notes = rt.block_on(async {
        let bus = hub.bus().await;
        bus.read_notes(&[Seat::new("claude").unwrap()], 0, 20, Duration::ZERO)
            .await
            .unwrap()
    });
    let sent = notes
        .iter()
        .find(|n| n.note.kind == hgl_ai_proto::Kind::Done)
        .unwrap_or_else(|| panic!("no done note: {notes:?}\n{}", log()));
    assert_eq!(sent.note.sender, Seat::new("w1").unwrap());
    assert_eq!(sent.note.repo.as_deref(), Some("demo"));
    assert_eq!(sent.note.issue, 70);
    assert_eq!(sent.note.head.as_deref(), Some(task.start.as_str()));
    // The tool prints the sequence and the stamped header for the comment.
    let printed = std::fs::read_to_string(&out).unwrap();
    assert!(printed.starts_with("seq "), "{printed:?}");
    assert!(
        printed.contains(&format!("stamped demo#70 head={}", task.start)),
        "{printed:?}"
    );
    assert!(printed.contains(" model="), "{printed:?}");
    let warn = std::fs::read_to_string(&warn).unwrap();
    let lines: Vec<&str> = warn.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 1, "one warning per send: {warn:?}");
    assert!(
        lines[0].contains("ignoring --repo, --issue, --head"),
        "{warn:?}"
    );
    stop_bridge(bridge, &log);
    drop(hub);
}

/// hgl-ai#876 r5: a taskless receipt drafted without `--repo`/`--issue` gets its target
/// from the PROTO-19 body in `redirect` and is routed to the coordinator. The draft must
/// carry that normalized repository and PR so the coordinator can bind the receipt.
#[cfg(feature = "integration-tests")]
#[cfg(target_os = "linux")]
#[test]
fn a_taskless_routed_receipt_carries_its_normalized_target() {
    let d = Scratch::new("taskless-receipt");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let host = d.0.join("host-a");
    let receipt = host.join("receipt.json");
    std::fs::create_dir_all(&host).unwrap();
    let head = "1".repeat(40);
    let main = "2".repeat(40);
    std::fs::write(
        &receipt,
        serde_json::json!({
            "repo": "demo", "pr": 7, "head": head, "main": main,
            "reviewer": "r1", "family": "gpt", "model": "gpt-test",
            "verdict": "clean", "evidence": "fixture",
        })
        .to_string(),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_hgl-ai");
    let marker = codex_home(&host).join("sent");
    // hgl-ai#876 r5: the skill's rendered inbox command without `--head` must be
    // rejected ("needs a full head"); the documented explicit head must send.
    let nohead = codex_home(&host).join("nohead.err");
    let body = format!(
        r#""{bin}" --config "{cfg}" note send --to claude --kind receipt \
--body-file "{receipt}" 2> "{nohead}" || true
"{bin}" --config "{cfg}" note send --to claude --kind receipt \
--head {head} --body-file "{receipt}" && date > "{marker}""#,
        cfg = host.join("config.toml").display(),
        receipt = receipt.display(),
        nohead = nohead.display(),
        marker = marker.display(),
    );
    let (dir, p) = seat_host(&d.0, &hub, &token, "host-a", &body);
    // A reviewer in an inbox turn, with automatic routing for demo: `redirect` fills the
    // omitted repository and PR from the receipt body and addresses the coordinator.
    let mut cfg = Config::load(&p).unwrap();
    cfg.seats[0].name = Seat::new("r1").unwrap();
    cfg.seats[0].role = Role::Reviewer;
    cfg.github.repos = vec!["demo".into()];
    cfg.github.review_pools.insert(
        "demo".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        },
    );
    cfg.save(&p).unwrap();
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let bridge = start_bridge_with(&d.0, &dir, &p, &["--seat", "r1"]);
    let trigger = hgl(
        &p,
        &[
            "note", "send", "--from", "claude", "--to", "r1", "--kind", "question", "--body", "go",
        ],
    )
    .output()
    .unwrap();
    assert!(trigger.status.success(), "{}", err(&trigger));
    until("the taskless receipt send ran", 60, &log, || {
        marker.exists()
    });
    // The rendered inbox command without --head fails with the full-head error.
    let nohead = std::fs::read_to_string(&nohead).unwrap();
    assert!(
        nohead.contains("needs a full head"),
        "{nohead:?}\n{}",
        log()
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let notes = rt.block_on(async {
        let bus = hub.bus().await;
        bus.read_notes(&[Seat::new("coord").unwrap()], 0, 20, Duration::ZERO)
            .await
            .unwrap()
    });
    let sent = notes
        .iter()
        .find(|n| n.note.kind == hgl_ai_proto::Kind::Receipt)
        .unwrap_or_else(|| panic!("no routed receipt: {notes:?}\n{}", log()));
    assert_eq!(sent.note.sender, Seat::new("r1").unwrap());
    assert_eq!(sent.note.recipient, Seat::new("coord").unwrap());
    assert_eq!(sent.note.repo.as_deref(), Some("demo"));
    assert_eq!(sent.note.issue, 7);
    assert_eq!(sent.note.head.as_deref(), Some(head.as_str()));
    // The coordinator's intake binds the routed receipt to its envelope.
    let bound = hgl_ai_gh::state::routed_receipt(&cfg.github.owner, &sent.note)
        .unwrap_or_else(|| panic!("intake cannot bind the receipt: {:?}\n{}", sent.note, log()));
    assert_eq!((bound.repo.as_str(), bound.pr), ("demo", 7));
    assert_eq!(bound.head, head);
    stop_bridge(bridge, &log);
    drop(hub);
}

/// hgl-ai#876 r5 (5981): the skill's documented taskless batch command — `--repo REPO
/// --issue DRAFT_PR` and the full integration tip as `--head` — sends a batch receipt
/// the controller's intake binds against the draft PR.
#[cfg(feature = "integration-tests")]
#[cfg(target_os = "linux")]
#[test]
fn a_taskless_batch_receipt_runs_the_documented_command() {
    let d = Scratch::new("taskless-batch-receipt");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    remote(&g, &d.0, "demo");
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let host = d.0.join("host-a");
    let receipt = host.join("receipt.json");
    std::fs::create_dir_all(&host).unwrap();
    let tip = "3".repeat(40);
    let member_head = "4".repeat(40);
    std::fs::write(
        &receipt,
        serde_json::json!({
            "repo": "demo", "batch": 12, "tip": tip, "main": "2".repeat(40),
            "reviewer": "r1", "family": "gpt", "model": "gpt-test",
            "members": [{
                "pr": 7, "head": member_head, "verdict": "clean", "evidence": "fixture"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_hgl-ai");
    let marker = codex_home(&host).join("sent");
    // The documented command: the draft PR and the full tip, named in the envelope.
    let body = format!(
        r#""{bin}" --config "{cfg}" note send --to claude --kind receipt \
--repo demo --issue 8 --head {tip} --body-file "{receipt}" && date > "{marker}""#,
        cfg = host.join("config.toml").display(),
        receipt = receipt.display(),
        marker = marker.display(),
    );
    let (dir, p) = seat_host(&d.0, &hub, &token, "host-a", &body);
    // A reviewer in an inbox turn with automatic routing for demo.
    let mut cfg = Config::load(&p).unwrap();
    cfg.seats[0].name = Seat::new("r1").unwrap();
    cfg.seats[0].role = Role::Reviewer;
    cfg.github.repos = vec!["demo".into()];
    cfg.github.review_pools.insert(
        "demo".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        },
    );
    cfg.save(&p).unwrap();
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let bridge = start_bridge_with(&d.0, &dir, &p, &["--seat", "r1"]);
    let trigger = hgl(
        &p,
        &[
            "note", "send", "--from", "claude", "--to", "r1", "--kind", "question", "--body", "go",
        ],
    )
    .output()
    .unwrap();
    assert!(trigger.status.success(), "{}", err(&trigger));
    until("the taskless batch receipt send ran", 60, &log, || {
        marker.exists()
    });

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (notes, receipt_events) = rt.block_on(async {
        let bus = hub.bus().await;
        let notes = bus
            .read_notes(&[Seat::new("claude").unwrap()], 0, 20, Duration::ZERO)
            .await
            .unwrap();
        let receipt_events = bus
            .history(
                hgl_ai_proto::STREAM_EVENTS,
                &hgl_ai_proto::EventKind::Receipt.subject(),
                chrono::DateTime::UNIX_EPOCH,
                20,
            )
            .await
            .unwrap();
        (notes, receipt_events)
    });
    let sent = notes
        .iter()
        .find(|n| n.note.kind == hgl_ai_proto::Kind::Receipt)
        .unwrap_or_else(|| panic!("no batch receipt: {notes:?}\n{}", log()));
    assert_eq!(sent.note.sender, Seat::new("r1").unwrap());
    assert_eq!(sent.note.recipient, Seat::new("claude").unwrap());
    assert_eq!(sent.note.repo.as_deref(), Some("demo"));
    assert_eq!(sent.note.issue, 8);
    assert_eq!(sent.note.head.as_deref(), Some(tip.as_str()));
    assert_eq!(receipt_events.len(), 1, "exactly one Receipt sidecar");
    assert_eq!(
        serde_json::from_slice::<hgl_ai_proto::Event>(&receipt_events[0].payload).unwrap(),
        hgl_ai_proto::Event::for_note(&sent.note).unwrap()
    );
    // The controller's intake binds the batch receipt to the draft PR and the tip.
    let bound = hgl_ai_gh::state::routed_batch_receipt(&cfg.github.owner, &sent.note, 8)
        .unwrap_or_else(|| {
            panic!(
                "intake cannot bind the batch receipt: {:?}\n{}",
                sent.note,
                log()
            )
        });
    assert_eq!(bound.batch, 12);
    assert_eq!(bound.tip, tip);
    assert_eq!(bound.members.len(), 1);
    assert_eq!(bound.members[0].pr, 7);
    stop_bridge(bridge, &log);
    drop(hub);
}

/// Whether `pid` runs: `kill -0` succeeds and it is no zombie.
#[cfg(feature = "integration-tests")]
fn running(pid: i32) -> bool {
    let exists = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    exists
        && std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
            s.rfind(')')
                .is_some_and(|i| !s[i + 1..].trim_start().starts_with('Z'))
        })
}

#[cfg(feature = "integration-tests")]
#[test]
fn pending_review_priority_orders_live_turns() {
    let d = Scratch::new("priority");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    let (_, seed) = remote(&g, &d.0, "demo");
    let head = g
        .run(&seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (mut cfg, p) = config(&d.0, &hub.url, &token);
    cfg.seats.push(SeatConfig {
        name: Seat::new("r1").unwrap(),
        role: Role::Reviewer,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: Some(4),
        headless: false,
    });
    cfg.save(&p).unwrap();
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let bin = d.0.join("bin");
    let calls = codex_home(&d.0).join("calls");
    let release = codex_home(&d.0).join("release");
    fake_codex(
        &d.0,
        r#"while [ ! -e "$CODEX_HOME/release" ]; do sleep 0.1; done"#,
    );
    fake_gh(&bin);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut bridge = hgl(&p, &["bridge", "run", "--seat", "r1"]);
    isolate(&mut bridge, &d.0);
    let log = std::fs::File::create(d.0.join("bridge.log")).unwrap();
    let _daemon = Daemon(
        bridge
            .env("PATH", path)
            .env("HGL_AI_LOG", "info")
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let bridge_log = || std::fs::read_to_string(d.0.join("bridge.log")).unwrap_or_default();
    until("reviewer advertised", 20, &bridge_log, || {
        out(&hgl(&p, &["hosts"]).output().unwrap()).contains("r1 reviewer/codex")
    });
    let send = |issue: &str, high: bool| {
        let mut args = vec![
            "note", "send", "--from", "claude", "--to", "r1", "--kind", "review", "--repo", "demo",
            "--issue", issue, "--head", &head, "--body", "review",
        ];
        if high {
            args.extend(["--priority", "high"]);
        }
        let o = hgl(&p, &args).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
    };
    send("1", false);
    until("first turn started", 30, &bridge_log, || calls.exists());
    send("2", false);
    send("3", false);
    send("4", true);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notes = rt.block_on(async {
        let client = async_nats::ConnectOptions::with_token(hub.token.clone())
            .connect(&hub.url)
            .await
            .unwrap();
        async_nats::jetstream::new(client)
            .get_stream(hgl_ai_proto::STREAM_NOTES)
            .await
            .unwrap()
    });
    until("all four reviews delivered to r1", 20, &bridge_log, || {
        let info = rt.block_on(notes.consumer_info("inbox-r1")).unwrap();
        info.num_pending == 0 && info.num_ack_pending == 4
    });
    std::fs::write(release, "go").unwrap();
    until("four turns", 60, &bridge_log, || {
        std::fs::read_to_string(&calls).is_ok_and(|s| s.lines().count() == 4)
    });
    let got = std::fs::read_to_string(calls).unwrap();
    let order: Vec<_> = got
        .lines()
        .map(|line| line.split('/').rev().nth(1).unwrap())
        .collect();
    assert_eq!(
        order,
        [
            "demo-1-review",
            "demo-4-review",
            "demo-2-review",
            "demo-3-review"
        ]
    );
}

#[cfg(feature = "integration-tests")]
#[test]
fn startup_drains_live_backlog_before_dispatch() {
    let d = Scratch::new("priority-startup");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    let (_, seed) = remote(&g, &d.0, "demo");
    let head = g
        .run(&seed, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (mut cfg, p) = config(&d.0, &hub.url, &token);
    cfg.seats.push(SeatConfig {
        name: Seat::new("r1").unwrap(),
        role: Role::Reviewer,
        binding: Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: Some(4),
        headless: false,
    });
    cfg.save(&p).unwrap();
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let send = |kind: &str, issue: &str, high: bool| {
        let mut args = vec![
            "note", "send", "--from", "claude", "--to", "r1", "--kind", kind, "--repo", "demo",
            "--issue", issue, "--body", "test",
        ];
        if kind == "review" {
            args.extend(["--head", &head]);
        }
        if high {
            args.extend(["--priority", "high"]);
        }
        let o = hgl(&p, &args).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
    };
    // Simulate a bridge crash with the high note delivered but unacknowledged.
    send("review", "99", true);
    // Exceed JetStream's default max_ack_pending as well as the bridge channel.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bus = hub.bus().await;
        let mut old = bus
            .inbox_with(
                &Seat::new("r1").unwrap(),
                hgl_ai_bus::InboxOptions {
                    ack_wait: Duration::from_secs(4),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let held = old.fetch(1, Duration::from_secs(2)).await.unwrap();
        assert_eq!(held[0].note.issue, 99);
        // Release it later, as JetStream does when a crashed holder's timer expires.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            held[0].nak(Duration::ZERO).await.unwrap();
        });
        drop(old);
        for i in 10000..11002 {
            let mut n = hgl_ai_proto::Note::new(
                Seat::new("claude").unwrap(),
                Seat::new("r1").unwrap(),
                hgl_ai_proto::Kind::Review,
                "normal",
            );
            n.repo = Some("demo".into());
            n.issue = i;
            n.head = Some(head.clone());
            bus.send(&n).await.unwrap();
        }
    });
    send("review", "88", true);
    send("closed", "88", false);
    let bin = d.0.join("bin");
    let calls = codex_home(&d.0).join("calls");
    fake_codex(&d.0, "");
    fake_gh(&bin);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut bridge = hgl(&p, &["bridge", "run", "--seat", "r1"]);
    isolate(&mut bridge, &d.0);
    let log = std::fs::File::create(d.0.join("bridge.log")).unwrap();
    let _daemon = Daemon(
        bridge
            .env("PATH", path)
            .env("HGL_AI_LOG", "info")
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let bridge_log = || std::fs::read_to_string(d.0.join("bridge.log")).unwrap_or_default();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !calls.exists(),
        "started while the older delivery was outstanding: {}",
        bridge_log()
    );
    until("first queued turn", 90, &bridge_log, || calls.exists());
    let got = std::fs::read_to_string(calls).unwrap();
    assert!(
        got.lines().next().unwrap().contains("demo-99-review"),
        "{got}\n{}",
        bridge_log()
    );
    assert!(!got.contains("demo-88-review"), "{got}");
}

#[cfg(feature = "integration-tests")]
#[test]
fn bridge_shuts_down_when_the_hub_stops() {
    let d = Scratch::new("shutdown-offline");
    let Some(mut hub) = Hub::start(&d.0) else {
        return;
    };
    let token = d.0.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (dir, p) = seat_host(&d.0, &hub, &token, "offline", "exit 0");
    assert!(hgl(&p, &["init"]).output().unwrap().status.success());
    let bridge = start_bridge(&d.0, &dir, &p);
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    until("seat advertised", 20, &log, || {
        out(&hgl(&p, &["hosts"]).output().unwrap()).contains("w1 implementor/codex")
    });
    hub.stop();
    stop_bridge(bridge, &log);
}

/// hgl-ai#764: `hgl-ai bridge run` for a headless controller requires an isolated
/// bridge-only release identity in `[controller] credential_file` (on both NKey hub
/// layouts and legacy shared-token hubs), refuses admin/seat reuse, does not load it for
/// non-headless bridge processes, ignores forged/unsigned release records, and honors
/// authenticated ones. Integration tier (hgl-ai#305): requires `nats-server`.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn headless_controller_bridge_enforces_release_authority_in_both_layouts() {
    use hgl_ai_bus::{
        Bus, Credential, InboxRelease, ReleaseDecision, ReleaseEntry, generate_release_seed,
        inbox_release_key, parse_credential,
    };
    use hgl_ai_install::{
        nats::{Auth, render_conf},
        users::{Registry, Role as HubRole},
    };
    use std::os::unix::fs::PermissionsExt as _;

    for accounts in [false, true] {
        let scratch = Scratch::new(if accounts { "cb-acct" } else { "cb-single" });
        let root = &scratch.0;
        let mut users = Registry::default();
        let admin_cred = users.issue("admin", HubRole::Admin, false).unwrap();
        let seat_cred = users.issue("host", HubRole::Seat, false).unwrap();
        let cb_cred = users
            .issue("controller-bridge", HubRole::ControllerBridge, false)
            .unwrap();
        std::fs::create_dir_all(root.join("store")).unwrap();
        let auth = if accounts {
            Auth::Accounts(&users)
        } else {
            Auth::Users(&users)
        };
        let conf = render_conf("127.0.0.1", 0, &root.join("store"), &auth);
        let Some(hub) = Hub::start_conf(root, conf, String::new()) else {
            panic!("the integration tier needs nats-server on PATH");
        };
        let credential = parse_credential(&admin_cred).unwrap().unwrap();
        let admin = Bus::connect_with(&hub.url, Some(credential.clone()))
            .await
            .unwrap();
        admin.provision().await.unwrap();
        let authority = Bus::connect_with(&hub.url, parse_credential(&cb_cred).unwrap())
            .await
            .unwrap();

        let save = |name: &str, text: &str| {
            let p = root.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            p
        };
        let admin_token = save("admin.cred", &admin_cred);
        let host_token = save("host.cred", &seat_cred);
        let cb_token = save("cb.cred", &cb_cred);

        let dir = root.join("host");
        std::fs::create_dir_all(&dir).unwrap();
        let (mut cfg, cfg_path) = config(&dir, &hub.url, &host_token);
        let binding = Binding {
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
            profile: None,
        };
        // The fake runtime precedes every bridge (step 4's worker included): a host
        // without `codex` would otherwise send the controller a startup alert that joins
        // its first turn (hgl-ai#1098).
        let prompts = codex_home(&dir).join("prompts");
        fake_codex(&dir, "cat >> \"$CODEX_HOME/prompts\"");
        cfg.seats = vec![
            SeatConfig {
                name: Seat::new("claude").unwrap(),
                role: Role::Controller,
                headless: true,
                binding: binding.clone(),
                cost: None,
                qualities: Vec::new(),
                fallback: vec![],
                memcap_gb: None,
            },
            SeatConfig {
                name: Seat::new("w1").unwrap(),
                role: Role::Implementor,
                headless: false,
                binding,
                cost: None,
                qualities: Vec::new(),
                fallback: vec![],
                memcap_gb: None,
            },
        ];
        cfg.save(&cfg_path).unwrap();

        // 1. Missing [controller] credential_file on an NKey hub is refused at startup.
        let o = hgl(&cfg_path, &["bridge", "run", "--seat", "claude"])
            .output()
            .unwrap();
        assert!(!o.status.success(), "accounts {accounts}: {}", out(&o));
        assert!(
            err(&o).contains("credential_file"),
            "accounts {accounts}: {}",
            err(&o)
        );

        // 2. Even when the bridge itself connects as admin, omitting [controller]
        //    credential_file (or passing admin there) is refused: release signing must
        //    stay isolated from the hub credential turns inherit.
        cfg.hub.token_file = admin_token.display().to_string();
        cfg.save(&cfg_path).unwrap();
        let o = hgl(&cfg_path, &["bridge", "run", "--seat", "claude"])
            .output()
            .unwrap();
        assert!(
            !o.status.success(),
            "accounts {accounts}: admin fallback refused"
        );
        cfg.hub.token_file = host_token.display().to_string();
        cfg.controller.credential_file = Some(admin_token.display().to_string());
        cfg.save(&cfg_path).unwrap();
        let o = hgl(&cfg_path, &["bridge", "run", "--seat", "claude"])
            .output()
            .unwrap();
        assert!(
            !o.status.success(),
            "accounts {accounts}: admin role refused"
        );
        assert!(
            err(&o).contains("controller-bridge"),
            "accounts {accounts}: {}",
            err(&o)
        );

        // 3. Passing a seat credential in [controller] credential_file is refused.
        cfg.controller.credential_file = Some(host_token.display().to_string());
        cfg.save(&cfg_path).unwrap();
        let o = hgl(&cfg_path, &["bridge", "run", "--seat", "claude"])
            .output()
            .unwrap();
        assert!(!o.status.success(), "accounts {accounts}: {}", out(&o));
        assert!(
            err(&o).contains("isolated") || err(&o).contains("controller-bridge"),
            "accounts {accounts}: {}",
            err(&o)
        );

        // 4. A non-headless bridge process (`--seat w1`) does NOT load [controller]
        //    credential_file at all, even if it points to a nonexistent path.
        cfg.controller.credential_file = Some(root.join("missing.cred").display().to_string());
        cfg.save(&cfg_path).unwrap();
        let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
        let prefix = credential.inbox_prefix().unwrap();
        let Credential::Nkey { seed, .. } = credential else {
            unreachable!()
        };
        let client = async_nats::ConnectOptions::with_nkey(seed)
            .custom_inbox_prefix(prefix)
            .connect(&hub.url)
            .await
            .unwrap();
        let hosts = watch_bucket(&jetstream::new(client), hgl_ai_proto::KV_HOSTS).await;
        let worker_bridge = start_isolated_bridge(root, &dir, &cfg_path, &["--seat", "w1"]);
        wait_for_update(hosts, "the non-headless seat", 15, &log, async || {
            admin
                .hosts()
                .await
                .unwrap()
                .iter()
                .any(|h| h.host == cfg.host && h.seats.iter().any(|s| s.seat.as_str() == "w1"))
        })
        .await;
        stop_bridge(worker_bridge, &log);

        // 5. Configure the dedicated controller-bridge credential.
        cfg.controller.credential_file = Some(cb_token.display().to_string());
        cfg.save(&cfg_path).unwrap();

        let controller = Seat::new("claude").unwrap();
        let stream = admin.notes_created().await.unwrap();
        let must_run = admin
            .send(&hgl_ai_proto::Note::new(
                Seat::new("coord").unwrap(),
                controller.clone(),
                hgl_ai_proto::Kind::Note,
                "[coord] Alert: forged release must not drop me",
            ))
            .await
            .unwrap()
            .seq;
        let now = chrono::Utc::now();
        let forged = InboxRelease {
            notes_stream: Some(stream),
            fence: None,
            decisions: [(
                must_run,
                ReleaseEntry {
                    decision: ReleaseDecision::Ack,
                    decided_at: now,
                },
            )]
            .into(),
            notices: Default::default(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        };
        admin
            .inbox_release_update(&controller, &forged, 0)
            .await
            .unwrap();

        let bridge = start_isolated_bridge(root, &dir, &cfg_path, &["--seat", "claude"]);
        until("forged record ignored and note ran", 25, &log, || {
            std::fs::read_to_string(&prompts)
                .map(|c| c.contains("forged release must not drop me"))
                .unwrap_or(false)
                && turn_ended_with(&log(), "claude", must_run)
        });
        let end = Instant::now() + Duration::from_secs(20);
        while !authority
            .inbox_release_get(&controller)
            .await
            .unwrap()
            .0
            .is_empty()
            || admin
                .inbox_held(&controller)
                .await
                .unwrap()
                .0
                .owed
                .contains(&must_run)
        {
            assert!(Instant::now() < end, "must_run never settled: {}", log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop_bridge(bridge, &log);

        // 6. Persist an authenticated Ack decision via `controller-bridge`: the
        //    restarted bridge acks `handled` without invoking codex.
        let handled = admin
            .send(&hgl_ai_proto::Note::new(
                Seat::new("coord").unwrap(),
                controller.clone(),
                hgl_ai_proto::Kind::Note,
                "[coord] Alert: authenticated release drops me without running",
            ))
            .await
            .unwrap()
            .seq;
        let (_, rev) = authority.inbox_release_get(&controller).await.unwrap();
        let legit = InboxRelease {
            notes_stream: Some(stream),
            fence: None,
            decisions: [(
                handled,
                ReleaseEntry {
                    decision: ReleaseDecision::Ack,
                    decided_at: chrono::Utc::now(),
                },
            )]
            .into(),
            notices: Default::default(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        };
        authority
            .inbox_release_update(&controller, &legit, rev)
            .await
            .unwrap();
        let bridge = start_isolated_bridge(root, &dir, &cfg_path, &["--seat", "claude"]);
        let end = Instant::now() + Duration::from_secs(20);
        while !authority
            .inbox_release_get(&controller)
            .await
            .unwrap()
            .0
            .is_empty()
        {
            assert!(
                Instant::now() < end,
                "handled release decision never cleared: {}",
                log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            log().contains(&format!(
                "carrying out saved release decision seat=claude seq={handled} action=Ack"
            )),
            "accounts {accounts}: {}",
            log()
        );
        let called = std::fs::read_to_string(&prompts).unwrap_or_default();
        assert!(
            !called.contains("authenticated release drops me without running"),
            "accounts {accounts}: authenticated Ack ran a turn: {called}"
        );
        stop_bridge(bridge, &log);
    }

    // 7. Legacy shared-token hub: headless bridge still refuses missing [controller]
    //    credential_file, and with an isolated NKey signer ignores unsigned records
    //    written by another shared-token client while honoring signed decisions.
    let scratch = Scratch::new("cb-shared-token");
    let root = &scratch.0;
    let Some(hub) = Hub::start(root) else {
        panic!("the integration tier needs nats-server on PATH");
    };
    let shared_bus = hub.bus().await;
    shared_bus.provision().await.unwrap();

    let dir = root.join("host");
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = root.join("shared.token");
    std::fs::write(&token_path, &hub.token).unwrap();
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let (mut cfg, cfg_path) = config(&dir, &hub.url, &token_path);
    cfg.seats = vec![SeatConfig {
        name: Seat::new("claude").unwrap(),
        role: Role::Controller,
        headless: true,
        binding: Binding {
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
            profile: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
    }];
    cfg.save(&cfg_path).unwrap();

    // Refused on shared-token hub without [controller] credential_file.
    let o = hgl(&cfg_path, &["bridge", "run", "--seat", "claude"])
        .output()
        .unwrap();
    assert!(
        !o.status.success(),
        "shared-token hub must require release signer"
    );
    assert!(err(&o).contains("credential_file"), "{}", err(&o));

    // Configure an isolated NKey signing key on the shared-token hub.
    let seed = generate_release_seed();
    let signer_path = root.join("release.nk");
    std::fs::write(
        &signer_path,
        Credential::render_nkey("controller-bridge", "controller-bridge", &seed),
    )
    .unwrap();
    std::fs::set_permissions(&signer_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    cfg.controller.credential_file = Some(signer_path.display().to_string());
    cfg.save(&cfg_path).unwrap();

    let controller = Seat::new("claude").unwrap();
    let stream = shared_bus.notes_created().await.unwrap();
    let unsigned_seq = shared_bus
        .send(&hgl_ai_proto::Note::new(
            Seat::new("coord").unwrap(),
            controller.clone(),
            hgl_ai_proto::Kind::Note,
            "[coord] Alert: unsigned on shared token must run",
        ))
        .await
        .unwrap()
        .seq;
    // Another shared-token client writes an unsigned release record directly to HGL_STATE.
    shared_bus
        .state_put(
            &inbox_release_key(&controller),
            &format!(
                r#"{{"seat":"claude","payload":"{{\"notes_stream\":{stream},\"decisions\":{{\"{unsigned_seq}\":{{\"decision\":{{\"action\":\"ack\"}},\"decided_at\":\"2026-12-03T00:00:00Z\"}}}},\"notices\":{{}}}}"}}"#
            ),
        )
        .await
        .unwrap();

    let prompts = codex_home(&dir).join("prompts");
    fake_codex(&dir, "cat >> \"$CODEX_HOME/prompts\"");
    let log = || std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default();
    let bridge = start_isolated_bridge(root, &dir, &cfg_path, &["--seat", "claude"]);
    until(
        "unsigned record ignored on shared-token hub",
        25,
        &log,
        || {
            std::fs::read_to_string(&prompts)
                .map(|c| c.contains("unsigned on shared token must run"))
                .unwrap_or(false)
                && turn_ended_with(&log(), "claude", unsigned_seq)
        },
    );
    let signed_bus = shared_bus.with_release_signer_seed(&seed).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while !signed_bus
        .inbox_release_get(&controller)
        .await
        .unwrap()
        .0
        .is_empty()
        || signed_bus
            .inbox_held(&controller)
            .await
            .unwrap()
            .0
            .owed
            .contains(&unsigned_seq)
    {
        assert!(
            Instant::now() < end,
            "unsigned_seq never settled: {}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop_bridge(bridge, &log);

    // Now write a legitimately signed Ack decision using the isolated signer: honored
    // without invoking codex.
    let signed_seq = signed_bus
        .send(&hgl_ai_proto::Note::new(
            Seat::new("coord").unwrap(),
            controller.clone(),
            hgl_ai_proto::Kind::Note,
            "[coord] Alert: signed on shared token drops cleanly",
        ))
        .await
        .unwrap()
        .seq;
    let (_, rev) = signed_bus.inbox_release_get(&controller).await.unwrap();
    let legit = InboxRelease {
        notes_stream: Some(stream),
        fence: None,
        decisions: [(
            signed_seq,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: chrono::Utc::now(),
            },
        )]
        .into(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    signed_bus
        .inbox_release_update(&controller, &legit, rev)
        .await
        .unwrap();
    let bridge = start_isolated_bridge(root, &dir, &cfg_path, &["--seat", "claude"]);
    let end = Instant::now() + Duration::from_secs(20);
    while !signed_bus
        .inbox_release_get(&controller)
        .await
        .unwrap()
        .0
        .is_empty()
    {
        assert!(
            Instant::now() < end,
            "signed decision never cleared: {}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let called = std::fs::read_to_string(&prompts).unwrap_or_default();
    assert!(
        !called.contains("signed on shared token drops cleanly"),
        "signed Ack on shared-token hub ran a turn: {called}"
    );
    stop_bridge(bridge, &log);
}

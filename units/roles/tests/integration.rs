//! One built program, a real checkout and bare forge. The programs for
//! other units are kit players. Shell glue supplies only their side effects.
use hgl_ai_kit::testing::{command_player::CommandPlayer, player::Contracts};
use hgl_ai_roles::Git;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
hgl_ai_kit::command_player_test!();

fn roots() -> [PathBuf; 1] {
    [Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts")]
}
fn read(p: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}
fn assign() -> Value {
    read(roots()[0].join("roles/cmd.roles.turn.v2.examples/ok/assign.json"))["request"].take()
}
fn script(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, format!("#!/bin/sh\nset -eu\n{text}\n")).unwrap();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(tmp, path).unwrap();
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    src: PathBuf,
    forge: PathBuf,
    git: Git,
    tree: CommandPlayer,
    cap: CommandPlayer,
    location: CommandPlayer,
    run: CommandPlayer,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("work/demo-12/src");
        let forge = root.join("forge.git");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&forge).unwrap();
        let config = root.join("gitconfig");
        fs::write(&config, "[user]\nname=bot\nemail=bot@example.invalid\n").unwrap();
        let git = Git::isolated(&config);
        git.run(&forge, ["init", "-q", "--bare", "-b", "main"])
            .unwrap();
        git.run(&src, ["init", "-q", "-b", "q12-fix"]).unwrap();
        git.run(&src, ["remote", "add", "origin", forge.to_str().unwrap()])
            .unwrap();
        git.run(&src, ["commit", "-q", "--allow-empty", "-m", "initial"])
            .unwrap();
        git.run(&src, ["push", "-q", "origin", "HEAD:main"])
            .unwrap();
        let player = |name: &str, id: &str, example: &str| {
            let p = CommandPlayer::new(&roots(), id, &root.join(name)).unwrap();
            p.answer(example).unwrap();
            p
        };
        let tree = player("tree", "cmd.tree.make.v1", "implement.json");
        let location = player("location", "cmd.seat.where.v1", "where.json");
        let cap = player("cap", "cmd.cap.run.v1", "passed.json");
        let run = player("run", "cmd.seat.run.v1", "codex-ok.json");
        fs::create_dir(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_hgl-ai-roles"), root.join("bin/roles"))
            .unwrap();
        script(
            &root.join("bin/hgl-ai"),
            r#"
case "$1" in
tree) exec tree/program "$@" ;;
note) exec roles "$@" ;;
cap)
    cap/program "$@" </dev/null >&2
    while [ "$1" != -- ]; do shift; done
    shift
    exec "$@" ;;
*) exit 2 ;;
esac"#,
        );
        let f = Self {
            _tmp: tmp,
            root,
            src,
            forge,
            git,
            tree,
            cap,
            location,
            run,
        };
        f.adaptor("exec run/program \"$@\"");
        f
    }

    fn adaptor(&self, finish: &str) {
        // A player does not edit the tree or call the agent CLI. Do that
        // as the agent, under cap and with only the run's environment.
        let text = r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
[ "$1" = run ]
[ "$2" = --account ] && [ "$4" = --serves ] && [ "$6" = --binding ] && [ "$8" = --cwd ]
cp "$7" actual-binding
cat >prompt
echo change >>"$9/file"
[ -z "${HGL_AI_HUB_CREDENTIAL:-}" ] || exit 1
if HGL_AI_NOTE_TOKEN=foreign hgl-ai note send --kind blocked --body forged >bad 2>&1; then exit 1; fi
hgl-ai note send --kind blocked --body check --repo other --issue 93 --head wrong --from other --json >stamped
hgl-ai note send --kind ready --to controller --body done --json >ack
"#;
        script(
            &self.root.join("bin/seat-claude"),
            &format!("{text}\n{finish}"),
        );
    }
    fn command(&self, req: &Value) -> Command {
        fs::write(self.root.join("request"), req.to_string()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hgl-ai-roles"));
        cmd.args(["roles", "turn", "--request", "request", "--json"])
            .current_dir(&self.root)
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HGL_AI_HUB_CREDENTIAL", "must-not-be-inherited")
            .env(
                "PATH",
                format!(
                    "{}/bin:{}",
                    self.root.display(),
                    std::env::var("PATH").unwrap()
                ),
            );
        cmd
    }
    fn turn(&self, req: &Value) -> Value {
        let output = self.command(req).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut lines = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        let result = lines.pop().unwrap();
        let mut record =
            json!({"args":["--request","request","--json"],"request":req,"result":result,"exit":0});
        if !lines.is_empty() {
            record["control"] = json!({"out":lines,"in":[]});
        }
        let mut contracts = Contracts::open(&roots()).unwrap();
        let errors = contracts.check("cmd.roles.turn.v2", &record);
        assert!(errors.is_empty(), "{errors:?} {record}");
        for msg in result["messages"].as_array().unwrap() {
            let kind = msg["kind"].as_str().unwrap();
            let version = if matches!(kind, "evt.roles.run" | "evt.roles.done") {
                2
            } else {
                1
            };
            let errors = contracts.check_value(&format!("{kind}.v{version}"), &msg["body"]);
            assert!(errors.is_empty(), "{errors:?} {msg}");
        }
        result
    }
    fn head(&self) -> String {
        self.git
            .run(&self.src, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .into()
    }
    fn pushed(&self, result: &Value) {
        let head = self.head();
        assert_eq!(result["round_end"]["head"], head, "{result}");
        assert_eq!(result["round_end"]["pushed"], true, "{result}");
        assert_eq!(result["handoff"]["role"]["head"], head);
        assert_eq!(
            self.git
                .run(&self.forge, ["rev-parse", "q12-fix"])
                .unwrap()
                .trim(),
            head
        );
        assert!(
            self.git
                .run(&self.src, ["status", "--porcelain"])
                .unwrap()
                .is_empty()
        );
    }
}

fn find<'a>(result: &'a Value, kind: &str) -> Option<&'a Value> {
    result["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["kind"] == kind)
}

#[test]
fn assist_mode_commits_and_pushes_what_a_turn_leaves() {
    let f = Fixture::new();
    let req = assign();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(r["handoff"]["role"]["commits"], json!([f.head()]));
    assert_eq!(f.tree.runs()[0]["request"]["user"]["seat"], req["seat"]);
    assert_eq!(f.tree.runs()[0]["request"]["create"], req["create"]);
    assert_eq!(f.location.runs()[0]["request"]["account"], "claude-a");
    let binding = json!({"seat":req["seat"],"number":1});
    assert_eq!(f.location.runs()[0]["request"]["binding"], binding);
    assert_eq!(read(f.root.join("actual-binding")), binding);
    let cap = f.cap.runs();
    let writable = cap[0]["args"]
        .as_array()
        .unwrap()
        .windows(2)
        .filter(|w| w[0] == "--writable")
        .map(|w| w[1].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        writable,
        json!([f.src, f.root.join("sessions/impl-demo-12.2")])
            .as_array()
            .unwrap()
            .as_slice()
    );
    let args = &f.run.runs()[0]["args"];
    assert!(
        args.as_array()
            .unwrap()
            .windows(4)
            .any(|a| a == ["--account", "claude-a", "--serves", "impl-demo#12"])
    );
    assert!(
        fs::read_to_string(f.root.join("prompt"))
            .unwrap()
            .contains("note-0007-7c1e")
    );
    let receipt = read(f.root.join("stamped"));
    let mut contracts = Contracts::open(&roots()).unwrap();
    for (kind, result) in [
        ("blocked", receipt.clone()),
        ("ready", read(f.root.join("ack"))),
    ] {
        let errors = contracts.check(
            "cmd.roles.note-send.v1",
            &json!({"args":["--kind",kind,"--body","check","--json"],"result":result,"exit":0}),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
    assert_eq!(receipt["issue"], 12);
    assert_eq!(receipt["repo"], "demo");
    assert_eq!(receipt["head"], r["record"]["start_head"]);
    assert_eq!(
        find(&r, "evt.roles.blocked").unwrap()["body"]["text"],
        "check"
    );
    assert!(find(&r, "evt.roles.ready").is_none());
    assert_eq!(read(f.root.join("ack"))["deferred"], true);
    let build = find(&r, "req.builder.run").unwrap();
    assert_eq!(build["body"]["purpose"], "ready");
    assert_eq!(build["body"]["head"], f.head());
    assert_eq!(r["handoff"]["role"]["asked"], json!([build["id"]]));
    let usage = find(&r, "evt.roles.run").unwrap();
    assert_eq!(usage["body"]["seat"], req["seat"]);
    assert_eq!(usage["body"]["binding"], 1);
}

#[test]
fn a_crash_publishes_one_failed_event_with_its_task_and_no_second_run() {
    let f = Fixture::new();
    f.run.answer("cannot-start.json").unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    f.pushed(&r);
    assert_eq!(f.run.runs().len(), 1);
    assert!(r["handoff"].get("model").is_none());
    assert!(find(&r, "req.builder.run").is_none());
    assert!(find(&r, "evt.roles.ready").is_none());
}

#[test]
fn a_restarted_bridge_pushes_the_owed_commit_once() {
    let f = Fixture::new();
    let hook = f.forge.join("hooks/pre-receive");
    script(&hook, "exit 1");
    let req = assign();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], false);
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert!(find(&r, "req.builder.run").is_none());
    let first = f.head();
    fs::remove_file(hook).unwrap();
    let mut retry = read(
        roots()[0].join("roles/cmd.roles.turn.v2.examples/ok/round-end-alone.json"),
    )["request"]
        .take();
    retry["owed"]["turn"] = req["turn_id"].clone();
    let result = f.turn(&retry);
    assert_eq!(result["outcome"], "clean", "{result}");
    assert_eq!(result["owed_end"]["turn"], req["turn_id"]);
    assert_eq!(result["owed_end"]["head"], first);
    assert_eq!(result["owed_end"]["commits"], json!([first]));
    assert_eq!(result["owed_end"]["pushed"], true);
    assert!(result.get("round_end").is_none());
    assert!(result["handoff"].get("model").is_none());
    assert!(result.get("run").is_none());
    assert_eq!(f.run.runs().len(), 1);
    assert_eq!(
        f.git
            .run(&f.forge, ["rev-parse", "q12-fix"])
            .unwrap()
            .trim(),
        first
    );
}

#[test]
fn a_dead_turn_keeps_its_link_and_the_followup_resumes() {
    let f = Fixture::new();
    let mut j = assign();
    let initial = f.head();
    let work = json!({"active":["earlier",initial],"stamp":{"seat":"impl-demo#12","family":"gpt","model":"old"}});
    fs::write(f.src.parent().unwrap().join("work.json"), work.to_string()).unwrap();
    fs::write(f.src.join("from-earlier"), "owed").unwrap();
    j["binding"]["session"] = "continued".into();
    let r = f.turn(&j);
    f.pushed(&r);
    assert_eq!(r["owed_end"]["turn"], "earlier");
    let parent = f.git.run(&f.src, ["rev-parse", "HEAD^"]).unwrap();
    assert_eq!(r["record"]["start_head"], parent.trim());
    assert_eq!(r["owed_end"]["head"], parent.trim());
    assert_eq!(r["round_end"]["commits"], json!([f.head()]));
    assert!(
        f.git
            .run(&f.src, ["log", "-1", "--format=%B", "HEAD^"])
            .unwrap()
            .contains("gpt/old")
    );
    assert!(
        f.run.runs()[0]["args"]
            .as_array()
            .unwrap()
            .windows(2)
            .any(|w| w == ["--resume", "continued"])
    );
}

#[test]
fn only_a_release_pass_at_the_clean_pushed_head_makes_ready_without_a_model() {
    let f = Fixture::new();
    let mut j = assign();
    let first = f.turn(&j);
    let mut pass = read(roots()[0].join("roles/note.test.v1.examples/ok/ready-pass.json"));
    pass["body"]["head"] = json!(f.head());
    pass["env"]["about"]["head"] = json!(f.head());
    pass["env"]["about"]["ask"] = first["handoff"]["role"]["asked"][0].clone();
    j["turn_id"] = "20261219T093000Z-impl-demo-12-2".into();
    j["handoff"] = json!({"revision":1,"record":first["handoff"]});
    j["notes"][0]["note"] = pass;
    let ready = f.turn(&j);
    assert_eq!(ready["outcome"], "clean", "{ready}");
    assert_eq!(
        find(&ready, "evt.roles.ready").unwrap()["about"]["head"],
        f.head()
    );
    assert!(ready.get("run").is_none());
    assert_eq!(f.run.runs().len(), 1);
    let mut wrong = j.clone();
    wrong["notes"][0]["note"]["env"]["about"]["ask"] = "another".into();
    assert!(find(&f.turn(&wrong), "evt.roles.ready").is_none());
    let head = f.head();
    let old = f.git.run(&f.src, ["rev-parse", "HEAD^"]).unwrap();
    f.git
        .run(&f.forge, ["update-ref", "refs/heads/q12-fix", old.trim()])
        .unwrap();
    let stale = f.turn(&j);
    let why = stale["failure"]["why"].as_str().unwrap();
    assert!(why.contains(&head) && why.contains(old.trim()), "{why}");
    assert!(find(&stale, "evt.roles.ready").is_none());
    f.git
        .run(&f.forge, ["update-ref", "refs/heads/q12-fix", &head])
        .unwrap();
    fs::write(f.src.join("dirty"), "uncommitted").unwrap();
    assert!(find(&f.turn(&j), "evt.roles.ready").is_none());
    assert_eq!(f.head(), head);
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_soft_limit_exchange_ends_the_capped_run_and_commits_the_work() {
    let f = Fixture::new();
    Command::new("mkfifo")
        .current_dir(&f.root)
        .arg("wait")
        .status()
        .unwrap();
    f.adaptor(
        r#"echo '{"cap":"soft","limit":"time","soft":"1h"}' >&2
exec cat wait"#,
    );
    let j = assign();
    let mut child = f
        .command(&j)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap());
    let mut warnings = vec![];
    let warning = loop {
        let line = lines.next().unwrap();
        assert!(line.get("warning").is_some(), "{line}");
        warnings.push(line.clone());
        if line["warning"]["body"]["progress"]
            .as_str()
            .unwrap()
            .contains("time")
        {
            break line;
        }
    };
    let end = json!({"turn":j["turn_id"],"warning":warning["warning"]["id"],"decision":{"action":"end"},"reason":"finish"});
    writeln!(child.stdin.take().unwrap(), "{end}").unwrap();
    let r = lines.next().unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(r["failure"]["ending"]["kind"], "controller-ended", "{r}");
    f.pushed(&r);
    let record = json!({"args":["--request","request","--json"],"request":j,"control":{"in":[end],"out":warnings},"result":r,"exit":0});
    let errors = Contracts::open(&roots())
        .unwrap()
        .check("cmd.roles.turn.v2", &record);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn a_held_turn_lock_defers_the_turn() {
    let f = Fixture::new();
    let lock = fs::File::create(f.src.parent().unwrap().join("roles-turn.lock")).unwrap();
    lock.lock().unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "busy");
    assert!(f.run.runs().is_empty());
}

#[test]
fn a_spent_allowance_keeps_the_previous_model_text_and_still_pushes() {
    let f = Fixture::new();
    let mut j = assign();
    j["handoff"] = read(
        roots()[0].join("roles/cmd.roles.turn.v2.examples/ok/round-end-alone.json"),
    )["request"]["handoff"]
        .clone();
    f.run.answer("claude-quota.json").unwrap();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "quota", "{r}");
    assert_eq!(r["run"]["result_ok"], false);
    assert!(r["handoff"].get("model").is_none());
    assert!(
        fs::read_to_string(f.root.join("prompt"))
            .unwrap()
            .contains("Drain answers once")
    );
    f.pushed(&r);
}

#[test]
fn only_success_replaces_the_model_part_and_the_role_stamps_the_turn() {
    let f = Fixture::new();
    // #2501 writes the captured summary under the binding's directory.
    let captures = f.root.join("sessions/impl-demo-12.2/captures");
    fs::create_dir_all(&captures).unwrap();
    let file = captures.join("turn.json");
    let captured = json!({
        "summary":json!({"turn":"wrong","done":"finished","layer":[]}).to_string(),
        "actions":[{"kind":"command","at":"20261202T143205Z","argv":"echo password=hidden","exit":0}],
        "files_changed":1
    });
    fs::write(&file, captured.to_string()).unwrap();
    f.adaptor(&format!(
        r#"run/program "$@" | sed '/"line":"result"/s|^{{|{{"capture":{},|'"#,
        json!(file)
    ));
    let j = assign();
    let r = f.turn(&j);
    f.pushed(&r);
    assert_eq!(r["handoff"]["model"]["turn"], j["turn_id"], "{r}");
    assert_eq!(r["handoff"]["model"]["done"], "finished");
    assert_eq!(r["record"]["files_changed"], 1);
    assert_eq!(r["record"]["actions"][0]["exit"], 0);
    assert!(!r.to_string().contains("hidden"));
    let hook = f.forge.join("hooks/pre-receive");
    script(&hook, "exit 1");
    let failed = f.turn(&j);
    assert_eq!(failed["outcome"], "failed");
    assert!(failed["handoff"].get("model").is_none());
}

#[test]
fn a_refusal_at_the_start_is_in_the_prompt_and_paid_by_the_followup() {
    let f = Fixture::new();
    let hook = f.forge.join("hooks/pre-receive");
    script(&hook, "exit 1");
    let mut j = assign();
    let first = f.turn(&j);
    let earlier = f.head();
    assert_eq!(first["round_end"]["pushed"], false);
    // The bare forge accepts the next push only once the writer runs.
    script(&hook, "test -f allow");
    f.adaptor("touch forge.git/allow\nexec run/program \"$@\"");
    j["owed"] = json!({"turn":"evt-first","refusal":"previous push refused"});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    let r = f.turn(&j);
    f.pushed(&r);
    assert_eq!(r["owed_end"]["turn"], "evt-first");
    assert_eq!(r["owed_end"]["pushed"], true);
    assert_eq!(r["owed_end"]["head"], earlier);
    assert_eq!(r["record"]["start_head"], earlier);
    assert!(
        fs::read_to_string(f.root.join("prompt"))
            .unwrap()
            .contains("push refused")
    );
}

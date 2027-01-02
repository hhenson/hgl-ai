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
    sync::OnceLock,
};
hgl_ai_kit::command_player_test!();
#[path = "ask/mod.rs"]
mod ask;
#[path = "author_build/mod.rs"]
mod author_build;
#[path = "busy/mod.rs"]
mod busy;
#[path = "close/mod.rs"]
mod close;
#[path = "conflict/mod.rs"]
mod conflict;
#[path = "debug/mod.rs"]
mod debug;
#[path = "deputy/mod.rs"]
mod deputy;
#[path = "distil/mod.rs"]
mod distil;
#[path = "ended/mod.rs"]
mod ended;
#[path = "escalate/mod.rs"]
mod escalate;
#[path = "exchange/mod.rs"]
mod exchange;
#[path = "follow_check/mod.rs"]
mod follow_check;
#[path = "layers/mod.rs"]
mod layers;
#[path = "lines/mod.rs"]
mod lines;
#[path = "main_failure/mod.rs"]
mod main_failure;
#[path = "main_moved/mod.rs"]
mod main_moved;
#[path = "mend/mod.rs"]
mod mend;
#[path = "overridden/mod.rs"]
mod overridden;
#[path = "passed/mod.rs"]
mod passed;
#[path = "pin/mod.rs"]
mod pin;
#[path = "place/mod.rs"]
mod place;
#[path = "platform/mod.rs"]
mod platform;
#[path = "prepared/mod.rs"]
mod prepared;
#[path = "programs/mod.rs"]
mod programs;
#[path = "record/mod.rs"]
mod record;
#[path = "relay/mod.rs"]
mod relay;
#[path = "review/mod.rs"]
mod review;
#[path = "said/mod.rs"]
mod said;
#[path = "stalled/mod.rs"]
mod stalled;
#[path = "test_writer/mod.rs"]
mod test_writer;
#[path = "triage/mod.rs"]
mod triage;

#[path = "../tests/support/inputs.rs"]
mod inputs;
#[path = "../tests/support/service.rs"]
mod service;

/// The contract file at `path` under `contracts/`.
fn contract(path: &str) -> Value {
    serde_json::from_str(&inputs::CONTRACTS[path]).unwrap()
}
fn check(id: &str, value: &Value) -> Vec<String> {
    let mut contracts = Contracts::built().unwrap();
    contracts.check(id, value)
}

#[test]
fn embedded_turn_schema_rejects_a_malformed_result() {
    let mut record = contract("roles/cmd.roles.turn.v3.examples/ok/assign.json");
    let mut contracts = Contracts::built().unwrap();
    let errors = contracts.check("cmd.roles.turn.v3", &record);
    assert!(errors.is_empty(), "{errors:?}");

    record["result"]["outcome"] = json!(false);
    let errors = contracts.check("cmd.roles.turn.v3", &record);
    assert!(!errors.is_empty(), "{record}");
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let program = if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-roles")
    } else {
        PathBuf::from(env!("CARGO_BIN_EXE_hgl-ai-roles"))
    };
    // Here, before a test waits for what the program would send.
    assert!(program.is_file(), "{}: no such program", program.display());
    program
}
fn read(p: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}
fn assign() -> Value {
    contract("roles/cmd.roles.turn.v3.examples/ok/assign.json")["request"].take()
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
    copy: CommandPlayer,
    free: CommandPlayer,
    remove: CommandPlayer,
    cap: CommandPlayer,
    location: CommandPlayer,
    run: CommandPlayer,
    /// The role that [`Fixture::asked`] waits for, to kill it from another thread.
    asking: prepared::Shared,
}

impl Fixture {
    fn new() -> Self {
        Self::below("")
    }

    /// The fixture in the directory `below` of its temporary one.
    fn below(below: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join(below);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("work/demo-12/src");
        let forge = root.join("forge.git");
        // Model the host's scratch separately from the task filesystem.
        fs::create_dir(root.join("scratch")).unwrap();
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
        // The task's start is a commit of the clone, as Ready's merge loss check reads it.
        let start = git.run(&src, ["rev-parse", "HEAD"]).unwrap();
        fs::write(root.join("task-main"), start.trim()).unwrap();
        let player = |name: &str, id: &str, example: &str| {
            let schema = format!("{id}.schema.json");
            let ok = format!("{id}.examples/ok/");
            let bad = format!("{id}.examples/bad/");
            let staged = inputs::staged(|path| {
                path.split_once('/').is_some_and(|(_, file)| {
                    file == schema || file.starts_with(&ok) || file.starts_with(&bad)
                })
            });
            let contracts = [staged.path().to_owned()];
            let p = CommandPlayer::new(&contracts, id, &root.join(name)).unwrap();
            p.answer(example).unwrap();
            p
        };
        let tree = player("tree", "cmd.tree.make.v1", "implement.json");
        let copy = player("copy", "cmd.tree.copy.v1", "debug.json");
        let free = player("free", "cmd.tree.free.v1", "gate-builder.json");
        let remove = player("remove", "cmd.tree.remove.v2", "removed.json");
        let location = player("location", "cmd.seat.where.v1", "where.json");
        let cap = player("cap", "cmd.cap.run.v2", "passed.json");
        let run = player("run", "cmd.seat.run.v1", "codex-ok.json");
        fs::create_dir(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(program(), root.join("bin/roles")).unwrap();
        script(
            &root.join("bin/hgl-ai"),
            &format!(
                "root=.{}{}",
                ended::HOLD,
                r#"
case "$1" in
tree)
    if [ "$2" = set-branch ] && [ -f set-branch-answer ]; then
        cat set-branch-answer; exit 1
    elif [ -L bin/tree ]; then
        if [ "$2" = make ]; then cp "$4" tree-request; fi
        export GIT_CONFIG_GLOBAL="$PWD/gitconfig" GIT_CONFIG_NOSYSTEM=1
        exec bin/tree "$@"
    elif [ "$2" = remove ]; then
        echo "$*" >>removals
        # Hold tree until roles stops it, or answer outside the examples.
        if [ -p hold ]; then head -n 1 <>hold & echo $! >descendant; echo held >started; wait; fi
        if [ -f remove-answer ]; then cat remove-answer; exit "$(cat remove-exit)"; fi
        shift 2
        exec remove/program "$@"
    elif [ "$2" = free ] && [ -f free-answer ]; then
        # A refusal of the test's choice.
        cat free-answer; exit 1
    elif [ "$2" = free ] && [ -f child-stays ] && [ ! -f run-ended ]; then
        echo '{"code":"early","error":"the run still goes on"}'; exit 1
    elif [ "$2" = free ]; then
        free/program "$@" >released || { cat released; exit 1; }
        sed 's/=gate"/"/' released
    elif [ "$2" = copy ]; then
        if [ -f copy-answer ]; then cat copy-answer; exit 1; fi
        exec copy/program "$@"
    elif [ "$2" = list ]; then
        echo "$*" >>tree-lists
        cat list-answer
    elif [ -f make-answer ]; then
        # A refusal that tree's examples do not have.
        cat make-answer; exit 1
    elif [ -f task-main ]; then
        tree/program "$@" >made || { cat made; exit 1; }
        if [ -f detached ]; then
            cat detached
        else
            sed "s/a1b2c3d4e5f60718293a4b5c6d7e8f9011223344/$(cat task-main)/g" made
        fi
    else
        exec tree/program "$@"
    fi ;;
note|ask|act|roles|issue|record) exec roles "$@" ;;
help)
    if [ -f help-answer ]; then cat help-answer; exit 1; fi
    echo '{"groups":[{"group":"build","unit":"builder"},{"group":"issues","unit":"forge"},{"group":"test","unit":"tester"}],"conflicts":[]}' ;;
build|test|issues)
    # The answer of `hgl-ai` where the unit's program is not there, else a unit's own.
    if [ -f "no-$1" ]; then echo '{"error":"no program"}'; exit 1; fi
    exit 2 ;;
cap)
    # Play cap's own failures and kills, including a truncated stream.
    cap/program "$@" </dev/null >cap-record || {
        code=$?
        cat cap-record >&2
        if [ -f cap-error ]; then cat cap-error >&2; fi
        if [ -f truncated ]; then printf '{"line":'; fi
        exit "$code"
    }
    if [ -f not-started ]; then
        # The file can hold more edits of the result.
        code=1
        if grep -q '"time_limit":true' not-started; then code=143; fi
        sed -e "s/\"status\":0/\"status\":$code/;s/\"command_status\":0/\"command_status\":$code/;s/\"started\":true/\"started\":false/" -f not-started cap-record >&2
        exit "$code"
    fi
    record=
    while [ "$1" != -- ]; do
        if [ "$1" = --slice-record ]; then record=$2; fi
        shift
    done
    shift
    code=0
    if [ -n "$record" ] && [ -d cgroup ]; then
        # Play the slice of the run: the group of its command, which no kernel fills.
        slice=app-hgl_ai_cap_$$_0_1.slice
        group=cgroup/$slice
        mkdir -p "$group"
        echo "populated 1" >"$group/cgroup.events"
        : >"$group/cgroup.kill"
        printf '{"slice":"%s","cgroup":"/%s","boot_id":"%s"}\n' "$slice" "$slice" \
            "$(cat /proc/sys/kernel/random/boot_id)" >"$record"
        if [ -f supervisors-die ]; then
            # The command goes on alone, and says itself when the slice is empty.
            rm supervisors-die
            kill -9 "$PPID"
            HIDDEN=$group "$@" &
            kill -9 $$
        fi
        HIDDEN=$group sh -c 'echo $$ >"$1/cgroup.procs"; shift; exec "$@"' sh "$group" "$@" || code=$?
        # A hidden child that the command left says itself when the slice is empty.
        # In one step: roles reads the file meanwhile.
        if [ ! -f child-stays ]; then
            echo "populated 0" >"$group/next"
            mv "$group/next" "$group/cgroup.events"
        fi
    else
        "$@" || code=$?
    fi
    if [ -f cap-reply ]; then
        cat cap-reply >&2
        exit "$code"
    fi
    if [ -f supervisor-error ]; then
        echo "cap supervisor failed" >&2
        exit 1
    fi
    if [ -f conflicting-results ]; then
        # Report a non-start before the normal result for the same exit.
        sed -n 's/"status":0/"status":1/;s/"command_status":0/"command_status":1/;s/"started":true/"started":false/p' cap-record >&2
    fi
    # A normal cap exit reports the wrapped command's actual status.
    if [ -f mismatch ]; then cat cap-record >&2
    else sed "s/\"status\":0/\"status\":$code/;s/\"command_status\":0/\"command_status\":$code/" cap-record >&2
    fi
    exit "$code" ;;
*) exit 2 ;;
esac"#
            ),
        );
        let f = Self {
            _tmp: tmp,
            root,
            src,
            forge,
            git,
            tree,
            copy,
            free,
            remove,
            cap,
            location,
            run,
            asking: prepared::Shared::default(),
        };
        f.adaptor("exec run/program \"$@\"");
        // Never the settings of the user who runs these tests, which name a real forge.
        f.host_file("[roles]\n");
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
hgl-ai note send --kind ready --headline Sooner. --to controller --body done --json >ack
"#;
        script(
            &self.root.join("bin/seat-claude"),
            &format!("{text}\n{finish}"),
        );
    }
    /// From here on cap records a slice in groups that the fixture plays. The program reads
    /// the kernel's groups alone, so [`role_helper`] plays the role.
    fn groups(&self) {
        if !cfg!(target_os = "linux") || self.root.join("cgroup").exists() {
            return;
        }
        fs::create_dir(self.root.join("cgroup")).unwrap();
        fs::write(self.root.join("cgroup/cgroup.controllers"), "").unwrap();
        // The harness writes to stdout before the test: only the role gets the real one.
        let text = format!(
            r#"{ROLE}="$(printf '%s\n' "$@")"
export {ROLE}
exec '{}' --exact role_helper --nocapture 3>&1 >/dev/null"#,
            std::env::current_exe().unwrap().display()
        );
        script(&self.root.join("bin/role-helper"), &text);
    }
    fn role(&self) -> PathBuf {
        let helper = self.root.join("bin/role-helper");
        if helper.exists() { helper } else { program() }
    }
    fn command(&self, req: &Value) -> Command {
        self.role_command("turn", req)
    }
    fn role_command(&self, action: &str, req: &Value) -> Command {
        fs::write(self.root.join("request"), req.to_string()).unwrap();
        let mut cmd = Command::new(self.role());
        cmd.args(["roles", action, "--request", "request", "--json"])
            .current_dir(&self.root)
            .env("TMPDIR", self.root.join("scratch"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("HGL_AI_TEST_CGROUPS", self.root.join("cgroup"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HGL_AI_HUB_CREDENTIAL", "must-not-be-inherited")
            // Never the endpoint of a bridge whose turn runs these tests.
            .env_remove("HGL_AI_NOTE_ENDPOINT")
            .env_remove("HGL_AI_NOTE_TOKEN")
            .env(
                "PATH",
                format!(
                    "{}/bin:{}",
                    self.root.display(),
                    std::env::var("PATH").unwrap()
                ),
            );
        let settings = self.root.join("config/hgl-ai/host.toml");
        if settings.exists() {
            cmd.env("HGL_AI_HOST_FILE", settings);
        }
        cmd
    }
    fn turn(&self, req: &Value) -> Value {
        let output = self.command(req).output().unwrap();
        self.checked(req, &["--request", "request", "--json"], output)
    }
    /// The result of a finished command, checked with its messages.
    fn checked(&self, req: &Value, args: &[&str], output: std::process::Output) -> Value {
        assert!(output.status.success(), "{output:?}");
        let mut lines = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        let result = lines.pop().unwrap();
        let mut record = json!({"args":args,"request":req,"result":result,"exit":0});
        if !lines.is_empty() {
            record["control"] = json!({"out":lines,"in":[]});
        }
        let mut contracts = Contracts::built().unwrap();
        let schema = if req.get("mend").is_some() {
            "cmd.roles.turn.v5"
        } else {
            "cmd.roles.turn.v3"
        };
        let errors = contracts.check(schema, &record);
        assert!(errors.is_empty(), "{errors:?} {record}");
        for msg in result["messages"].as_array().unwrap() {
            let kind = msg["kind"].as_str().unwrap();
            let version = if matches!(
                kind,
                "evt.roles.run"
                    | "evt.roles.done"
                    | "evt.roles.receipt"
                    | "evt.roles.signoff"
                    | "req.builder.run"
            ) {
                2
            } else {
                1
            };
            let mut body = msg["body"].clone();
            if kind == "evt.roles.run" {
                // The bridge writes the vendor account's fingerprint (hgl-ai#2566).
                assert!(body.get("account").is_none(), "{msg}");
                body["account"] = json!("0123456789ab");
            }
            let errors = contracts.check_value(&format!("{kind}.v{version}"), &body);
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
    /// The tip of `branch` on the forge, as the checkout's origin has it.
    fn on_forge(&self, branch: &str) -> String {
        let name = format!("refs/heads/{branch}");
        let tip = self.git.run(&self.src, ["ls-remote", "origin", &name]);
        let tip = tip.unwrap();
        tip.split_whitespace().next().unwrap_or_default().into()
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

const ROLE: &str = "HGL_AI_TEST_ROLE";

/// Not a test: where [`ROLE`] has arguments, one a line, the program's `main` with the groups
/// that `HGL_AI_TEST_CGROUPS` names. Its stdout is descriptor 3.
#[test]
fn role_helper() {
    use std::os::fd::AsFd as _;
    let Ok(args) = std::env::var(ROLE) else {
        return;
    };
    // SAFETY: both calls change only this process's own descriptors.
    assert!(unsafe { libc::dup2(3, 1) == 1 && libc::close(3) == 0 });
    let stdin = std::io::stdin();
    let cmd = hgl_ai_roles::Roles {
        env: std::env::vars_os().filter(|(key, _)| key != ROLE).collect(),
        input_fd: Some(stdin.as_fd()),
    };
    let args: Vec<String> = args.lines().map(String::from).collect();
    let code = hgl_ai_roles::health::run_args(
        &cmd,
        &args,
        hgl_ai_kit::command::parse,
        &mut stdin.lock(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::exit(code);
}

/// The author's text in a Ready that a pass made, and what the role writes after it.
const SAID: &str = "\n\ndone\n\nThe bridge added this result after the author's text above.";

/// An outstanding ask whose id looks like a build's.
const OTHER_ASK: &str = "20261218-120000-aa0001";

impl Fixture {
    /// The turn that brings the release pass of the Ready `build` at HEAD, as the bridge
    /// matched it to the id that it gave the request.
    fn ready_pass(&self, handoff: &Value, build: &Value) -> Value {
        let mut j = assign();
        j["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
        let mut note = contract("roles/note.test.v1.examples/ok/ready-pass.json");
        service::sent(&mut note);
        note["body"]["head"] = json!(self.head());
        note["body"]["build"] = build.clone();
        note["body"]["unit"] = json!("repository");
        let env = note["env"].as_object_mut().unwrap();
        env.remove("to");
        env.insert("to_parts".into(), j["seat"].clone());
        env["about"] = json!({"repo":"demo","issue":12,"head":self.head(),"ask":"evt-ready"});
        j["notes"][0]["note"] = note;
        j["notes"][0]["matched"] = json!({"id":"evt-ready","kind":"build","ref":build,
            "head":self.head(),"purpose":"ready","platform":"linux"});
        j["handoff"] = json!({"revision":1,"record":handoff});
        j["handoff"]["record"]["role"]["asked"] = json!([OTHER_ASK, "evt-ready"]);
        j
    }
}

/// The work of the turn is pushed, and its Ready was refused for `reason` (hgl-ai#6699).
fn refused_ready(f: &Fixture, r: &Value, reason: &str) {
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "crashed", "{r}");
    assert_eq!(r["round_end"]["pushed"], true, "{r}");
    assert!(find(r, "req.builder.run").is_none(), "{r}");
    let refused = &r["failure"]["ready_refused"];
    assert_eq!(refused["head"], f.head(), "{r}");
    let why = refused["reason"].as_str().unwrap_or_default();
    assert!(why.contains(reason), "{reason}: {r}");
}

/// The turn failed for `reason`, and its text gives the operator each of `ways`.
fn names(result: &Value, reason: &str, ways: &[&str]) {
    let why = result["failure"]["why"].as_str().or(result["why"].as_str());
    let why = why.unwrap_or_else(|| panic!("no reason: {result}"));
    for part in std::iter::once(&reason).chain(ways) {
        assert!(why.contains(*part), "{part}: {why}");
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
fn child_commands_inherit_the_selected_host_settings_only() {
    let f = Fixture::new();
    for program in ["hgl-ai", "seat-claude"] {
        let path = f.root.join("bin").join(program);
        fs::rename(&path, path.with_extension("player")).unwrap();
        script(
            &path,
            r#"
[ -z "${HGL_AI_HUB_CREDENTIAL:-}" ] && [ -z "${FORGE_TOKEN:-}" ] || exit 1
printf '%s\n%s\n' "${HGL_AI_HOST_FILE:-}" "${XDG_CONFIG_HOME:-}" >"$1.settings"
exec "$0.player" "$@""#,
        );
    }
    let xdg = f.root.join("custom-config");
    let set = "[roles]\nforge_answer = \"2m\"\n";
    fs::write(f.root.join("explicit.toml"), set).unwrap();
    for (flag, expected) in [(None, "env.toml"), (Some("explicit.toml"), "explicit.toml")] {
        let mut cmd = f.command(&assign());
        cmd.env("XDG_CONFIG_HOME", &xdg)
            .env("HGL_AI_HOST_FILE", "env.toml")
            .env("FORGE_TOKEN", "must-not-be-inherited");
        if let Some(file) = flag {
            cmd.args(["--host-file", file]);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        for child in ["tree", "where", "cap", "run"] {
            let got = fs::read_to_string(f.root.join(format!("{child}.settings"))).unwrap();
            assert_eq!(got, format!("{expected}\n{}\n", xdg.display()), "{child}");
        }
    }
    // The role reads its own waits there too, and keeps the last good ones.
    let kept = read(f.root.join("state/hgl-ai/roles/settings.json"));
    assert_eq!(kept, json!({"forge_answer":120}));
}

#[test]
fn note_send_reads_dash_from_the_turn_input() {
    let f = Fixture::new();
    fs::write(f.root.join("-"), "wrong source").unwrap();
    f.adaptor(
        r#"printf 'first\nsecond\n' | hgl-ai note send --kind done --body-file - --json >sent
exec run/program "$@""#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(
        find(&r, "evt.roles.done").unwrap()["body"]["text"],
        "first\nsecond\n"
    );
}

#[test]
fn only_agy_gets_a_terminal_in_its_sandbox() {
    for runtime in ["claude", "agy"] {
        let f = Fixture::new();
        let adaptor = f.root.join(format!("bin/seat-{runtime}"));
        if runtime != "claude" {
            fs::copy(f.root.join("bin/seat-claude"), adaptor).unwrap();
        }
        let mut req = assign();
        req["binding"]["runtime"] = json!(runtime);
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        let cap = f.cap.runs();
        let args = cap[0]["args"].as_array().unwrap();
        let own = args.iter().take_while(|a| **a != "--");
        let asked = own.filter(|a| **a == "--terminal").count();
        assert_eq!(asked, usize::from(runtime == "agy"), "{args:?}");
    }
}

#[test]
fn login_files_from_where_are_passed_to_cap_as_grant_read() {
    let cap_args = |where_example: &str| {
        let f = Fixture::new();
        f.location.answer(where_example).unwrap();
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], "clean", "{where_example}: {r}");
        let raw: Vec<String> = f.cap.runs()[0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect();
        let root = f.root.to_string_lossy().trim_end_matches('/').to_owned();
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == "--binding" && i + 1 < raw.len() {
                out.push(raw[i].clone());
                out.push("<binding>".into());
                i += 2;
            } else if raw[i] == "--slice-record" && i + 1 < raw.len() {
                let path = raw[i + 1].replace(&root, "<root>");
                assert!(
                    path.starts_with("<root>/state/hgl-ai/roles/host-a=demo=12.run.")
                        && path.ends_with(".slice"),
                    "{path}"
                );
                out.push(raw[i].clone());
                out.push("<slice-record>".into());
                i += 2;
            } else if raw[i] == "--readable"
                && i + 1 < raw.len()
                && raw[i + 1]
                    .replace(&root, "<root>")
                    .starts_with("<root>/scratch/roles-client-")
            {
                out.push(raw[i].clone());
                out.push("<root>/scratch/roles-client-<rand>".into());
                i += 2;
            } else {
                out.push(raw[i].replace(&root, "<root>"));
                i += 1;
            }
        }
        out
    };

    let absent = cap_args("where.json");
    let empty = cap_args("no-login-files.json");
    assert_eq!(absent, empty);
    assert!(!absent.iter().any(|a| a == "--grant-read"), "{absent:?}");

    let with_files = cap_args("login-files.json");
    let sep = with_files.iter().position(|a| a == "--").unwrap();
    let grants: Vec<&str> = with_files[..sep]
        .windows(2)
        .filter(|w| w[0] == "--grant-read")
        .map(|w| w[1].as_str())
        .collect();
    let expected: Vec<String> =
        contract("seat/cmd.seat.where.v1.examples/ok/login-files.json")["result"]["login_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
    assert_eq!(grants, expected, "{with_files:?}");

    let mut stripped = Vec::new();
    let mut i = 0;
    while i < with_files.len() {
        if i < sep && with_files[i] == "--grant-read" {
            i += 2;
        } else {
            stripped.push(with_files[i].clone());
            i += 1;
        }
    }
    assert_eq!(stripped, absent);

    // A malformed login_files reply fails before cap is started.
    let f = Fixture::new();
    let seat = f.root.join("bin/seat-claude");
    script(
        &seat,
        r#"if [ "$1" = where ]; then echo '{"dir":"sessions/a","login_files":["relative/token"]}'; exit 0; fi
exec run/program "$@""#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed", "{r}");
    assert!(f.cap.runs().is_empty(), "{:?}", f.cap.runs());
}

#[test]
fn a_redirected_author_target_refuses_the_turn_before_cap() {
    let f = Fixture::new();
    let cargo = f.src.parent().unwrap().join("tmp/author-cargo");
    fs::create_dir_all(&cargo).unwrap();
    std::os::unix::fs::symlink(f.root.join("scratch"), cargo.join("target")).unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed", "{r}");
    assert!(
        r["failure"]["ending"]["why"]
            .as_str()
            .unwrap()
            .contains("target"),
        "{r}"
    );
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
    assert!(find(&r, "req.builder.run").is_none());
    assert_eq!(f.free.runs().len(), 1);
}

#[test]
fn assist_mode_commits_and_pushes_what_a_turn_leaves() {
    let f = Fixture::new();
    f.adaptor(
        r#"
test "$CARGO_HOME" = "$HGL_AI_TASK_DIR/tmp/author-cargo/home"
test "$CARGO_TARGET_DIR" = "$HGL_AI_TASK_DIR/tmp/author-cargo/target"
test "$CARGO_BUILD_JOBS" = 4
test "$RUST_TEST_THREADS" = 4
echo cached >"$CARGO_TARGET_DIR/kept"
exec run/program "$@""#,
    );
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
        json!([
            f.src,
            f.root.join("sessions/impl-demo-12.2"),
            f.root.join("work/demo-12/tmp/author-cargo/home"),
            f.root.join("work/demo-12/tmp/author-cargo/target")
        ])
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
    let mut contracts = Contracts::built().unwrap();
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
    assert!(build.get("id").is_none());
    // Only the bridge knows the id of the ask.
    assert_eq!(r["handoff"]["role"]["asked"], json!([]));
    let usage = find(&r, "evt.roles.run").unwrap();
    assert_eq!(usage["body"]["seat"], req["seat"]);
    assert_eq!(usage["body"]["binding"], 1);
}

#[test]
fn a_crash_publishes_one_failed_event_with_its_task_and_no_second_run() {
    let f = Fixture::new();
    f.run.answer("cannot-start.json").unwrap();
    let start = f.head();
    let j = assign();
    let r = f.turn(&j);
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"start-failed","why":"no such program"}),
        "{r}"
    );
    assert_eq!(r["outcome"], "failed", "{r}");
    // The fixture edited the tree before reporting that the model could not start.
    assert_writer(&r, &j, &start);
    assert!(find(&r, "evt.roles.run").is_none());
    assert!(r.get("run").is_none());
    f.pushed(&r);
    assert_eq!(f.run.runs().len(), 1);
    assert!(r["handoff"].get("model").is_none());
    assert!(find(&r, "req.builder.run").is_none());
    assert!(find(&r, "evt.roles.ready").is_none());
}

fn assert_no_provider(r: &Value) {
    assert!(find(r, "evt.roles.run").is_none(), "{r}");
    assert!(r.get("run").is_none());
    assert_eq!(r["record"]["can_write"], false);
    assert_eq!(r["record"]["family"], Value::Null);
}

fn assert_writer(r: &Value, j: &Value, start: &str) {
    assert_eq!(r["record"]["can_write"], true);
    assert_eq!(r["record"]["family"], j["binding"]["family"]);
    assert_eq!(r["record"]["start_head"], start);
}

/// The program `bin` of another unit, built here.
fn built(unit: &str, bin: &str) -> PathBuf {
    let build_dir = std::env::var_os("HGL_AI_BUILD_DIR")
        .expect("run the Roles integration recipe to build another unit");
    let target = PathBuf::from(build_dir).join(unit);
    let status = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["build", "--locked", "--manifest-path"])
        .arg(format!("../{unit}/Cargo.toml"))
        .args(["--bin", bin, "--target-dir"])
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success(), "could not build {unit}: {status}");
    target.join("debug").join(bin)
}

impl Fixture {
    fn use_real_tree(&mut self) {
        static TREE: OnceLock<PathBuf> = OnceLock::new();
        let binary = TREE.get_or_init(|| built("tree", "tree"));
        assert!(
            binary.is_file(),
            "missing staged Tree at {}",
            binary.display()
        );
        std::os::unix::fs::symlink(binary, self.root.join("bin/tree")).unwrap();
        fs::rename(self.root.join("work/demo-12"), self.root.join("seed")).unwrap();
        fs::rename(&self.forge, self.root.join("demo.git")).unwrap();
        self.src = self.root.join("work/.tasks/demo-12/demo-12/src");
        self.host_file(&format!(
            "[roles]\n[tree]\nhost='host-a'\nwork_root='{0}/work'\nclone_url='{0}/{{repo}}.git'\n",
            self.root.display()
        ));
    }
}

/// The handoff of a writer whose last round end was at `head` on `branch`, on another host.
fn moved(head: &str, branch: &str) -> Value {
    json!({"revision":1,"record":{"role":{
        "turn":"20261219T083000Z-host-z-impl-demo-12-1-1","head":head,
        "branch":branch,"host":"host-z"}}})
}

#[test]
fn reassigned_writer_starts_at_the_confirmed_commit_with_normal_create_defaults() {
    let mut f = Fixture::new();
    f.git
        .run(
            &f.src,
            ["commit", "-qm", "previous writer", "--allow-empty"],
        )
        .unwrap();
    let head = f.head();
    f.git
        .run(&f.src, ["push", "-q", "origin", "HEAD:previous-writer"])
        .unwrap();
    f.use_real_tree();

    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    req["binding"]["number"] = json!(2);
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-2-1");
    req["target"]["resume_head"] = json!(head);
    req["handoff"] = moved(&head, "previous-writer");
    let (result, prepared) = f.bound(&req, prepared::accept);
    assert_eq!(prepared.unwrap()["start_head"], head);
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert_eq!(result["round_end"]["head"], f.head());
    assert_eq!(
        f.git.run(&f.src, ["rev-parse", "HEAD^"]).unwrap().trim(),
        head
    );
    let make = read(f.root.join("tree-request"));
    assert_eq!(
        make["create"],
        json!({
            "kind":"implement", "title":"Fix drain", "head":head,
            "branch":"previous-writer",
            "delivery":{"seq":req["notes"][0]["seq"], "stream_created":req["notes_stream"]}
        })
    );
    assert!(make.get("at").is_none() && make.get("recover").is_none());
}

/// hgl-ai#7381: a task with a branch moves after a failed turn. Its new place is on that branch.
#[test]
fn a_task_that_moves_after_a_failed_turn_keeps_its_branch() {
    let (mut f, first) = failed_turn();
    let role = &first["handoff"]["role"];
    assert_eq!(role["branch"], "q12-fix");
    assert_eq!(role["host"], assign()["binding"]["host"]);
    f.use_real_tree();

    let mut req = after_the_move(&first);
    // The tree of the fixture is host-a's, so the record is made another host's.
    req["handoff"]["record"]["role"]["host"] = json!("host-z");
    let (result, prepared) = f.bound(&req, prepared::accept);
    assert_eq!(prepared.unwrap()["start_head"], role["head"], "{result}");
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    let make = read(f.root.join("tree-request"));
    assert_eq!(make["create"]["branch"], "q12-fix", "{make}");
    assert_eq!(result["handoff"]["role"]["branch"], "q12-fix");
    assert_eq!(f.on_forge("q12-fix"), f.head());
}

/// The way out for a handoff from before it named the branch (README, "Ways out"): the
/// operator puts the new place on the task's branch, and the turns after that keep it.
#[test]
fn an_operator_gives_a_moved_task_the_branch_that_its_handoff_lacks() {
    let (mut f, first) = failed_turn();
    f.use_real_tree();
    let mut req = after_the_move(&first);
    let role = req["handoff"]["record"]["role"].as_object_mut().unwrap();
    role.remove("branch");
    role.remove("host");
    let (result, _) = f.bound(&req, prepared::accept);
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    let make = read(f.root.join("tree-request"));
    assert!(make["create"].get("branch").is_none(), "{make}");
    let named = result["handoff"]["role"]["branch"].as_str().unwrap();
    assert_ne!(named, "q12-fix");
    let head = f.head();
    assert_eq!(f.on_forge(named), head);

    // The operator's three steps.
    for args in [
        &["push", "-q", "origin", "HEAD:q12-fix"][..],
        &["switch", "-q", "-c", "q12-fix"],
    ] {
        f.git.run(&f.src, args.iter().copied()).unwrap();
    }
    let set = Command::new(f.root.join("bin/tree"))
        .args(["tree", "set-branch", "host-a=demo=12", "q12-fix", "--json"])
        .current_dir(&f.root)
        .env("HGL_AI_HOST_FILE", f.root.join("config/hgl-ai/host.toml"))
        .env("GIT_CONFIG_GLOBAL", f.root.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(set.status.success(), "{set:?}");

    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-2-2");
    req["target"].as_object_mut().unwrap().remove("resume_head");
    req["handoff"] = json!({"revision":2,"record":result["handoff"]});
    let (result, prepared) = f.bound(&req, prepared::accept);
    assert_eq!(prepared.unwrap()["start_head"], head, "{result}");
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert_eq!(result["handoff"]["role"]["branch"], "q12-fix");
    assert_eq!(f.on_forge("q12-fix"), f.head());
}

/// A task's turn that failed with its work on the forge, on the branch `q12-fix`.
fn failed_turn() -> (Fixture, Value) {
    let f = Fixture::new();
    f.run.answer("cannot-start.json").unwrap();
    let first = f.turn(&assign());
    assert_eq!(first["outcome"], "failed", "{first}");
    assert_eq!(first["round_end"]["pushed"], true, "{first}");
    f.run.answer("codex-ok.json").unwrap();
    (f, first)
}

/// The request of the turn on the next host after `first`.
fn after_the_move(first: &Value) -> Value {
    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    req["binding"]["number"] = json!(2);
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-2-1");
    req["thread"]["text"]["issue"]["title"] = json!("A turn of yours failed, put this right");
    req["target"]["resume_head"] = first["handoff"]["role"]["head"].clone();
    req["handoff"] = json!({"revision":1,"record":first["handoff"]});
    req
}

#[test]
fn reassigned_writer_stops_when_tree_cannot_supply_the_confirmed_commit() {
    let missing = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
    for legacy in [false, true] {
        let mut f = Fixture::new();
        let start = f.head();
        if !legacy {
            f.use_real_tree();
        }
        let mut req = assign();
        req["target"]["resume_head"] = json!(missing);
        req["handoff"] = moved(missing, "q12-fix");
        let (result, prepared) = f.bound(&req, |_| panic!("unexpected preparation"));
        assert!(prepared.is_none());
        assert_eq!(result["outcome"], "prep-failed", "{result}");
        let why = result["why"].as_str().unwrap();
        assert!(why.contains(missing), "{result}");
        let make = if legacy {
            assert!(why.contains(&start), "{result}");
            assert_eq!(f.free.runs().len(), 1);
            assert_eq!(f.head(), start);
            f.tree.runs()[0]["request"].clone()
        } else {
            assert!(
                why.contains("requested head is not on the forge"),
                "{result}"
            );
            assert!(!f.src.exists());
            read(f.root.join("tree-request"))
        };
        let mut expected = req["create"].clone();
        expected["head"] = json!(missing);
        expected["branch"] = json!("q12-fix");
        assert_eq!(make["create"], expected);
        assert!(f.location.runs().is_empty() && f.cap.runs().is_empty() && f.run.runs().is_empty());
        assert_eq!(result["messages"], json!([]));
    }
}

#[test]
fn reassignment_preserves_tree_busy_and_removed_handling() {
    for (answer, outcome, why) in [
        ("in-use.json", "busy", "in-use"),
        ("removed.json", "prep-failed", "hgl-ai tree reopen"),
    ] {
        let f = Fixture::new();
        f.tree.answer(answer).unwrap();
        let mut req = assign();
        req["target"]["resume_head"] = json!(f.head());
        let result = f.turn(&req);
        assert_eq!(result["outcome"], outcome, "{result}");
        assert!(result["why"].as_str().unwrap().contains(why), "{result}");
        assert!(f.cap.runs().is_empty());
    }
}

/// Reject the initial implementor push, run `retry` before and after reopening the forge,
/// verify the owed commit is pushed once with no second model run, and return
/// `(head, refused_retry, paid_retry)`.
fn retry_owed_push(retry: impl FnOnce(&Value, &str) -> Value) -> (String, Value, Value) {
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
    assert_eq!(r["record"]["end_head"], first);
    assert_eq!(r["run"]["result_ok"], true);
    let retry = retry(&req, &first);
    let blocked = f.turn(&retry);
    assert_eq!(blocked["record"]["from_turn"], "evt-first");
    assert_eq!(blocked["record"]["end_head"], first);
    assert_eq!(blocked["record"]["forge_has"], false);
    assert_eq!(blocked["record"]["owed_host"], req["binding"]["host"]);
    fs::remove_file(hook).unwrap();
    let result = f.turn(&retry);
    assert_eq!(result["record"]["from_turn"], "evt-first");
    assert_eq!(result["record"]["end_head"], first);
    assert_eq!(result["record"]["forge_has"], true);
    assert!(result["record"].get("owed_host").is_none());
    assert_eq!(result["owed_end"]["turn"], "evt-first");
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
    (first, blocked, result)
}

#[test]
fn a_restarted_bridge_pushes_the_owed_commit_once() {
    let (_, _, result) = retry_owed_push(|_, _| {
        let mut retry =
            contract("roles/cmd.roles.turn.v3.examples/ok/round-end-alone.json")["request"].take();
        retry["owed"]["turn"] = json!("evt-first");
        retry
    });
    assert_eq!(result["outcome"], "clean", "{result}");
}

/// hgl-ai#4523: state folds a comment after the turn began that it was made before.
#[test]
fn a_late_comment_reaches_the_saved_session_once_its_turn_ends_well() {
    let f = Fixture::new();
    let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
    let say = |id: u64, text: &str| json!({"id":id,"author":"alex","body":text,"at":"2026-12-01T10:00:00Z"});
    let mut j = assign();
    j["thread"]["text"]["comments"] = json!([say(8, "a punctual word")]);
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(prompt().contains("a punctual word"));

    j["thread"]["text"]["comments"] = json!([say(7, "folded late"), say(8, "a punctual word")]);
    j["binding"]["session"] = json!("continued");
    let next = |j: &mut Value, n: u64| {
        j["turn_id"] = json!(format!("20261219T1{n}0000Z-host-a-impl-demo-12-1-{n}"));
    };
    // A run without an allowance may have read nothing, so the next one is told again.
    f.run.answer("claude-quota.json").unwrap();
    next(&mut j, 2);
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "quota", "{r}");
    f.run.answer("codex-ok.json").unwrap();
    next(&mut j, 3);
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(prompt().contains("folded late") && !prompt().contains("a punctual word"));
    next(&mut j, 4);
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(prompt().contains("No comment on the task is new") && !prompt().contains("folded"));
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
    let missing = f.turn(&j);
    assert_eq!(missing["outcome"], "prep-failed");
    assert!(missing.get("owed_end").is_none());
    assert!(f.run.runs().is_empty());
    assert_eq!(f.head(), initial);
    j["owed"] = json!({"turn":"evt-earlier-end"});
    let r = f.turn(&j);
    f.pushed(&r);
    assert_eq!(r["owed_end"]["turn"], "evt-earlier-end");
    assert_eq!(r["record"]["from_turn"], "evt-earlier-end");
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

impl Fixture {
    fn fifo(&self, name: &str) {
        let made = Command::new("mkfifo").arg(self.root.join(name)).status();
        assert!(made.unwrap().success());
    }

    /// Kill the role of `j` while its run goes on, and leave that run a last edit to make
    /// when it is told to end.
    fn orphan(&self, j: &Value) {
        self.groups();
        self.orphaned(self.command(j));
    }

    /// The same for `role`, which was made after [`Fixture::groups`]: both turns have to read
    /// the same groups.
    fn orphaned(&self, role: Command) {
        self.adaptor(
            r#"trap 'kill "$!" || :; echo last >>"$9/file"; echo ended >run-ended; exit 1' TERM
# Its role's pipes are gone: a word on stderr would kill the shell before its trap.
exec 2>/dev/null
(echo up >started; exec cat never) &
wait"#,
        );
        self.killed_in_its_run(role);
        self.adaptor("exec run/program \"$@\"");
    }

    /// The command that leaves a hidden child of a run: it has a session of its own, no lock,
    /// no environment and no parent of the run. Its arguments are the checkout and the group of
    /// the run. The child does `last` when it is told to end, and writes to `started`.
    #[cfg(target_os = "linux")]
    fn hidden(&self, last: &str) -> &'static str {
        for name in ["started", "never"] {
            self.fifo(name);
        }
        let child = format!(
            r#"trap 'kill $!; {last}; echo ended >run-ended; echo populated 0 >"$2/next"; mv "$2/next" "$2/cgroup.events"; exit' TERM
for fd in /proc/$$/fd/*; do
    fd=${{fd##*/}}
    if [ "$fd" -gt 2 ]; then eval "exec $fd>&-"; fi
done
exec </dev/null >/dev/null 2>&1
echo $$ >"$2/cgroup.procs"
(echo up >started; exec cat never) &
wait"#
        );
        fs::write(self.root.join("hidden"), child).unwrap();
        r#"setsid env -i PATH="$PATH" bash -c "$(cat hidden)" bash"#
    }

    /// Kill `role` once its run has written to `started`.
    fn killed_in_its_run(&self, mut role: Command) {
        assert_eq!(role.get_program(), self.role());
        for name in ["started", "never"] {
            self.fifo(name);
        }
        let mut role = role
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let up = fs::read_to_string(self.root.join("started")).unwrap();
        assert_eq!(up, "up\n");
        role.kill().unwrap();
        role.wait().unwrap();
        assert!(!self.root.join("run-ended").exists());
    }
}

/// hgl-ai#2989: cap and the model go on when only their role is killed.
#[test]
fn a_run_that_outlived_its_role_ends_before_its_work_is_committed() {
    for alone in [true, false] {
        let f = Fixture::new();
        let mut j = assign();
        f.orphan(&j);
        j["owed"] = json!({"turn":"evt-killed"});
        j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
        if alone {
            j.as_object_mut().unwrap().remove("notes");
        }
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(r["owed_end"]["pushed"], true, "{r}");
        // The commit holds the last thing that the old run wrote.
        let owed = r["owed_end"]["head"].as_str().unwrap();
        assert_eq!(
            f.git
                .run(&f.src, ["show", &format!("{owed}:file")])
                .unwrap(),
            "change\nlast\n"
        );
        assert_eq!(f.run.runs().len(), usize::from(!alone));
    }
}

/// The role and cap die before the adaptor says anything.
#[cfg(target_os = "linux")]
#[test]
fn a_hidden_child_of_a_run_without_supervisors_ends_before_its_work_is_committed() {
    let f = Fixture::new();
    f.groups();
    let hidden = f.hidden(r#"echo last >>"$1/file""#);
    fs::write(f.root.join("supervisors-die"), "").unwrap();
    script(
        &f.root.join("bin/seat-claude"),
        &format!(
            r#"if [ "$1" = where ]; then exec location/program "$@"; fi
exec {hidden} "$9" "$HIDDEN""#
        ),
    );
    let mut j = assign();
    let mut role = f
        .command(&j)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = fs::read_to_string(f.root.join("started")).unwrap();
    assert_eq!(up, "up\n");
    assert!(!role.wait().unwrap().success());
    f.adaptor("exec run/program \"$@\"");
    j["owed"] = json!({"turn":"evt-killed"});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["owed_end"]["pushed"], true, "{r}");
    let owed = r["owed_end"]["head"].as_str().unwrap();
    let file = f.git.run(&f.src, ["show", &format!("{owed}:file")]);
    assert_eq!(file.unwrap(), "last\n");
    assert_eq!(f.run.runs().len(), 1);
}

#[cfg(target_os = "linux")]
const CLOSED: &str = "HGL_AI_TEST_CLOSED";

/// Not a test: where [`CLOSED`] is set, a process that no other of its user may read, as
/// `ssh-agent` is. It ends with its stdin.
#[cfg(target_os = "linux")]
#[test]
fn closed_helper() {
    if std::env::var_os(CLOSED).is_none() {
        return;
    }
    // SAFETY: prctl changes only this process.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }, 0);
    std::io::stderr().write_all(b"closed\n").unwrap();
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
}

/// hgl-ai#6097: it is younger than the run that is left, so its age does not clear it.
#[cfg(target_os = "linux")]
#[test]
fn a_turn_starts_while_an_unrelated_process_cannot_be_read() {
    let f = Fixture::new();
    let mut j = assign();
    f.orphan(&j);
    let mut other = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "closed_helper"])
        .env(CLOSED, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    let mut stderr = BufReader::new(other.stderr.take().unwrap());
    stderr.read_line(&mut said).unwrap();
    assert_eq!(said, "closed\n");
    // Readable, it would prove nothing. So this fails for root, or with CAP_SYS_PTRACE.
    let denied = fs::read(format!("/proc/{}/environ", other.id()))
        .expect_err("this case needs an account that may not read a closed process");
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    j["owed"] = json!({"turn":"evt-killed"});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["owed_end"]["pushed"], true, "{r}");
    assert_eq!(f.run.runs().len(), 1);
    // It was not taken for a process of the run.
    assert!(other.try_wait().unwrap().is_none());
    drop(other.stdin.take());
    assert!(other.wait().unwrap().success());
}

fn review_rules(bridge: &std::net::TcpListener, account_host: &str) {
    let read = relay::Taken::next(bridge);
    assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
    let rules = json!({
        "accounts":{"a":{"host":account_host,"runtime":"codex"}},
        "mix":[{"role":"review","class":"complex","models":[{"accounts":["a"]}]}]
    });
    read.answer(&json!({"ok":{"revision":7,"value":rules}}).to_string());
}

#[test]
fn ready_names_the_oversize_review_diff_before_requesting_a_build() {
    let f = Fixture::implementor();
    f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 10\n");
    let result = f.while_held_with(
        &assign(),
        &prepared::ARGS,
        |bridge| {
            review_rules(bridge, "host-a");
            assert!(prepared::serve(bridge, prepared::accept).is_some());
        },
        |_| {},
    );
    refused_ready(&f, &result, "16777216 bytes and 10 characters");
    names(&result, "The review diff is", &["Split the change"]);
    assert!(find(&result, "evt.roles.ready").is_none());
}

#[test]
fn ready_refuses_missing_review_rules() {
    let f = Fixture::implementor();
    let result = f.while_held_with(
        &assign(),
        &prepared::ARGS,
        |bridge| {
            let read = relay::Taken::next(bridge);
            assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
            read.answer(r#"{"ok":{"missing":true}}"#);
            assert!(prepared::serve(bridge, prepared::accept).is_some());
        },
        |_| {},
    );
    refused_ready(&f, &result, "rules document is missing");
    assert!(find(&result, "evt.roles.ready").is_none());
}

#[test]
fn ready_refuses_a_failed_read_of_labels_used_by_review_policy() {
    let f = Fixture::implementor();
    let result = f.while_held_with(
        &assign(),
        &prepared::ARGS,
        |bridge| {
            let rules = relay::Taken::next(bridge);
            assert_eq!(rules.1["read"], json!({"doc":"doc.rules"}));
            rules.answer(
                &json!({"ok":{"revision":7,"value":{
                    "review":{"rule":[{
                        "when":{"risk":["unknown"]},"path":[{"stage":[{"id":"review"}]}]
                    }]}
                }}})
                .to_string(),
            );
            let state = relay::Taken::next(bridge);
            assert_eq!(state.1["read"], json!({"doc":"doc.state.task.demo.12"}));
            state.answer(r#"{"error":"task state unavailable"}"#);
            assert!(prepared::serve(bridge, prepared::accept).is_some());
        },
        |_| {},
    );
    refused_ready(
        &f,
        &result,
        "Cannot check review size for Ready without task state",
    );
    assert!(find(&result, "evt.roles.ready").is_none());
}

#[test]
fn a_release_pass_rechecks_the_current_review_limits() {
    let f = Fixture::new();
    let first = f.turn(&assign());
    let build = &find(&first, "req.builder.run").unwrap()["body"]["id"];
    let pass = f.ready_pass(&first["handoff"], build);
    f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 10\n");
    let result = f.while_held_with(
        &pass,
        &prepared::ARGS,
        |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            let record = relay::Taken::next(bridge);
            assert_eq!(
                record.1["read"]["doc"],
                format!("doc.builder.build.{}", build.as_str().unwrap())
            );
            record.answer(r#"{"ok":{"missing":true}}"#);
            review_rules(bridge, "host-a");
        },
        |_| panic!("a model ran"),
    );
    assert!(find(&result, "evt.roles.ready").is_none(), "{result}");
    refused_ready(&f, &result, "10 characters");
    names(
        &result,
        "The review diff is",
        &["10 characters", "Split the change"],
    );
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn only_a_release_pass_at_the_clean_pushed_head_makes_ready_without_a_model() {
    let f = Fixture::new();
    let mut j = assign();
    let first = f.turn(&j);
    let build = &find(&first, "req.builder.run").unwrap()["body"]["id"];
    j = f.ready_pass(&first["handoff"], build);
    let mut mixed = j.clone();
    mixed["notes"]
        .as_array_mut()
        .unwrap()
        .push(assign()["notes"][0].clone());
    let mut wrong_build = j.clone();
    wrong_build["notes"][0]["note"]["body"]["build"] = "20261218-170500-9c2e41".into();
    let mut wrong_ask = j.clone();
    wrong_ask["notes"][0]["note"]["env"]["about"]["ask"] = OTHER_ASK.into();
    let mut retired = j.clone();
    retired["handoff"]["record"]["role"]["asked"] = json!([OTHER_ASK, build]);
    for refused in [mixed, wrong_build, wrong_ask, retired] {
        let output = f.command(&refused).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
    }
    assert_eq!((f.run.runs().len(), f.tree.runs().len()), (1, 1));
    // The pull request is stated only where the tester's note has one.
    for pr in [None, Some(40)] {
        if let Some(pr) = pr {
            j["notes"][0]["note"]["env"]["about"]["pr"] = json!(pr);
        }
        let ready = f.turn(&j);
        assert_eq!(ready["outcome"], "clean", "{ready}");
        assert_eq!(ready["handoff"]["role"]["asked"], json!([OTHER_ASK]));
        let sent = find(&ready, "evt.roles.ready").unwrap();
        let mut about = json!({"repo":"demo","issue":12,"head":f.head()});
        if let Some(pr) = pr {
            about["pr"] = json!(pr);
        }
        assert_eq!(
            (&sent["about"], &sent["body"]["branch"]),
            (&about, &json!("q12-fix"))
        );
        let text = sent["body"]["text"].as_str().unwrap();
        let named = pr.map_or("Ready for task demo#12 at", |_| "Ready: demo#40 at");
        assert!(text.contains(named), "{text}");
        // What the author sent with the ask, since this turn has no model.
        assert!(text.contains(SAID), "{text}");
        assert_eq!(text.lines().nth(2), Some("Sooner."), "{text}");
        assert_eq!(sent["body"]["headline"], "Sooner.");
        assert_eq!(
            sent["body"]["tested"],
            json!({"run":"20261218-164000-5d3e7a","build":build})
        );
        assert!(ready.get("run").is_none());
    }
    assert_eq!(f.run.runs().len(), 1);
    // A journal of the program before the headline: the Ready goes out without one.
    let journal = f.src.parent().unwrap().join("work.json");
    let whole = read(&journal);
    // The author, who had no part in this turn, finds the run there.
    assert_eq!(whole["passed"][0], json!(f.head()));
    let passed = whole["passed"][1].as_str().unwrap();
    assert!(
        passed.contains("Test run 20261218-164000-5d3e7a (pass)"),
        "{passed}"
    );
    let mut older = whole.clone();
    older.as_object_mut().unwrap().remove("headline").unwrap();
    // And one whose headline is of another head.
    let mut stale = whole.clone();
    stale["headline"][0] = json!("0".repeat(40));
    for kept in [older, stale] {
        fs::write(&journal, kept.to_string()).unwrap();
        let ready = f.turn(&j);
        let body = &find(&ready, "evt.roles.ready").unwrap()["body"];
        assert!(body.get("headline").is_none(), "{body}");
        assert!(body["text"].as_str().unwrap().contains(SAID));
    }
    fs::write(&journal, whole.to_string()).unwrap();

    let head = f.head();
    let old = f.git.run(&f.src, ["rev-parse", "HEAD^"]).unwrap();
    f.git
        .run(&f.forge, ["update-ref", "refs/heads/q12-fix", old.trim()])
        .unwrap();
    let no_recovery = |r: &Value| {
        assert!(find(r, "evt.roles.ready").is_none());
        assert!(r["failure"].get("ready_refused").is_none(), "{r}");
        assert!(r.get("round_end").is_none(), "{r}");
        assert_ne!(r["handoff"]["role"]["owed"], true);
        assert!(r["record"].get("owed_host").is_none());
        assert!(r["record"].get("forge_has").is_none());
        assert!(
            read(f.src.parent().unwrap().join("work.json"))
                .get("active")
                .is_none()
        );
    };
    let stale = f.turn(&j);
    no_recovery(&stale);
    j["handoff"]["record"] = stale["handoff"].clone();
    no_recovery(&f.turn(&j));
    assert_eq!(
        f.git
            .run(&f.forge, ["rev-parse", "q12-fix"])
            .unwrap()
            .trim(),
        old.trim()
    );
    let why = stale["failure"]["why"].as_str().unwrap();
    assert!(why.contains(&head) && why.contains(old.trim()), "{why}");
    assert!(find(&stale, "evt.roles.ready").is_none());
    f.git
        .run(&f.forge, ["update-ref", "refs/heads/q12-fix", &head])
        .unwrap();
    f.git
        .run(&f.src, ["config", "status.showUntrackedFiles", "no"])
        .unwrap();
    fs::write(f.src.join("dirty"), "uncommitted").unwrap();
    let dirty = f.turn(&j);
    no_recovery(&dirty);
    j["handoff"]["record"] = dirty["handoff"].clone();
    no_recovery(&f.turn(&j));
    assert_eq!(
        fs::read_to_string(f.src.join("dirty")).unwrap(),
        "uncommitted"
    );
    fs::remove_file(f.src.join("dirty")).unwrap();
    f.git.run(&f.src, ["remote", "remove", "origin"]).unwrap();
    no_recovery(&f.turn(&j));
    assert_eq!(f.head(), head);
    assert_eq!(f.run.runs().len(), 1);
}

/// Without its match a pass is only news, and a failure ends its wait and goes to the model.
#[test]
fn an_unmatched_pass_and_a_matched_failure_reach_the_model_and_make_no_ready() {
    for matched in [false, true] {
        let f = Fixture::new();
        let first = f.turn(&assign());
        let build = &find(&first, "req.builder.run").unwrap()["body"]["id"];
        let mut j = f.ready_pass(&first["handoff"], build);
        let item = j["notes"][0].as_object_mut().unwrap();
        let left = if matched {
            item["note"]["body"]["status"] = json!("fail");
            item["note"]["body"]["tests"]["failed"] = json!(1);
            json!([OTHER_ASK])
        } else {
            item.remove("matched");
            json!([OTHER_ASK, "evt-ready"])
        };
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert!(find(&r, "evt.roles.ready").is_none());
        assert_eq!(r["handoff"]["role"]["asked"], left);
        assert_eq!(f.run.runs().len(), 2);
    }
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
    // Keep the bridge pipe open through completion.
    writeln!(child.stdin.as_mut().unwrap(), "{end}").unwrap();
    let r = lines.next().unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(r["failure"]["ending"]["kind"], "controller-ended", "{r}");
    assert_eq!(r["record"]["can_write"], true);
    f.pushed(&r);
    let record = json!({"args":["--request","request","--json"],"request":j,"control":{"in":[end],"out":warnings},"result":r,"exit":0});
    let errors = check("cmd.roles.turn.v3", &record);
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
    j["handoff"] = contract("roles/cmd.roles.turn.v3.examples/ok/round-end-alone.json")["request"]
        ["handoff"]
        .clone();
    f.run.answer("claude-quota.json").unwrap();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "quota", "{r}");
    assert_eq!(r["run"]["result_ok"], false);
    assert_eq!(r["record"]["phase"], "failed");
    assert_eq!(r["record"]["ending"]["kind"], "allowance-spent");
    assert!(r["handoff"].get("model").is_none());
    assert!(
        fs::read_to_string(f.root.join("prompt"))
            .unwrap()
            .contains("Drain answers once")
    );
    f.pushed(&r);
}

#[test]
fn a_push_refusal_does_not_replace_the_run_ending() {
    for (answer, kind, outcome) in [
        ("claude-quota.json", "allowance-spent", "quota"),
        ("time.json", "limit", "failed"),
    ] {
        let f = Fixture::new();
        script(&f.forge.join("hooks/pre-receive"), "exit 1");
        if kind == "limit" {
            f.cap.answer(answer).unwrap();
        } else {
            f.run.answer(answer).unwrap();
        }
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], outcome, "{r}");
        assert_eq!(r["record"]["phase"], "failed");
        assert_eq!(r["record"]["ending"]["kind"], kind);
        assert_eq!(r["record"]["end_head"], f.head());
        assert_eq!(r["record"]["forge_has"], false);
        assert_eq!(r["handoff"]["role"]["owed"], true);
        assert!(r["round_end"]["refusal"].is_string());
    }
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

#[test]
fn a_followup_can_repair_an_uncommitted_round_end() {
    for (break_it, repair, reason) in [
        (
            "git -C \"$9\" checkout -q --detach",
            "git -C \"$9\" checkout -q q12-fix",
            "detached",
        ),
        (
            r#"git -C "$9" checkout -q -b side
git -C "$9" -c user.email=t@example.invalid -c user.name=t commit -q --allow-empty -m unrelated"#,
            "git -C \"$9\" checkout -q q12-fix",
            "branch side",
        ),
        ("touch \"$9/reject.rej\"", "rm \"$9/reject.rej\"", "hygiene"),
    ] {
        let f = Fixture::new();
        f.adaptor(&format!("{break_it}\nexec run/program \"$@\""));
        let mut j = assign();
        let base = f.head();
        let first = f.turn(&j);
        if reason == "branch side" {
            assert_ne!(f.head(), base);
            assert_eq!(first["round_end"]["head"], base);
        }
        assert_eq!(first["round_end"]["pushed"], false, "{first}");
        assert!(first["record"].get("end_head").is_none(), "{first}");
        assert_eq!(first["record"]["forge_has"], false);
        let original = json!("evt-original");
        j["owed"] = json!({"turn":original,"refusal":first["round_end"]["refusal"]});
        j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
        let mut alone = j.clone();
        alone.as_object_mut().unwrap().remove("notes");
        let held = f.turn(&alone);
        assert_eq!(held["owed_end"]["turn"], original, "{held}");
        assert_eq!(held["owed_end"]["pushed"], false);
        assert_eq!(held["record"]["from_turn"], original);
        assert!(held["record"].get("end_head").is_none());
        assert_eq!(f.run.runs().len(), 1);
        // The seat may be rebound on this host before the repair.
        j["binding"]["number"] = json!(2);
        j["binding"]["model"] = json!("replacement");
        f.adaptor(&format!("{repair}\nexec run/program \"$@\""));
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(r["owed_end"]["turn"], original);
        assert_eq!(r["owed_end"]["pushed"], true);
        let old = f.git.run(&f.src, ["rev-parse", "HEAD^"]).unwrap();
        assert_eq!(r["owed_end"]["head"], old.trim());
        assert_eq!(r["owed_end"]["commits"], json!([old.trim()]));
        assert_eq!(r["round_end"]["commits"], json!([f.head()]));
        assert_eq!(
            f.git.run(&f.src, ["show", "HEAD^:file"]).unwrap(),
            "change\n"
        );
        assert_eq!(
            f.git.run(&f.src, ["show", "HEAD:file"]).unwrap(),
            "change\nchange\n"
        );
        assert!(
            f.git
                .run(&f.src, ["ls-tree", "--name-only", "HEAD^", "reject.rej"])
                .unwrap()
                .is_empty()
        );
        let repair_message = f.git.run(&f.src, ["log", "-1", "--format=%B"]).unwrap();
        assert!(
            repair_message.contains("claude/replacement"),
            "{repair_message}"
        );
        assert_eq!(r["record"]["start_head"], r["owed_end"]["head"]);
        let message = f
            .git
            .run(&f.src, ["log", "-1", "--format=%B", "HEAD^"])
            .unwrap();
        assert!(message.contains("claude/claude-opus-5-5"), "{message}");
        assert_eq!(r["record"]["model"], "replacement");
        assert!(
            fs::read_to_string(f.root.join("prompt"))
                .unwrap()
                .contains(reason)
        );
        f.pushed(&r);
    }
}

/// hgl-ai#4242: hgl-ai#3645 and hgl-ai#3767 stood still after such a refusal.
#[test]
fn a_commit_that_hygiene_refuses_is_told_once_and_is_no_crash() {
    let f = Fixture::new();
    // Built when it runs, so that this source holds no such path.
    let path = ["/", "home/someone/x"].concat();
    f.adaptor(&format!(
        "printf 'one\\n{path}\\n' >\"$9/report.rs\"\nexec run/program \"$@\""
    ));
    let told = |r: &Value| -> Vec<Value> {
        let all = r["messages"].as_array().unwrap().iter();
        all.filter_map(|m| m["body"].get("commit_refused").cloned())
            .collect()
    };
    let mut j = assign();
    let first = f.turn(&j);
    assert_eq!(first["outcome"], "blocked", "{first}");
    assert!(first.get("failure").is_none(), "{first}");
    assert_eq!(first["why"], first["round_end"]["refusal"]);
    assert_eq!(first["round_end"]["pushed"], false);
    assert_eq!(first["record"]["phase"], "ended");
    assert!(first["record"].get("ending").is_none(), "{first}");
    assert_eq!(first["record"]["forge_has"], false);
    assert_eq!(
        told(&first),
        [json!({"turn":j["turn_id"],"at":[{"rule":"home-path","path":"report.rs","line":2}]})]
    );
    assert!(!first.to_string().contains(&path), "{first}");
    assert!(find(&first, "req.builder.run").is_none());

    // The round end alone: the same tree is refused again, and nothing new is said.
    j["owed"] = json!({"turn":"evt-first","refusal":first["round_end"]["refusal"]});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    let mut alone = j.clone();
    alone.as_object_mut().unwrap().remove("notes");
    let again = f.turn(&alone);
    assert_eq!(again["outcome"], "blocked", "{again}");
    assert_eq!(again["messages"], json!([]));
    // Where the first turn could not say it, this one does.
    alone["owed"].as_object_mut().unwrap().remove("refusal");
    let late = f.turn(&alone);
    assert_eq!(told(&late)[0]["turn"], alone["turn_id"], "{late}");
    assert_eq!(f.run.runs().len(), 1);

    // A second try that leaves it as it is says so again.
    let second = f.turn(&j);
    assert_eq!(second["outcome"], "blocked", "{second}");
    assert_eq!(told(&second)[0]["turn"], j["turn_id"]);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("home-path at report.rs:2"), "{prompt}");

    j["owed"] = json!({"turn":"evt-second","refusal":second["round_end"]["refusal"]});
    j["turn_id"] = "20261219T120000Z-host-a-impl-demo-12-1-3".into();
    f.adaptor("rm \"$9/report.rs\"\nexec run/program \"$@\"");
    let paid = f.turn(&j);
    assert_eq!(paid["outcome"], "clean", "{paid}");
    assert!(told(&paid).is_empty());
    f.pushed(&paid);
}

fn conflicting_branches() -> Fixture {
    let f = Fixture::new();
    f.git.run(&f.src, ["checkout", "-q", "-b", "side"]).unwrap();
    for (branch, content) in [("side", "theirs"), ("q12-fix", "ours")] {
        f.git.run(&f.src, ["checkout", "-q", branch]).unwrap();
        fs::write(f.src.join("both"), content).unwrap();
        f.git.run(&f.src, ["add", "both"]).unwrap();
        f.git.run(&f.src, ["commit", "-qm", content]).unwrap();
    }
    f
}

#[test]
fn a_failed_checkpoint_keeps_the_old_writer_across_a_rebind() {
    let f = conflicting_branches();
    f.adaptor(
        r#"git -C "$9" -c user.email=t@example.invalid -c user.name=t cherry-pick side >&2 || :
exec run/program "$@""#,
    );
    let mut j = assign();
    let first = f.turn(&j);
    assert_eq!(first["round_end"]["pushed"], false, "{first}");
    assert!(f.src.join(".git/CHERRY_PICK_HEAD").is_file());
    let journal = f.src.parent().unwrap().join("work.json");
    let old = read(&journal);
    let start = f.head();
    j["owed"] = json!({"turn":"evt-cherry","refusal":first["round_end"]["refusal"]});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    j["binding"]["number"] = json!(2);
    j["binding"]["model"] = json!("replacement");
    f.adaptor(
        r#"git -C "$9" cherry-pick --quit
echo resolved >"$9/both"
git -C "$9" add both
exec run/program "$@""#,
    );
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["owed_end"]["turn"], "evt-cherry");
    assert_eq!(r["owed_end"]["pushed"], false);
    assert!(r.get("round_end").is_none());
    assert!(r["record"].get("end_head").is_none());
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert_no_provider(&r);
    assert_eq!(f.run.runs().len(), 1);
    let retained = read(&journal);
    assert_eq!(retained["active"], old["active"]);
    assert_eq!(retained["stamp"], old["stamp"]);
    assert_eq!(f.head(), start);
    assert_eq!(fs::read_to_string(f.src.join("file")).unwrap(), "change\n");
}

#[test]
fn a_repair_separates_the_old_work_from_the_merge_resolution() {
    let f = conflicting_branches();
    f.adaptor(
        r#"git -C "$9" -c user.email=t@example.invalid -c user.name=t merge --no-edit side >&2 || :
exec run/program "$@""#,
    );
    let mut j = assign();
    let first = f.turn(&j);
    assert_eq!(first["round_end"]["pushed"], false, "{first}");
    assert!(first["record"].get("end_head").is_none());
    j["owed"] = json!({"turn":"evt-merge","refusal":first["round_end"]["refusal"]});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    j["binding"]["number"] = json!(2);
    j["binding"]["model"] = json!("replacement");
    f.adaptor(
        r#"echo resolved >"$9/both"
git -C "$9" add both
exec run/program "$@""#,
    );
    let r = f.turn(&j);
    f.pushed(&r);
    let git = |args| f.git.run(&f.src, args).unwrap();
    assert_eq!(r["owed_end"]["head"], git(["rev-parse", "HEAD^"]).trim());
    assert_eq!(r["record"]["start_head"], r["owed_end"]["head"]);
    assert_eq!(git(["show", "HEAD^:both"]), "ours");
    assert_eq!(git(["show", "HEAD^:file"]), "change\n");
    assert_eq!(git(["show", "HEAD:both"]), "resolved\n");
    assert_eq!(git(["rev-parse", "HEAD^2"]), git(["rev-parse", "side"]));
}

#[test]
fn a_direct_checkout_keeps_its_state_outside_git_and_the_working_tree() {
    let mut f = Fixture::new();
    let root = f.src.parent().unwrap().to_owned();
    fs::rename(&f.src, f.root.join("moved")).unwrap();
    fs::rename(f.root.join("moved"), &root).unwrap();
    f.src = root;
    f.adaptor(
        r#"echo "$HGL_AI_TASK_DIR" >task-dir
echo home >"$CARGO_HOME/marker"
echo target >"$CARGO_TARGET_DIR/marker"
exec run/program "$@""#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let dir = PathBuf::from(fs::read_to_string(f.root.join("task-dir")).unwrap().trim());
    assert_eq!(dir, f.src.with_extension("roles"));
    assert!(!dir.starts_with(&f.src));
    for cache in ["home", "target"] {
        let marker = dir.join("tmp/author-cargo").join(cache).join("marker");
        assert_eq!(fs::read_to_string(marker).unwrap().trim(), cache);
    }
    for file in ["roles-turn.lock", "work.json"] {
        assert!(dir.join(file).is_file());
        assert!(!f.src.join(".git").join(file).exists());
    }
}

#[test]
fn hard_limits_win_over_truncated_stdout() {
    for limit in ["memory", "time"] {
        let f = Fixture::new();
        f.cap.answer(&format!("{limit}.json")).unwrap();
        fs::write(f.root.join("truncated"), "").unwrap();
        let r = f.turn(&assign());
        assert_eq!(
            r["failure"]["ending"],
            json!({"kind":"limit","limit":limit}),
            "{r}"
        );
        f.pushed(&r);
    }
}

#[test]
fn cap_and_pre_spawn_failures_name_the_start_error() {
    let f = Fixture::new();
    f.cap.answer("not-found.json").unwrap();
    let why = contract("cap/cmd.cap.run.v2.examples/ok/not-found.json")["error"].clone();
    fs::write(f.root.join("cap-error"), why.as_str().unwrap()).unwrap();
    let r = f.turn(&assign());
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"start-failed","why":why}),
        "{r}"
    );
    assert_no_provider(&r);
    f.pushed(&r);
    script(
        &f.root.join("bin/seat-claude"),
        r#"echo '{"error":"where failed"}'; exit 1"#,
    );
    let r = f.turn(&assign());
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"start-failed","why":"where failed"}),
        "{r}"
    );
    assert_no_provider(&r);
    assert_eq!(r["record"]["forge_has"], true);
    assert_eq!(r["record"]["end_head"], f.head());
    assert!(f.run.runs().is_empty());
}

#[test]
fn quota_without_a_vendor_result_keeps_result_ok_null() {
    let f = Fixture::new();
    f.run.answer("claude-quota.json").unwrap();
    // A rejected rate_limit_event can be the last vendor event.
    f.adaptor(
        r#"run/program "$@" >seat-lines || code=$?
sed 's/"result_ok":false/"result_ok":null/' seat-lines
exit "$code""#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "quota", "{r}");
    assert_eq!(r["run"].get("result_ok"), Some(&Value::Null));
    assert!(r.get("failure").is_none());
    f.pushed(&r);
}

#[test]
fn quota_before_reading_the_prompt_survives_a_closed_pipe() {
    let f = Fixture::new();
    f.run.answer("claude-quota.json").unwrap();
    script(
        &f.root.join("bin/seat-claude"),
        r#"if [ "$1" = where ]; then exec location/program "$@"; fi
exec run/program "$@" </dev/null"#,
    );
    let mut j = assign();
    // Exceed the pipe capacity so the prompt cannot finish before exit.
    j["thread"]["text"]["issue"]["body"] = json!("x".repeat(512 * 1024));
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "quota", "{r}");
    assert_eq!(r["run"]["result_ok"], false);
    assert!(r.get("failure").is_none());
    f.pushed(&r);
}

#[test]
fn quota_cannot_mask_a_status_mismatch_or_bad_stdout() {
    let f = Fixture::new();
    f.run.answer("claude-quota.json").unwrap();
    let mismatch = f.root.join("mismatch");
    fs::write(&mismatch, "").unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert!(r["failure"]["why"].as_str().unwrap().contains("cap status"));
    assert!(r.get("run").is_none());
    fs::remove_file(mismatch).unwrap();
    f.adaptor(
        r#"run/program "$@" || code=$?
echo invalid
exit "$code""#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert!(
        r["failure"]["why"]
            .as_str()
            .unwrap()
            .contains("invalid adaptor JSON")
    );
    assert_eq!(r["failure"]["ending"]["kind"], "crashed");
    assert_eq!(r["failure"]["ending"]["exit"], 1);
    f.pushed(&r);
}

#[test]
fn invalid_streams_never_prove_a_binding() {
    for finish in [
        r#"run/program "$@"; echo bad"#,
        r#"run/program "$@"; exit 1"#,
        r#"run/program "$@" >out; cat out; tail -1 out"#,
        r#"echo '{"line":"started"}'; exec run/program "$@""#,
        r#"echo '{"line":"result","result_ok":null,"session_id":"s","quota":true,"ended":{"kind":"exited"}}'; exit 1"#,
        r#"echo '{"line":"result","session_id":"s","result_ok":false,"ended":{"kind":"exited","status":1}}'; echo bad; exit 1"#,
        r#"echo '{"line":"result","session_id":"s","result_ok":false,"ended":{"kind":"exited","status":1}}'; exit 0"#,
    ] {
        let f = Fixture::new();
        f.adaptor(finish);
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], "failed", "{r}");
        assert!(r.get("run").is_none(), "{r}");
        assert!(find(&r, "req.builder.run").is_none());
        f.pushed(&r);
    }
}

#[test]
fn a_crash_before_any_valid_line_keeps_the_writer_without_usage_or_proof() {
    for finish in ["exit 1", r#"echo '{"line":"started"}'; exit 1"#] {
        let f = Fixture::new();
        let start = f.head();
        f.adaptor(finish);
        let j = assign();
        let r = f.turn(&j);
        f.pushed(&r);
        assert_ne!(f.head(), start);
        assert_eq!(r["failure"]["ending"]["kind"], "crashed");
        // It had asked for a Ready, and the run is what failed.
        assert!(r["failure"].get("ready_refused").is_none(), "{r}");
        assert_writer(&r, &j, &start);
        assert!(find(&r, "evt.roles.run").is_none());
        assert!(r.get("run").is_none());
    }
}

#[test]
fn a_cap_supervisor_error_after_edits_keeps_the_writer() {
    assert_cap_crash_keeps_writer("supervisor-error", "cap supervisor failed");
}

#[test]
fn conflicting_cap_results_cannot_exclude_the_writer() {
    assert_cap_crash_keeps_writer("conflicting-results", "duplicate cap result");
}

fn assert_cap_crash_keeps_writer(marker: &str, why: &str) {
    let f = Fixture::new();
    let start = f.head();
    f.adaptor("exit 1");
    fs::write(f.root.join(marker), "").unwrap();
    let j = assign();
    let r = f.turn(&j);
    f.pushed(&r);
    assert_ne!(f.head(), start);
    assert_eq!(r["failure"]["ending"]["kind"], "crashed");
    assert_eq!(r["failure"]["why"], why);
    assert_writer(&r, &j, &start);
    assert!(find(&r, "evt.roles.run").is_none());
    assert!(r.get("run").is_none());
}

#[test]
fn a_cap_the_host_did_not_admit_is_a_start_failure() {
    let f = Fixture::new();
    f.cap.answer("not-admitted.json").unwrap();
    let why = contract("cap/cmd.cap.run.v2.examples/ok/not-admitted.json")["error"].clone();
    fs::write(f.root.join("cap-error"), why.as_str().unwrap()).unwrap();
    let r = f.turn(&assign());
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"start-failed","why":why}),
        "{r}"
    );
    assert_no_provider(&r);
    f.pushed(&r);
    assert!(f.run.runs().is_empty());
}

fn cap_without_start(code: i32, time_limit: bool) -> String {
    json!({"cap":"result","started":false,"status":code,"command_status":code,
        "memory_limit":false,"time_limit":time_limit,"stopped":false})
    .to_string()
}

#[test]
fn edits_identify_the_writer_even_when_cap_denies_a_start() {
    for (reply, finish, ending) in [
        (cap_without_start(1, false), "exit 1", "start-failed"),
        (cap_without_start(143, true), "exit 143", "limit"),
        (
            cap_without_start(1, false),
            r#"exec run/program "$@""#,
            "crashed",
        ),
        ("command not found".into(), "exit 127", "start-failed"),
    ] {
        let f = Fixture::new();
        f.run.answer("cannot-start.json").unwrap();
        f.adaptor(finish);
        fs::write(f.root.join("cap-reply"), reply).unwrap();
        let start = f.head();
        let j = assign();
        let r = f.turn(&j);
        f.pushed(&r);
        assert_eq!(r["round_end"]["commits"], json!([f.head()]));
        assert_eq!(
            f.git.run(&f.forge, ["show", "q12-fix:file"]).unwrap(),
            "change\n"
        );
        assert_writer(&r, &j, &start);
        assert_eq!(r["failure"]["ending"]["kind"], ending);
        assert!(find(&r, "evt.roles.run").is_none());
        assert!(r.get("run").is_none());
    }
}

#[test]
fn a_first_turn_rewind_keeps_the_writer_on_start_failure() {
    let f = Fixture::new();
    let parent = f.head();
    f.git
        .run(&f.src, ["commit", "-q", "--allow-empty", "-m", "tip"])
        .unwrap();
    let start = f.head();
    f.adaptor(
        r#"git -C "$9" add file
git -C "$9" reset -q --hard HEAD^
exec run/program "$@""#,
    );
    f.run.answer("cannot-start.json").unwrap();
    let j = assign();
    let r = f.turn(&j);
    f.pushed(&r);
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    assert_eq!(r["record"]["end_head"], parent);
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert_writer(&r, &j, &start);
}

#[test]
fn a_failed_rev_list_after_commit_keeps_the_writer_on_start_failure() {
    let f = Fixture::new();
    let start = f.head();
    // Fixture::command prepends the fixture bin directory to PATH.
    script(
        &f.root.join("bin/git"),
        r#"if [ "$1" = rev-list ]; then echo "cannot list commits" >&2; exit 1; fi
PATH=${PATH#*:}
exec git "$@""#,
    );
    f.run.answer("cannot-start.json").unwrap();
    let j = assign();
    let r = f.turn(&j);
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    assert_ne!(f.head(), start);
    assert_eq!(r["record"]["end_head"], f.head());
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert!(
        r["round_end"]["refusal"]
            .as_str()
            .unwrap()
            .contains("cannot list commits")
    );
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert_writer(&r, &j, &start);
}

#[test]
fn an_owed_commit_keeps_the_writer_even_on_start_failure() {
    let f = Fixture::new();
    f.adaptor(r#"touch "$9/reject.rej"; exit 127"#);
    fs::write(f.root.join("cap-reply"), "command not found").unwrap();
    let start = f.head();
    let j = assign();
    let r = f.turn(&j);
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert!(r["record"].get("end_head").is_none());
    assert_writer(&r, &j, &start);
}

#[test]
fn an_owed_push_at_the_start_head_keeps_the_writer_on_start_failure() {
    let f = Fixture::new();
    fs::write(f.root.join("not-started"), "").unwrap();
    script(&f.forge.join("hooks/pre-receive"), "exit 1");
    let start = f.head();
    let j = assign();
    let r = f.turn(&j);
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    assert_eq!(r["record"]["end_head"], start);
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert_eq!(r["round_end"]["pushed"], false);
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert_writer(&r, &j, &start);
}

#[test]
fn cap_denying_a_start_beside_provider_output_keeps_usage_without_proof() {
    let f = Fixture::new();
    f.adaptor(
        r#"echo '{"line":"usage","input_tokens":8}'
echo '{"line":"result","session_id":"s","result_ok":false,"ended":{"kind":"exited","status":1}}'
exit 1"#,
    );
    fs::write(f.root.join("cap-reply"), cap_without_start(1, false)).unwrap();
    let start = f.head();
    let j = assign();
    let r = f.turn(&j);
    assert_eq!(r["failure"]["ending"]["kind"], "crashed");
    assert_eq!(
        find(&r, "evt.roles.run").unwrap()["body"]["input_tokens"],
        8
    );
    assert!(r.get("run").is_none());
    assert_writer(&r, &j, &start);
    f.pushed(&r);
}

#[test]
fn cap_denying_a_start_keeps_positive_usage_from_the_result_alone() {
    for (key, count) in [
        ("input_tokens", 8),
        ("output_tokens", 3),
        ("input_tokens", 0),
    ] {
        let f = Fixture::new();
        let result = json!({"line":"result","result_ok":false,(key):count,
            "ended":{"kind":"spawn-failed","why":"waiting failed"}});
        f.adaptor(&format!("echo '{result}'\nexit 1"));
        fs::write(f.root.join("cap-reply"), cap_without_start(1, false)).unwrap();
        let r = f.turn(&assign());
        assert_eq!(r["failure"]["ending"]["kind"], "crashed");
        assert!(r.get("run").is_none());
        assert_eq!(
            find(&r, "evt.roles.run").map(|event| &event["body"][key]),
            (count > 0).then_some(&result[key])
        );
    }
}

#[test]
fn cap_confirming_no_start_excludes_the_writer() {
    let f = Fixture::new();
    fs::write(f.root.join("not-started"), "").unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    assert_no_provider(&r);
    assert!(r["record"].get("start_head").is_none());
    assert!(f.run.runs().is_empty());
    f.pushed(&r);
}

#[test]
fn a_failed_model_returns_its_validated_session_for_resume() {
    let finish = r#"echo '{"line":"result","session_id":"resume-me","result_ok":false,"ended":{"kind":"exited","status":1}}'
exit 1"#;
    for early in [false, true] {
        let f = Fixture::new();
        let mut j = assign();
        if early {
            j["thread"]["text"]["issue"]["body"] = json!("x".repeat(512 * 1024));
            script(
                &f.root.join("bin/seat-claude"),
                &format!(
                    r#"if [ "$1" = where ]; then exec location/program "$@"; fi
{finish}"#
                ),
            );
        } else {
            f.adaptor(finish);
        }
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["failure"]["ending"]["exit"], 1);
        assert_eq!(r["run"], json!({"session":"resume-me","result_ok":false}));
        assert!(find(&r, "req.builder.run").is_none());
        f.pushed(&r);
    }
}

#[test]
fn a_positive_result_at_nonzero_exit_needs_the_whole_prompt() {
    let f = Fixture::new();
    script(
        &f.root.join("bin/seat-claude"),
        r#"if [ "$1" = where ]; then exec location/program "$@"; fi
echo '{"line":"result","session_id":"s","result_ok":true,"ended":{"kind":"exited","status":42}}'
exit 1"#,
    );
    let mut j = assign();
    j["thread"]["text"]["issue"]["body"] = json!("x".repeat(512 * 1024));
    let r = f.turn(&j);
    assert_eq!(r["failure"]["ending"]["exit"], 42);
    assert!(r.get("run").is_none());
    f.pushed(&r);
}

#[test]
fn a_valid_model_result_survives_a_nonzero_vendor_exit_without_ready() {
    let f = Fixture::new();
    f.adaptor(
        r#"run/program "$@" >seat-lines
sed 's/"status":0/"status":42/' seat-lines
exit 1"#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed");
    assert_eq!(r["failure"]["ending"]["exit"], 42);
    let played = contract("seat/cmd.seat.run.v1.examples/ok/codex-ok.json");
    assert_eq!(
        r["run"],
        json!({"session":played["result"]["session_id"],"result_ok":true})
    );
    assert!(find(&r, "req.builder.run").is_none());
    assert!(find(&r, "evt.roles.ready").is_none());
    f.pushed(&r);
}

#[test]
fn an_exited_model_reports_its_own_exit_code() {
    let f = Fixture::new();
    f.adaptor(r#"echo '{"line":"result","result_ok":false,"error":"model stopped","ended":{"kind":"exited","status":42}}'
exit 1"#);
    let r = f.turn(&assign());
    assert_eq!(
        r["failure"]["ending"],
        json!({"kind":"crashed","exit":42,"why":"model stopped"}),
        "{r}"
    );
    f.pushed(&r);
}

#[test]
fn a_turn_that_the_provider_refused_ends_with_its_message() {
    let f = Fixture::new();
    let why = "This content was flagged.";
    f.adaptor(r#"echo '{"line":"result","session_id":"s-1","result_ok":false,"refused":true,"output_tokens":7,"error":"This content was flagged.","ended":{"kind":"exited","status":1}}'
exit 1"#);
    let r = f.turn(&assign());
    let ending = json!({"kind":"refused","why":why});
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"], ending, "{r}");
    assert_eq!(r["failure"]["why"], why);
    assert_eq!(r["record"]["ending"], ending);
    assert_eq!(r["record"]["error"], why);
    assert!(find(&r, "evt.roles.run").is_some());
    f.pushed(&r);
}

#[test]
fn the_kit_caller_supplies_the_live_turns_input() {
    use hgl_ai_kit::command::{Command as _, Ctx};
    let f = Fixture::new();
    // Run the players from their fixture without changing the process cwd.
    script(
        &f.root.join("bin/hgl-ai"),
        r#"
cd "$(dirname "$0")/.."
case "$1" in
tree) if [ "$2" = free ]; then free/program "$@" | sed 's/=gate"/"/'
      else tree/program "$@" | sed "s|work/demo-12|$PWD/work/demo-12|"; fi ;;
cap) exec cap/program "$@" </dev/null >&2 ;;
esac"#,
    );
    script(
        &f.root.join("bin/seat-claude"),
        r#"
cd "$(dirname "$0")/.."
exec location/program "$@""#,
    );
    let request = assign();
    let decision =
        json!({"turn":request["turn_id"],"reason":"in-process stop","decision":{"action":"end"}});
    let ctx = Ctx {
        args: vec!["roles".into(), "turn".into()],
        request: Some(request),
        env: f
            .command(&assign())
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
            .collect(),
        ..Default::default()
    };
    let mut out = Vec::new();
    let response = hgl_ai_roles::Roles::default()
        .run_with_io(&ctx, &mut decision.to_string().as_bytes(), &mut out)
        .unwrap()
        .value;
    assert_eq!(
        response["failure"]["ending"],
        json!({"kind":"controller-ended","reason":"in-process stop"}),
        "{response}"
    );
}

#[test]
fn a_failed_free_keeps_push_facts_and_the_prior_handoff_waits() {
    let f = Fixture::new();
    let mut j = assign();
    let first = f.turn(&j);
    let prior = first["handoff"]["role"]["asked"].clone();
    j["handoff"] = json!({"revision":1,"record":first["handoff"]});
    j["handoff"]["record"]["model"] = json!({"turn":j["turn_id"],"done":"earlier summary"});
    j["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    f.free.answer("read-error.json").unwrap();
    f.adaptor(r#"run/program "$@" | sed '/"line":"result"/s|^{|{"summary":"new summary",|'"#);
    let failed = f.turn(&j);
    assert_eq!(failed["outcome"], "failed");
    assert!(find(&failed, "req.builder.run").is_none());
    assert!(find(&failed, "evt.roles.run").is_some());
    assert_eq!(failed["handoff"]["role"]["asked"], prior);
    assert!(failed["handoff"].get("model").is_none());
    assert_eq!(failed["handoff"]["role"]["commits"], json!([f.head()]));
    f.pushed(&failed);
}

#[test]
fn a_failed_free_does_not_retire_the_ready_wait() {
    let f = Fixture::new();
    let mut j = assign();
    let first = f.turn(&j);
    let build = &find(&first, "req.builder.run").unwrap()["body"]["id"];
    j = f.ready_pass(&first["handoff"], build);
    f.free.answer("read-error.json").unwrap();
    let failed = f.turn(&j);
    assert_eq!(failed["outcome"], "failed");
    assert!(find(&failed, "evt.roles.ready").is_none());
    assert_eq!(
        failed["handoff"]["role"]["asked"],
        j["handoff"]["record"]["role"]["asked"]
    );
    f.pushed(&failed);
    f.free.answer("gate-builder.json").unwrap();
    j["handoff"]["record"] = failed["handoff"].clone();
    let retry = f.turn(&j);
    assert!(find(&retry, "evt.roles.ready").is_some());
    assert_eq!(retry["handoff"]["role"]["asked"], json!([OTHER_ASK]));
}

#[test]
fn turn_end_formats_only_changed_source_and_keeps_a_file_rustfmt_refuses() {
    // As a worker's own directory is, so that each absolute path in it is masked.
    let f = Fixture::below("home/someone");
    fs::write(
        f.src.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.99\"\n",
    )
    .unwrap();
    fs::write(
        f.src.join(".gitattributes"),
        "generated.rs linguist-generated\n",
    )
    .unwrap();
    fs::create_dir(f.src.join("fixtures")).unwrap();
    let untouched = ["unchanged.rs", "generated.rs", "fixtures/example.rs"];
    let unformatted = "fn example(){}\n";
    for path in untouched {
        fs::write(f.src.join(path), unformatted).unwrap();
    }
    f.git.run(&f.src, ["add", "unchanged.rs"]).unwrap();
    f.git
        .run(&f.src, ["commit", "-m", "Add a Rust file"])
        .unwrap();
    let start = f.head();
    f.git
        .run(&f.src, ["push", "origin", "HEAD:refs/heads/q12-fix"])
        .unwrap();
    fs::write(f.root.join("task-main"), start).unwrap();
    let mut formatted = (0..10)
        .map(|n| format!("changed-{n}.rs"))
        .collect::<Vec<_>>();
    formatted.push(format!("{}.rs", "z".repeat(210)));
    for path in &formatted {
        fs::write(f.src.join(path), unformatted).unwrap();
    }
    // The formatter's chmod must change the mode even under a restrictive umask.
    let mode = f.src.join("mode.rs");
    fs::write(&mode, "fn mode(){}\n").unwrap();
    fs::set_permissions(&mode, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(f.src.join("broken.rs"), "fn broken(\n").unwrap();
    script(
        &f.root.join("bin/rustup"),
        r#"
[ "$*" = "run 1.100.99 rustfmt --edition 2024 --emit stdout" ]
case "$(cat)" in
    'fn broken(') echo 'unclosed delimiter' >&2; exit 1 ;;
    'fn mode(){}') chmod 600 mode.rs; printf 'fn mode() {}\n' ;;
    'fn example(){}') printf 'fn example() {}\n' ;;
    *) exit 1 ;;
esac
"#,
    );

    let result = f.turn(&assign());
    f.pushed(&result);
    let committed = |path: &str| {
        f.git
            .run(&f.forge, ["show", &format!("q12-fix:{path}")])
            .unwrap()
    };
    for path in &formatted {
        assert_eq!(committed(path).trim(), "fn example() {}");
    }
    assert_eq!(committed("mode.rs").trim(), "fn mode(){}");
    assert_eq!(
        fs::metadata(mode).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let request = find(&result, "req.builder.run").unwrap();
    let work = f.src.parent().unwrap().join("work.json");
    let mut journal = read(&work);
    assert_eq!(journal["ready"][0], f.head());
    let warnings = journal["ready"][1].as_str().unwrap();
    assert!(warnings.contains("unclosed delimiter"), "{warnings}");
    assert!(
        request["body"]["format_warnings"]
            .as_str()
            .unwrap()
            .contains("unclosed delimiter")
    );
    assert!(
        warnings.contains("rustfmt skipped mode.rs: file changed"),
        "{warnings}"
    );
    for path in untouched {
        assert_eq!(committed(path).trim(), unformatted.trim());
    }
    assert_eq!(committed("broken.rs").trim(), "fn broken(");

    // Simulate interruption after placement. The occupied slot and the held inode
    // must both survive the next round end, and the transaction must clear.
    use std::os::unix::fs::MetadataExt as _;
    let parent = fs::metadata(&f.src).unwrap();
    let git_dir = f.src.join(".git");
    let held = git_dir.join("HGL_AI_RUSTFMT_ORIGINAL");
    #[cfg(target_os = "macos")]
    {
        use sha2::{Digest, Sha256};

        let archive_dir = work.with_file_name("tmp");
        let entries = journal["archived"].as_object_mut().unwrap();
        for path in &formatted {
            let name = format!("orig.{:x}", Sha256::digest(path.as_bytes()));
            assert_eq!(entries[&name]["path"].as_str(), Some(path.as_str()));
            assert_eq!(
                fs::read_to_string(archive_dir.join(name)).unwrap(),
                unformatted
            );
        }
        // An affected worker could stop with both the saved name and its holding link.
        for (path, suffix) in [("changed-1.rs", ""), ("changed-0.rs", ".1")] {
            let name = format!("orig.{:x}", Sha256::digest(path.as_bytes()));
            let legacy = format!("orig.HGL_AI_RUSTFMT_ORIGINAL{suffix}");
            fs::rename(archive_dir.join(&name), archive_dir.join(&legacy)).unwrap();
            let entry = entries.remove(&name).unwrap();
            entries.insert(legacy, entry);
        }
        fs::hard_link(archive_dir.join("orig.HGL_AI_RUSTFMT_ORIGINAL.1"), &held).unwrap();
    }
    #[cfg(not(target_os = "macos"))]
    fs::write(&held, unformatted).unwrap();
    journal["formatting"] = json!({
        "path": b"changed-0.rs",
        "parent": format!("{}:{}", parent.dev(), parent.ino())
    });
    fs::write(&work, serde_json::to_vec(&journal).unwrap()).unwrap();

    let mut next = assign();
    next["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    f.pushed(&f.turn(&next));
    assert!(read(&work).get("formatting").is_none());
    assert!(!held.exists());
    #[cfg(target_os = "macos")]
    for name in [
        "orig.HGL_AI_RUSTFMT_ORIGINAL",
        "orig.HGL_AI_RUSTFMT_ORIGINAL.1",
    ] {
        assert_eq!(
            fs::read_to_string(work.with_file_name("tmp").join(name)).unwrap(),
            unformatted
        );
    }
    let kept = fs::read_dir(&git_dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("hgl-ai-rustfmt-original-")
        });
    #[cfg(target_os = "macos")]
    assert!(kept.is_none());
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        fs::read_to_string(kept.unwrap().path()).unwrap(),
        unformatted
    );
    assert_eq!(committed("changed-0.rs").trim(), "fn example() {}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("rustfmt skipped broken.rs"), "{prompt}");
    let notice = prompt
        .lines()
        .find(|line| line.starts_with("The previous round end ran rustfmt"))
        .unwrap();
    for path in &formatted {
        assert!(notice.contains(path), "{notice}");
    }

    // Simulate interruption after archiving but before clearing the journal.
    let id = "b1483ca6-5c7a-4b68-b72b-4da66625a45d";
    let saved_name = format!("hgl-ai-rustfmt-original-{id}");
    fs::write(git_dir.join(&saved_name), unformatted).unwrap();
    let mut journal = read(&work);
    journal["formatting"] = json!({
        "path": b"changed-0.rs",
        "parent": format!("{}:{}", parent.dev(), parent.ino()),
        "archive": id
    });
    fs::write(&work, serde_json::to_vec(&journal).unwrap()).unwrap();

    f.adaptor(
        r#"git -C "$9" rev-parse HEAD >"$9/.git/CHERRY_PICK_HEAD"
exec run/program "$@""#,
    );
    next["turn_id"] = "20261219T120000Z-host-a-impl-demo-12-1-3".into();
    let refused = f.turn(&next);
    assert_eq!(refused["round_end"]["pushed"], false, "{refused}");
    let journal = read(&work);
    assert!(journal.get("formatting").is_none());
    let notice = journal["pending_format_archives"][0].as_str().unwrap();
    assert!(notice.contains(&saved_name), "{notice}");
    assert!(!notice.contains("home/someone"), "{notice}");

    fs::remove_file(git_dir.join("CHERRY_PICK_HEAD")).unwrap();
    next["turn_id"] = "20261219T130000Z-host-a-impl-demo-12-1-4".into();
    next["owed"] = json!({"turn":"evt-formatter","refusal":refused["round_end"]["refusal"]});
    next.as_object_mut().unwrap().remove("notes");
    let paid = f.turn(&next);
    assert_eq!(paid["owed_end"]["pushed"], true, "{paid}");
    let journal = read(&work);
    assert!(journal.get("pending_format_archives").is_none());
    assert_eq!(journal["format_errors"][0], f.head());
    let warnings = journal["format_errors"][1].as_str().unwrap();
    assert!(warnings.contains(&saved_name), "{warnings}");
    assert!(!warnings.contains("home/someone"), "{warnings}");
    assert_eq!(
        fs::read_to_string(git_dir.join(saved_name)).unwrap(),
        unformatted
    );
}

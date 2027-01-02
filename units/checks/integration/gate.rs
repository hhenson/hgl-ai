//! `ci/v3-gate.sh` in fixture repositories, with the real program of this unit
//! (hgl-ai#2438; the two file checks of hgl-ai#2382, moved from v2's
//! `crates/ci/tests/structure/v3_gate.rs`). A stub `cargo` runs `hgl-ai-checks` for the
//! script's `cargo run --manifest-path units/checks/Cargo.toml -- ARGS` and emulates the
//! recipe runner's build directory and only logs the rest, so no fixture unit is compiled.
//! Each case is a change on a branch of a fixture `main`; a rule must reject it by its name
//! and the file, and a clean control passes.
//! Integration tier: it starts git, sh and the program.

#![cfg(unix)]

#[path = "../tests/support/mod.rs"]
mod support;

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Command, Output},
};

use support::Fixture;

const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";
/// What the script and git need.
const TOOLS: &[&str] = &[
    "sh", "git", "grep", "sed", "sort", "tr", "wc", "mktemp", "rm", "cat", "cmp", "cp", "mkdir",
    "readlink", "ln", "mv", "tee", "awk", "head", "chmod", "jq",
];
const SCHEMA: &str = "contracts/tree/evt.tree.changed.v1.schema.json";
const OK_EXAMPLE: &str = "contracts/tree/evt.tree.changed.v1.examples/ok/one.json";
const BAD_EXAMPLE: &str = "contracts/tree/evt.tree.changed.v1.examples/bad/one.json";
const LIB: &str = "units/tree/src/lib.rs";

/// A host that the literals rule refuses, built so that a scan of this file reads none.
fn corp_host() -> String {
    format!("build01{0}corp{0}com", '.')
}

/// The gate and its list, embedded: a tester has no checkout.
const GATE: &str = include_str!("../../../ci/v3-gate.sh");
const HUB_UNITS: &str = include_str!("../../../ci/v3-hub-units.txt");
const PACK: &str = include_str!("../pack.sh");

fn lock(packages: &[(&str, &str)]) -> String {
    let mut text = String::from("version = 4\n");
    for (name, version) in packages {
        text += &format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{REGISTRY}\"\n"
        );
    }
    text
}

fn schema(props: &str, required: &str) -> String {
    format!(
        "{{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"type\":\"object\",\
         \"required\":[{required}],\"properties\":{{{props}}}}}"
    )
}

const PROPS: &str = "\"id\":{\"type\":\"string\",\"pattern\":\"^[a-z]+$\"},\"n\":{\"type\":\"integer\",\"minimum\":0}";

struct Gate {
    repo: Fixture,
    root: PathBuf,
    bin: tempfile::TempDir,
}

impl Gate {
    /// A `main` with the gate, a root lock, the kit, the checks unit, one unit and one
    /// contract; the change is then made on a branch.
    fn new() -> Self {
        let repo = Fixture::new();
        repo.init();
        let root = repo.root().canonicalize().unwrap();
        repo.write("ci/v3-gate.sh", GATE);
        repo.write("ci/v3-hub-units.txt", HUB_UNITS);
        repo.write("Cargo.lock", &lock(&[("serde", "1.0.0")]));
        repo.write("README.md", "fixture\n");
        repo.write("units/README.md", "units\n");
        repo.write("kit/Cargo.toml", "[package]\n[workspace]\n");
        repo.write("kit/Cargo.lock", &lock(&[("serde", "1.0.0")]));
        repo.write("kit/src/lib.rs", "");
        for unit in ["checks", "tree"] {
            let provides = if unit == "tree" {
                "[\"evt.tree.changed.v1\"]"
            } else {
                "[]"
            };
            repo.write(
                &format!("units/{unit}/unit.toml"),
                &format!(
                    "name = \"{unit}\"\njob = \"Does {unit}.\"\nplatforms = [\"linux-x86_64\"]\nprovides = {provides}\nconsumes = []\n"
                ),
            );
            repo.write(
                &format!("units/{unit}/recipe.toml"),
                &format!(
                    "repo = \"hgl-ai\"\nunit = \"{unit}\"\n\n\
                     [[step]]\nname = \"fmt\"\nrun = \"cargo fmt --check\"\n\n\
                     [[step]]\nname = \"compile\"\nrun = \"cargo build --locked\"\n"
                ),
            );
            repo.write(
                &format!("units/{unit}/tests.toml"),
                &format!("repo = \"hgl-ai\"\nunit = \"{unit}\"\n\n[[step]]\nname = \"unit\"\nrun = \"tests/unit --format=json\"\n"),
            );
            repo.write(
                &format!("units/{unit}/Cargo.toml"),
                "[package]\n[workspace]\n",
            );
            repo.write(
                &format!("units/{unit}/Cargo.lock"),
                &lock(&[("serde", "1.0.0")]),
            );
            repo.write(&format!("units/{unit}/src/lib.rs"), "");
        }
        repo.write(SCHEMA, &schema(PROPS, "\"id\",\"n\""));
        repo.write(OK_EXAMPLE, "{\"id\":\"abc\",\"n\":1}");
        repo.write(BAD_EXAMPLE, "{\"n\":1}");
        repo.write("contracts/tree/hub.toml", "unit = \"tree\"\n");
        repo.commit();
        // The fixture's main is also its origin/main, as in a builder's clone.
        repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(&["checkout", "-q", "-b", "change"]);
        let bin = tempfile::tempdir().unwrap();
        let gate = Self { repo, root, bin };
        // Only what the script and git need, so a missing stub is a missing tool.
        let tools = gate.bin.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        for tool in TOOLS {
            let found = Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .unwrap();
            let path = String::from_utf8(found.stdout).unwrap();
            symlink(path.trim(), tools.join(tool)).unwrap();
        }
        let stubs = gate.bin.path().join("stubs");
        fs::create_dir_all(&stubs).unwrap();
        // `cargo run ... --manifest-path units/checks/Cargo.toml -- ARGS` is the program;
        // the recipe runner makes its build directory, and every other call is only logged.
        gate.stub(
            "cargo",
            "case \"$*\" in\n*--manifest-path\\ units/checks/Cargo.toml\\ --\\ *)\nfor a; do shift; [ \"$a\" = -- ] && break; done\nexec \"$CHECKS\" \"$@\";;\n*--bin\\ v3-recipe\\ *)\nmkdir -p \"$HGL_AI_BUILD_DIR\";;\nesac",
        );
        for name in ["nats-server", "forgejo", "node", "npm"] {
            gate.stub(name, "");
        }
        gate
    }

    /// A stub that logs its directory and arguments, then runs `then`.
    fn stub(&self, name: &str, then: &str) {
        let file = self.bin.path().join("stubs").join(name);
        let script = format!(
            "#!/bin/sh\nd=${{PWD#\"$ROOT\"}}\nd=${{d#/}}\nprintf '%s: {name} %s\\n' \"${{d:-.}}\" \"$*\" >> \"$LOG\"\n{then}\n"
        );
        fs::write(&file, script).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Commits `files` as the change.
    fn change(&self, files: &[(&str, &str)]) {
        for (path, text) in files {
            self.repo.write(path, text);
        }
        self.repo.commit();
    }

    fn remove(&self, paths: &[&str]) {
        for path in paths {
            fs::remove_file(self.root.join(path)).unwrap();
        }
        self.repo.commit();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.bin.path().join("log")).unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> Output {
        let _ = fs::remove_file(self.bin.path().join("log"));
        let path = format!(
            "{}:{}",
            self.bin.path().join("stubs").display(),
            self.bin.path().join("tools").display()
        );
        Command::new(self.bin.path().join("tools/sh"))
            .arg("ci/v3-gate.sh")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.bin.path())
            .env("TMPDIR", self.bin.path())
            .env("ROOT", &self.root)
            .env("LOG", self.bin.path().join("log"))
            .env("CHECKS", support::binary())
            .output()
            .unwrap()
    }

    /// The gate refuses the change, by `rule` and `file`; its output says so.
    fn rejects(&self, rule: &str, file: &str) {
        let out = self.run(&[]);
        let all = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(1), "{all}");
        assert!(
            all.lines()
                .any(|l| l.starts_with(file) && l.contains(&format!(": {rule}: "))),
            "no finding of {rule} on {file}:\n{all}"
        );
    }

    /// The gate takes the change.
    fn accepts(&self) {
        let out = self.run(&[]);
        let all = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0), "{all}");
        assert!(all.contains("v3-gate: pass"), "{all}");
    }
}

#[test]
fn the_gate_runs_the_four_commands_of_the_unit() {
    let gate = Gate::new();
    gate.change(&[(LIB, "pub fn id() -> u32 {\n    1\n}\n")]);
    gate.accepts();
    let run = "cargo run --quiet --locked --manifest-path units/checks/Cargo.toml --";
    let log = gate.log();
    let calls: Vec<&str> = log.lines().filter(|l| l.contains(run)).collect();
    let base = gate.repo.root().join(".git"); // only the order and the arguments matter
    drop(base);
    assert_eq!(calls.len(), 4, "{log}");
    for (call, want) in
        calls
            .iter()
            .zip(["change --base ", "contracts --base ", "units", "literals"])
    {
        assert!(call.contains(&format!("-- {want}")), "{call} lacks {want}");
    }
    // A named target has no base: the contracts' files are judged alone.
    let out = gate.run(&["checks"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let log = gate.log();
    let calls: Vec<&str> = log.lines().filter(|l| l.contains(run)).collect();
    assert_eq!(
        calls
            .iter()
            .map(|c| c.split("-- ").nth(1).unwrap())
            .collect::<Vec<_>>(),
        ["contracts", "units", "literals"],
        "{log}"
    );
}

#[test]
fn a_checks_only_change_is_gated_against_another_units_files() {
    let gate = Gate::new();
    // Only Cargo is stubbed. The compile script selects and runs the real executable
    // from its artifact stream, then packs a test artifact if validation succeeds.
    gate.stub(
        "cargo",
        "case $1 in\nbuild) printf '%s\\n' \"$RELEASE_ARTIFACT\";;\ntest) printf '%s\\n' \"$TEST_ARTIFACT\";;\n*) exit 2;;\nesac",
    );
    let artifact = |name: &str, test: bool| {
        serde_json::json!({
            "reason": "compiler-artifact",
            "target": {"name": name},
            "profile": {"test": test},
            "executable": support::binary(),
        })
        .to_string()
    };
    let run = |base: &str| {
        let path =
            std::env::join_paths([gate.bin.path().join("stubs"), gate.bin.path().join("tools")])
                .unwrap();
        Command::new(gate.bin.path().join("tools/sh"))
            .arg("pack.sh")
            .current_dir(gate.root.join("units/checks"))
            .env_clear()
            .env("PATH", path)
            .env("HOME", gate.bin.path())
            .env("TMPDIR", gate.bin.path())
            .env("ROOT", &gate.root)
            .env("LOG", gate.bin.path().join("log"))
            .env("HGL_AI_BUILD_DIR", gate.bin.path())
            .env("HGL_AI_CHECKS_PROOF_BASE", base)
            .env("RELEASE_ARTIFACT", artifact("hgl-ai-checks", false))
            .env("TEST_ARTIFACT", artifact("hgl_ai_checks", true))
            .output()
            .unwrap()
    };
    let base = gate.repo.rev("HEAD");
    gate.change(&[("units/checks/pack.sh", PACK)]);
    let out = run(&base);
    assert!(out.status.success(), "{out:?}");

    // The candidate's binary rejects this lock entry, which is already in the base.
    let lockfile = "units/tree/Cargo.lock";
    gate.change(&[(lockfile, &lock(&[("serde", "1.0.1")]))]);
    let base = gate.repo.rev("HEAD");
    gate.change(&[("units/checks/src/lib.rs", "// changed checks\n")]);
    let out = run(&base);
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(3), "{all}");
    assert!(
        all.lines()
            .any(|line| line.starts_with(lockfile) && line.contains(": lock-source: ")),
        "{all}"
    );

    let out = run("");
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_clean_change_to_a_contract_is_accepted() {
    let gate = Gate::new();
    // The control of the compatibility cases: a field added, with an example that has it.
    gate.change(&[
        (
            SCHEMA,
            &schema(
                &format!("{PROPS},\"note\":{{\"type\":\"string\"}}"),
                "\"id\",\"n\"",
            ),
        ),
        (
            "contracts/tree/evt.tree.changed.v1.examples/ok/two.json",
            "{\"id\":\"abc\",\"n\":1,\"note\":\"x\"}",
        ),
    ]);
    gate.accepts();
}

#[test]
fn a_removed_required_field_is_rejected_by_its_rule() {
    let gate = Gate::new();
    gate.change(&[(
        SCHEMA,
        &schema(
            "\"id\":{\"type\":\"string\",\"pattern\":\"^[a-z]+$\"}",
            "\"id\"",
        ),
    )]);
    gate.rejects("field-removed", SCHEMA);
}

#[test]
fn a_tightened_contract_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let tighter = PROPS.replace("\"minimum\":0", "\"minimum\":1");
    gate.change(&[(SCHEMA, &schema(&tighter, "\"id\",\"n\""))]);
    gate.rejects("stricter", SCHEMA);
}

#[test]
fn a_new_value_in_a_closed_list_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let wider = PROPS.replace("\"minimum\":0", "\"enum\":[0,1]");
    let schema = |props: &str| schema(props, "\"id\",\"n\"");
    gate.change(&[(SCHEMA, &schema(&wider))]);
    gate.repo
        .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    gate.change(&[(SCHEMA, &schema(&wider.replace("[0,1]", "[0,1,2]")))]);
    gate.rejects("closed-list", SCHEMA);
}

#[test]
fn a_new_required_field_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let props = format!("{PROPS},\"note\":{{\"type\":\"string\"}}");
    gate.change(&[
        (SCHEMA, &schema(&props, "\"id\",\"n\",\"note\"")),
        (
            "contracts/tree/evt.tree.changed.v1.examples/ok/two.json",
            "{\"id\":\"abc\",\"n\":1,\"note\":\"x\"}",
        ),
    ]);
    gate.rejects("required-added", SCHEMA);
}

#[test]
fn a_changed_example_is_rejected_by_its_rule() {
    let gate = Gate::new();
    gate.change(&[(OK_EXAMPLE, "{\"id\":\"abcd\",\"n\":1}")]);
    gate.rejects("example-changed", OK_EXAMPLE);
}

#[test]
fn each_contract_needs_an_ok_and_a_bad_example() {
    let gate = Gate::new();
    gate.remove(&[BAD_EXAMPLE]);
    gate.rejects("no-example", SCHEMA);
}

#[test]
fn a_malformed_level_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let with_desc = |desc: &str| {
        format!(
            "{{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\
             \"description\":\"{desc}\",\"type\":\"object\",\
             \"required\":[\"id\",\"n\"],\"properties\":{{{PROPS}}}}}"
        )
    };
    gate.change(&[(SCHEMA, &with_desc("Event. Level: unknown."))]);
    gate.rejects("level", SCHEMA);
    let model = with_desc("Event. Level: the model's (session).");
    gate.change(&[(SCHEMA, &model)]);
    gate.accepts();
}

#[test]
fn a_removed_level_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let with_level = format!(
        "{{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\
         \"description\":\"Event. Level: the task's.\",\"type\":\"object\",\
         \"required\":[\"id\",\"n\"],\"properties\":{{{PROPS}}}}}"
    );
    gate.change(&[(SCHEMA, &with_level)]);
    gate.repo
        .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    gate.change(&[(SCHEMA, &schema(PROPS, "\"id\",\"n\""))]);
    gate.rejects("level", SCHEMA);
}

#[test]
fn a_new_state_schema_without_level_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let doc = "contracts/tree/doc.tree.task.v1.schema.json";
    let ok = "contracts/tree/doc.tree.task.v1.examples/ok/one.json";
    let bad = "contracts/tree/doc.tree.task.v1.examples/bad/one.json";
    gate.change(&[
        (doc, &schema(PROPS, "\"id\",\"n\"")),
        (ok, "{\"id\":\"abc\",\"n\":1}"),
        (bad, "{\"n\":1}"),
    ]);
    gate.rejects("level", doc);
    let with_level = format!(
        "{{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\
         \"description\":\"Task state. Level: the task's.\",\"type\":\"object\",\
         \"required\":[\"id\",\"n\"],\"properties\":{{{PROPS}}}}}"
    );
    gate.change(&[(doc, &with_level)]);
    gate.accepts();
}

#[test]
fn a_deployment_literal_in_a_unit_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let host = corp_host();
    gate.change(&[(
        LIB,
        &format!("pub const HOST: &str = \"https://{host}/x\";\n"),
    )]);
    gate.rejects("deployment-literal", LIB);
}

#[test]
fn a_synthetic_host_in_a_unit_is_accepted() {
    let gate = Gate::new();
    gate.change(&[(
        LIB,
        "pub const HOST: &str = \"https://build.example.com/x\";\n",
    )]);
    gate.accepts();
}

#[test]
fn a_deployment_literal_in_the_contracts_is_rejected_by_its_rule() {
    let gate = Gate::new();
    let host = corp_host();
    gate.change(&[(
        "contracts/tree/hub.toml",
        &format!("unit = \"tree\"\n# see https://{host}/x\n"),
    )]);
    gate.rejects("deployment-literal", "contracts/tree/hub.toml");
}

#[test]
fn a_new_sleep_in_test_code_is_rejected_by_its_rule() {
    // Spelt apart, so that this file does not count its own fixture.
    let waits = "#[test]\nfn t() {\n    SLEEP(TICK);\n}\n".replace("SLEEP", "sleep");
    let gate = Gate::new();
    gate.change(&[(LIB, &waits)]);
    gate.rejects("test-sleeps", LIB);
    let marked = waits.replace("TICK);", "TICK); // test-sleeps: exception: a fixture");
    let gate = Gate::new();
    gate.change(&[(LIB, &marked)]);
    gate.accepts();
}

#[test]
fn a_new_wall_clock_or_process_in_unit_tests_is_rejected_by_its_rule() {
    let clock = "#[test]\nfn t() {\n    let _ = std::time::Instant::now();\n}\n";
    let gate = Gate::new();
    gate.change(&[(LIB, clock)]);
    gate.rejects("test-time", LIB);
    let marked = clock.replace("now();", "now(); // test-time: exception: a fixture");
    let gate = Gate::new();
    gate.change(&[(LIB, &marked)]);
    gate.accepts();
    let integration = format!("#[cfg(feature = \"integration\")]\n{clock}");
    let gate = Gate::new();
    gate.change(&[(LIB, &integration)]);
    gate.accepts();
}

#[test]
fn a_recipe_missing_a_unit_platform_is_rejected_by_the_gate_unless_left_out() {
    let gate = Gate::new();
    let missing = "repo = \"hgl-ai\"\nunit = \"tree\"\n\
        [[step]]\nname = \"compile\"\nrun = \"cargo build --locked\"\nplatforms = [\"macos\"]\n";
    gate.change(&[("units/tree/recipe.toml", missing)]);
    gate.rejects("recipe", "units/tree/recipe.toml");
    let left_out = format!(
        "{missing}\
         [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"x86_64\"\n\
         by = \"owner\"\non = \"2026-12-25\"\nwhy = \"macos only\"\n"
    );
    gate.change(&[("units/tree/recipe.toml", &left_out)]);
    gate.accepts();
}

#[test]
fn a_lock_entry_outside_the_root_lock_fails() {
    let gate = Gate::new();
    gate.change(&[("units/tree/Cargo.lock", &lock(&[("serde", "1.0.1")]))]);
    gate.rejects("lock-source", "units/tree/Cargo.lock");
}

#[test]
fn a_refused_change_runs_no_other_check() {
    let gate = Gate::new();
    gate.change(&[(LIB, "// change\n"), ("kit/src/lib.rs", "// change\n")]);
    gate.rejects("one-area", "units/tree/src/lib.rs");
    let log = gate.log();
    assert!(log.contains(" change --base "), "{log}");
    for later in ["-- contracts", "-- units", "-- literals"] {
        assert!(
            !log.contains(later),
            "{later} ran after a refused change:\n{log}"
        );
    }
}

/// `.gitmodules` cannot hide the kit from the change rule.
#[test]
fn a_pin_of_an_ignored_submodule_is_a_change_of_its_area() {
    let gate = Gate::new();
    let repo = &gate.repo;
    repo.ignored_submodule("kit/vendor");
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo.write(LIB, "// change\n");
    repo.stage();
    repo.pin("kit/vendor", &repo.rev("HEAD"));
    repo.git(&["commit", "-qm", "both"]);
    gate.rejects("one-area", LIB);
}

#[test]
fn a_consumed_contract_that_no_unit_provides_is_reported_and_does_not_fail_the_gate() {
    let gate = Gate::new();
    // Units land one at a time: a unit may read a contract before its provider has landed.
    gate.change(&[(
        "units/tree/unit.toml",
        "name = \"tree\"\njob = \"Does tree.\"\nplatforms = [\"linux-x86_64\"]\nprovides = []\nconsumes = [\"evt.tree.changed.v1\"]\n",
    )]);
    let out = gate.run(&[]);
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "{all}");
    assert!(
        all.lines()
            .any(|l| l.starts_with("units/tree/unit.toml: unprovided (advisory)")),
        "the advisory is not shown:\n{all}"
    );
}

/// A batch of one member for each unit runs the tests of both (hgl-ai#3075), and one whose
/// member alone crosses areas runs none.
#[test]
fn a_batch_runs_the_tests_of_every_unit_that_its_members_touch() {
    let gate = Gate::new();
    let repo = &gate.repo;
    repo.pull_request(11, "main", &[(LIB, "// change\n")]);
    repo.pull_request(12, "main", &[("units/checks/src/lib.rs", "// change\n")]);
    repo.merge_member(11);
    repo.merge_member(12);
    gate.accepts();
    let log = gate.log();
    for unit in ["units/tree", "units/checks"] {
        let line = format!("{unit}: cargo test --locked");
        assert!(log.lines().any(|l| l == line), "{line} is not in:\n{log}");
    }
    let both = [(LIB, "// two\n"), ("kit/src/lib.rs", "// two\n")];
    repo.pull_request(13, "main", &both);
    repo.git(&["checkout", "-q", "-B", "change", "main"]);
    repo.merge_member(12);
    repo.merge_member(13);
    gate.rejects("one-area", LIB);
    assert!(!gate.log().contains("cargo test"), "{}", gate.log());
}

fn lib_fixture(gate: &Gate, name: &str, users: &str) {
    gate.change(&[
        (
            &format!("libs/{name}/lib.toml"),
            &format!(
                "name = \"{name}\"\njob = \"Shared {name}.\"\nplatforms = [\"linux-x86_64\"]\nusers = [{users}]\n"
            ),
        ),
        (
            &format!("libs/{name}/recipe.toml"),
            &format!(
                "repo = \"hgl-ai\"\nunit = \"{name}\"\n[[step]]\nname = \"compile\"\nrun = \"cargo build --locked\"\n"
            ),
        ),
        (
            &format!("libs/{name}/tests.toml"),
            &format!(
                "repo = \"hgl-ai\"\nunit = \"{name}\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n"
            ),
        ),
        (
            &format!("libs/{name}/Cargo.toml"),
            "[package]\n[workspace]\n",
        ),
        (
            &format!("libs/{name}/Cargo.lock"),
            &lock(&[("serde", "1.0.0")]),
        ),
        (&format!("libs/{name}/src/lib.rs"), ""),
    ]);
}

#[test]
fn an_invalid_lib_toml_is_rejected_by_its_rule() {
    let gate = Gate::new();
    lib_fixture(&gate, "recipe", "");
    gate.accepts();
    gate.change(&[(
        "libs/recipe/lib.toml",
        "name = \"wrong\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = []\n",
    )]);
    gate.rejects("lib-toml", "libs/recipe/lib.toml");
}

#[test]
fn a_mismatched_library_user_is_rejected_by_its_rule() {
    let gate = Gate::new();
    lib_fixture(&gate, "recipe", "");
    gate.repo
        .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    // Unit depends on library without being listed in lib.toml.
    gate.change(&[(
        "units/tree/Cargo.toml",
        "[package]\n[workspace]\n[dependencies]\nhgl-ai-recipe = { path = \"../../libs/recipe\" }\n",
    )]);
    gate.rejects("library", "units/tree/Cargo.toml");
    // Adding only its own name to libs/recipe/lib.toml passes both `one-area` and `library`.
    gate.change(&[(
        "libs/recipe/lib.toml",
        "name = \"recipe\"\njob = \"Shared recipe.\"\nplatforms = [\"linux-x86_64\"]\nusers = [\"tree\"]\n",
    )]);
    gate.accepts();
}

#[test]
fn a_library_lock_outside_the_root_lock_fails() {
    let gate = Gate::new();
    lib_fixture(&gate, "recipe", "");
    gate.change(&[("libs/recipe/Cargo.lock", &lock(&[("serde", "1.0.1")]))]);
    gate.rejects("lock-source", "libs/recipe/Cargo.lock");
}

#[test]
fn a_new_copy_across_units_or_in_tests_is_rejected_by_its_rule() {
    let block: String = (0..12)
        .map(|n| format!("    let item_{n} = compute(input, {n});\n"))
        .collect();
    let original = format!("pub fn run(input: usize) {{\n{block}}}\n");
    let gate = Gate::new();
    gate.change(&[(LIB, &original)]);
    gate.repo
        .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    // Copy into another unit fails.
    gate.change(&[("units/checks/src/copy.rs", &original)]);
    gate.rejects("new-copy", "units/checks/src/copy.rs");
    // Copy into test code also fails.
    let gate = Gate::new();
    gate.change(&[(LIB, &original)]);
    gate.repo
        .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    gate.change(&[("units/tree/tests/copy.rs", &original)]);
    gate.rejects("new-copy", "units/tree/tests/copy.rs");
}

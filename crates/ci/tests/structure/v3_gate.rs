//! `ci/v3-gate.sh` (hgl-ai#2382) in fixture repositories. A stub `cargo` records
//! where and what the script runs, so no fixture unit is compiled; the two file
//! checks run the real `hgl-ai-ci`. They run with `structure`: the gate
//! holds the layout rule of v3, and its own steps are not read by the test audit.

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use super::support::{Fixture, assert_output};

const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";
const STUBS: &[&str] = &["cargo", "nats-server", "forgejo", "node", "npm"];
/// What the script and git need; the tests take one away to show its failure is seen.
const TOOLS: &[&str] = &[
    "sh", "git", "grep", "sed", "sort", "tr", "wc", "mktemp", "mkdir", "rm", "cat", "tee",
];
const SKIPPED: &str = "skipped: no v3 gate script in this checkout, its recipe or its base";

struct Gate {
    repo: Fixture,
    root: PathBuf,
    bin: tempfile::TempDir,
}

pub(super) fn repo_file(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(root.join(path)).unwrap()
}

fn lock(packages: &[(&str, &str)]) -> String {
    let mut text = String::from("version = 4\n");
    for (name, version) in packages {
        text += &format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{REGISTRY}\"\n"
        );
    }
    text
}

impl Gate {
    /// A `main` with the gate, a root lock, the kit and three units; the change
    /// is then made on a branch.
    fn new() -> Self {
        Self::with_base(true)
    }

    fn with_base(script: bool) -> Self {
        let repo = Fixture::new();
        repo.init();
        let root = repo.root().canonicalize().unwrap();
        if script {
            repo.write("ci/v3-gate.sh", &repo_file("ci/v3-gate.sh"));
        }
        repo.write("ci/v3-hub-units.txt", &repo_file("ci/v3-hub-units.txt"));
        repo.write("Cargo.lock", &lock(&[("serde", "1.0.0")]));
        repo.write("README.md", "fixture\n");
        for dir in ["kit", "units/tree", "units/cap", "units/rules"] {
            repo.write(&format!("{dir}/Cargo.toml"), "[package]\n[workspace]\n");
            repo.write(&format!("{dir}/Cargo.lock"), &lock(&[("serde", "1.0.0")]));
            repo.write(&format!("{dir}/src/lib.rs"), "");
        }
        repo.write("units/README.md", "units\n");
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
            gate.link_tool(tool);
        }
        let stubs = gate.bin.path().join("stubs");
        fs::create_dir_all(&stubs).unwrap();
        for stub in STUBS {
            gate.stub(stub, "");
        }
        gate
    }

    /// Puts the host's `tool` on the path of the script.
    fn link_tool(&self, tool: &str) {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .unwrap();
        let path = String::from_utf8(found.stdout).unwrap();
        symlink(path.trim(), self.bin.path().join("tools").join(tool)).unwrap();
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

    fn unstub(&self, name: &str) {
        fs::remove_file(self.bin.path().join("stubs").join(name)).unwrap();
    }

    /// Takes a tool that the script itself needs off the path.
    fn drop_tool(&self, name: &str) {
        fs::remove_file(self.bin.path().join("tools").join(name)).unwrap();
    }

    /// Puts `tool` behind a wrapper that runs `case` (shell `case` arms on the
    /// arguments) first and the real tool otherwise. It logs nothing.
    fn wrap(&self, tool: &str, arms: &str) {
        let real = fs::read_link(self.bin.path().join("tools").join(tool)).unwrap();
        let file = self.bin.path().join("stubs").join(tool);
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n{arms}\nesac\nexec '{}' \"$@\"\n",
            real.display()
        );
        fs::write(&file, script).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Commits what is staged and written under `message`.
    fn commit_as(&self, message: &str) {
        self.repo.stage();
        self.repo.git(&["commit", "-qm", message, "--allow-empty"]);
    }

    /// Makes `origin/main` the current commit.
    fn set_origin_main(&self) {
        self.repo
            .git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    /// Sets the mode of the directory that holds the loose `origin/main` ref.
    fn origin_mode(&self, mode: u32) {
        let dir = self.root.join(".git/refs/remotes/origin");
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Makes the directory of `origin/main` readable again, where it still exists.
    fn heal(&self) {
        let dir = self.root.join(".git/refs/remotes/origin");
        if dir.exists() {
            self.origin_mode(0o755);
        }
    }

    /// Overwrites the loose `origin/main` ref, so that git reads it as malformed.
    fn break_origin_main(&self, text: &str) {
        let file = self.root.join(".git/refs/remotes/origin/main");
        assert!(file.is_file(), "origin/main is not a loose ref");
        fs::write(file, text).unwrap();
    }

    fn rev(&self, rev: &str) -> String {
        let out = Command::new("git")
            .args(["rev-parse", rev])
            .current_dir(&self.root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{rev}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// What a builder job checks out: a projected base of `main` and `ahead`, which is
    /// not on `main`, with the change merged onto it under the builder's message.
    fn builder_merge(&self, ahead: &[(&str, &str)]) {
        let head = self.rev("HEAD");
        self.repo.git(&["checkout", "-q", "-b", "train", "main"]);
        self.change(ahead);
        let base = self.rev("HEAD");
        self.repo.git(&["checkout", "-q", "--detach", &base]);
        let message = format!("Build merge of {} onto {}", &head[..12], &base[..12]);
        self.repo
            .git(&["merge", "-q", "--no-edit", "-m", &message, &head]);
    }

    /// Merges `head` as a commit of its own.
    fn merge(&self, message: &str, head: &str) {
        self.repo
            .git(&["merge", "-q", "--no-ff", "--no-edit", "-m", message, head]);
    }

    fn change(&self, files: &[(&str, &str)]) {
        for (path, text) in files {
            self.repo.write(path, text);
        }
        self.repo.commit();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.bin.path().join("log")).unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.sh(&[&["ci/v3-gate.sh"][..], args].concat(), env)
    }

    /// The `run` text of a step of this repository's recipe, in the fixture.
    fn run_step(&self, name: &str) -> Output {
        self.run_step_env(name, &[])
    }

    fn run_step_env(&self, name: &str, env: &[(&str, &str)]) -> Output {
        let recipe: toml::Table = toml::from_str(&repo_file("recipes/hgl-ai.toml")).unwrap();
        let step = recipe["step"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("no {name} step"));
        self.sh(&["-c", step["run"].as_str().unwrap()], env)
    }

    fn sh(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let _ = fs::remove_file(self.bin.path().join("log"));
        let path = format!(
            "{}:{}",
            self.bin.path().join("stubs").display(),
            self.bin.path().join("tools").display()
        );
        Command::new(self.bin.path().join("tools/sh"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.bin.path())
            .env("TMPDIR", self.bin.path())
            .env("ROOT", &self.root)
            .env("LOG", self.bin.path().join("log"))
            .env("HGL_AI_CI", env!("CARGO_BIN_EXE_hgl-ai-ci"))
            // One by one, so that the log has the targets' order.
            .env("HGL_AI_V3_AT_ONCE", "1")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }
}

fn gated(dir: &str) -> String {
    [
        "cargo fmt --check",
        "cargo clippy --all-targets --locked -- -D warnings",
        // The kit lints its integration cases, a unit only compiles them (#6083).
        if dir == "kit" {
            "cargo clippy --all-targets --all-features --locked -- -D warnings"
        } else {
            "cargo check --all-targets --all-features --locked"
        },
        "cargo test --locked",
    ]
    .into_iter()
    .map(|command| format!("{dir}: {command}\n"))
    .collect()
}

#[test]
fn a_change_to_one_unit_gates_that_unit_in_its_directory() {
    let gate = Gate::new();
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&[]), 0, &["gates: units/tree", "v3-gate: pass"]);
    assert_eq!(gate.log(), gated("units/tree"));
    assert_output(
        gate.run(&["--hub"]),
        0,
        &["units/tree: gated by the v3 step", "gates: nothing"],
    );
    assert_eq!(gate.log(), "");
}

#[test]
fn a_hub_unit_is_gated_by_the_hub_run_alone() {
    let gate = Gate::new();
    gate.change(&[("units/rules/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&[]), 0, &["units/rules: gated by the v3-hub step"]);
    assert_eq!(gate.log(), "");
    assert_output(gate.run(&["--hub"]), 0, &["gates: units/rules"]);
    assert_eq!(gate.log(), gated("units/rules"));
}

#[test]
fn a_change_that_touches_two_areas_is_refused() {
    for second in [
        "units/cap/src/lib.rs",
        "kit/src/lib.rs",
        "contracts/README.md",
        "ci/v3-hub-units.txt",
        "docs/units.md",
        "units/README.md",
    ] {
        let gate = Gate::new();
        gate.change(&[("units/tree/src/lib.rs", "// change\n"), (second, "x\n")]);
        for args in [&[][..], &["--hub"]] {
            assert_output(
                gate.run(args),
                1,
                &["FAIL refused: a v3 change touches one of"],
            );
            assert_eq!(gate.log(), "", "{second}");
        }
    }
}

#[test]
fn a_kit_change_gates_the_kit_and_every_unit() {
    let gate = Gate::new();
    gate.change(&[("kit/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&[]), 0, &["gates: kit units/cap units/tree"]);
    assert_eq!(
        gate.log(),
        [gated("kit"), gated("units/cap"), gated("units/tree")].concat()
    );
    assert_output(gate.run(&["--hub"]), 0, &["kit: gated by the v3 step"]);
    assert_eq!(gate.log(), gated("units/rules"));
}

#[test]
fn only_the_kits_dependencies_may_refresh_each_units_lock() {
    let refresh = lock(&[("serde", "1.0.0")]) + "\n";
    let gate = Gate::new();
    gate.change(&[
        ("kit/Cargo.toml", "[package]\n[workspace]\n[dependencies]\n"),
        ("units/tree/Cargo.lock", &refresh),
        ("units/rules/Cargo.lock", &refresh),
    ]);
    assert_output(gate.run(&[]), 0, &["a change to the kit's dependencies"]);
    // Kit source with a unit's lock, or the kit's manifest with a unit's source.
    for second in [
        ("kit/src/lib.rs", "// change\n"),
        ("units/tree/src/lib.rs", "// change\n"),
    ] {
        let gate = Gate::new();
        let lock = if second.0.starts_with("kit/") {
            ("units/rules/Cargo.lock", refresh.as_str())
        } else {
            ("kit/Cargo.toml", "[package]\n[workspace]\n[dependencies]\n")
        };
        gate.change(&[lock, second]);
        assert_output(gate.run(&[]), 1, &["FAIL refused"]);
    }
}

#[test]
fn a_lock_entry_outside_the_root_lock_fails() {
    let gate = Gate::new();
    gate.change(&[(
        "units/tree/Cargo.lock",
        &lock(&[("serde", "1.0.0"), ("anyhow", "1.0.0")]),
    )]);
    let (_, stderr) = assert_output(
        gate.run(&[]),
        1,
        &["units/tree/Cargo.lock: anyhow 1.0.0", "FAIL lock files"],
    );
    assert!(!stderr.contains("serde"), "{stderr}");
    // The name, the version and the source must all match; a path package has none.
    let git = "git+https://example.invalid/serde?rev=1#1";
    let entry = |extra: &str| format!("{}\n[[package]]\nname = \"serde\"\n{extra}", lock(&[]));
    for (text, said) in [
        (lock(&[("serde", "1.0.1")]), "serde 1.0.1 ("),
        (
            entry(&format!("version = \"1.0.0\"\nsource = \"{git}\"\n")),
            "serde 1.0.0 (git+",
        ),
        (
            entry("source = \"x\"\n"),
            "a package without a name or version",
        ),
    ] {
        let gate = Gate::new();
        gate.change(&[("units/tree/Cargo.lock", &text)]);
        assert_output(gate.run(&[]), 1, &[said, "FAIL lock files"]);
    }
    let gate = Gate::new();
    let path =
        lock(&[("serde", "1.0.0")]) + "\n[[package]]\nname = \"tree\"\nversion = \"0.1.0\"\n";
    gate.change(&[("units/tree/Cargo.lock", &path)]);
    assert_output(gate.run(&[]), 0, &["lock files: units/tree/Cargo.lock"]);
    gate.repo.git(&["rm", "-q", "units/cap/Cargo.lock"]);
    gate.repo.commit();
    assert_output(gate.run(&["cap"]), 1, &["units/cap/Cargo.lock: missing"]);
}

#[test]
fn each_contract_needs_an_ok_and_a_bad_example() {
    let id = "contracts/common/envelope.v1";
    let gate = Gate::new();
    gate.change(&[
        (&format!("{id}.schema.json"), "{}"),
        (&format!("{id}.examples/ok/one.json"), "{}"),
    ]);
    assert_output(
        gate.run(&[]),
        1,
        &[
            &format!("{id}.schema.json: no bad example"),
            "FAIL contracts",
        ],
    );
    gate.change(&[(&format!("{id}.examples/bad/one.json"), "[]")]);
    assert_output(gate.run(&[]), 0, &["gates: contracts", "v3-gate: pass"]);
    assert_eq!(
        gate.log(),
        [gated("kit"), gated("units/cap"), gated("units/tree")].concat()
    );
    assert_output(gate.run(&["--hub"]), 0, &["gates: units/rules"]);
    assert_eq!(gate.log(), gated("units/rules"));
    // Each file is JSON; a fault names the file and where it is.
    let bad = format!("{id}.examples/bad/one.json");
    for text in ["{\"a\": 1,}", "{\"a\": tru}", "[1 2]", "{} x", ""] {
        gate.repo.write(&bad, text);
        let said = format!("{bad}: does not parse as JSON");
        assert_output(gate.run(&["contracts"]), 1, &[&said, "FAIL contracts"]);
    }
    gate.repo.write(&bad, "[]");
    // An example only in a nested directory is not one of the contract's examples.
    gate.repo
        .write(&format!("{id}.examples/ok/more/two.json"), "{}");
    fs::remove_file(gate.root.join(format!("{id}.examples/ok/one.json"))).unwrap();
    assert_output(gate.run(&["contracts"]), 1, &["no ok example"]);
    gate.repo.write(&format!("{id}.examples/ok/one.json"), "{}");
    // Once the kit has its contract test, the gate runs that instead.
    gate.repo.write("kit/tests/contracts.rs", "");
    assert_output(gate.run(&["contracts"]), 0, &["v3-gate: pass"]);
    assert_eq!(gate.log(), "kit: cargo test --locked --test contracts\n");
}

/// The kit's own tests read the contracts too: a contracts change that breaks one fails
/// the change's own gate (hgl-ai#2969).
#[test]
fn a_contracts_change_that_breaks_a_kit_test_fails() {
    let contract = "contracts/common/hub.toml";
    let gate = Gate::new();
    gate.repo.write("kit/tests/contracts.rs", "");
    gate.repo.write(contract, "good\n");
    gate.repo.commit();
    gate.set_origin_main();
    gate.stub(
        "cargo",
        &format!(
            "case \"${{PWD##*/}}: $*\" in\n'kit: test --locked') grep -q good \"$ROOT/{contract}\" || exit 1;;\nesac"
        ),
    );
    gate.change(&[(contract, "good, grown\n")]);
    assert_output(gate.run(&[]), 0, &["gates: contracts kit units/cap"]);
    assert_eq!(
        gate.log(),
        [gated("kit"), gated("units/cap"), gated("units/tree")].concat()
    );
    gate.change(&[(contract, "bad\n")]);
    assert_output(gate.run(&[]), 1, &["FAIL kit: cargo test --locked"]);
    // The hub step leaves the kit to the v3 step, and a removal is a change too.
    assert_output(gate.run(&["--hub"]), 0, &["kit: gated by the v3 step"]);
    gate.repo.git(&["rm", "-rq", "contracts"]);
    gate.repo.commit();
    assert_output(gate.run(&[]), 1, &["FAIL kit: cargo test --locked"]);
}

#[test]
fn a_named_target_runs_alone_and_on_its_own_step() {
    let gate = Gate::new();
    assert_output(gate.run(&["tree"]), 0, &["target tree"]);
    assert_eq!(gate.log(), gated("units/tree"));
    assert_output(gate.run(&["--hub", "rules"]), 0, &[]);
    assert_eq!(gate.log(), gated("units/rules"));
    for (args, said) in [
        (&["rules"][..], "units/rules is gated by the v3-hub step"),
        (&["--hub", "tree"], "units/tree is gated by the v3 step"),
        (&["--hub", "kit"], "kit is gated by the v3 step"),
        (&["missing"], "no unit units/missing"),
        (&["../kit"], "no target ../kit"),
        (&["tree", "cap"], "name one target at most"),
    ] {
        assert_output(gate.run(args), 2, &[said]);
    }
}

fn integrated(dir: &str) -> String {
    format!("{dir}: cargo test --locked --no-fail-fast --features integration\n")
}

/// hgl-ai#3362: the integration tier of every target, with no base and no change to judge.
#[test]
fn the_integration_run_takes_every_target_and_needs_no_base() {
    let gate = Gate::new();
    gate.change(&[
        ("units/tree/src/lib.rs", "// change\n"),
        ("kit/src/lib.rs", "// change\n"),
    ]);
    gate.repo
        .git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    assert_output(
        gate.run(&["--integration"]),
        0,
        &[
            "units/rules: gated by the v3-hub-integration step",
            "v3-gate: pass: kit units/cap units/tree",
        ],
    );
    let all = ["kit", "units/cap", "units/tree"].map(integrated).concat();
    assert_eq!(gate.log(), all);
    assert_output(gate.run(&["--integration", "--hub"]), 0, &[]);
    assert_eq!(gate.log(), integrated("units/rules"));
    assert_output(gate.run(&["--integration", "tree"]), 0, &[]);
    assert_eq!(gate.log(), integrated("units/tree"));
    for (args, said) in [
        (
            &["--integration", "contracts"][..],
            "contracts has no integration tier",
        ),
        (
            &["--integration", "rules"],
            "units/rules is gated by the v3-hub-integration step",
        ),
    ] {
        assert_output(gate.run(args), 2, &[said]);
    }
}

/// Each failed test is named with its unit, and the other units still run.
#[test]
fn a_failed_integration_test_is_named_with_its_unit() {
    let gate = Gate::new();
    gate.stub(
        "cargo",
        "case $d in units/cap) printf 'test b::two ... FAILED\\ntest a::one ... FAILED\\ntest c ... ok\\n'; exit 101;; esac",
    );
    let (stdout, _) = assert_output(gate.run(&["--integration"]), 1, &["v3-gate: failed:"]);
    let failed: Vec<_> = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("v3-gate: FAIL "))
        .collect();
    assert_eq!(
        failed,
        [
            "units/cap: cargo test --locked --no-fail-fast --features integration",
            "units/cap: test a::one",
            "units/cap: test b::two",
        ]
    );
    assert!(gate.log().ends_with(&integrated("units/tree")));
}

/// One build may run both tiers of one tree: a pass of one is none of the other.
#[test]
fn a_pass_of_the_unit_tier_is_no_pass_of_the_integration_tier() {
    let gate = Gate::new();
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    let build = tempfile::tempdir().unwrap();
    let env = [
        ("HGL_AI_BUILD_ID", "b1"),
        ("HGL_AI_BUILD_DIR", build.path().to_str().unwrap()),
    ];
    assert_output(gate.run_env(&[], &env), 0, &[]);
    assert_eq!(gate.log(), gated("units/tree"));
    let again = "passed in an earlier attempt of build b1";
    for wanted in [&integrated("units/tree")[..], ""] {
        let (stdout, _) = assert_output(gate.run_env(&["--integration"], &env), 0, &[]);
        assert!(gate.log().ends_with(wanted));
        assert_eq!(stdout.contains(again), wanted.is_empty(), "{stdout}");
    }
    assert_eq!(gate.log(), "");
}

/// hgl-ai#3358: no unit holds the test of the lander with the receiver. The gate lints it with
/// what it builds against, and only its own integration step runs it.
#[test]
fn the_landing_test_is_linted_by_the_hub_run_and_has_its_own_integration_run() {
    let gate = Gate::new();
    let lint = "integration/landing: cargo fmt --check\n\
        integration/landing: cargo clippy --all-targets --features integration --locked -- -D warnings\n";
    assert_output(
        gate.run(&["--hub", "landing"]),
        2,
        &["no integration/landing"],
    );
    let run = "printf 'failures:\\n\\n    lands_a_change\\n\\ntest result: FAILED.\\n'; exit 1\n";
    gate.change(&[
        ("integration/landing/Cargo.toml", "[package]\n[workspace]\n"),
        ("integration/landing/run.sh", run),
    ]);
    assert_output(gate.run(&["--hub"]), 0, &["v3-gate: pass: landing"]);
    assert_eq!(gate.log(), lint);
    assert_output(gate.run(&[]), 0, &["landing: gated by the v3-hub step"]);
    assert_eq!(gate.log(), "");
    assert_output(gate.run(&["landing"]), 2, &["landing needs --hub"]);
    // The units' integration run leaves it to its own step.
    assert_output(gate.run(&["--integration", "--hub"]), 0, &[]);
    assert_eq!(gate.log(), integrated("units/rules"));
    let own = ["--integration", "--hub", "landing"];
    assert_output(gate.run(&own), 1, &["FAIL missing tool sqlite3"]);
    gate.stub("sqlite3", "");
    let (stdout, _) = assert_output(gate.run(&own), 1, &[]);
    assert!(
        stdout.contains("v3-gate: FAIL integration/landing: test lands_a_change\n"),
        "{stdout}"
    );
    assert_eq!(gate.log(), "");
    // A kit change can break it.
    gate.set_origin_main();
    gate.change(&[("kit/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&["--hub"]), 0, &[]);
    assert_eq!(gate.log(), [&gated("units/rules"), lint].concat());
}

#[test]
fn landing_requires_the_recipe_runner_before_it_can_run_the_launcher() {
    let gate = Gate::new();
    gate.stub("sqlite3", "");
    gate.change(&[
        ("Cargo.toml", "[workspace]\n"),
        ("integration.toml", "invalid recipe\n"),
        ("integration/landing/Cargo.toml", "[package]\n[workspace]\n"),
        ("integration/landing/run.sh", "echo launched >>\"$LOG\"\n"),
    ]);
    let args = ["--integration", "--hub", "landing"];
    // Even a caller with HGL_AI_CI set must use the root recipe.
    for env in [&[("HGL_AI_CI", "")][..], &[]] {
        assert_output(
            gate.run_env(&args, env),
            1,
            &["FAIL missing integration recipe runner"],
        );
        assert_eq!(gate.log(), "");
    }
}

#[test]
fn a_missing_tool_fails_by_name() {
    let gate = Gate::new();
    gate.change(&[("units/rules/src/lib.rs", "// change\n")]);
    gate.unstub("forgejo");
    assert_output(gate.run(&["--hub"]), 1, &["FAIL missing tool forgejo"]);
    assert_eq!(gate.log(), "");
    // The run without --hub gates no hub unit and needs no hub tool.
    gate.unstub("nats-server");
    assert_output(gate.run(&[]), 0, &["gates: nothing"]);
    assert_output(gate.run(&["cap"]), 1, &["FAIL missing tool nats-server"]);
}

#[test]
fn the_change_that_adds_the_gate_gates_everything() {
    let gate = Gate::with_base(false);
    gate.change(&[
        ("ci/v3-gate.sh", &repo_file("ci/v3-gate.sh")),
        ("units/tree/src/lib.rs", "// change\n"),
        ("contracts/README.md", "contracts\n"),
    ]);
    assert_output(
        gate.run(&[]),
        0,
        &[
            "the change adds the gate script",
            "gates: contracts kit units/cap units/tree",
        ],
    );
    // An edit of the gate's list gates every target, and only with no other area.
    let gate = Gate::new();
    gate.change(&[("ci/v3-hub-units.txt", "tree\n")]);
    assert_output(gate.run(&["--hub"]), 0, &["gates: units/tree"]);
}

#[test]
fn the_checks_unit_takes_over_the_change_and_lock_rules() {
    let gate = Gate::new();
    gate.change(&[
        ("units/checks/Cargo.toml", "[package]\n[workspace]\n"),
        ("units/checks/Cargo.lock", &lock(&[("anyhow", "9.0.0")])),
    ]);
    gate.change(&[
        ("units/tree/src/lib.rs", "// change\n"),
        ("units/cap/src/lib.rs", "// change\n"),
    ]);
    let base = String::from_utf8(
        Command::new("git")
            .args(["merge-base", "HEAD", "main"])
            .current_dir(&gate.root)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_output(
        gate.run(&[]),
        0,
        &["units/checks: change", "units/checks: units"],
    );
    let checks = "cargo run --quiet --locked --manifest-path units/checks/Cargo.toml --";
    let change = format!(".: {checks} change --base {}\n", base.trim());
    let units = format!(".: {checks} units\n");
    // hgl-ai#2389, #2438: the unit's other rules run beside the change and lock rules.
    let contracts_against_base = format!(".: {checks} contracts --base {}\n", base.trim());
    let contracts = format!(".: {checks} contracts\n");
    let literals = format!(".: {checks} literals\n");
    assert_eq!(
        gate.log(),
        [
            change.clone(),
            contracts_against_base,
            units.clone(),
            literals.clone(),
            gated("units/cap"),
            gated("units/checks"),
            gated("units/tree"),
        ]
        .concat()
    );
    // A named target has no change to judge, and units/checks still holds the lock
    // rule: v2's `hgl-ai-ci v3-locks` never runs once the unit exists.
    for (args, gates) in [
        (&["tree"][..], gated("units/tree")),
        (&["checks"], gated("units/checks")),
        (&["--hub", "rules"], gated("units/rules")),
        (&["kit"], [gated("kit")].concat()),
    ] {
        let (stdout, _) = assert_output(gate.run(args), 0, &["units/checks: units"]);
        assert!(!stdout.contains("lock files"), "{args:?}: {stdout}");
        assert_eq!(
            gate.log(),
            [contracts.clone(), units.clone(), literals.clone(), gates].concat(),
            "{args:?}"
        );
    }
    // A refused change builds nothing, as with the script's own change rule.
    gate.stub("cargo", "case \"$*\" in *' change '*) exit 1;; esac");
    let (_, stderr) = assert_output(gate.run(&[]), 1, &["FAIL units/checks: change"]);
    assert!(!stderr.contains("FAIL units/checks: units"), "{stderr}");
    assert_eq!(gate.log(), change);
}

/// Commits that cancel out are still judged: they may be the members of a batch, and each
/// must keep the change rule (hgl-ai#3075).
#[test]
fn a_change_with_no_net_diff_is_still_judged_by_the_checks_unit() {
    let gate = Gate::new();
    gate.change(&[("units/checks/Cargo.toml", "[package]\n[workspace]\n")]);
    gate.set_origin_main();
    let base = gate.rev("HEAD");
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    gate.change(&[("units/tree/src/lib.rs", "")]);
    let checks = "cargo run --quiet --locked --manifest-path units/checks/Cargo.toml --";
    let change = format!(".: {checks} change --base {base}\n");
    for args in [&[][..], &["--hub"]] {
        gate.stub("cargo", "");
        assert_output(gate.run(args), 0, &["nothing changed against"]);
        assert_eq!(gate.log(), change, "{args:?}");
        gate.stub("cargo", "case \"$*\" in *' change '*) exit 1;; esac");
        assert_output(gate.run(args), 1, &["FAIL units/checks: change"]);
    }
}

/// A batch gates what each member touches, also where a later member restores it
/// (hgl-ai#3210), and under a gate build's own merge too.
#[test]
fn a_batch_gates_what_its_members_touch_and_restore() {
    let gate = Gate::new();
    gate.change(&[("units/checks/Cargo.toml", "[package]\n[workspace]\n")]);
    gate.set_origin_main();
    let base = gate.rev("HEAD");
    let git = |args: &[&str]| gate.repo.git(args);
    git(&["checkout", "-q", "-b", "edits", &base]);
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    git(&["checkout", "-q", "-b", "restores"]);
    gate.change(&[("units/tree/src/lib.rs", "")]);
    git(&["checkout", "-q", "-b", "cap", &base]);
    gate.change(&[("units/cap/src/lib.rs", "// change\n")]);
    // A number with a plus is a claim to units/checks too.
    for (claim, members, gates) in [
        ("#+", &["edits", "restores"][..], "gates: units/tree\n"),
        (
            "#",
            &["edits", "cap", "restores"],
            "gates: units/cap units/tree\n",
        ),
    ] {
        git(&["checkout", "-q", "--detach", &base]);
        for (i, member) in members.iter().enumerate() {
            gate.merge(&format!("Batch 7: merge {claim}{}", i + 1), member);
        }
        let batch = gate.rev("HEAD");
        assert_output(gate.run(&[]), 0, &[gates]);
        git(&["checkout", "-q", "--detach", &base]);
        gate.merge("Build merge of the batch onto main", &batch);
        assert_output(gate.run(&[]), 0, &[gates]);
        // The proof of the batch is the checks unit's: refused, it builds nothing.
        gate.stub("cargo", "case \"$*\" in *' change '*) exit 1;; esac");
        assert_output(gate.run(&[]), 1, &["FAIL units/checks: change"]);
        assert!(!gate.log().contains("cargo test"));
        gate.stub("cargo", "");
    }
    gate.wrap("git", "rev-list*) exit 128 ;;");
    assert_output(gate.run(&[]), 1, &["FAIL cannot read the commits of HEAD"]);
    assert_eq!(gate.log(), "");
}

/// A submodule that .gitmodules has git ignore still counts, alone and in a batch that
/// restores it, as units/checks counts it.
#[test]
fn an_ignored_submodule_is_a_change_of_its_unit() {
    let gate = Gate::new();
    let git = |args: &[&str]| gate.repo.git(args);
    // An index entry alone: git keeps it while the directory is there and empty.
    let pin = |commit: &str| {
        fs::create_dir_all(gate.root.join("units/tree/vendor")).unwrap();
        let entry = format!("160000,{commit},units/tree/vendor");
        git(&["update-index", "--add", "--cacheinfo", &entry]);
        git(&["commit", "-qm", "pin"]);
    };
    let old = gate.rev("HEAD");
    gate.change(&[
        ("units/checks/Cargo.toml", "[package]\n[workspace]\n"),
        (
            ".gitmodules",
            "[submodule \"vendor\"]\n\tpath = units/tree/vendor\n\turl = ./vendor\n\tignore = all\n",
        ),
    ]);
    let new = gate.rev("HEAD");
    pin(&old);
    gate.set_origin_main();
    let base = gate.rev("HEAD");
    git(&["checkout", "-q", "-b", "edits"]);
    pin(&new);
    assert_output(gate.run(&[]), 0, &["gates: units/tree\n"]);
    git(&["checkout", "-q", "-b", "restores"]);
    pin(&old);
    git(&["checkout", "-q", "--detach", &base]);
    gate.merge("Batch: merge #1", "edits");
    gate.merge("Batch: merge #2", "restores");
    assert_output(gate.run(&[]), 0, &["gates: units/tree\n"]);
}

/// With no commit there is no change, whatever the working copy holds (hgl-ai#3210).
#[test]
fn uncommitted_edits_are_no_change() {
    let gate = Gate::new();
    gate.change(&[("units/checks/Cargo.toml", "[package]\n[workspace]\n")]);
    gate.set_origin_main();
    gate.repo.write("kit/src/lib.rs", "// local\n");
    gate.repo.write("units/tree/src/lib.rs", "// local\n");
    let unchanged = || {
        for args in [&[][..], &["--hub"]] {
            assert_output(gate.run(args), 0, &["nothing changed against"]);
            assert_eq!(gate.log(), "", "{args:?}");
        }
    };
    unchanged();
    // Staged, also under a name that no unit may have.
    gate.repo.write("units/bad name/file", "local\n");
    gate.repo.stage();
    unchanged();
}

/// With units/checks, a run that gates no package still runs cargo for the unit's
/// checks, so a missing cargo fails by name before anything runs.
#[test]
fn the_checks_unit_needs_cargo_when_nothing_else_is_gated() {
    let gate = Gate::new();
    gate.change(&[("units/checks/Cargo.toml", "[package]\n[workspace]\n")]);
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    gate.unstub("cargo");
    // The hub run of a change to units that are not on the hub gates no package.
    let (stdout, _) = assert_output(
        gate.run(&["--hub"]),
        1,
        &["gates: nothing", "FAIL missing tool cargo"],
    );
    assert!(!stdout.contains("units/checks: change"), "{stdout}");
}

/// The two steps skip only a checkout that, with its own recipe and its merge base,
/// predates the gate script, as the `structure` step does (hgl-ai#2382): a change
/// that deletes the script fails them.
#[test]
fn the_v3_steps_skip_only_a_checkout_older_than_the_gate() {
    let recipe = repo_file("recipes/hgl-ai.toml");
    for step in ["v3", "v3-hub"] {
        // Older than the gate everywhere: skipped.
        let gate = Gate::with_base(false);
        gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
        let (stdout, _) = assert_output(gate.run_step(step), 0, &[SKIPPED]);
        assert!(!stdout.contains("v3-gate:"), "{step}: {stdout}");
        // No script here or at the merge base, but the checkout's own recipe names it:
        // the recipe alone decides, and the step fails.
        let gate = Gate::with_base(false);
        gate.change(&[("recipes/hgl-ai.toml", &recipe)]);
        let output = gate.run_step(step);
        assert_ne!(output.status.code(), Some(0), "{step}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SKIPPED));
        // The script deleted, the recipe still naming it: fails.
        let gate = Gate::new();
        gate.change(&[("recipes/hgl-ai.toml", &recipe)]);
        gate.repo.git(&["rm", "-q", "ci/v3-gate.sh"]);
        gate.repo.commit();
        let output = gate.run_step(step);
        assert_ne!(output.status.code(), Some(0), "{step}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SKIPPED));
        // The script and the steps deleted, the merge base still with them: fails.
        let gate = Gate::new();
        gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
        gate.repo.git(&["rm", "-q", "ci/v3-gate.sh"]);
        gate.repo.commit();
        let output = gate.run_step(step);
        assert_ne!(output.status.code(), Some(0), "{step}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SKIPPED));
        // A checkout with the script runs it.
        let gate = Gate::new();
        gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
        assert_output(gate.run_step(step), 0, &["v3-gate: pass"]);
    }
}

/// The script finds its base as the `structure` step does: the merge base with
/// HGL_AI_STRUCTURE_BASE if set, else with origin/main, else with main (hgl-ai#2382,
/// "Source in v2").
#[test]
fn the_gate_takes_its_base_as_the_structure_step_does() {
    let gate = Gate::new();
    gate.change(&[("units/cap/src/lib.rs", "// landed\n")]);
    let landed = gate.rev("HEAD");
    gate.set_origin_main();
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    assert_output(
        gate.run(&[]),
        0,
        &[&format!("base {landed}"), "gates: units/tree"],
    );
    assert_output(
        gate.run_env(&[], &[("HGL_AI_STRUCTURE_BASE", "main")]),
        1,
        &["FAIL refused", "units/cap units/tree"],
    );
    // Without origin/main the run stops: it never falls back to main.
    gate.repo
        .git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    assert_output(gate.run(&[]), 1, &["FAIL cannot read origin/main"]);
    assert_eq!(gate.log(), "");
    assert_output(
        gate.run_env(&[], &[("HGL_AI_STRUCTURE_BASE", &landed)]),
        0,
        &["gates: units/tree"],
    );
}

/// A builder job's prepared base, a projected train ahead of origin/main, reaches
/// the gate through HGL_AI_STRUCTURE_BASE alone (hgl-ai#2439). Without it the
/// change ahead is counted, and the change is refused, never passed (Astra r6, P2 1).
#[test]
fn a_projected_base_is_read_from_the_structure_base() {
    let gate = Gate::new();
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    gate.builder_merge(&[("units/cap/src/lib.rs", "// ahead\n")]);
    let projected = gate.rev("HEAD^1");
    let based = [("HGL_AI_STRUCTURE_BASE", projected.as_str())];
    assert_output(
        gate.run_env(&[], &based),
        0,
        &["gates: units/tree", "v3-gate: pass"],
    );
    assert_eq!(gate.log(), gated("units/tree"));
    assert_output(gate.run(&[]), 1, &["FAIL refused"]);
    assert_eq!(gate.log(), "");
}

/// A commit's subject and parents are the change's own, so they never name the base:
/// the builder's merge can fast-forward to the head (Astra r6, round 2, P2 1).
#[test]
fn a_commit_subject_never_names_the_base() {
    // A head that is a merge under the builder's subject, with matching parents.
    let gate = Gate::new();
    gate.change(&[("units/cap/src/lib.rs", "// change\n")]);
    let first = gate.rev("HEAD");
    gate.repo.git(&["checkout", "-q", "-b", "side", "main"]);
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    let second = gate.rev("HEAD");
    gate.repo.git(&["checkout", "-q", "change"]);
    let message = format!("Build merge of {} onto {}", &second[..12], &first[..12]);
    gate.repo
        .git(&["merge", "-q", "--no-edit", "-m", &message, "side"]);
    for args in [&[][..], &["--hub"]] {
        assert_output(gate.run(args), 1, &["FAIL refused", "units/cap units/tree"]);
        assert_eq!(gate.log(), "");
    }
    // A one-parent tip under that subject, after its parent deleted the script and
    // the recipe's steps: the merge base still has the script.
    let gate = Gate::new();
    gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
    gate.repo.git(&["rm", "-q", "ci/v3-gate.sh"]);
    gate.repo.commit();
    gate.repo.write("README.md", "tip\n");
    gate.commit_as("Build merge of feature onto main");
    for step in ["v3", "v3-hub"] {
        let (stdout, _) = assert_output(gate.run_step(step), 1, &["v3: FAIL"]);
        assert!(!stdout.contains(SKIPPED), "{step}: {stdout}");
    }
}

/// A read of the base that fails stops the run; it never falls back to an older
/// base, which could grant the bootstrap or the skip. origin/main gives way to main
/// only on proof that it does not exist: a malformed or unreadable ref is not absent,
/// though `rev-parse --verify` answers 1 for both (Astra r6, rounds 2 and 3, P2 2).
#[test]
fn a_failed_base_read_never_falls_back() {
    // origin/main holds the gate, added ahead of a local main that predates it.
    let ahead = |change: &[(&str, &str)]| {
        let gate = Gate::with_base(false);
        gate.change(&[("ci/v3-gate.sh", &repo_file("ci/v3-gate.sh"))]);
        gate.set_origin_main();
        gate.change(change);
        gate
    };
    let two = [
        ("units/tree/src/lib.rs", "// change\n"),
        ("units/cap/src/lib.rs", "// change\n"),
    ];
    assert_output(ahead(&two).run(&[]), 1, &["FAIL refused"]);
    // Each way that origin/main cannot be read: a failed listing, a failed merge base,
    // and a ref that holds garbage or the null id.
    type Spoil = fn(&Gate);
    let spoils: [(&str, Spoil, &str); 8] = [
        (
            "a failed read",
            |gate| {
                gate.wrap(
                    "git",
                    "'rev-parse --verify -q refs/remotes/origin/main^{commit}') exit 128 ;;",
                )
            },
            "FAIL cannot read origin/main",
        ),
        (
            "a dangling symref",
            |gate| {
                gate.repo.git(&[
                    "symbolic-ref",
                    "refs/remotes/origin/main",
                    "refs/remotes/origin/gone",
                ])
            },
            "FAIL cannot read origin/main",
        ),
        (
            "an absent ref",
            |gate| {
                gate.repo
                    .git(&["update-ref", "-d", "refs/remotes/origin/main"])
            },
            "FAIL cannot read origin/main",
        ),
        // A directory git can enter but not list: the ref is read, and it holds.
        (
            "a directory of mode 111",
            |gate| gate.origin_mode(0o111),
            "FAIL refused",
        ),
        // Unreadable, unless the tests run with the rights to read it anyway.
        (
            "a directory of mode 000",
            |gate| gate.origin_mode(0o000),
            "FAIL",
        ),
        (
            "a failed merge base",
            |gate| gate.wrap("git", "merge-base*) exit 128 ;;"),
            "FAIL cannot find the merge base",
        ),
        (
            "a garbage ref",
            |gate| gate.break_origin_main("garbage\n"),
            "FAIL cannot read origin/main",
        ),
        (
            "a null ref",
            |gate| gate.break_origin_main(&format!("{}\n", "0".repeat(40))),
            "FAIL cannot read origin/main",
        ),
    ];
    for (what, spoil, said) in spoils {
        let gate = ahead(&two);
        spoil(&gate);
        let output = gate.run(&[]);
        gate.heal();
        let (stdout, _) = assert_output(output, 1, &[said]);
        assert!(!stdout.contains("adds the gate script"), "{what}: {stdout}");
        assert_eq!(gate.log(), "", "{what}");
    }
    // The change deletes the gate and its steps: the base cannot be read, and the
    // step fails rather than skip against the older main.
    for step in ["v3", "v3-hub"] {
        for (what, spoil, _) in spoils {
            let gate = ahead(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
            gate.repo.git(&["rm", "-q", "ci/v3-gate.sh"]);
            gate.repo.commit();
            spoil(&gate);
            let output = gate.run_step(step);
            gate.heal();
            let (stdout, _) = assert_output(output, 1, &["v3: FAIL"]);
            assert!(!stdout.contains(SKIPPED), "{step}, {what}: {stdout}");
        }
    }
    // Without origin/main, a tree older than the gate everywhere is skipped only
    // against a base that is named.
    let gate = Gate::with_base(false);
    gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
    gate.repo
        .git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    for step in ["v3", "v3-hub"] {
        assert_output(gate.run_step(step), 1, &["v3: FAIL"]);
        let named = [("HGL_AI_STRUCTURE_BASE", "main")];
        assert_output(gate.run_step_env(step, &named), 0, &[SKIPPED]);
    }
}

/// Git quotes a path with a quote, a backslash or a tab even with core.quotepath
/// off; the script reads paths with -z, and refuses a path with a newline
/// (Astra r6, P2 2).
#[test]
fn a_path_that_git_would_quote_is_read_as_it_is() {
    let gate = Gate::new();
    gate.change(&[
        ("units/tree/src/a\"b.rs", "// change\n"),
        ("units/cap/src/b\\c\td.rs", "// change\n"),
    ]);
    assert_output(gate.run(&[]), 1, &["FAIL refused", "units/cap units/tree"]);
    assert_eq!(gate.log(), "");
    let gate = Gate::new();
    gate.change(&[("units/tree/src/a\"b.rs", "// change\n")]);
    assert_output(gate.run(&[]), 0, &["gates: units/tree"]);
    assert_eq!(gate.log(), gated("units/tree"));
    let gate = Gate::new();
    gate.change(&[("contracts/common/x\"y.schema.json", "{")]);
    assert_output(gate.run(&[]), 1, &["gates: contracts", "does not parse"]);
    let gate = Gate::new();
    gate.change(&[("units/tree/src/a\nb.rs", "// change\n")]);
    assert_output(gate.run(&[]), 1, &["FAIL a path holds a newline"]);
    assert_eq!(gate.log(), "");
    // A unit's directory is a unit name, so no list of units splits or globs.
    let gate = Gate::new();
    gate.change(&[("units/a b/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&[]), 1, &["units/a b: not a unit name"]);
    assert_eq!(gate.log(), "");
}

/// A read that fails stops the run; it is never an empty list (Astra r6, P2 3).
#[test]
fn a_failed_inventory_fails_the_run() {
    for (tool, arms, said) in [
        (
            "git",
            "ls-files*) exit 128 ;;",
            "cannot list the tracked files of units/",
        ),
        ("git", "diff*) exit 128 ;;", "cannot compare HEAD with"),
        ("grep", "*hub-units*) exit 2 ;;", "failed (2)"),
    ] {
        let gate = Gate::new();
        gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
        gate.wrap(tool, arms);
        let output = gate.run(&[]);
        assert_ne!(output.status.code(), Some(0), "{tool} {arms}");
        assert_output(output, 1, &[said]);
        assert_eq!(gate.log(), "", "{tool} {arms}");
    }
    for tool in ["sort", "tr", "sed"] {
        let gate = Gate::new();
        gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
        gate.drop_tool(tool);
        assert_output(gate.run(&[]), 1, &["FAIL cannot"]);
        assert_eq!(gate.log(), "", "{tool}");
    }
    // Only the newline filter fails, on a path with a newline: the run still stops
    // (Astra r6, round 2, P3 3).
    let gate = Gate::new();
    gate.change(&[("units/tree\nalias/src/lib.rs", "// change\n")]);
    gate.wrap("tr", "-cd*) exit 1 ;;");
    assert_output(gate.run(&[]), 1, &["FAIL cannot read"]);
    assert_eq!(gate.log(), "");
}

/// The script's absence at the base is read; a failed read grants no bootstrap, in
/// the script or in either step's skip guard (Astra r6, P2 4).
#[test]
fn a_failed_read_grants_no_bootstrap_and_no_skip() {
    let gate = Gate::new();
    gate.change(&[
        ("units/tree/src/lib.rs", "// change\n"),
        ("units/cap/src/lib.rs", "// change\n"),
    ]);
    gate.wrap("git", "ls-tree*) exit 128 ;; cat-file*) exit 128 ;;");
    let (stdout, _) = assert_output(gate.run(&[]), 1, &["FAIL cannot read the tree of"]);
    assert!(!stdout.contains("adds the gate script"), "{stdout}");
    assert_eq!(gate.log(), "");
    for step in ["v3", "v3-hub"] {
        // Older than the gate, but the tree of the base cannot be read.
        let gate = Gate::with_base(false);
        gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
        gate.wrap("git", "ls-tree*) exit 128 ;;");
        let (stdout, _) = assert_output(gate.run_step(step), 1, &["v3: FAIL"]);
        assert!(!stdout.contains(SKIPPED), "{step}: {stdout}");
        // Older than the gate, but the recipe cannot be read.
        let gate = Gate::with_base(false);
        gate.change(&[("recipes/hgl-ai.toml", "[[step]]\nname = \"structure\"\n")]);
        gate.wrap("grep", "*recipes/hgl-ai.toml*) exit 2 ;;");
        let (stdout, _) = assert_output(gate.run_step(step), 1, &["v3: FAIL"]);
        assert!(!stdout.contains(SKIPPED), "{step}: {stdout}");
    }
}

/// The dependency exception is the kit's two dependency files with the units' lock
/// files, and nothing else of the kit (Astra r6, P2 5).
#[test]
fn the_dependency_exception_takes_no_kit_source() {
    let gate = Gate::new();
    gate.change(&[
        ("kit/Cargo.toml", "[package]\n[workspace]\n# a comment\n"),
        ("kit/src/lib.rs", "// change\n"),
        (
            "units/tree/Cargo.lock",
            &(lock(&[("serde", "1.0.0")]) + "\n"),
        ),
    ]);
    for args in [&[][..], &["--hub"]] {
        assert_output(gate.run(args), 1, &["FAIL refused"]);
        assert_eq!(gate.log(), "");
    }
}

/// A unit's directory without its own manifest is not built: cargo would find the
/// root workspace and run v2's suite (Astra r6, P2 6).
#[test]
fn a_unit_without_its_manifest_fails_unbuilt() {
    let gate = Gate::new();
    gate.repo.git(&["rm", "-q", "units/tree/Cargo.toml"]);
    gate.change(&[("units/tree/src/lib.rs", "// change\n")]);
    assert_output(gate.run(&[]), 1, &["FAIL units/tree: no Cargo.toml"]);
    assert_eq!(gate.log(), "");
}

/// A named target that the tree lacks is refused; a tree found without one is not
/// (Astra r6, P3 7).
#[test]
fn an_absent_named_target_is_refused() {
    let gate = Gate::new();
    gate.repo.git(&["rm", "-rq", "kit"]);
    gate.repo.commit();
    assert_output(gate.run(&["kit"]), 2, &["no kit (no kit/Cargo.toml)"]);
    assert_output(gate.run(&["contracts"]), 2, &["no contracts/ in this tree"]);
    assert_eq!(gate.log(), "");
    // The change that adds the gate to a tree with neither gates what there is.
    let gate = Gate::with_base(false);
    gate.repo.git(&["rm", "-rq", "kit"]);
    gate.change(&[("ci/v3-gate.sh", &repo_file("ci/v3-gate.sh"))]);
    assert_output(
        gate.run(&[]),
        0,
        &[
            "kit: none in this tree",
            "contracts: none in this tree",
            "gates: units/cap units/tree",
        ],
    );
}

//! `ci/v3-gate.sh` (hgl-ai#2382) in fixture repositories. A stub `cargo` records
//! where and what the script runs, so no fixture unit is compiled. The script's
//! own checks need only the tools linked here. They run with `structure`: the gate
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

struct Gate {
    repo: Fixture,
    root: PathBuf,
    bin: tempfile::TempDir,
}

fn repo_file(path: &str) -> String {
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
        repo.git(&["checkout", "-q", "-b", "change"]);
        let bin = tempfile::tempdir().unwrap();
        let gate = Self { repo, root, bin };
        // Only what the script and git need, so a missing stub is a missing tool.
        let tools = gate.bin.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        for tool in ["sh", "git", "grep", "sed", "sort", "awk", "find"] {
            let found = Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .unwrap();
            let path = String::from_utf8(found.stdout).unwrap();
            symlink(path.trim(), tools.join(tool)).unwrap();
        }
        let stubs = gate.bin.path().join("stubs");
        fs::create_dir_all(&stubs).unwrap();
        for stub in STUBS {
            gate.stub(stub, "");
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

    fn unstub(&self, name: &str) {
        fs::remove_file(self.bin.path().join("stubs").join(name)).unwrap();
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
            .env("ROOT", &self.root)
            .env("LOG", self.bin.path().join("log"))
            .output()
            .unwrap()
    }
}

fn gated(dir: &str) -> String {
    [
        "cargo fmt --check",
        "cargo clippy --all-targets --locked -- -D warnings",
        "cargo test --locked",
        "cargo test --locked --features integration",
    ]
    .map(|command| format!("{dir}: {command}\n"))
    .concat()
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
    assert_eq!(gate.log(), "");
    // Each file is JSON; a fault names the file and where it is.
    let bad = format!("{id}.examples/bad/one.json");
    for (text, said) in [
        ("{\"a\": 1,}", "a key that is not a string at byte 9"),
        ("{\"a\": tru}", "an unexpected character at byte 7"),
        ("[1 2]", "no comma or ] at byte 4"),
        ("{} x", "text after the value"),
        ("", "no value"),
    ] {
        gate.repo.write(&bad, text);
        let said = format!("{bad}: not JSON: {said}");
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
    assert_output(gate.run(&[]), 0, &["units/checks: change, units"]);
    let checks = "cargo run --quiet --locked --manifest-path units/checks/Cargo.toml --";
    assert_eq!(
        gate.log(),
        [
            format!(".: {checks} change --base {}\n", base.trim()),
            format!(".: {checks} units\n"),
            gated("units/cap"),
            gated("units/checks"),
            gated("units/tree"),
        ]
        .concat()
    );
    gate.stub("cargo", "case \"$*\" in *' change '*) exit 1;; esac");
    assert_output(gate.run(&[]), 1, &["FAIL units/checks: change"]);
}

/// The script finds its base as the `structure` step does: its merge-base lines are
/// that step's, word for word (hgl-ai#2382, "Source in v2").
#[test]
fn the_gate_takes_its_base_as_the_structure_step_does() {
    let recipe = repo_file("recipes/hgl-ai.toml");
    let step = recipe.split("name = \"structure\"").nth(1).unwrap();
    let script = repo_file("ci/v3-gate.sh");
    let lines: Vec<_> = script.lines().map(str::trim).collect();
    let base: Vec<_> = step
        .lines()
        .map(str::trim)
        .skip_while(|l| !l.starts_with("if [ -n \"${HGL_AI_STRUCTURE_BASE:-}\" ]"))
        .take(5)
        .collect();
    assert_eq!(base.last(), Some(&"fi"), "{base:?}");
    assert!(
        lines.windows(base.len()).any(|w| w == base.as_slice()),
        "ci/v3-gate.sh lacks the structure step's base lines: {base:?}"
    );
}

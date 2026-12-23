#![cfg(all(unix, feature = "integration-tests"))]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
};

#[path = "support/git.rs"]
mod git;
mod support;
#[path = "structure/v3_gate.rs"]
mod v3_gate;

use support::{Fixture, assert_output};

const BASE: &str = "ci/structure-baseline.tsv";
const HEADER: &str = "# Bridge, roles and seats ratchet (hgl-ai#1022).\n";
const TIER3: &str = "crates/config/src/tier3-baseline.txt";
const COMMAND: &str = "structure";
const PARSER: &str =
    r#"pub fn next_links(h: &str) -> Vec<&str> { h.split("rel=\"next\"").collect() }"#;

fn branch(repo: &Fixture) {
    repo.commit();
    repo.git(&["checkout", "-qb", "change"]);
}

fn check(repo: &Fixture, status: i32, diagnostics: &[&str]) {
    repo.stage();
    assert_output(
        repo.check(COMMAND, &["--base", "main"]),
        status,
        diagnostics,
    );
}

#[test]
fn holds_file_counts_and_rejects_a_rise_even_with_a_baseline() {
    let repo = Fixture::new();
    repo.init();
    let a = "crates/demo/src/a.rs";
    let b = "crates/demo/src/b.rs";
    repo.write("crates/demo/src/lib.rs", "mod a;\nmod b;\n");
    repo.write(a, PARSER);
    repo.write(b, "");
    let baseline = format!("{HEADER}link-header\t{a}\t1\toriginal parser\n");
    repo.write(BASE, &baseline);
    branch(&repo);
    check(&repo, 0, &["link-header 1", "structure: pass"]);
    repo.write(b, PARSER);
    check(
        &repo,
        1,
        &[
            "b.rs:1: link-header counted 1 with no baseline entry",
            "link-header: total 2 rises above 1",
        ],
    );
    repo.write(
        BASE,
        &format!("{baseline}link-header\t{b}\t1\tnew parser\n"),
    );
    check(
        &repo,
        1,
        &[
            "new link-header entry",
            "names none of the entries it replaces",
            "total 2 rises above 1",
        ],
    );
    repo.write(a, "");
    check(
        &repo,
        1,
        &[
            "baseline link-header entry is stale",
            "names none of the entries it replaces",
        ],
    );
    repo.write(
        BASE,
        &format!("{HEADER}link-header\t{b}\t1\treplaces {a}\n"),
    );
    check(&repo, 0, &["added: link-header", "removed: link-header"]);
    repo.write(BASE, &format!("{HEADER}link-header\t{b}\t2\tbroken\n"));
    check(&repo, 2, &["link-header counts files; its count is 1"]);
}

#[test]
fn resolves_grouped_paths_and_counts_edges_by_module_pair() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "crates/demo/src/lib.rs",
        "mod forge;\nmod gate;\nmod release;\n",
    );
    repo.write("crates/demo/src/forge.rs", "mod same;\n");
    repo.write(
        "crates/demo/src/forge/same.rs",
        "use crate::{gate::*, release::{self as other, job}};\nuse super::super::gate;\n",
    );
    repo.write("crates/demo/src/gate.rs", "");
    repo.write("crates/demo/src/release.rs", "");
    let groups = concat!(
        "group\tcrates/demo/src/forge\tforge\tfixture\n",
        "group\tcrates/demo/src/gate\tgate\tfixture\n",
        "group\tcrates/demo/src/release\trelease\tfixture\n",
    );
    repo.write(
        BASE,
        &format!("{HEADER}{groups}edge\tforge>gate\t2\tfixture\nedge\tforge>release\t1\tfixture\n"),
    );
    branch(&repo);
    check(
        &repo,
        1,
        &["forge>gate: baseline edge 2, counted 1; lower the entry"],
    );
    repo.write(
        BASE,
        &format!("{HEADER}{groups}edge\tforge>gate\t1\tfixture\nedge\tforge>release\t1\tfixture\n"),
    );
    check(&repo, 0, &["edge 2"]);
    repo.write(
        "crates/demo/src/lib.rs",
        "mod forge;\nmod gate;\nmod release;\nmod stray;\n",
    );
    repo.write("crates/demo/src/stray.rs", "");
    check(&repo, 1, &["stray.rs: module has no group"]);
}

#[test]
fn checks_ownership_and_ignores_inline_tests_comments_and_strings() {
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    branch(&repo);
    let source = r#"
fn run<G: crate::exec::Gh>() {
    let _ = (Runtime::Kimi, "CLAUDE_CONFIG_DIR");
    let _ = Role::Reviewer;
    Command::new("git");
    Command::new("forge");
    ForgeProvider::from_profile();
    // Role::Implementor
    let _ = "ForgeProvider::from_profile()";
}
#[cfg(test)]
fn ignored() { Command::new("git"); }
"#;
    repo.write("crates/bridge/src/lib.rs", &format!("mod seats;\n{source}"));
    repo.write("crates/bridge/src/seats.rs", source);
    repo.write("crates/forge/src/lib.rs", "mod forge;\n");
    repo.write("crates/forge/src/forge.rs", "mod github;\n");
    repo.write("crates/forge/src/forge/github.rs", source);
    repo.stage();
    let (stdout, _) = assert_output(repo.check(COMMAND, &["--print"]), 0, &[]);
    for row in [
        "seat-vendor\tcrates/bridge/src/lib.rs\t2",
        "role-name\tcrates/bridge/src/seats.rs\t1",
        "role-git\tcrates/bridge/src/lib.rs\t1",
        "role-forge\tcrates/bridge/src/lib.rs\t1",
        "provider-branch\tcrates/bridge/src/lib.rs\t1",
        "gh-bound\tcrates/bridge/src/lib.rs\t1",
    ] {
        assert!(stdout.contains(row), "{stdout}");
    }
    for row in [
        "seat-vendor\tcrates/bridge/src/seats.rs",
        "provider-branch\tcrates/forge",
        "gh-bound\tcrates/forge",
    ] {
        assert!(!stdout.contains(row), "{stdout}");
    }
}

#[test]
fn validates_move_and_split_origins_for_tier_three() {
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    let old = "crates/demo/src/lib.rs";
    let split = "crates/demo/src/lib/part.rs";
    repo.write(old, "fn main() {}\n");
    repo.write(TIER3, old);
    branch(&repo);
    repo.write(split, "fn part() {}\n");
    repo.write(TIER3, &format!("{old}\n{split}\n"));
    check(&repo, 1, &["has no moved or split origin"]);
    repo.write(old, "fn changed() {}\n");
    check(&repo, 0, &["structure: pass"]);
    repo.git(&["checkout", "main", "--", old]);
    repo.git(&["mv", old, "crates/demo/src/main.rs"]);
    repo.write(TIER3, old);
    check(
        &repo,
        1,
        &["entry crates/demo/src/lib.rs is left for a path this change removed"],
    );
    repo.write(TIER3, "crates/demo/src/main.rs");
    check(&repo, 0, &["structure: pass"]);
}

#[test]
fn handles_bootstrap_and_stale_merge_bases() {
    let repo = Fixture::new();
    repo.init();
    branch(&repo);
    repo.write(BASE, HEADER);
    check(
        &repo,
        0,
        &["no ci/structure-baseline.tsv at the merge base"],
    );
    assert_output(
        repo.check(COMMAND, &["--base", "missing"]),
        2,
        &["no merge base with missing"],
    );
    repo.git(&["checkout", "main"]);
    repo.commit();
    repo.git(&["checkout", "change"]);
    repo.write(BASE, HEADER);
    check(&repo, 1, &["predates the ratchet but main has it"]);
}

#[test]
fn measures_references_at_a_pre_bridge_ratchet_merge_base() {
    let repo = Fixture::new();
    repo.init();
    let path = "crates/bridge/src/lib.rs";
    repo.write(path, "const AGENT: &str = \"codex\";\n");
    repo.write(BASE, "");
    branch(&repo);
    repo.write(BASE, &format!("{HEADER}seat-vendor\t{path}\t1\t{path}\n"));
    check(&repo, 0, &["seat-vendor 1"]);
    repo.write(path, "const AGENTS: [&str; 2] = [\"codex\", \"kimi\"];\n");
    check(&repo, 1, &["seat-vendor: total 2 rises above 1"]);
}

const RECIPE: &str = include_str!("../../../recipes/hgl-ai.toml");
const MIGRATED: &[&str] = &[
    "deployment-literals",
    "structure",
    "test-sleeps",
    "test-time",
    "timer-loops",
    "test-workspace",
    "test",
];

fn recipe_step(repo: &Fixture, name: &str, reference: Option<&str>) -> std::process::Output {
    let base = reference.map(|reference| ("HGL_AI_STRUCTURE_BASE", reference));
    step_of(RECIPE, repo, name, base)
}

fn step_of(
    recipe: &str,
    repo: &Fixture,
    name: &str,
    base: Option<(&str, &str)>,
) -> std::process::Output {
    let recipe: toml::Value = toml::from_str(recipe).unwrap();
    let run = recipe["step"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"].as_str() == Some(name))
        .unwrap()["run"]
        .as_str()
        .unwrap();
    // Let the recipe run its normal checker command against this fixture.
    // The outer recipe already ran this integration test.
    let cargo = repo.write(
        "bin/cargo",
        r#"#!/bin/sh
if [ "$*" = 'test --workspace --locked --message-format=json' ]; then
  echo 'legacy workspace test'
  exit 0
fi
if [ ! -f crates/ci/Cargo.toml ]; then
  echo 'missing crates/ci/Cargo.toml' >&2
  exit 101
fi
case "$1" in
  test) exit 0 ;;
  run) while [ "$1" != -- ]; do shift; done; shift; exec "$CI_FIXTURE_BIN" "$@" --root "$PWD" ;;
  *) exit 2 ;;
esac
"#,
    );
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = vec![repo.root().join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut sh = Command::new("sh");
    sh.args(["-c", run])
        .current_dir(repo.root())
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("CI_FIXTURE_BIN", env!("CARGO_BIN_EXE_hgl-ai-ci"))
        .env_remove("HGL_AI_STRUCTURE_BASE")
        .env_remove("HGL_AI_BASE_SHA")
        .envs(base);
    sh.output().unwrap()
}

/// The gate of v3's unit `repository` (hgl-ai#3653).
#[test]
fn the_repository_recipe_refuses_a_script_and_compares_with_the_jobs_base() {
    let recipe = v3_gate::repo_file("recipe.toml");
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    repo.write("crates/ci/Cargo.toml", "");
    branch(&repo);
    repo.write("integration/landing/run.sh", "true\n");
    repo.stage();
    let run = |base| step_of(&recipe, &repo, COMMAND, Some(("HGL_AI_BASE_SHA", base)));
    // The builder says `none` for a job without a base.
    for base in ["none", "main"] {
        assert_output(run(base), 0, &["structure: pass"]);
    }
    assert_output(run("missing"), 2, &["no merge base with missing"]);
    repo.write("integration/landing/helper.py", "");
    repo.stage();
    assert_output(
        run("main"),
        1,
        &["integration/landing/helper.py: new Python, Ruby or Perl files belong in"],
    );
}

#[test]
fn imported_recipe_handles_python_era_worktrees_and_missing_rust_manifests() {
    let repo = Fixture::new();
    repo.init();
    let old_recipe = MIGRATED
        .iter()
        .map(|step| format!("[[step]]\nname = '{step}'\nrun = 'python3 legacy.py'\n"))
        .collect::<String>();
    repo.write("recipes/hgl-ai.toml", &old_recipe);
    repo.write(BASE, HEADER);
    repo.write("ci/check-structure.py", "# Legacy checker\n");
    branch(&repo);

    for &step in MIGRATED {
        let expected = if step == "test" {
            "legacy workspace test"
        } else {
            "skipped:"
        };
        assert_output(recipe_step(&repo, step, None), 0, &[expected]);
    }
    assert_output(
        recipe_step(&repo, COMMAND, Some("missing")),
        101,
        &["missing crates/ci/Cargo.toml"],
    );

    // A branch can adopt the Rust recipe before its base does. The recipe
    // marker must still make losing the manifest a failure in every step.
    repo.write("recipes/hgl-ai.toml", RECIPE);
    for &step in MIGRATED {
        assert_output(
            recipe_step(&repo, step, None),
            101,
            &["missing crates/ci/Cargo.toml"],
        );
    }
}

#[test]
fn imported_schedule_needs_a_verified_pre_adoption_base() {
    let repo = Fixture::new();
    repo.init();
    let recipe = "recipes/hgl-ai.toml";
    let old = "repo = 'demo'\n";
    let module = "crates/ci/src/workspace/inventory/schedule.rs";
    repo.write(recipe, old);
    branch(&repo);
    let run = |base| recipe_step(&repo, "test-schedule", base);
    assert_output(run(None), 0, &["skipped:"]);
    assert_output(run(Some("missing")), 1, &[]);
    repo.write(recipe, RECIPE);
    assert_output(run(None), 1, &["missing test-schedule"]);
    repo.write(module, "");
    repo.commit();
    fs::remove_file(repo.root().join(module)).unwrap();
    repo.write(recipe, old);
    repo.commit();
    assert_output(run(Some("HEAD~1")), 1, &["missing test-schedule"]);
}

#[test]
fn structure_refuses_loss_of_both_migration_markers_after_a_rust_base() {
    let repo = Fixture::new();
    repo.init();
    repo.write("recipes/hgl-ai.toml", RECIPE);
    repo.write("crates/ci/Cargo.toml", "");
    repo.write(BASE, HEADER);
    branch(&repo);
    fs::remove_file(repo.root().join("crates/ci/Cargo.toml")).unwrap();
    repo.write("recipes/hgl-ai.toml", "[[step]]\nname = 'structure'\n");
    repo.commit();
    assert_output(
        recipe_step(&repo, COMMAND, None),
        101,
        &["missing crates/ci/Cargo.toml"],
    );
}

#[test]
fn recipe_accepts_marked_prototypes_and_rejects_farm_references_and_other_scripts() {
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    repo.write("crates/ci/Cargo.toml", "");
    branch(&repo);
    repo.write("scratch-prototypes/README.md", "# Standalone prototypes\n");
    for ext in ["py", "rb", "pl"] {
        repo.write(
            &format!("scratch-prototypes/demo.{ext}"),
            "# standalone prototype\n",
        );
    }
    repo.stage();
    assert_output(recipe_step(&repo, COMMAND, None), 0, &["structure: pass"]);
    fs::remove_file(repo.root().join("scratch-prototypes/README.md")).unwrap();
    repo.stage();
    assert_output(
        recipe_step(&repo, COMMAND, None),
        1,
        &["document the standalone prototype directory"],
    );
    repo.write("scratch-prototypes/README.md", "# Standalone prototypes\n");
    for (file, source) in [
        (
            "recipes/extra.toml",
            "run = 'python3 scratch-prototypes/demo.py'\n",
        ),
        (
            "crates/hgl-ai/src/main.rs",
            "fn f() { Command::new(\"python3\").arg(\"scratch-prototypes/demo.py\"); }\n",
        ),
        (
            ".github/workflows/run.yml",
            "run: cd SCRATCH-PROTOTYPES && ruby demo.rb\n",
        ),
    ] {
        repo.write(file, source);
        repo.stage();
        assert_output(
            recipe_step(&repo, COMMAND, None),
            1,
            &[file, "farm inputs may not reference scratch-prototypes/"],
        );
        fs::remove_file(repo.root().join(file)).unwrap();
    }
    symlink(
        "scratch-prototypes/demo.py",
        repo.root().join("prototype-alias"),
    )
    .unwrap();
    for ext in ["py", "rb", "pl"] {
        repo.write(&format!("tools/demo.{ext}"), "# fixture\n");
    }
    // No list grants an exception (hgl-ai#1449).
    repo.write("ci/legacy-scripts.txt", "tools/demo.py\n");
    repo.stage();
    assert_output(
        recipe_step(&repo, COMMAND, None),
        1,
        &[
            "tools/demo.py: new Python",
            "tools/demo.rb: new Python",
            "tools/demo.pl: new Python",
            "prototype-alias: symlink to scratch-prototypes/ is forbidden",
        ],
    );
}

#[test]
fn recipe_checks_farm_symlink_contents_resolved_targets_and_directories() {
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    repo.write("crates/ci/Cargo.toml", "");
    branch(&repo);
    repo.write("scratch-prototypes/README.md", "# Standalone prototypes\n");
    repo.write("scratch-prototypes/demo.py", "# Standalone prototype\n");
    repo.write("docs/safe.txt", "run = 'cargo fmt'\n");
    fs::create_dir_all(repo.root().join("recipes")).unwrap();
    symlink("../docs/safe.txt", repo.root().join("recipes/safe.toml")).unwrap();
    symlink(
        "../docs/future.txt",
        repo.root().join("recipes/future.toml"),
    )
    .unwrap();
    repo.stage();
    assert_output(recipe_step(&repo, COMMAND, None), 0, &["structure: pass"]);

    repo.write(
        "docs/launcher.txt",
        "\nrun = 'python3 scratch-prototypes/demo.py'\n",
    );
    repo.write(
        "crates/hgl-ai/tests/launcher.txt",
        "\nfn f() { Command::new(\"python3\").arg(\"scratch-prototypes/demo.py\"); }\n",
    );
    fs::create_dir_all(repo.root().join("crates/hgl-ai/src")).unwrap();
    for (link, target) in [
        ("recipes/linked.toml", "../docs/launcher.txt"),
        ("ci/run.sh", "../docs/launcher.txt"),
        ("crates/hgl-ai/src/main.rs", "../tests/launcher.txt"),
        ("ci/sub", "../docs"),
        ("docs/prototypes", "../scratch-prototypes"),
        ("ci/chain", "../docs/prototypes/demo.py"),
        ("ci/broken", "../scratch-prototypes/absent.py"),
    ] {
        symlink(target, repo.root().join(link)).unwrap();
    }
    repo.stage();
    let (_, stderr) = assert_output(recipe_step(&repo, COMMAND, None), 1, &[]);
    for diagnostic in [
        "recipes/linked.toml:2: farm inputs may not reference scratch-prototypes/",
        "ci/run.sh:2: farm inputs may not reference scratch-prototypes/",
        "crates/hgl-ai/src/main.rs:2: farm inputs may not reference scratch-prototypes/",
        "ci/sub: directory symlink in farm inputs is forbidden",
        "ci/chain: symlink to scratch-prototypes/ is forbidden",
        "ci/broken: symlink to scratch-prototypes/ is forbidden",
    ] {
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}

#[test]
fn gh_fake_includes_test_code_and_rejects_listed_and_unlisted_growth() {
    let repo = Fixture::new();
    repo.init();
    let a = "crates/demo/src/lib.rs";
    let b = "crates/demo/tests/live.rs";
    let one = "#[cfg(test)] fn t() { FakeGh::default(); } // FakeGh\n";
    repo.write(a, one);
    repo.write(b, r#"const NAME: &str = "FakeGh";"#);
    for exempt in [
        "crates/release/tests/t.rs",
        "crates/forge/src/exec.rs",
        "crates/forge/src/exec/test_fake.rs",
        // v3's copies of v2's tests are counted by v3's `checks` (hgl-ai#2382).
        "units/forge/src/tests.rs",
        "kit/src/lib.rs",
        "contracts/demo/x.rs",
    ] {
        repo.write(exempt, one);
    }
    repo.write(BASE, HEADER);
    branch(&repo);
    let rows =
        format!("{HEADER}# GitHub test runner ratchet (hgl-ai#1773).\ngh-fake\t{a}\t1\tlegacy\n");
    repo.write(BASE, &rows);
    check(&repo, 0, &["gh-fake 1", "structure: pass"]);
    repo.write(a, &one.repeat(2));
    check(
        &repo,
        1,
        &[
            "baseline gh-fake 1, counted 2",
            "gh-fake: total 2 rises above 1",
        ],
    );
    repo.write(a, one);
    repo.write(b, one);
    check(
        &repo,
        1,
        &["live.rs:1: gh-fake counted 1 with no baseline entry"],
    );
    repo.write(BASE, &format!("{rows}gh-fake\t{b}\t1\tlegacy\n"));
    check(&repo, 1, &["gh-fake: total 2 rises above 1"]);
}

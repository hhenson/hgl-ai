#![cfg(all(unix, feature = "integration-tests"))]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[path = "support/git.rs"]
mod git;
mod support;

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

fn recipe_step(repo: &Fixture, reference: Option<&str>) -> std::process::Output {
    let source = include_str!("../../../recipes/hgl-ai.toml");
    let recipe: toml::Value = toml::from_str(source).unwrap();
    let run = recipe["step"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"].as_str() == Some(COMMAND))
        .unwrap()["run"]
        .as_str()
        .unwrap();
    // Let the recipe run its normal checker command against this fixture.
    // The outer recipe already ran this integration test.
    let cargo = repo.write("bin/cargo", "#!/bin/sh\ncase \"$1\" in\n  test) exit 0 ;;\n  run) while [ \"$1\" != -- ]; do shift; done; shift; exec \"$CI_FIXTURE_BIN\" \"$@\" --root \"$PWD\" ;;\n  *) exit 2 ;;\nesac\n");
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = vec![repo.root().join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut sh = Command::new("sh");
    sh.args(["-c", run])
        .current_dir(repo.root())
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("CI_FIXTURE_BIN", env!("CARGO_BIN_EXE_hgl-ai-ci"))
        .env_remove("HGL_AI_STRUCTURE_BASE");
    if let Some(reference) = reference {
        sh.env("HGL_AI_STRUCTURE_BASE", reference);
    }
    sh.output().unwrap()
}

#[test]
fn recipe_skips_only_when_the_checkout_and_merge_base_predate_structure() {
    let repo = Fixture::new();
    repo.init();
    repo.write("recipes/hgl-ai.toml", "[[step]]\nname = 'fmt'\n");
    branch(&repo);
    assert_output(
        recipe_step(&repo, None),
        0,
        &["skipped: no structure check"],
    );
    assert_output(
        recipe_step(&repo, Some("missing")),
        2,
        &["no merge base with missing"],
    );
    repo.git(&["checkout", "main"]);
    repo.write(BASE, HEADER);
    repo.commit();
    repo.git(&["checkout", "-B", "change"]);
    fs::remove_file(repo.root().join(BASE)).unwrap();
    repo.commit();
    let (stdout, _) = assert_output(
        recipe_step(&repo, None),
        1,
        &["missing bridge ratchet header"],
    );
    assert!(!stdout.contains("skipped"), "{stdout}");
}

#[test]
fn recipe_accepts_marked_prototypes_and_rejects_farm_references_and_new_exceptions() {
    let repo = Fixture::new();
    repo.init();
    repo.write(BASE, HEADER);
    repo.write("crates/ci/Cargo.toml", "");
    repo.write("legacy.py", "print('legacy')\n");
    repo.write("ci/legacy-scripts.txt", "legacy.py\n");
    branch(&repo);
    repo.write("scratch-prototypes/README.md", "# Standalone prototypes\n");
    for ext in ["py", "rb", "pl"] {
        repo.write(
            &format!("scratch-prototypes/demo.{ext}"),
            "# standalone prototype\n",
        );
    }
    repo.stage();
    assert_output(recipe_step(&repo, None), 0, &["structure: pass"]);
    fs::remove_file(repo.root().join("scratch-prototypes/README.md")).unwrap();
    repo.stage();
    assert_output(
        recipe_step(&repo, None),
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
            recipe_step(&repo, None),
            1,
            &[file, "farm inputs may not reference scratch-prototypes/"],
        );
        fs::remove_file(repo.root().join(file)).unwrap();
    }
    std::os::unix::fs::symlink(
        "scratch-prototypes/demo.py",
        repo.root().join("prototype-alias"),
    )
    .unwrap();
    for ext in ["py", "rb", "pl"] {
        repo.write(&format!("tools/demo.{ext}"), "# fixture\n");
    }
    repo.write("ci/legacy-scripts.txt", "legacy.py\ntools/demo.py\n");
    repo.stage();
    assert_output(
        recipe_step(&repo, None),
        1,
        &[
            "new exception for tools/demo.py",
            "tools/demo.rb: new Python",
            "tools/demo.pl: new Python",
            "prototype-alias: symlink to scratch-prototypes/ is forbidden",
        ],
    );
    fs::remove_file(repo.root().join("legacy.py")).unwrap();
    check(&repo, 1, &["stale exception for legacy.py"]);
}

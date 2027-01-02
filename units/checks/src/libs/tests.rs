use crate::{
    finding::Report,
    source::{Input, Mem},
    units,
};

const REG: &str = "registry+https://github.com/rust-lang/crates.io-index";

fn lock(packages: &[(&str, &str)]) -> String {
    let entries: String = packages
        .iter()
        .map(|(n, v)| {
            format!("\n[[package]]\nname = \"{n}\"\nversion = \"{v}\"\nsource = \"{REG}\"\n")
        })
        .collect();
    format!("version = 4\n{entries}")
}

fn pkg_files(
    dir: &str,
    name: &str,
    manifest: (&str, String),
    cargo_toml: &str,
) -> Vec<(String, String)> {
    let at = |file: &str, text: String| (format!("{dir}/{name}/{file}"), text);
    vec![
        at(manifest.0, manifest.1),
        at(
            "recipe.toml",
            format!(
                "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"build\"\nrun = \"cargo build --locked\"\n"
            ),
        ),
        at(
            "tests.toml",
            format!(
                "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n"
            ),
        ),
        at("Cargo.toml", cargo_toml.into()),
        at("Cargo.lock", lock(&[("serde", "1.0.200")])),
    ]
}

fn unit_files(name: &str, cargo_toml: &str) -> Vec<(String, String)> {
    let manifest = format!("name = \"{name}\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n");
    pkg_files("units", name, ("unit.toml", manifest), cargo_toml)
}

fn lib_files(name: &str, users: &str, cargo_toml: &str) -> Vec<(String, String)> {
    let manifest = format!(
        "name = \"{name}\"\njob = \"Shared {name}.\"\nplatforms = [\"linux-x86_64\"]\nusers = [{users}]\n"
    );
    pkg_files("libs", name, ("lib.toml", manifest), cargo_toml)
}

fn check(files: Vec<(String, String)>) -> Report {
    let input = Input {
        head: Box::new(Mem::new(files)),
        base: None,
        git: None,
    };
    units::check(&input).unwrap()
}

fn findings(report: &Report) -> Vec<(&'static str, &str, bool)> {
    report
        .findings()
        .iter()
        .map(|f| (f.rule, f.file.as_str(), f.advisory))
        .collect()
}

#[test]
fn clean_library_and_users_dag_passes() {
    let mut files = vec![("Cargo.lock".into(), lock(&[("serde", "1.0.200")]))];
    files.extend(lib_files(
        "recipe",
        "\"builder\", \"engine\"",
        "[package]\nname = \"hgl-ai-recipe\"\n[workspace]\n",
    ));
    files.extend(lib_files(
        "engine",
        "\"builder\"",
        "[package]\nname = \"hgl-ai-engine\"\n[workspace]\n[dependencies]\nhgl-ai-recipe = { path = \"../../libs/recipe\" }\n",
    ));
    files.extend(unit_files(
        "builder",
        "[package]\nname = \"hgl-ai-builder\"\n[workspace]\n[dependencies]\nhgl-ai-recipe = { path = \"../../libs/recipe\" }\nhgl-ai-engine = { path = \"../../libs/engine\" }\n",
    ));
    assert_eq!(findings(&check(files)), []);
}

#[test]
fn lib_toml_requires_valid_file_lib_v1_and_reader_checks() {
    // Missing lib.toml.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.retain(|(p, _)| p != "libs/recipe/lib.toml");
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("lib-toml", "libs/recipe/lib.toml", false)]
    );

    // Invalid schema (missing `users`).
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    for (p, t) in &mut files {
        if p == "libs/recipe/lib.toml" {
            *t = "name = \"recipe\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n".into();
        }
    }
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("lib-toml", "libs/recipe/lib.toml", false)]
    );
    assert!(report.findings()[0].message.contains("file.lib.v1"));

    // Name does not match directory.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    for (p, t) in &mut files {
        if p == "libs/recipe/lib.toml" {
            *t = t.replace("name = \"recipe\"", "name = \"other\"");
        }
    }
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("lib-toml", "libs/recipe/lib.toml", false)]
    );

    // Reserved name.
    let files = lib_files("kit", "", "[package]\n[workspace]\n");
    let report = check(files);
    assert!(
        report
            .findings()
            .iter()
            .any(|f| f.rule == "lib-toml" && f.message.contains("reserved")),
        "{:?}",
        report.findings()
    );

    // Collides with a unit name.
    let mut files = lib_files("tree", "", "[package]\n[workspace]\n");
    files.extend(unit_files("tree", "[package]\n[workspace]\n"));
    let report = check(files);
    assert!(
        report
            .findings()
            .iter()
            .any(|f| f.rule == "lib-toml" && f.message.contains("also a unit")),
        "{:?}",
        report.findings()
    );

    // Lists itself and lists a user twice.
    let mut files = lib_files(
        "recipe",
        "\"recipe\", \"builder\", \"builder\"",
        "[package]\n[workspace]\n",
    );
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace]\n[dependencies]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    let msgs: Vec<_> = report
        .findings()
        .iter()
        .filter(|f| f.rule == "lib-toml")
        .map(|f| f.message.as_str())
        .collect();
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("its own name")));
    assert!(msgs.iter().any(|m| m.contains("more than once")));
}

#[test]
fn library_holds_users_list_and_manifests_equal() {
    // Unit depends on library that does not list it.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace]\n[dependencies]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "units/builder/Cargo.toml", false)]
    );

    // Library lists unit whose Cargo.toml does not depend on it.
    let mut files = lib_files("recipe", "\"builder\"", "[package]\n[workspace]\n");
    files.extend(unit_files("builder", "[package]\n[workspace]\n"));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "libs/recipe/lib.toml", false)]
    );

    // Library lists unknown user.
    let files = lib_files("recipe", "\"ghost\"", "[package]\n[workspace]\n");
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "libs/recipe/lib.toml", false)]
    );
    assert!(
        report.findings()[0]
            .message
            .contains("neither a unit nor a library")
    );

    // Library depends on another library that does not list it.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.extend(lib_files(
        "engine",
        "",
        "[package]\n[workspace]\n[dependencies]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "libs/engine/Cargo.toml", false)]
    );

    // Library depends on kit or a unit: forbidden by V4.
    for dep in ["../../kit", "../../units/builder"] {
        let mut files = lib_files(
            "recipe",
            "",
            &format!("[package]\n[workspace]\n[dependencies]\nx = {{ path = \"{dep}\" }}\n"),
        );
        files.extend(unit_files("builder", "[package]\n[workspace]\n"));
        let report = check(files);
        assert_eq!(
            findings(&report),
            [("library", "libs/recipe/Cargo.toml", false)],
            "{dep}"
        );
    }

    // Kit may not depend on a library.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.push((
        "kit/Cargo.toml".into(),
        "[package]\n[workspace]\n[dependencies]\nr = { path = \"../libs/recipe\" }\n".into(),
    ));
    files.push(("kit/Cargo.lock".into(), lock(&[("serde", "1.0.200")])));
    let report = check(files);
    assert_eq!(findings(&report), [("library", "kit/Cargo.toml", false)]);
}

#[test]
fn library_rejects_cycles_in_users() {
    let mut files = lib_files(
        "alpha",
        "\"beta\"",
        "[package]\n[workspace]\n[dependencies]\nb = { path = \"../../libs/beta\" }\n",
    );
    files.extend(lib_files(
        "beta",
        "\"alpha\"",
        "[package]\n[workspace]\n[dependencies]\na = { path = \"../../libs/alpha\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [
            ("library", "libs/alpha/lib.toml", false),
            ("library", "libs/beta/lib.toml", false),
        ]
    );
    assert!(report.findings()[0].message.contains("cycle"));

    // Overlapping sub-cycle (a -> b, b -> c,d, c -> b, d -> a) must terminate and report.
    let mut overlap = lib_files(
        "a",
        "\"b\"",
        "[package]\n[workspace]\n[dependencies]\nd = { path = \"../../libs/d\" }\n",
    );
    overlap.extend(lib_files(
        "b",
        "\"c\", \"d\"",
        "[package]\n[workspace]\n[dependencies]\na = { path = \"../../libs/a\" }\nc = { path = \"../../libs/c\" }\n",
    ));
    overlap.extend(lib_files(
        "c",
        "\"b\"",
        "[package]\n[workspace]\n[dependencies]\nb = { path = \"../../libs/b\" }\n",
    ));
    overlap.extend(lib_files(
        "d",
        "\"a\"",
        "[package]\n[workspace]\n[dependencies]\nb = { path = \"../../libs/b\" }\n",
    ));
    let report = check(overlap);
    let cycle_files: Vec<_> = report
        .findings()
        .iter()
        .filter(|f| f.rule == "library" && f.message.contains("cycle"))
        .map(|f| f.file.as_str())
        .collect();
    assert_eq!(
        cycle_files,
        [
            "libs/a/lib.toml",
            "libs/b/lib.toml",
            "libs/c/lib.toml",
            "libs/d/lib.toml",
        ]
    );
}

#[test]
fn library_requires_manifest_and_lock_and_rejects_invalid_caller_manifests() {
    // Missing Cargo.toml and Cargo.lock on a library with valid lib.toml/recipe/tests.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.retain(|(p, _)| p != "libs/recipe/Cargo.toml" && p != "libs/recipe/Cargo.lock");
    let report = check(files);
    assert_eq!(
        findings(&report),
        [
            ("library", "libs/recipe/Cargo.toml", false),
            ("lock-source", "libs/recipe/Cargo.lock", false),
        ]
    );

    // Invalid Cargo.toml in kit, unit, and library all report `library`.
    let mut files = lib_files("recipe", "", "[package\n");
    files.extend(unit_files("builder", "[package\n"));
    files.push(("kit/Cargo.toml".into(), "[package\n".into()));
    files.push(("kit/Cargo.lock".into(), lock(&[("serde", "1.0.200")])));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [
            ("library", "kit/Cargo.toml", false),
            ("library", "units/builder/Cargo.toml", false),
            ("library", "libs/recipe/Cargo.toml", false),
        ]
    );
}

#[test]
fn patch_and_unused_workspace_deps_do_not_satisfy_users_while_inherited_deps_do() {
    // `[patch.crates-io]` alone does not satisfy a `lib.toml` user entry.
    let mut files = lib_files("recipe", "\"builder\"", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace]\n[patch.crates-io]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "libs/recipe/lib.toml", false)]
    );

    // Unused `[workspace.dependencies]` entry alone does not satisfy a `lib.toml` user entry.
    let mut files = lib_files("recipe", "\"builder\"", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace.dependencies]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "libs/recipe/lib.toml", false)]
    );

    // Inheriting `[workspace.dependencies]` via `workspace = true` satisfies both directions.
    let mut files = lib_files("recipe", "\"builder\"", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace.dependencies]\nr = { path = \"../../libs/recipe\" }\n[dependencies]\nr = { workspace = true }\n",
    ));
    assert_eq!(findings(&check(files)), []);

    // Unlisted inherited dependency is reported once, not twice.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace.dependencies]\nr = { path = \"../../libs/recipe\" }\n[dependencies]\nr = { workspace = true }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "units/builder/Cargo.toml", false)]
    );

    // Unlisted library in `[patch.crates-io]` is still refused on the forward check.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.extend(unit_files(
        "builder",
        "[package]\n[workspace]\n[patch.crates-io]\nr = { path = \"../../libs/recipe\" }\n",
    ));
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("library", "units/builder/Cargo.toml", false)]
    );
}

#[test]
fn library_locks_and_recipes_follow_the_same_rules_as_units() {
    // Missing Cargo.lock for a library with Cargo.toml.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.retain(|(p, _)| p != "libs/recipe/Cargo.lock");
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("lock-source", "libs/recipe/Cargo.lock", false)]
    );

    // Lagging dependency in library Cargo.lock.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.extend(unit_files("builder", "[package]\n[workspace]\n"));
    for (p, t) in &mut files {
        if p == "libs/recipe/Cargo.lock" {
            *t = lock(&[("serde", "1.0.199")]);
        }
    }
    let report = check(files);
    assert_eq!(
        findings(&report),
        [("lock-lag", "libs/recipe/Cargo.lock", true)]
    );

    // Missing recipe.toml and tests.toml on a library.
    let mut files = lib_files("recipe", "", "[package]\n[workspace]\n");
    files.retain(|(p, _)| p != "libs/recipe/recipe.toml" && p != "libs/recipe/tests.toml");
    let report = check(files);
    assert_eq!(
        findings(&report),
        [
            ("recipe", "libs/recipe/recipe.toml", false),
            ("tests", "libs/recipe/tests.toml", false),
        ]
    );
}

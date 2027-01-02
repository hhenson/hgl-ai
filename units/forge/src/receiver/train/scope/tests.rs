use super::*;
use crate::receiver::train::{Bounds, Member};
use serde_json::json;
use sha2::{Digest, Sha256};

const ROWS: &str = r#"
verdicts = ["linux", "mac"]
[units.alpha]
verdicts = ["linux-x86_64", "macos-arm64"]
[units.bravo]
verdicts = ["linux-x86_64"]
[units.kit]
verdicts = ["linux-x86_64", "macos-arm64"]
[units.contracts]
verdicts = ["linux-x86_64", "macos-arm64"]
[units.repository]
paths = ["docs/"]
verdicts = ["linux-x86_64"]
"#;

fn settings(rows: &str) -> String {
    format!(
        "[landing]\noverriders=['operator']\n[github.gate.Demo]\n{}",
        rows.replace("[units.", "[github.gate.Demo.units.")
    )
}

fn policy() -> Gate {
    toml::from_str(ROWS).unwrap()
}

#[test]
fn only_the_destination_in_the_bound_file_can_select_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings");
    let read = |rows: &str, repo: &str| {
        let text = settings(rows);
        std::fs::write(&file, &text).unwrap();
        Gate::read(Path::new(repo), &file, &hex::encode(Sha256::digest(&text)))
    };
    let (name, gate) = read(ROWS, "demo.git").unwrap();
    assert_eq!(name, "Demo");
    assert_eq!(gate.units.len(), 5);
    assert!(Gate::read(Path::new("demo.git"), &file, &"0".repeat(64)).is_err());
    assert!(read(ROWS, "elsewhere.git").is_err());
    assert!(read(&format!("{ROWS}\n[github.gate.demo]"), "demo.git").is_err());
    assert!(read(&format!("followed=true\n{ROWS}"), "demo.git").is_err());
    assert!(read("[units.repository]\nverdicts=['linux-x86_64']", "demo.git").is_err());
}

fn paths(list: &[&str]) -> Names {
    list.iter().copied().map(String::from).collect()
}

#[test]
fn classify_both_names_of_moves_and_only_the_kit_dependency_exception() {
    let rows = policy();
    let of = |list: &[&str]| {
        rows.primary(&Change {
            paths: paths(list),
            regular_edits: true,
        })
        .map(str::to_owned)
    };
    assert_eq!(of(&["docs/a", "docs/b"]).unwrap(), "repository");
    assert_eq!(
        of(&["kit/Cargo.toml", "units/alpha/Cargo.lock"]).unwrap(),
        "kit"
    );
    for list in [
        &["units/alpha/a", "units/bravo/b"][..],
        &["kit/src/lib.rs", "units/alpha/Cargo.lock"],
        &["kit/Cargo.lock", "units/alpha/Cargo.toml"],
        &["units/kit/src/lib.rs"],
        &["units/alpha/a", "docs/b"],
        &["other"],
        &[],
    ] {
        assert!(of(list).is_err(), "{list:?}");
    }
}

#[derive(Default)]
struct History {
    files: BTreeMap<(String, String), String>,
    irregular: Names,
    branch: BTreeMap<String, Names>,
    merged: BTreeMap<String, Names>,
    inventory: BTreeMap<String, Names>,
    inventory_unavailable: bool,
    manifests: BTreeMap<(String, String), Option<String>>,
}

impl Source for History {
    fn merge(&self, member: &Member, parent: &str) -> Result<String> {
        assert_eq!(parent, "a".repeat(40));
        assert_eq!(member.merge, "c".repeat(40));
        Ok("f".repeat(40))
    }
    fn fork(&self, parent: &str, head: &str) -> Result<String> {
        if head.len() == 40 {
            assert_eq!(parent, "a".repeat(40));
        } else {
            assert_eq!(
                parent,
                format!("m{}", head[1..].parse::<usize>().unwrap() - 1)
            );
        }
        Ok("fork".into())
    }
    fn paths(&self, from: &str, to: &str) -> Result<Change> {
        let paths = if from == "fork" {
            self.branch[to].clone()
        } else {
            if to.len() == 40 {
                assert_eq!(from, "a".repeat(40));
            } else {
                assert_eq!(from, format!("m{}", to[1..].parse::<usize>().unwrap() - 1));
            }
            self.merged[to].clone()
        };
        Ok(Change {
            paths,
            regular_edits: !self.irregular.contains(to),
        })
    }
    fn inventory(&self, at: &str) -> Result<Names> {
        ensure!(!self.inventory_unavailable, "invalid unit directory");
        Ok(self
            .inventory
            .get(at)
            .cloned()
            .unwrap_or_else(|| paths(&["alpha", "bravo"])))
    }
    fn manifest(&self, at: &str, unit: &str, whole: bool) -> Result<Option<String>> {
        if whole {
            ensure!(self.inventory(at)?.contains(unit), "missing unit");
        }
        Ok(self
            .manifests
            .get(&(at.into(), unit.into()))
            .cloned()
            .unwrap_or_else(|| {
                Some(format!(
                    "name='{unit}'\njob='Builds.'\nplatforms=['linux-x86_64']"
                ))
            }))
    }
    fn files_below(&self, at: &str, dir: &str) -> Result<Files> {
        Ok(self
            .files
            .iter()
            .filter(|((rev, _), _)| rev == at)
            .filter_map(|((_, name), blob)| {
                Some((
                    name.strip_prefix(dir)?.into(),
                    ("100644".into(), blob.clone()),
                ))
            })
            .collect())
    }
    fn file(&self, at: &str, path: &str) -> Result<String> {
        if let Some(text) = self.files.get(&(at.to_owned(), path.to_owned())) {
            return Ok(text.clone());
        }
        let step = if path == "units/alpha/recipe.toml" && at == "a".repeat(40) {
            "compile"
        } else if path == "units/alpha/tests.toml" && at == "c".repeat(40) {
            "test"
        } else {
            anyhow::bail!("unexpected file")
        };
        Ok(format!(
            "repo='Demo'\nunit='alpha'\n[[step]]\nname='{step}'\nrun='true'"
        ))
    }
    fn release(&self, _: &str) -> Result<String> {
        Ok(RELEASE.into())
    }
}

fn history(changes: &[&str]) -> (History, Train) {
    let mut src = History::default();
    let mut train = Train {
        base: "m0".into(),
        tip: format!("m{}", changes.len()),
        tree: String::new(),
        members: vec![],
        evidence: Bounds {
            settings: String::new(),
            hub: vec![],
        },
    };
    for (index, path) in changes.iter().enumerate() {
        let pr = index as u64 + 1;
        let head = format!("h{pr}");
        let merge = format!("m{pr}");
        src.branch.insert(head.clone(), paths(&[path]));
        src.merged.insert(merge.clone(), paths(&[path]));
        train.members.push(Member {
            issue: None,
            pr,
            head,
            merge,
            visit: String::new(),
            facts: String::new(),
            issues: vec![],
        });
    }
    (src, train)
}

fn passes(units: &[&str]) -> Vec<Pass> {
    let mut gate = Vec::new();
    for &unit in units {
        for platform in &BOTH[..if unit == "bravo" { 1 } else { 2 }] {
            let build = 2 * gate.len() as u64 + 1;
            gate.push(Pass {
                unit: unit.into(),
                platform: (*platform).into(),
                build,
                verdict: build + 1,
            });
        }
    }
    gate
}

#[test]
fn union_is_exact_even_if_the_third_member_undoes_the_first() {
    let (mut src, train) = history(&["units/alpha/a", "units/bravo/b", "units/alpha/a"]);
    let mut gate = passes(&["bravo", "alpha"]);
    let rows = policy();
    rows.verify(&train, &gate, &src).unwrap();
    assert!(rows.verify(&train, &gate[..2], &src).is_err());
    assert!(rows.verify(&train, &gate[..1], &src).is_err());
    gate[2].platform = "windows-arm64".into();
    assert!(rows.verify(&train, &gate, &src).is_err());
    let gate = passes(&["alpha", "bravo", "contracts"]);
    assert!(rows.verify(&train, &gate, &src).is_err());
    src.merged.insert("m2".into(), paths(&["units/alpha/b"]));
    assert!(
        rows.verify(&train, &passes(&["alpha", "bravo"]), &src)
            .is_err()
    );
}

#[test]
fn both_manifest_versions_count_and_the_row_cannot_omit_a_platform() {
    let (mut src, train) = history(&["units/bravo/change"]);
    let passes = passes(&["bravo"]);
    let mut rows = policy();
    rows.verify(&train, &passes, &src).unwrap();
    for at in ["m0", "m1"] {
        src.manifests.insert(
            (at.into(), "bravo".into()),
            Some("name='bravo'\njob='Builds.'\nplatforms=['macos-arm64']".into()),
        );
        assert!(rows.verify(&train, &passes, &src).is_err());
        src.manifests.clear();
    }
    rows.units
        .get_mut("bravo")
        .unwrap()
        .left_out
        .push("macos-arm64".into());
    assert!(rows.verify(&train, &passes, &src).is_err());
}

#[test]
fn kit_expands_once_and_contracts_keeps_its_own_wide_row() {
    let (mut src, train) = history(&["units/alpha/a", "kit/a", "contracts/a", "kit/b"]);
    let gate = passes(&["alpha", "kit", "bravo", "contracts"]);
    let mut rows = policy();
    rows.verify(&train, &gate, &src).unwrap();
    assert!(
        rows.verify(&train, &passes(&["alpha", "kit", "contracts"]), &src)
            .is_err()
    );
    for at in ["m1", "m2", "m3", "m4"] {
        src.inventory.insert(at.into(), paths(&["alpha"]));
        assert!(rows.verify(&train, &gate, &src).is_err());
        src.inventory.clear();
    }
    src.manifests.insert(("m4".into(), "bravo".into()), None);
    assert!(rows.verify(&train, &gate, &src).is_err());
    let (src, train) = history(&["contracts/b"]);
    let gate = passes(&["contracts"]);
    rows.verify(&train, &gate, &src).unwrap();
    rows.units.get_mut("contracts").unwrap().verdicts.pop();
    assert!(rows.verify(&train, &gate[..1], &src).is_err());
}

const RELEASE: &str = r#"
[[release]]
repo = "demo"
version = { scheme = "semver", tag = "{version}", next = "tag", sources = [] }
trigger = { kind = "none", timeout = "10m" }
[[release.platform]]
name = "linux-x86_64"
target = "x86_64-unknown-linux-gnu"
units = []
"#;

#[test]
fn release_cannot_silently_pack_another_units_work() {
    no_packed_inputs(RELEASE).unwrap();
    let packed = RELEASE.replace("units = []", "units = ['alpha']");
    checked(&packed, "file.release.release.v1").unwrap();
    assert!(no_packed_inputs(&packed).is_err());
    for bad in [
        "",
        "[[release]]\nplatform=1",
        "[[release]]\n[[release.platform]]\nunits=['alpha']",
    ] {
        assert!(no_packed_inputs(bad).is_err());
    }
}

#[test]
fn only_regular_modifications_on_both_sides_allow_a_kit_refresh() {
    let (mut src, train) = history(&["kit/Cargo.toml"]);
    src.branch
        .get_mut("h1")
        .unwrap()
        .insert("units/alpha/Cargo.lock".into());
    src.merged
        .get_mut("m1")
        .unwrap()
        .insert("units/alpha/Cargo.lock".into());
    let rows = policy();
    let gate = passes(&["kit", "alpha", "bravo"]);
    rows.verify(&train, &gate, &src).unwrap();
    for at in ["h1", "m1"] {
        src.irregular = paths(&[at]);
        assert!(rows.verify(&train, &gate, &src).is_err());
    }
}

#[test]
fn invalid_toml_values_cannot_select_a_gate() {
    let (mut src, train) = history(&["units/bravo/a"]);
    let mut rows = policy();
    rows.verdicts = vec!["linux".into()];
    rows.units.get_mut("bravo").unwrap().verdicts = vec!["macos-arm64".into()];
    let mut gate = passes(&["bravo"]);
    gate[0].platform = "macos-arm64".into();
    for at in ["m0", "m1"] {
        src.manifests.insert(
            (at.into(), "bravo".into()),
            Some("name='bravo'\njob='Builds.'\nplatforms=['linux']".into()),
        );
    }
    assert!(rows.verify(&train, &gate, &src).is_err());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("landing");
    let invalid = settings(ROWS).replace("overriders=['operator']", "");
    std::fs::write(&file, &invalid).unwrap();
    assert!(
        Gate::read(
            Path::new("demo.git"),
            &file,
            &hex::encode(Sha256::digest(invalid))
        )
        .is_err()
    );
    assert!(
        no_packed_inputs(&RELEASE.replace("trigger = { kind = \"none\", timeout = \"10m\" }", ""))
            .is_err()
    );
}

#[test]
fn a_valid_bound_train_still_needs_its_work_and_plan_verified() {
    use crate::receiver::{Mark, Update, tests::config};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("landing");
    let text = settings(ROWS);
    std::fs::write(&file, &text).unwrap();
    let mut cfg = config("").unwrap();
    cfg.landing_settings = Some(file);
    let mut example: Value = serde_json::from_str(include_str!(
        "../../../../../../contracts/lander/landing-attempt.v4.examples/ok/one-member.json"
    ))
    .unwrap();
    example["land"]["evidence"]["settings"] = hex::encode(Sha256::digest(text)).into();
    let mark = Mark::read(&format!("lander mark\n\n{example}\n"), |_, _| {}).unwrap();
    let main = Update {
        name: "refs/heads/main".into(),
        old: "a".repeat(40),
        new: "c".repeat(40),
    };
    let mut src = History::default();
    src.branch.insert("b".repeat(40), paths(&["units/alpha/a"]));
    src.merged.insert("c".repeat(40), paths(&["units/alpha/a"]));
    let landing = mark.land.unwrap();
    let dir = Path::new("demo.git");
    let verify = |cfg: &_, valid| {
        landing.verify_with(&main, dir, cfg, &src, |_, repo, train, passes, _| {
            assert_eq!(repo, "Demo");
            assert_eq!(train.tip, main.new);
            assert_eq!(passes.len(), 2);
            ensure!(valid, "work refused");
            Ok(())
        })
    };
    assert_eq!(
        verify(&cfg, true).unwrap_err().to_string(),
        "unit train admission is not enabled"
    );
    cfg.unit_train_repositories.push("Demo".into());
    cfg.judge_repository = Some("Demo".into());
    assert_eq!(verify(&cfg, false).unwrap_err().to_string(), "work refused");
    verify(&cfg, true).unwrap();
}

#[test]
fn areas_and_new_units_need_the_plans_of_published_main() {
    for unit in ["kit", "contracts", "new"] {
        let (mut src, train) = history(&["kit/change", "kit/again"]);
        let gate = passes(&[unit]);
        let check = |src: &History| {
            plan::Plans::read(src, "Demo", &train, &gate, plan::Root::default(), true)
        };
        let mut files = Vec::new();
        for file in ["recipe.toml", "tests.toml"] {
            let text = format!("repo='Demo'\nunit='{unit}'\n[[step]]\nname='job'\nrun='test'");
            let path = format!("units/builder/plans/Demo/{unit}/{file}");
            src.files.insert(("m1".into(), path.clone()), text.clone());
            src.files
                .insert(("m2".into(), format!("units/{unit}/{file}")), text.clone());
            files.push((("m0".into(), path), text));
        }
        assert!(check(&src).is_err());
        src.files.extend(files);
        if unit == "new" {
            assert!(check(&src).is_err());
            for platforms in ["'linux-x86_64'", "'linux-x86_64','macos-arm64'"] {
                let manifest = format!("name='new'\njob='Builds.'\nplatforms=[{platforms}]");
                src.files.insert(
                    ("m0".into(), "units/builder/plans/Demo/new/unit.toml".into()),
                    manifest.clone(),
                );
                src.files
                    .insert(("m2".into(), "units/new/unit.toml".into()), manifest);
                assert_eq!(check(&src).is_ok(), platforms.contains("macos"));
            }
        }
        check(&src).unwrap();
        src.files.insert(
            ("m2".into(), format!("units/{unit}/tests.toml")),
            "other".into(),
        );
        assert_eq!(check(&src).is_ok(), unit != "new");
        let key = (
            "m0".into(),
            format!("units/builder/plans/Demo/{unit}/tests.toml"),
        );
        let text = src.files.get_mut(&key).unwrap();
        text.push_str("\non=['nightly']");
        let text = text.clone();
        src.files
            .insert(("m2".into(), format!("units/{unit}/tests.toml")), text);
        assert_eq!(
            check(&src).err().unwrap().to_string(),
            "partial reviewed plan"
        );
    }
}

#[test]
fn a_compile_plan_follows_the_same_recipe_rules_as_the_full_gate() {
    for (unit, dir) in [
        ("alpha", "units/alpha"),
        ("kit", "units/builder/plans/Demo/kit"),
    ] {
        let (mut src, train) = history(&["kit/change"]);
        let key = ("m0".to_owned(), format!("{dir}/recipe.toml"));
        src.files
            .insert(("m0".into(), format!("{dir}/tests.toml")), String::new());
        let mut check = |owner: &str, filter: &str| {
            let text = format!(
                "repo='Demo'\n{owner}\n[[step]]\nname='build'\nrun='cargo build --locked'\n[[step]]\nname='more'\nrun='cargo build --release'\n{filter}"
            );
            let rev = u64::from_be_bytes(Sha256::digest(&text)[..8].try_into().unwrap()) >> 1;
            src.files.insert(key.clone(), text);
            let mut steps = vec![json!({"name":"build","status":"pass"})];
            if filter.is_empty() {
                steps.push(json!({"name":"more","status":"pass"}));
            }
            let body = json!({"steps":steps,"job":{
                "unit":unit,"platform":"linux","arch":"x86_64","recipe_rev":rev}});
            plan::compile::planned(&src, "Demo", &train, &body, false, true)
                .map_err(|e| e.to_string())
        };
        let owner = format!("unit='{unit}'");
        check(&owner, "").unwrap();
        for wrong in ["", "unit='other'"] {
            assert_eq!(check(wrong, "").unwrap_err(), "wrong gate recipe owner");
        }
        // The builder leaves out what this trigger does not select, but a
        // reviewed plan may not say so.
        let partial = check(&owner, "on=['nightly']");
        if unit == "kit" {
            assert_eq!(partial.unwrap_err(), "partial reviewed plan");
            let paths = check(&owner, "paths=['src/**']");
            assert_eq!(paths.unwrap_err(), "partial reviewed plan");
        } else {
            partial.unwrap();
        }
    }
}

#[test]
fn compile_plan_skips_inventory_outside_judged_concrete_units() {
    let (mut src, train) = history(&["docs/change"]);
    src.inventory_unavailable = true;
    for (unit, path, judged, ok) in [
        ("repository", "recipe.toml", false, true),
        ("repository", "recipe.toml", true, true),
        (
            "kit",
            "units/builder/plans/Demo/kit/recipe.toml",
            true,
            true,
        ),
        ("alpha", "units/alpha/recipe.toml", false, true),
        ("alpha", "units/alpha/recipe.toml", true, false),
    ] {
        let text = format!(
            "repo='Demo'\nunit='{unit}'\n[[step]]\nname='build'\nrun='cargo build --locked'"
        );
        let rev = u64::from_be_bytes(Sha256::digest(&text)[..8].try_into().unwrap()) >> 1;
        src.files.insert(("m0".into(), path.into()), text);
        if unit == "kit" {
            src.files.insert(
                (
                    "m0".into(),
                    "units/builder/plans/Demo/kit/tests.toml".into(),
                ),
                String::new(),
            );
        }
        let body = json!({
            "steps":[{"name":"build","status":"pass"}],
            "job":{"unit":unit,"platform":"linux","arch":"x86_64","recipe_rev":rev}
        });
        let result = plan::compile::planned(&src, "Demo", &train, &body, false, judged);
        assert_eq!(
            result.is_ok(),
            ok,
            "{unit} judged={judged}: {:?}",
            result.err()
        );
    }
}

#[test]
fn release_trigger_is_checked_for_the_branch_and_the_merge_even_after_a_revert() {
    let (mut src, train) = history(&["docs/cuts/a", "docs/cuts/a"]);
    let rows = policy();
    let gate = &passes(&["repository"])[..1];
    let tests = "repo='Demo'\n[release]\npaths=['docs/cuts']\nsteps=['ship']\n[[step]]\nname='ship'\non=['nightly']\nrun='test'";
    src.files
        .insert(("m2".into(), "tests.toml".into()), tests.into());
    rows.verify(&train, gate, &src).unwrap();
    src.branch.insert("h1".into(), paths(&["docs/other"]));
    assert!(rows.verify(&train, gate, &src).is_err());
    src.branch.insert("h1".into(), paths(&["docs/cuts/a"]));
    src.merged.insert("m2".into(), paths(&["docs/other"]));
    assert!(rows.verify(&train, gate, &src).is_err());
}

#[test]
fn reviewed_commands_and_packaging_must_use_the_reviewed_files() {
    let (mut src, train) = history(&["units/new/file"]);
    let gate = passes(&["new"]);
    let check =
        |src: &History| plan::Plans::read(src, "Demo", &train, &gate, plan::Root::default(), true);
    for (file, text) in [
        (
            "unit.toml",
            "name='new'\njob='Builds.'\nplatforms=['linux-x86_64','macos-arm64']",
        ),
        (
            "recipe.toml",
            "repo='Demo'\nunit='new'\n[[step]]\nname='compile'\ncwd='src'\nrun='sh ../pack.sh'",
        ),
        (
            "tests.toml",
            "repo='Demo'\nunit='new'\n[[step]]\nname='test'\nrun='test'",
        ),
    ] {
        src.files.insert(
            ("m0".into(), format!("units/builder/plans/Demo/new/{file}")),
            text.into(),
        );
        src.files
            .insert(("m1".into(), format!("units/new/{file}")), text.into());
    }
    let script = ("m1".into(), "units/new/pack.sh".into());
    src.files.insert(script.clone(), "one".into());
    assert_eq!(
        check(&src).err().unwrap().to_string(),
        "gate command names an unreviewed file"
    );
    src.files.insert(
        ("m0".into(), "units/builder/plans/Demo/new/pack.sh".into()),
        "one".into(),
    );
    check(&src).unwrap();
    src.files.insert(script.clone(), "two".into());
    assert!(check(&src).is_err());
    src.files.insert(script, "one".into());
    src.files.insert(
        ("m1".into(), "units/new/scripts/extra".into()),
        "extra".into(),
    );
    assert_eq!(
        check(&src).err().unwrap().to_string(),
        "unreviewed packaging file"
    );
}

#[test]
fn root_owners_and_step_names_must_work_with_both_build_recipes() {
    let (mut src, train) = history(&["docs/change"]);
    let gate = &passes(&["repository"])[..1];
    let check = |src: &History| {
        let root = policy().verify(&train, gate, src)?;
        plan::Plans::read(src, "Demo", &train, gate, root, false)
    };
    let build = "repo='Demo'\nunit='repository'\n[[step]]\nname='compile'\nrun='make'";
    let tests = build.replace("compile", "smoke");
    for (at, name, text) in [
        ("m0", "recipe.toml", build),
        ("m1", "recipe.toml", build),
        ("m1", "tests.toml", &tests),
    ] {
        src.files.insert((at.into(), name.into()), text.into());
    }
    check(&src).unwrap();
    for (at, name) in [
        ("m0", "recipe.toml"),
        ("m1", "recipe.toml"),
        ("m1", "tests.toml"),
    ] {
        let key = (at.into(), name.into());
        let original = src.files[&key].clone();
        src.files
            .insert(key.clone(), original.replace("unit='repository'\n", ""));
        assert!(check(&src).is_err());
        if name == "recipe.toml" {
            src.files.insert(key.clone(), tests.clone());
            assert_eq!(
                check(&src).err().unwrap().to_string(),
                "repository build and test steps share a name"
            );
        }
        src.files.insert(key, original);
    }
}

#[test]
fn an_existing_unit_can_omit_the_test_owner_and_only_the_judge_reserves_checks() {
    use crate::receiver::train::work::Kind;
    use serde_json::json;
    let (mut src, train) = history(&["units/alpha/code"]);
    let gate = passes(&["alpha"]);
    let check = |src: &History, judged| {
        let plans = plan::Plans::read(src, "Demo", &train, &gate, plan::Root::default(), judged)?;
        plans.check(
            &gate[0],
            Kind::Build,
            &json!({
                "asked":{"request":{"body":{"full":true}}},
                "steps":[{"name":"checks-own","status":"pass"},{"name":"pack","status":"pass"}]
            }),
            "m0",
        )
    };
    let tests = "repo='Demo'\n[[step]]\nname='smoke'\nrun='test'";
    let build = "repo='Demo'\nunit='alpha'\n[[step]]\nname='checks-own'\nrun='make'";
    src.files.insert(
        ("m0".into(), "units/alpha/recipe.toml".into()),
        build.into(),
    );
    src.files
        .insert(("m1".into(), "units/alpha/tests.toml".into()), tests.into());
    check(&src, false).unwrap();
    assert_eq!(
        check(&src, true).unwrap_err().to_string(),
        "reserved build step"
    );
    src.files.insert(
        ("m0".into(), "units/alpha/recipe.toml".into()),
        build.replace("unit='alpha'\n", ""),
    );
    assert!(check(&src, false).is_err());
}

#[test]
fn a_whole_repository_requires_a_platform_and_coverage_of_every_member() {
    let mut gate: Gate = toml::from_str("").unwrap();
    assert!(gate.repository_platforms().is_err());
    gate.units.insert(
        "repository".into(),
        Row {
            paths: Some(vec!["docs/".into()]),
            verdicts: vec![],
            left_out: vec![],
        },
    );
    assert!(gate.repository_platforms().is_err());
    gate.units
        .get_mut("repository")
        .unwrap()
        .verdicts
        .push("linux-x86_64".into());
    gate.repository_platforms().unwrap();
    gate.repository_paths(&paths(&["docs/file"])).unwrap();
    assert!(gate.repository_paths(&paths(&[])).is_err());
    assert!(
        gate.repository_paths(&paths(&["docs/file", "src/lib.rs"]))
            .is_err()
    );
}

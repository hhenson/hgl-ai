use super::*;
use crate::receiver::train::{Bounds, Member};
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

fn policy() -> Gate {
    toml::from_str(ROWS).unwrap()
}

#[test]
fn only_the_destination_in_the_bound_file_can_select_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings");
    let read = |rows: &str, repo: &str| {
        let text = format!(
            "[github.gate.Demo]\n{}",
            rows.replace("[units.", "[github.gate.Demo.units.")
        );
        std::fs::write(&file, &text).unwrap();
        Gate::read(Path::new(repo), &file, &hex::encode(Sha256::digest(&text)))
    };
    assert_eq!(read(ROWS, "demo.git").unwrap().units.len(), 5);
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
    let of = |list: &[&str]| rows.primary(&paths(list)).map(str::to_owned);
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
    branch: BTreeMap<String, Names>,
    merged: BTreeMap<String, Names>,
    inventory: BTreeMap<String, Names>,
    manifests: BTreeMap<(String, String), Option<String>>,
}

impl Source for History {
    fn fork(&self, parent: &str, head: &str) -> Result<String> {
        assert_eq!(
            parent,
            format!("m{}", head[1..].parse::<usize>().unwrap() - 1)
        );
        Ok("fork".into())
    }
    fn paths(&self, from: &str, to: &str) -> Result<Names> {
        if from == "fork" {
            return Ok(self.branch[to].clone());
        }
        assert_eq!(from, format!("m{}", to[1..].parse::<usize>().unwrap() - 1));
        Ok(self.merged[to].clone())
    }
    fn inventory(&self, at: &str) -> Result<Names> {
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
            .unwrap_or_else(|| Some(format!("name='{unit}'\nplatforms=['linux-x86_64']"))))
    }
    fn release(&self, _: &str) -> Result<String> {
        Ok("[[release]]".into())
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
            Some("name='bravo'\nplatforms=['macos-arm64']".into()),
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

#[test]
fn release_cannot_silently_pack_another_units_work() {
    no_packed_inputs("[[release]]\n[[release.platform]]\nunits=[]").unwrap();
    for bad in [
        "",
        "[[release]]\nplatform=1",
        "[[release]]\n[[release.platform]]\nunits=['alpha']",
    ] {
        assert!(no_packed_inputs(bad).is_err());
    }
}

//! Checks every example under `contracts/` against its schema. The gate script runs it.

use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::hub_process::OwnedDir;

#[path = "../src/testing/data.rs"]
mod data;

#[test]
fn every_example_under_contracts() {
    contract::examples(&[data::contracts()]).assert_clean();
}

/// The gate fails where its contract tree is absent, and where the tree holds no contract.
#[test]
fn a_missing_contract_tree_fails_the_gate() {
    let absent = std::env::temp_dir().join(format!("kit-absent-{}", hgl_ai_kit::hub::new_id()));
    let report = contract::examples(std::slice::from_ref(&absent));
    assert!(!report.findings.is_empty(), "{report:?}");
    let caught = std::panic::catch_unwind(|| report.assert_clean());
    assert!(caught.is_err());
    let empty = std::env::temp_dir().join(format!("kit-empty-{}", hgl_ai_kit::hub::new_id()));
    std::fs::create_dir_all(&empty).unwrap();
    let caught = std::panic::catch_unwind(|| {
        contract::examples(std::slice::from_ref(&empty)).assert_clean()
    });
    std::fs::remove_dir_all(&empty).unwrap();
    assert!(caught.is_err());
}

#[test]
fn every_example_of_the_kit_fixtures() {
    contract::examples(&data::sample_contracts()).assert_clean();
}

/// This program in a pack of its own: the data beside its `tests/`, and no other.
struct Pack(OwnedDir);

impl Pack {
    fn new() -> Self {
        let pack = OwnedDir::new("kit-pack").unwrap();
        for dir in ["contracts", "kit/tests/fixtures", "kit/tests/sample_unit"] {
            let from = match dir.strip_prefix("kit/") {
                Some(dir) => data::kit().join(dir),
                None => data::contracts(),
            };
            copy(&from, &pack.path().join(dir));
        }
        let program = std::env::current_exe().unwrap();
        let packed = pack.path().join("tests/contracts");
        std::fs::create_dir(packed.parent().unwrap()).unwrap();
        // A link where it can be: the program is large.
        if std::fs::hard_link(&program, &packed).is_err() {
            std::fs::copy(&program, &packed).unwrap();
        }
        Self(pack)
    }

    /// Whether its test of the kit's fixtures passes, and what it printed.
    fn run(&self) -> (bool, String) {
        let out = std::process::Command::new(self.0.path().join("tests/contracts"))
            .args(["--exact", "every_example_of_the_kit_fixtures"])
            .current_dir(self.0.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("running 1 test"), "{text}");
        (out.status.success(), text)
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let (path, to) = {
            let entry = entry.unwrap();
            (entry.path(), to.join(entry.file_name()))
        };
        match path.is_dir() {
            true => copy(&path, &to),
            // Not its mode: the files of a pack are read-only.
            false => std::fs::write(&to, std::fs::read(&path).unwrap()).unwrap(),
        }
    }
}

/// From a pack, the tests read the pack alone, and refuse one whose data is not of their
/// build, by the names of its files (hgl-ai#2687).
#[test]
fn a_pack_is_read_whole_or_refused() {
    let pack = Pack::new();
    let (passed, text) = pack.run();
    assert!(passed, "{text}");
    let at = |path: &str| pack.0.path().join(path);
    let schema = "contracts/common/envelope.v1.schema.json";
    std::fs::write(at(schema), "{}").unwrap();
    std::fs::write(at("contracts/common/later.v1.schema.json"), "{}").unwrap();
    std::fs::remove_dir_all(at("kit/tests/fixtures/contracts/echo")).unwrap();
    let (passed, text) = pack.run();
    assert!(!passed, "{text}");
    for wrong in [
        "changed: contracts/common/envelope.v1.schema.json",
        "not of this build: contracts/common/later.v1.schema.json",
        "missing: kit/tests/fixtures/contracts/echo/",
    ] {
        assert!(text.contains(wrong), "{wrong}: {text}");
    }
    std::fs::remove_dir_all(at("contracts")).unwrap();
    let (passed, text) = pack.run();
    assert!(
        !passed && text.contains(&format!("missing: {schema}")),
        "{text}"
    );
}

#[test]
fn a_bad_contract_is_found() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("kit-contracts-{}", hgl_ai_kit::hub::new_id()));
    let put = |name: &str, text: &str| {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    put(
        "u/doc.u.v1.schema.json",
        r#"{"type":"object","additionalProperties":false,"title":"t"}"#,
    );
    put("u/doc.u.v1.examples/ok/1.json", r#"[]"#);
    put(
        "u/doc.u.v2.schema.json",
        r#"{"type":"object","required":["n"]}"#,
    );
    put("u/doc.u.v2.examples/bad/1.json", r#"{"n":1}"#);
    // A message: whole, and of the contract's kind and major version.
    put("u/evt.u.x.v1.schema.json", r#"{"type":"object"}"#);
    put("u/envelope.v1.schema.json", r#"{"type":"object"}"#);
    let env = |kind: &str, v: u32| {
        format!(r#"{{"id":"a","kind":"{kind}","v":{v},"time":"20261218T000000Z","sender":"u"}}"#)
    };
    put(
        "u/evt.u.x.v1.examples/ok/kind.json",
        &format!(r#"{{"env":{},"body":{{}}}}"#, env("evt.u.y", 1)),
    );
    put(
        "u/evt.u.x.v1.examples/ok/major.json",
        &format!(r#"{{"env":{},"body":{{}}}}"#, env("evt.u.x", 2)),
    );
    put(
        "u/evt.u.x.v1.examples/ok/three.json",
        &format!(r#"{{"env":{},"body":{{}},"also":1}}"#, env("evt.u.x", 1)),
    );
    put(
        "u/evt.u.x.v1.examples/bad/whole.json",
        &format!(r#"{{"env":{},"body":{{}}}}"#, env("evt.u.x", 1)),
    );
    let report = contract::examples(std::slice::from_ref(&dir));
    let all = report.findings.join("\n");
    assert!(all.contains("\"title\" is not an allowed word"), "{all}");
    assert!(
        all.contains("additionalProperties takes a schema, never false"),
        "{all}"
    );
    assert!(
        all.contains("doc.u.v1 needs an ok and a bad example"),
        "{all}"
    );
    assert!(all.contains("ok/1.json: /: not of type"), "{all}");
    assert!(all.contains("bad/1.json: passes"), "{all}");
    assert!(
        all.contains("ok/kind.json: env.kind \"evt.u.y\" is not evt.u.x"),
        "{all}"
    );
    assert!(all.contains("ok/major.json: env.v is not 1"), "{all}");
    assert!(
        all.contains("ok/three.json: a message of evt.u.x.v1 is"),
        "{all}"
    );
    assert!(all.contains("bad/whole.json: passes"), "{all}");
    std::fs::remove_dir_all(dir).unwrap();
}

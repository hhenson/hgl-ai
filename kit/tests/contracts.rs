//! Checks every example under `contracts/` against its schema. The gate script runs it.

use std::path::{Path, PathBuf};

use hgl_ai_kit::testing::contract;

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn every_example_under_contracts() {
    let root = manifest().join("../contracts");
    // hgl-ai#2382 adds contracts/; until it lands there is nothing to check.
    if !root.is_dir() {
        eprintln!(
            "SKIPPED: {} does not exist yet (hgl-ai#2382)",
            root.display()
        );
        return;
    }
    contract::examples(&[root]).assert_clean();
}

#[test]
fn every_example_of_the_kit_fixtures() {
    contract::examples(&[manifest().join("tests/fixtures/contracts")]).assert_clean();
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
    std::fs::remove_dir_all(dir).unwrap();
}

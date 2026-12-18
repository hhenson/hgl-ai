#![cfg(feature = "integration-tests")]

#[path = "support/git.rs"]
mod git;
mod support;

use support::{Fixture, assert_output};

const BASE: &str = "ci/deployment-literals.tsv";
const COMMAND: &str = "deployment-literals";

#[test]
fn rejects_new_classified_literals_and_preserves_occurrence_diagnostics() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "runtime.toml",
        r#"
base = "nats://primary.corp.net:4222"
peer = "PRIMARY.CORP.NET:4222"
owner = "new-owner"
recipient = "runner"
model = "vendor/custom"
branch_prefix = "vendor/"
path = "/Users/realuser/state"
address = "10.47.11.24"
port = 9444
host = "git@remote.company.io"
"#,
    );
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "runtime.toml:2: new host literal 'primary.corp.net:4222' (2 occurrence(s))",
            "new owner literal 'new-owner'",
            "new seat literal 'runner'",
            "new model literal 'vendor/custom'",
            "new branch literal 'vendor/'",
            "new home literal '/Users/realuser/state'",
            "new address literal '10.47.11.24'",
            "new port literal '9444'",
            "remote.company.io",
        ],
    );
}

#[test]
fn baseline_inventory_reports_duplicate_invalid_rising_and_stale_rows() {
    let repo = Fixture::new();
    repo.init();
    let row = "runtime.toml\tnew-owner\t1\tprotocol\tfixture";
    repo.write(BASE, &format!("{row}\n{row}\n"));
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        2,
        &["duplicate entries: [('runtime.toml', 'new-owner')]"],
    );
    repo.write(BASE, "runtime.toml\tnew-owner\t1\tinvented\tfixture\n");
    assert_output(
        repo.check(COMMAND, &[]),
        2,
        &["empty field or invalid disposition"],
    );
    repo.write(BASE, &format!("{row}\n"));
    repo.write("runtime.toml", "owner = 'new-owner'\nowner = 'new-owner'\n");
    repo.stage();
    assert_output(
        repo.check(COMMAND, &["--inventory"]),
        1,
        &[
            row,
            "expected 1, found 2; additional occurrences are rejected",
        ],
    );
    repo.write("runtime.toml", "owner = 'new-owner'\n");
    assert_output(repo.check(COMMAND, &[]), 0, &["1 protocol"]);
    repo.write("runtime.toml", "");
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["expected 1, found 0; delete or reconcile"],
    );
}

#[test]
fn generated_uses_source_or_provenance_and_matches_case_insensitively() {
    let repo = Fixture::new();
    repo.init();
    let generated = "crates/console/web/dist/app.js";
    repo.write(generated, "const x = 'https://Configured.corp.net/'");
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "generated authority literal 'configured.corp.net' has no first-party source or reviewed provenance",
        ],
    );
    repo.write(
        BASE,
        "crates/console/web/dist/\tconfigured.corp.net\t1\tprovenance\tfixture\n",
    );
    repo.stage();
    assert_output(repo.check(COMMAND, &[]), 0, &["1 generated"]);
    repo.write(
        generated,
        "const x = 'https://Configured.corp.net/ https://configured.CORP.net/'",
    );
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["generated baseline 'configured.corp.net': expected 1, found 2"],
    );
    repo.write(
        BASE,
        "crates/console/web/src/app.ts\tconfigured.corp.net\t1\tprotocol\tfixture\n",
    );
    repo.write(
        "crates/console/web/src/app.ts",
        "const x = 'https://configured.corp.net/'",
    );
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        0,
        &["deployment-literal guard: pass"],
    );
}

#[test]
fn scopes_out_test_fixtures_but_counts_source_embeds_and_real_homes() {
    let repo = Fixture::new();
    repo.init();
    repo.write("examples/config.toml", "owner = 'new-owner'\n");
    repo.write(
        "crates/demo/src/lib.rs",
        r###"
#[cfg(all(unix, test))]
fn test() {
    let fake = r#"nats://test.corp.net #[ ] }"#;
}
const PROD: &str = r#"https://runtime.corp.net"#;
const SYNTHETIC: &str = "https://demo.example.net 192.0.2.55 /Users/example/cache";
const REAL: &str = "/Users/actual/${project}/cache";
const WINDOWS: &str = "C:\\Users\\actual\\project";
"###,
    );
    repo.stage();
    let (_, stderr) = assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "runtime.corp.net",
            "/Users/actual/${project}/cache",
            "C:\\\\Users\\\\actual\\\\project",
        ],
    );
    for skipped in [
        "new-owner",
        "test.corp.net",
        "192.0.2.55",
        "demo.example.net",
        "/Users/example/cache",
    ] {
        assert!(!stderr.contains(skipped), "{stderr}");
    }
}

#[test]
fn scopes_out_contract_examples_and_the_json_schema_meta_schema() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "contracts/demo/doc.demo.v1.examples/ok/seat.json",
        "{\"seat\": \"w3\", \"owner\": \"new-owner\"}\n",
    );
    repo.write(
        "contracts/demo/doc.demo.v1.schema.json",
        r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://json-schema.org/draft/2020-12/demo",
  "examples": "https://runtime.corp.net/new-owner/x"
}
"#,
    );
    repo.stage();
    let (_, stderr) = assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "contracts/demo/doc.demo.v1.schema.json:3: new authority literal 'json-schema.org' (1 occurrence(s))",
            "contracts/demo/doc.demo.v1.schema.json:4: new authority literal 'runtime.corp.net'",
            "new owner literal 'new-owner'",
        ],
    );
    assert!(!stderr.contains(":2:"), "{stderr}");
    assert!(!stderr.contains("examples/ok"), "{stderr}");
    assert!(!stderr.contains("'w3'"), "{stderr}");
}

#[test]
fn production_scripts_and_retired_audit_literals_are_still_selected() {
    let repo = Fixture::new();
    repo.init();
    repo.write("ci/runner.sh", "repo='hgraph'\n");
    repo.write("containers/build.py", "owner = 'new-owner'\n");
    repo.stage();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &[
            "ci/runner.sh:1: new repository literal 'hgraph'",
            "containers/build.py:1: new owner literal 'new-owner'",
        ],
    );
}

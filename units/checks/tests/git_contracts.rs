//! The contracts command in git fixtures (integration tier): the base is a commit, the
//! change is read with git's own diff. v2's `validates_move_and_split_origins_for_tier_three`
//! (crates/ci/tests/structure.rs), adapted: a moved file is a gone file and a new one.

mod support;

use support::{Fixture, assert_output};

const ID: &str = "contracts/demo/evt.demo.done.v1";

fn schema(extra: &str) -> String {
    format!(
        r#"{{"type":"object","required":["id"],"properties":{{"id":{{"type":"string"}}{extra}}}}}"#
    )
}

/// A `main` with one contract, and a branch from it.
fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.init();
    repo.write(&format!("{ID}.schema.json"), &schema(""));
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"a"}"#);
    repo.write(&format!("{ID}.examples/bad/one.json"), "{}");
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    repo
}

/// New files are staged first: the checkout is git's tracked files.
fn run(repo: &Fixture, code: i32, fragments: &[&str]) {
    repo.stage();
    assert_output(
        repo.check("contracts", &["--base", "main"]),
        code,
        fragments,
    );
}

#[test]
fn a_change_that_only_grows_passes_and_a_loss_is_refused() {
    let repo = repo();
    run(&repo, 0, &["contracts: pass"]);
    repo.write(
        &format!("{ID}.schema.json"),
        &schema(r#","note":{"type":"string"}"#),
    );
    run(&repo, 3, &["no-example"]);
    repo.write(
        &format!("{ID}.examples/ok/two.json"),
        r#"{"id":"a","note":"x"}"#,
    );
    run(&repo, 0, &["contracts: pass"]);
    repo.write(
        &format!("{ID}.schema.json"),
        &schema("").replace(r#""id":{"type":"string"}"#, ""),
    );
    run(&repo, 3, &["field-removed"]);
}

#[test]
fn an_example_that_is_edited_or_moved_is_refused() {
    let repo = repo();
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"b"}"#);
    run(&repo, 3, &["example-changed"]);
    repo.git(&["checkout", "--", "."]);
    repo.stage();
    repo.git(&[
        "mv",
        &format!("{ID}.examples/ok/one.json"),
        &format!("{ID}.examples/ok/renamed.json"),
    ]);
    run(&repo, 3, &["example-changed"]);
}

#[test]
fn a_major_version_goes_only_when_no_unit_names_it() {
    let repo = Fixture::new();
    repo.init();
    repo.write(&format!("{ID}.schema.json"), &schema(""));
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"a"}"#);
    repo.write(&format!("{ID}.examples/bad/one.json"), "{}");
    repo.write(
        "units/tree/unit.toml",
        "name = \"tree\"\njob = \"x\"\nplatforms = []\nconsumes = [\"evt.demo.done.v1\"]\n",
    );
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    repo.git(&["rm", "-rq", "contracts/demo"]);
    run(&repo, 3, &["version-in-use"]);
    repo.write(
        "units/tree/unit.toml",
        "name = \"tree\"\njob = \"x\"\nplatforms = []\n",
    );
    run(&repo, 0, &["contracts: pass"]);
}

#[test]
fn a_file_that_is_not_json_is_found_without_a_base() {
    let repo = repo();
    repo.write(&format!("{ID}.examples/bad/two.json"), "{");
    repo.stage();
    assert_output(repo.check("contracts", &[]), 3, &["not-json"]);
}

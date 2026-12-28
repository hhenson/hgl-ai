//! The contracts command in git fixtures (integration tier): the base is a commit, the
//! change is read with git's own diff. v2's `validates_move_and_split_origins_for_tier_three`
//! (crates/ci/tests/structure.rs), adapted: a moved file is a gone file and a new one.

#[path = "../tests/support/mod.rs"]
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

/// A contract that is deleted while a kept one takes its place at the kept path: whatever
/// git shows for it (a rename onto the path, a change), the kept schema and example are
/// still compared with the base's, content for content.
#[test]
fn a_kept_file_that_takes_the_place_of_a_deleted_one_is_still_compared() {
    let repo = Fixture::new();
    repo.init();
    let old = "contracts/demo/evt.demo.old.v1";
    let wide = r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"n":{"type":"integer"},"m":{"type":"integer"}}}"#;
    repo.write(&format!("{old}.schema.json"), wide);
    repo.write(&format!("{old}.examples/ok/one.json"), r#"{"id":"a"}"#);
    repo.write(&format!("{old}.examples/bad/one.json"), "{}");
    repo.write(&format!("{ID}.schema.json"), wide);
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"b"}"#);
    repo.write(&format!("{ID}.examples/bad/one.json"), "{}");
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    // The old contract goes (no unit names it); the kept one loses a field and its example
    // is changed to what the deleted one had.
    for file in ["schema", "examples/ok/one", "examples/bad/one"] {
        let name = if file == "schema" {
            format!("{old}.schema.json")
        } else {
            format!("{old}.{file}.json")
        };
        std::fs::remove_file(repo.root().join(name)).unwrap();
    }
    repo.write(
        &format!("{ID}.schema.json"),
        &wide.replace(r#","m":{"type":"integer"}"#, ""),
    );
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"a"}"#);
    run(&repo, 3, &["field-removed", "example-changed"]);
}

/// A base blob that git lists and cannot read is no absence: the check could not judge.
#[test]
fn an_unreadable_base_blob_is_no_pass() {
    let repo = repo();
    let blob = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", &format!("main:{ID}.schema.json")])
            .current_dir(repo.root())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    repo.write(
        &format!("{ID}.schema.json"),
        &schema(r#","note":{"type":"string"}"#),
    );
    repo.stage();
    let object = repo
        .root()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    // Loose objects may be read-only on Windows. Take it out of the object store.
    std::fs::rename(&object, repo.root().join(".git/removed-blob")).unwrap();
    assert_output(
        repo.check("contracts", &["--base", "main"]),
        1,
        &["cat-file"],
    );
}

/// A schema that becomes a link is a change, not the text it points to.
#[cfg(unix)]
#[test]
fn a_schema_replaced_by_a_link_to_the_same_text_is_refused() {
    let repo = repo();
    let path = format!("{ID}.schema.json");
    repo.write("elsewhere.json", &schema(""));
    std::fs::remove_file(repo.root().join(&path)).unwrap();
    std::os::unix::fs::symlink(repo.root().join("elsewhere.json"), repo.root().join(&path))
        .unwrap();
    repo.stage();
    let out = repo.check("contracts", &["--base", "main"]);
    assert_ne!(out.status.code(), Some(0), "{out:?}");
}

#[cfg(unix)]
#[test]
fn a_tracked_symlink_cannot_hide_an_old_field_from_one_of() {
    for destination in ["target.v1.schema.json", "true"] {
        check_one_of_with_link(|repo, caller| {
            repo.write(caller, r#"{"$ref":"alias","required":["b"]}"#);
            // The link text can itself parse as JSON.
            if destination == "true" {
                repo.write("contracts/demo/true", r#"{"$ref":"target.v1.schema.json"}"#);
            }
            std::os::unix::fs::symlink(destination, repo.root().join("contracts/demo/alias"))
                .unwrap();
        });
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_at_a_schema_root_disables_the_one_of_exception() {
    check_one_of_with_link(|repo, caller| {
        repo.write(
            "contracts/demo/true",
            r#"{"$ref":"target.v1.schema.json","required":["b"]}"#,
        );
        std::os::unix::fs::symlink("true", repo.root().join(caller)).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn a_symlink_before_a_parent_component_disables_the_one_of_exception() {
    check_one_of_with_link(|repo, caller| {
        repo.write(caller, r#"{"$ref":"alias/../entry","required":["b"]}"#);
        repo.write("contracts/demo/sub/dir/keep", "");
        repo.write("contracts/demo/entry", "{}");
        repo.write(
            "contracts/demo/sub/entry",
            r#"{"$ref":"../target.v1.schema.json"}"#,
        );
        std::os::unix::fs::symlink("sub/dir", repo.root().join("contracts/demo/alias")).unwrap();
    });
}

/// The base has no link: the change redirects the file that the caller refers to.
#[cfg(unix)]
#[test]
fn a_changed_alias_cannot_hide_an_old_field_from_one_of() {
    use std::{fs, os::unix::fs::symlink};

    let alias = "contracts/demo/alias";
    let write_caller = |repo: &Fixture, caller: &str| {
        repo.write(caller, r#"{"$ref":"alias","required":["b"]}"#);
        repo.write(alias, r#"{"type":"object","properties":{"a":{}}}"#);
    };
    check_one_of(write_caller, |repo| {
        repo.write(alias, r#"{"$ref":"target.v1.schema.json"}"#);
    });
    check_one_of(write_caller, |repo| {
        let alias = repo.root().join(alias);
        fs::remove_file(&alias).unwrap();
        symlink("target.v1.schema.json", alias).unwrap();
    });
    // A directory on the way that becomes a link: the file at the plain path stays.
    check_one_of(
        |repo, caller| {
            repo.write(caller, r#"{"$ref":"alias/../entry","required":["b"]}"#);
            repo.write("contracts/demo/alias/keep", "");
            repo.write("contracts/demo/entry", "{}");
            repo.write("contracts/demo/sub/dir/keep", "");
            repo.write(
                "contracts/demo/sub/entry",
                r#"{"$ref":"../target.v1.schema.json"}"#,
            );
        },
        |repo| {
            let alias = repo.root().join(alias);
            fs::remove_dir_all(&alias).unwrap();
            symlink("sub/dir", alias).unwrap();
        },
    );
}

#[cfg(unix)]
fn check_one_of_with_link(write_caller: impl FnOnce(&Fixture, &str)) {
    check_one_of(write_caller, |_| {});
}

/// `redirect` is a part of the change, before the target grows.
#[cfg(unix)]
fn check_one_of(write_caller: impl FnOnce(&Fixture, &str), redirect: impl FnOnce(&Fixture)) {
    use hgl_ai_kit::testing::schema::Schemas;
    use serde_json::json;

    let repo = Fixture::new();
    repo.init();
    let target = "contracts/demo/target.v1.schema.json";
    let caller = "contracts/demo/caller.v1.schema.json";
    repo.write(target, r#"{"type":"object","properties":{"a":{}}}"#);
    repo.write("contracts/demo/target.v1.examples/ok/one.json", "{}");
    repo.write("contracts/demo/target.v1.examples/bad/one.json", "1");
    write_caller(&repo, caller);
    repo.write(
        "contracts/demo/caller.v1.examples/ok/one.json",
        r#"{"b":"y"}"#,
    );
    repo.write("contracts/demo/caller.v1.examples/bad/one.json", "{}");
    repo.commit();
    let validate_old_value = || {
        Schemas::new(&[repo.root().join("contracts")])
            .validate(&repo.root().join(caller), &json!({"a": "x", "b": "y"}))
    };
    assert_eq!(validate_old_value(), Vec::<String>::new());

    repo.git(&["checkout", "-q", "-b", "change"]);
    redirect(&repo);
    repo.write(
        "contracts/demo/target.v1.examples/ok/two.json",
        r#"{"b":"y"}"#,
    );
    // Ordinary property growth still passes.
    repo.write(target, r#"{"type":"object","properties":{"a":{},"b":{}}}"#);
    run(&repo, 0, &["contracts: pass"]);
    repo.write(
        target,
        r#"{"type":"object","properties":{"a":{},"b":{}},"oneOf":[{},{"required":["a","b"]}]}"#,
    );
    assert_eq!(
        validate_old_value(),
        ["/: matches 2 of oneOf, not exactly one"]
    );
    run(&repo, 3, &[target, "stricter", "oneOf"]);
}

#[test]
fn a_kept_caller_prevents_removing_its_unlisted_payload() {
    check_payload_removal(".schema.json", |_| {});
    check_payload_removal("", |_| {});
}

#[test]
fn a_changed_alias_spelling_uses_the_platforms_traversal_rules() {
    let repo = Fixture::new();
    repo.init();
    let alias = "contracts/demo/alias";
    let payload = "contracts/demo/payload";
    write_reference(&repo, "alias");
    repo.write(alias, r#"{"$ref":"payload"}"#);
    repo.write(payload, r#"{"type":"string"}"#);
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    repo.write(alias, r#"{"$ref":"sub/../payload"}"#);
    run(&repo, 0, &["contracts: pass"]);
    repo.git(&["rm", "-q", payload]);
    if cfg!(windows) {
        run(&repo, 3, &[alias, "version-in-use", payload]);
    } else {
        // The new spelling on Unix needs a real subdirectory.
        run(&repo, 0, &["contracts: pass"]);
    }
}

#[test]
fn an_already_broken_reference_does_not_prevent_removing_an_unused_file() {
    use hgl_ai_kit::testing::schema::Schemas;
    use serde_json::json;

    let schema = r#"{"type":"string"}"#;
    for (intermediate_is_directory, payload_text, valid_in_base) in [
        // Windows folds a canceled directory before looking it up.
        (false, schema, cfg!(windows)),
        (true, schema, true),
        (true, "legacy notes", false),
    ] {
        let repo = Fixture::new();
        repo.init();
        let caller = "contracts/demo/caller.v1.schema.json";
        let payload = "contracts/demo/payload";
        repo.write(caller, r#"{"$ref":"sub/../payload"}"#);
        repo.write("contracts/demo/caller.v1.examples/ok/one.json", r#""one""#);
        repo.write("contracts/demo/caller.v1.examples/bad/one.json", "1");
        repo.write(payload, payload_text);
        if intermediate_is_directory {
            repo.write("contracts/demo/sub/keep", "");
        }
        repo.commit();
        repo.git(&["checkout", "-q", "-b", "change"]);

        let validate = || {
            Schemas::new(&[repo.root().join("contracts")])
                .validate(&repo.root().join(caller), &json!("one"))
        };
        assert_eq!(validate().is_empty(), valid_in_base);
        repo.git(&["rm", "-q", payload]);
        assert!(!validate().is_empty());
        if valid_in_base {
            run(&repo, 3, &[caller, "version-in-use", payload]);
        }
        if intermediate_is_directory {
            repo.git(&["rm", "-q", "contracts/demo/sub/keep"]);
            assert!(!repo.root().join("contracts/demo/sub").exists());
            assert!(!validate().is_empty());
        }
        if valid_in_base {
            run(&repo, 3, &[caller, "version-in-use", payload]);
        } else {
            run(&repo, 0, &["contracts: pass"]);
        }
    }
}

#[cfg(unix)]
#[test]
fn an_unrelated_symlink_does_not_hide_a_removed_payload() {
    check_payload_removal(".schema.json", |repo| {
        repo.write("contracts/demo/plain", "{}");
        std::os::unix::fs::symlink("plain", repo.root().join("contracts/demo/link")).unwrap();
    });
}

/// The caller and its links stay; only the file that they lead to goes.
#[cfg(unix)]
#[test]
fn a_kept_symlink_does_not_hide_a_removed_payload() {
    use hgl_ai_kit::testing::schema::Schemas;
    use serde_json::json;

    let caller = "contracts/demo/caller.v1.schema.json";
    let middle = "contracts/demo/sub/middle";
    // The caller's reference, the links (path, text), the payload and who refers to it.
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, &'a str);
    let cases: [Case; 5] = [
        ("alias", &[("alias", "payload")], "payload", caller),
        (
            "alias",
            &[("alias", "second"), ("second", "./payload")],
            "payload",
            caller,
        ),
        // The directory goes with its only file.
        (
            "alias/payload",
            &[("alias", "store")],
            "store/payload",
            caller,
        ),
        // The parent of a link's target, not of the link.
        (
            "alias/../payload",
            &[("alias", "sub/dir")],
            "sub/payload",
            caller,
        ),
        // A file that a link leads to refers from its own directory.
        ("alias", &[("alias", "sub/middle")], "sub/payload", middle),
    ];
    for (reference, links, payload, referrer) in cases {
        let repo = Fixture::new();
        repo.init();
        let payload = format!("contracts/demo/{payload}");
        write_reference(&repo, reference);
        repo.write("contracts/demo/sub/dir/keep", "");
        repo.write(middle, r#"{"$ref":"payload"}"#);
        repo.write("contracts/demo/unused", r#"{"type":"string"}"#);
        repo.write(&payload, r#"{"type":"string"}"#);
        for (link, text) in links {
            let link = repo.root().join("contracts/demo").join(link);
            std::os::unix::fs::symlink(text, link).unwrap();
        }
        repo.commit();
        repo.git(&["checkout", "-q", "-b", "change"]);

        let validate = || {
            Schemas::new(&[repo.root().join("contracts")])
                .validate(&repo.root().join(caller), &json!("one"))
        };
        assert_eq!(validate(), Vec::<String>::new(), "{reference}");
        repo.git(&["rm", "-q", "contracts/demo/unused"]);
        assert_eq!(validate(), Vec::<String>::new(), "{reference}");
        run(&repo, 0, &["contracts: pass"]);
        repo.git(&["rm", "-q", &payload]);
        assert_eq!(validate().len(), 1, "{reference}");
        run(&repo, 3, &[referrer, "version-in-use", &payload]);
    }
}

/// A caller of the contract file `reference`, with its examples.
fn write_reference(repo: &Fixture, reference: &str) {
    let caller = "contracts/demo/caller.v1";
    repo.write(
        &format!("{caller}.schema.json"),
        &serde_json::json!({"$ref": reference}).to_string(),
    );
    repo.write(&format!("{caller}.examples/ok/one.json"), r#""one""#);
    repo.write(&format!("{caller}.examples/bad/one.json"), "1");
}

/// Git ignores a link that takes the place of the removed file, or of its directory: the
/// same tracked files give the same finding with it and without it.
#[cfg(unix)]
#[test]
fn an_ignored_symlink_does_not_hide_a_removed_payload() {
    use std::os::unix::fs::symlink;

    // The caller's reference, the text of `alias`, the payload, the ignored link and its text.
    for (reference, alias, payload, local, text) in [
        ("alias", "payload", "payload", "payload", "other"),
        ("payload", "other", "payload", "payload", "other"),
        ("alias", "store/payload", "store/payload", "store", "kept"),
        ("alias/../payload", "sub/dir", "sub/payload", "sub", "kept"),
    ] {
        for with_local in [false, true] {
            let repo = Fixture::new();
            repo.init();
            let demo = repo.root().join("contracts/demo");
            let payload = format!("contracts/demo/{payload}");
            write_reference(&repo, reference);
            for file in ["other", "kept/payload", "kept/dir/keep"] {
                repo.write(&format!("contracts/demo/{file}"), r#"{"type":"string"}"#);
            }
            repo.write(&payload, r#"{"type":"string"}"#);
            if alias == "sub/dir" {
                repo.write("contracts/demo/sub/dir/keep", "");
            }
            symlink(alias, demo.join("alias")).unwrap();
            repo.commit();
            repo.git(&["checkout", "-q", "-b", "change"]);
            run(&repo, 0, &["contracts: pass"]);

            // Of `sub`, the directory goes too.
            if alias == "sub/dir" {
                repo.git(&["rm", "-q", "contracts/demo/sub/dir/keep"]);
            }
            repo.git(&["rm", "-q", &payload]);
            if with_local {
                let ignored = format!("/contracts/demo/{local}\n");
                std::fs::write(repo.root().join(".git/info/exclude"), ignored).unwrap();
                symlink(text, demo.join(local)).unwrap();
            }
            run(
                &repo,
                3,
                &["caller.v1.schema.json", "version-in-use", &payload],
            );
        }
    }
}

/// A link that takes the place of a tracked file and is not staged: its text is not read as
/// that file's schema, also where it is one.
#[cfg(unix)]
#[test]
fn an_unstaged_symlink_text_is_no_schema() {
    use hgl_ai_kit::testing::schema::Schemas;
    use serde_json::json;

    let repo = Fixture::new();
    repo.init();
    let text = r#"{"$ref":"payload"}"#;
    write_reference(&repo, "alias");
    for file in ["alias", "payload", text] {
        repo.write(&format!("contracts/demo/{file}"), r#"{"type":"string"}"#);
    }
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    repo.git(&["rm", "-q", "contracts/demo/payload"]);
    let alias = repo.root().join("contracts/demo/alias");
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(text, &alias).unwrap();

    let caller = repo.root().join("contracts/demo/caller.v1.schema.json");
    let errors = Schemas::new(&[repo.root().join("contracts")]).validate(&caller, &json!("one"));
    assert_eq!(errors, Vec::<String>::new());
    assert_output(
        repo.check("contracts", &["--base", "main"]),
        0,
        &["contracts: pass"],
    );
    // `run` stages the link.
    run(&repo, 0, &["contracts: pass"]);
}

/// A link's text that is not UTF-8 names no other file, also not the one that it is shown as.
#[cfg(target_os = "linux")]
#[test]
fn a_symlink_text_that_is_not_utf8_is_no_reference_to_a_removed_file() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let repo = Fixture::new();
    repo.init();
    let unused = "contracts/demo/bad-\u{fffd}";
    write_reference(&repo, "alias");
    repo.write(unused, r#"{"type":"string"}"#);
    std::os::unix::fs::symlink(
        OsStr::from_bytes(b"bad-\xff"),
        repo.root().join("contracts/demo/alias"),
    )
    .unwrap();
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    repo.git(&["rm", "-q", unused]);
    run(&repo, 0, &["contracts: pass"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_name_does_not_mask_a_removed_symlink_payload() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, os::unix::fs::symlink};

    for neighbor_is_link in [false, true] {
        let repo = Fixture::new();
        repo.init();
        let caller = "contracts/demo/caller.v1.schema.json";
        let payload = "contracts/demo/bad-\u{fffd}";
        write_reference(&repo, "alias");
        repo.write(payload, r#"{"type":"string"}"#);
        let demo = repo.root().join("contracts/demo");
        symlink("bad-\u{fffd}", demo.join("alias")).unwrap();
        let neighbor = demo.join(OsStr::from_bytes(b"bad-\xff"));
        if neighbor_is_link {
            symlink("alias", neighbor).unwrap();
        } else {
            fs::write(neighbor, r#"{"type":"string"}"#).unwrap();
        }
        repo.commit();
        repo.git(&["checkout", "-q", "-b", "change"]);

        run(&repo, 0, &["contracts: pass"]);
        repo.git(&["rm", "-q", payload]);
        run(&repo, 3, &[caller, "version-in-use", payload]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_dangling_symlink_does_not_make_a_non_utf8_neighbor_required() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, os::unix::fs::symlink};

    let repo = Fixture::new();
    repo.init();
    write_reference(&repo, "alias");
    let demo = repo.root().join("contracts/demo");
    symlink("bad-\u{fffd}", demo.join("alias")).unwrap();
    let neighbor = demo.join(OsStr::from_bytes(b"bad-\xff"));
    fs::write(&neighbor, r#"{"type":"string"}"#).unwrap();
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);

    fs::remove_file(neighbor).unwrap();
    run(&repo, 0, &["contracts: pass"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_contract_schema_with_a_non_utf8_name_is_reported() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

    let repo = repo();
    let schema = OsStr::from_bytes(b"contracts/demo/bad-\xff.schema.json");
    fs::write(repo.root().join(schema), "{").unwrap();
    repo.stage();
    assert_output(
        repo.check("contracts", &[]),
        3,
        &["not-json", r"contracts/demo/bad-\xff.schema.json"],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_example_cannot_be_removed_from_a_retained_contract() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

    let repo = Fixture::new();
    repo.init();
    repo.write(&format!("{ID}.schema.json"), &schema(""));
    repo.write(
        &format!("{ID}.examples/ok/bad-\u{fffd}.json"),
        r#"{"id":"a"}"#,
    );
    repo.write(&format!("{ID}.examples/bad/one.json"), "{}");
    let dir = repo.root().join(format!("{ID}.examples/ok"));
    let raw_example = dir.join(OsStr::from_bytes(b"bad-\xff.json"));
    fs::write(&raw_example, r#"{"id":"a"}"#).unwrap();
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);

    fs::remove_file(raw_example).unwrap();
    run(
        &repo,
        3,
        &[
            "example-changed",
            &format!(r"{ID}.examples/ok/bad-\xff.json"),
        ],
    );
}

/// A link out of the contracts is not followed, and a cycle of links ends.
#[cfg(unix)]
#[test]
fn a_symlink_that_leads_to_no_contract_file_is_no_reference_to_a_removed_one() {
    for text in ["../../notes", "alias"] {
        let repo = Fixture::new();
        repo.init();
        write_reference(&repo, "alias");
        repo.write("contracts/demo/notes", r#"{"type":"string"}"#);
        repo.write("notes", r#"{"type":"string"}"#);
        std::os::unix::fs::symlink(text, repo.root().join("contracts/demo/alias")).unwrap();
        repo.commit();
        repo.git(&["checkout", "-q", "-b", "change"]);
        repo.git(&["rm", "-q", "contracts/demo/notes", "notes"]);
        run(&repo, 0, &["contracts: pass"]);
    }
}

fn state_alias(reference: &str, setup: impl FnOnce(&Fixture)) -> (Fixture, &'static str) {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "contracts/demo/state",
        r#"{"type":"object","description":"Level: the task's."}"#,
    );
    setup(&repo);
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);
    let event = "contracts/demo/evt.demo.snapshot.v1.schema.json";
    repo.write(event, &serde_json::json!({"$ref": reference}).to_string());
    repo.write(
        "contracts/demo/evt.demo.snapshot.v1.examples/ok/one.json",
        "{}",
    );
    repo.write(
        "contracts/demo/evt.demo.snapshot.v1.examples/bad/one.json",
        "1",
    );
    run(&repo, 3, &[event, "must declare"]);
    (repo, event)
}

#[cfg(windows)]
#[test]
fn a_canceled_junction_does_not_hide_a_state_alias() {
    let (repo, event) = state_alias("sub/../state", |_| {});
    // Leave the index unchanged. Only the canceled component differs on disk.
    repo.write("contracts/demo/store/handoff.v1.schema.json", "{}");
    let junction = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J", "sub", "store"])
        .current_dir(repo.root().join("contracts/demo"))
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    let check = || repo.check("contracts", &["--base", "main"]);
    assert_output(check(), 3, &[event, "must declare"]);
    // A surviving junction must still be refused before even a known state name.
    repo.write(event, r#"{"$ref":"sub/handoff.v1.schema.json"}"#);
    assert_output(check(), 0, &["contracts: pass"]);
}

#[cfg(unix)]
#[test]
fn an_unrelated_symlink_does_not_hide_a_state_alias() {
    let (repo, event) = state_alias("state", |repo| {
        repo.write("contracts/demo/plain", "{}");
        std::os::unix::fs::symlink("plain", repo.root().join("contracts/demo/link")).unwrap();
    });
    repo.write(
        event,
        r#"{"$ref":"state","description":"Level: the task's."}"#,
    );
    run(&repo, 0, &["contracts: pass"]);
}

fn check_payload_removal(suffix: &str, setup: impl FnOnce(&Fixture)) {
    use hgl_ai_kit::testing::schema::Schemas;
    use serde_json::json;

    let repo = Fixture::new();
    repo.init();
    let caller = "contracts/demo/caller.v1.schema.json";
    let payload_file = format!("payload.v1{suffix}");
    let payload = format!("contracts/demo/{payload_file}");
    let unused = format!("contracts/demo/unused.v1{suffix}");
    repo.write(
        caller,
        &json!({
            "type": "object",
            "required": ["payload"],
            "properties": {"payload": {"$ref": payload_file}},
        })
        .to_string(),
    );
    repo.write(
        "contracts/demo/caller.v1.examples/ok/one.json",
        r#"{"payload":"one"}"#,
    );
    repo.write("contracts/demo/caller.v1.examples/bad/one.json", "{}");
    for path in [&payload, &unused] {
        repo.write(path, r#"{"type":"string"}"#);
    }
    if !suffix.is_empty() {
        for id in ["contracts/demo/payload.v1", "contracts/demo/unused.v1"] {
            repo.write(&format!("{id}.examples/ok/one.json"), r#""one""#);
            repo.write(&format!("{id}.examples/bad/one.json"), "1");
        }
    }
    repo.write("units/tree/unit.toml", "consumes = [\"caller.v1\"]\n");
    setup(&repo);
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);

    let validate = || {
        Schemas::new(&[repo.root().join("contracts")])
            .validate(&repo.root().join(caller), &json!({"payload": "one"}))
    };
    assert!(validate().is_empty());
    let remove = |file: &str, examples: &str| {
        let mut args = vec!["rm", "-rq", file];
        if !suffix.is_empty() {
            args.push(examples);
        }
        repo.git(&args);
    };
    remove(&unused, "contracts/demo/unused.v1.examples");
    assert!(validate().is_empty());
    run(&repo, 0, &["contracts: pass"]);
    remove(&payload, "contracts/demo/payload.v1.examples");
    let errors = validate();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains(payload_file.as_str()), "{errors:?}");
    run(&repo, 3, &[caller, "version-in-use", &payload]);
}

#[test]
fn leading_checks_group_matches_direct_for_contracts() {
    let repo = repo();
    repo.assert_both_forms(
        "contracts",
        &["--base", "main", "--json"],
        0,
        &["\"findings\":[]"],
    );
    repo.write(
        &format!("{ID}.schema.json"),
        &schema("").replace(r#""id":{"type":"string"}"#, ""),
    );
    repo.stage();
    repo.assert_both_forms(
        "contracts",
        &["--base", "main", "--json"],
        3,
        &["field-removed", &format!("{ID}.schema.json")],
    );
}

#[test]
fn level_rule_checks_malformed_removed_and_new_state_schemas() {
    let repo = Fixture::new();
    repo.init();
    let prefix = r#"{"description":"State. Level: the task's.","#;
    let with_level = schema("").replacen('{', prefix, 1);
    repo.write(&format!("{ID}.schema.json"), &with_level);
    repo.write(&format!("{ID}.examples/ok/one.json"), r#"{"id":"a"}"#);
    repo.write(&format!("{ID}.examples/bad/one.json"), "{}");
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "change"]);

    // Malformed Level: is refused with or without --base.
    repo.write(
        &format!("{ID}.schema.json"),
        &with_level.replace("the task's", "unknown"),
    );
    repo.stage();
    assert_output(repo.check("contracts", &[]), 3, &["level"]);
    run(&repo, 3, &["level"]);

    // Dropping an existing Level: against --base is refused.
    repo.write(&format!("{ID}.schema.json"), &schema(""));
    run(&repo, 3, &["level"]);

    // Restoring a valid Level: passes, and a new state contract without Level: is refused.
    repo.write(&format!("{ID}.schema.json"), &with_level);
    let doc = "contracts/demo/doc.demo.task.v1";
    repo.write(&format!("{doc}.schema.json"), &schema(""));
    repo.write(&format!("{doc}.examples/ok/one.json"), r#"{"id":"a"}"#);
    repo.write(&format!("{doc}.examples/bad/one.json"), "{}");
    run(&repo, 3, &["level", &format!("{doc}.schema.json")]);

    repo.write(&format!("{doc}.schema.json"), &with_level);
    run(&repo, 0, &["contracts: pass"]);
}

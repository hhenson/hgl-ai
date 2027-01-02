//! Checks every example under `contracts/` against its schema. The gate script runs it.

use std::path::{Path, PathBuf};

use hgl_ai_kit::contract_check::same;
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::player::{Contracts, ENVELOPE, message_of};

#[path = "../src/testing/data.rs"]
mod data;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/generated_contracts.rs"));
}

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

/// A refused record without its `refusal` that has one value both ways breaks two rules.
/// The schema refuses it, though no example may break two (hgl-ai#2719).
#[test]
fn a_refused_record_with_a_value_both_ways_is_refused_without_its_refusal_too() {
    let root = data::contracts();
    for side in ["before", "after"] {
        let file = format!(
            "common/override-record.v1.examples/bad/refused-{side}-inline-and-in-parts.json"
        );
        let text = std::fs::read(root.join(file)).unwrap();
        let mut record: serde_json::Value = serde_json::from_slice(&text).unwrap();
        for _ in 0..2 {
            let found = contract::check(std::slice::from_ref(&root), "override-record.v1", &record);
            assert!(!found.is_empty(), "{side}");
            let body = record["body"].as_object_mut().unwrap();
            body.remove("refusal");
        }
    }
}

#[test]
fn every_example_of_the_kit_fixtures() {
    contract::examples(&data::sample_contracts()).assert_clean();
}

/// The files of a pack in a directory of its own, without its programs.
fn pack() -> OwnedDir {
    let pack = OwnedDir::new("kit-pack").unwrap();
    for dir in ["contracts", "kit/tests/fixtures", "kit/tests/sample_unit"] {
        let from = match dir.strip_prefix("kit/") {
            Some(dir) => data::kit().join(dir),
            None => data::contracts(),
        };
        copy(&from, &pack.path().join(dir));
    }
    pack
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

const SCHEMA: &str = "contracts/common/envelope.v1.schema.json";

/// Change a file of the pack, add one and remove some: how each is told.
fn spoil(pack: &Path) -> [&'static str; 3] {
    std::fs::write(pack.join(SCHEMA), "{}").unwrap();
    std::fs::write(pack.join("contracts/common/later.v1.schema.json"), "{}").unwrap();
    std::fs::remove_dir_all(pack.join("kit/tests/fixtures/contracts/echo")).unwrap();
    [
        "changed: contracts/common/envelope.v1.schema.json",
        "not of this build: contracts/common/later.v1.schema.json",
        "missing: kit/tests/fixtures/contracts/echo/",
    ]
}

/// A pack is taken whole, and one whose data is not of this build is told by the names of
/// its files (hgl-ai#2687).
#[test]
fn a_pack_that_is_not_of_this_build_is_told_by_its_files() {
    let pack = pack();
    assert_eq!(data::differences(pack.path()), [""; 0]);
    let wrong = spoil(pack.path());
    let found = data::differences(pack.path());
    for (i, wrong) in wrong.iter().enumerate() {
        assert!(found.iter().any(|f| f.starts_with(wrong)), "{i}: {found:?}");
    }
    std::fs::remove_dir_all(pack.path().join("contracts")).unwrap();
    let found = data::differences(pack.path());
    assert!(found.contains(&format!("missing: {SCHEMA}")), "{found:?}");
}

/// The same by this program, run from the pack: a real process.
#[cfg(feature = "integration")]
#[test]
fn a_program_in_a_pack_reads_the_pack_whole_or_refuses_it() {
    let pack = pack();
    let program = std::env::current_exe().unwrap();
    let packed = pack.path().join("tests/contracts");
    std::fs::create_dir(packed.parent().unwrap()).unwrap();
    // A link where it can be: the program is large.
    if std::fs::hard_link(&program, &packed).is_err() {
        std::fs::copy(&program, &packed).unwrap();
    }
    // Whether its test of the kit's fixtures passes, and what it printed.
    let run = || {
        let out = std::process::Command::new(&packed)
            .args(["--exact", "every_example_of_the_kit_fixtures"])
            .current_dir(pack.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("running 1 test"), "{text}");
        (out.status.success(), text)
    };
    let (passed, text) = run();
    assert!(passed, "{text}");
    let wrong = spoil(pack.path());
    let (passed, text) = run();
    assert!(!passed, "{text}");
    for wrong in wrong {
        assert!(text.contains(wrong), "{wrong}: {text}");
    }
    std::fs::remove_dir_all(pack.path().join("contracts")).unwrap();
    let (passed, text) = run();
    assert!(
        !passed && text.contains(&format!("missing: {SCHEMA}")),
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

/// Every `ok` example under `contracts/` reads into its generated type and writes back
/// equal; every `bad` example is refused.
#[test]
fn every_example_reads_into_its_generated_type_and_writes_back_equal() {
    let mut contracts = Contracts::open(&[data::contracts()]).unwrap();
    let ids: Vec<String> = contracts.ids().map(str::to_owned).collect();
    assert!(!ids.is_empty());
    let (mut ok_count, mut bad_count) = (0usize, 0usize);
    let mut failures = Vec::new();
    for id in &ids {
        let (ok, bad) = contracts.examples(id).unwrap();
        let is_msg = message_of(id).is_some();
        for ex in ok {
            ok_count += 1;
            let body = whole_body(&ex.value).unwrap_or(&ex.value);
            match generated::roundtrip(id, body) {
                Ok(written) => {
                    if !same(&written, body) {
                        failures.push(format!(
                            "{}: roundtrip mismatch\n  expected: {body}\n  got:      {written}",
                            ex.file.display()
                        ));
                    }
                }
                Err(refused) => failures.push(format!("{}: refused: {refused}", ex.file.display())),
            }
        }
        for ex in bad {
            bad_count += 1;
            let refused = if is_msg {
                match whole_parts(&ex.value) {
                    Some((env, body)) => {
                        let env_bad =
                            !contracts.check(ENVELOPE, env).is_empty() || !env_matches(id, env);
                        env_bad || generated::roundtrip(id, body).is_err()
                    }
                    None => true,
                }
            } else {
                generated::roundtrip(id, &ex.value).is_err()
            };
            if !refused {
                failures.push(format!("{}: bad example was accepted", ex.file.display()));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failure(s) out of {ok_count} ok and {bad_count} bad:\n{}",
        failures.len(),
        failures
            .iter()
            .take(25)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(ok_count > 0 && bad_count > 0);
}

fn whole_parts(v: &serde_json::Value) -> Option<(&serde_json::Value, &serde_json::Value)> {
    let o = v.as_object().filter(|o| o.len() == 2)?;
    Some((o.get("env")?, o.get("body")?))
}

fn whole_body(v: &serde_json::Value) -> Option<&serde_json::Value> {
    whole_parts(v).map(|(_, body)| body)
}

fn env_matches(id: &str, env: &serde_json::Value) -> bool {
    let Some((kind_of, version)) = message_of(id) else {
        return true;
    };
    let kind_ok = env
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|k| kind_of.fits(k));
    let v_ok = env.get("v").and_then(serde_json::Value::as_u64) == Some(u64::from(version));
    kind_ok && v_ok
}

/// Generated types expose typed open lists, tagged `oneOf` enums, multi-version `read`, and
/// `Draft::of`, while `hgl_ai_kit_gen::contracts` generates only the ids named in `unit.toml`.
#[test]
fn generator_produces_unit_scoped_typed_readers_and_multi_version_enums() {
    use hgl_ai_kit::contract::Open;
    use hgl_ai_kit::{Contract, Doc, Draft, Message, Place, Revision};
    use serde_json::json;

    // 1. Open list (`note.triage.v2` `cause`): known variant and unknown string both roundtrip.
    let triage_known: generated::note_triage_v2::Body =
        hgl_ai_kit::contract::read(&json!({"repo": "demo", "cause": "daily"})).unwrap();
    assert_eq!(
        triage_known.cause,
        Open::Known(generated::note_triage_v2::Cause::Daily)
    );
    let triage_other: generated::note_triage_v2::Body =
        hgl_ai_kit::contract::read(&json!({"repo": "demo", "cause": "custom-future"})).unwrap();
    assert_eq!(triage_other.cause, Open::Other("custom-future".into()));
    let draft = Draft::of(&triage_other);
    assert_eq!(draft.kind, "note.triage");
    assert_eq!(draft.v, 2);
    assert_eq!(draft.body["cause"], json!("custom-future"));

    // 2. Multi-version message enum (`EvtTesterVerdict::read(&Message)`).
    let contracts = Contracts::open(&[data::contracts()]).unwrap();
    let (v2_ok, _) = contracts.examples("evt.tester.verdict.v2").unwrap();
    let (env_v, body_v) = whole_parts(&v2_ok[0].value).unwrap();
    let msg = Message {
        env: serde_json::from_value(env_v.clone()).unwrap(),
        body: body_v.clone(),
        place: Place::new(hgl_ai_kit::hub::EVENTS, 1),
    };
    assert!(matches!(
        generated::EvtTesterVerdict::read(&msg).unwrap(),
        generated::EvtTesterVerdict::V2(_)
    ));
    let mut wrong_kind = msg.clone();
    wrong_kind.env.kind = "evt.other.kind".into();
    wrong_kind.env.v = 99;
    let refused = generated::EvtTesterVerdict::read(&wrong_kind).unwrap_err();
    assert_eq!(refused.faults.len(), 2, "{refused}");

    // 3. Multi-version document enum (`DocStateHost::read(&Doc)`).
    let (host_ok, host_bad) = contracts.examples("doc.state.host.v2").unwrap();
    let created = hgl_ai_kit::clock::parse_stamp("20270101T000000Z").unwrap();
    let doc = Doc {
        name: "doc.state.host.host-a".into(),
        value: host_ok[0].value.clone(),
        revision: Revision(1),
        created,
    };
    assert!(matches!(
        generated::DocStateHost::read(&doc).unwrap(),
        generated::DocStateHost::V2(_)
    ));
    let bad_doc = Doc {
        name: "doc.state.host.host-a".into(),
        value: json!("not-an-object"),
        revision: Revision(2),
        created,
    };
    assert!(generated::DocStateHost::read(&bad_doc).is_err());
    assert!(!host_bad.is_empty());

    // 4. Tagged `oneOf` enum (`evt.watcher.stall.v9` `kind`).
    let (stall_ok, _) = contracts.examples("evt.watcher.stall.v9").unwrap();
    let stall_body = whole_body(&stall_ok[0].value).unwrap();
    let stall: generated::evt_watcher_stall_v9::Body =
        hgl_ai_kit::contract::read(stall_body).unwrap();
    assert_eq!(
        generated::evt_watcher_stall_v9::Body::ID,
        "evt.watcher.stall.v9"
    );
    assert_eq!(
        serde_json::to_value(stall.kind).unwrap(),
        stall_body["kind"]
    );

    // 5. `hgl_ai_kit_gen::contracts` generates ONLY ids named in `unit.toml`.
    let dir = OwnedDir::new("kit-gen-unit").unwrap();
    let unit_toml = dir.path().join("unit.toml");
    let out_dir = dir.path().join("out");
    std::fs::write(
        &unit_toml,
        r#"
name = "sample"
job = "Sample unit."
platforms = ["linux-x86_64"]
provides = ["note.triage.v2"]
consumes = ["evt.tester.verdict.v1", "evt.tester.verdict.v2"]
"#,
    )
    .unwrap();
    hgl_ai_kit_gen::contracts(&unit_toml, &data::contracts(), &out_dir).unwrap();
    let generated_src = std::fs::read_to_string(out_dir.join("contracts.rs")).unwrap();
    assert!(generated_src.contains("pub mod note_triage_v2"));
    assert!(generated_src.contains("pub mod evt_tester_verdict_v1"));
    assert!(generated_src.contains("pub mod evt_tester_verdict_v2"));
    assert!(generated_src.contains("pub enum EvtTesterVerdict"));
    assert!(!generated_src.contains("pub mod evt_tester_verdict_v3"));
    assert!(!generated_src.contains("pub mod doc_rules_v2"));
}

/// Finding 1: multi-version `read` enforces explicit `"v"` tags on documents and tagged value
/// families, dispatches bare `override` on `&Message`, and omits content-fallback `read(&Value)`.
#[test]
fn multi_version_read_respects_explicit_v_tags_and_forbids_content_fallback() {
    use hgl_ai_kit::{Doc, Message, Place, Revision};
    use serde_json::json;

    let contracts = Contracts::open(&[data::contracts()]).unwrap();
    let created = hgl_ai_kit::clock::parse_stamp("20270101T000000Z").unwrap();

    // 1. `doc.builder.build.v7` declares `"v": {"const": 7}`: a bad v7 doc must NOT fall back to v5.
    let bad_v7_path =
        data::contracts().join("builder/doc.builder.build.v7.examples/bad/request-and-event.json");
    let bad_v7: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&bad_v7_path).unwrap()).unwrap();
    let doc_bad_v7 = Doc {
        name: "doc.builder.build.b1".into(),
        value: bad_v7,
        revision: Revision(1),
        created,
    };
    let refused = generated::DocBuilderBuild::read(&doc_bad_v7).unwrap_err();
    assert_eq!(refused.id, "doc.builder.build.v7");

    // A malformed v7 doc with `"v": 7.0` must also be held to v7 (never falling back to v5).
    let mut bad_v7_float = doc_bad_v7.value.clone();
    bad_v7_float["v"] = json!(7.0);
    let doc_bad_v7_float = Doc {
        name: "doc.builder.build.b1f".into(),
        value: bad_v7_float,
        revision: Revision(1),
        created,
    };
    let refused_float = generated::DocBuilderBuild::read(&doc_bad_v7_float).unwrap_err();
    assert_eq!(refused_float.id, "doc.builder.build.v7");

    // Inherited `summary.v1` `"v": {"const": 1}` is shared by `doc.tester.run.v1` and `v2`, so
    // it must NOT route `v2` documents exclusively to `V1`.
    let tr_v2_path = data::contracts()
        .join("tester/doc.tester.run.v2.examples/ok/ready-fenced-after-budget.json");
    let tr_v2: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&tr_v2_path).unwrap()).unwrap();
    let doc_tr_v2 = Doc {
        name: "doc.tester.run.r1".into(),
        value: tr_v2,
        revision: Revision(1),
        created,
    };
    assert!(matches!(
        generated::DocTesterRun::read(&doc_tr_v2).unwrap(),
        generated::DocTesterRun::V2(_)
    ));

    // Valid v7 doc still reads as V7, and valid v5 doc (untagged) reads as V5.
    let (v7_ok, _) = contracts.examples("doc.builder.build.v7").unwrap();
    let doc_v7 = Doc {
        name: "doc.builder.build.b2".into(),
        value: v7_ok[0].value.clone(),
        revision: Revision(2),
        created,
    };
    assert!(matches!(
        generated::DocBuilderBuild::read(&doc_v7).unwrap(),
        generated::DocBuilderBuild::V7(_)
    ));
    let (v5_ok, _) = contracts.examples("doc.builder.build.v5").unwrap();
    let doc_v5 = Doc {
        name: "doc.builder.build.b3".into(),
        value: v5_ok[0].value.clone(),
        revision: Revision(3),
        created,
    };
    assert!(matches!(
        generated::DocBuilderBuild::read(&doc_v5).unwrap(),
        generated::DocBuilderBuild::V5(_)
    ));

    // 2. Bare `override` (`override.v1`/`override.v2`) dispatches on `&Message` by `env.v` and
    // checks `req.<unit>.override`: a bad v2 override must NOT fall back to v1.
    let bad_ov2_path =
        data::contracts().join("common/override.v2.examples/bad/reason-over-the-bound.json");
    let bad_ov2: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&bad_ov2_path).unwrap()).unwrap();
    let (env_v, body_v) = whole_parts(&bad_ov2).unwrap();
    let bad_ov2_msg = Message {
        env: serde_json::from_value(env_v.clone()).unwrap(),
        body: body_v.clone(),
        place: Place::new(hgl_ai_kit::hub::EVENTS, 1),
    };
    let refused = generated::Override::read(&bad_ov2_msg).unwrap_err();
    assert_eq!(refused.id, "override.v2");

    let (ov2_ok, _) = contracts.examples("override.v2").unwrap();
    let (env_ok, body_ok) = whole_parts(&ov2_ok[0].value).unwrap();
    let ok_ov2_msg = Message {
        env: serde_json::from_value(env_ok.clone()).unwrap(),
        body: body_ok.clone(),
        place: Place::new(hgl_ai_kit::hub::EVENTS, 2),
    };
    assert!(matches!(
        generated::Override::read(&ok_ov2_msg).unwrap(),
        generated::Override::V2(_)
    ));
    let mut wrong_kind = ok_ov2_msg.clone();
    wrong_kind.env.kind = "evt.lander.override".into();
    assert!(generated::Override::read(&wrong_kind).is_err());

    // 3. `landing-attempt` has explicit `"v"` in every version: dispatches strictly on `"v"`.
    let (la9_ok, _) = contracts.examples("landing-attempt.v9").unwrap();
    assert!(matches!(
        generated::LandingAttempt::read(&la9_ok[0].value).unwrap(),
        generated::LandingAttempt::V9(_)
    ));
    assert!(generated::LandingAttempt::read(&json!({"v": 99})).is_err());

    // 4. Non-message, non-doc families without `"v"` tags (e.g. `receiver-refusal`) emit no `read`.
    let generated_rf = hgl_ai_kit_gen::generate_for_ids(
        &[
            "receiver-refusal.v1".to_owned(),
            "receiver-refusal.v2".to_owned(),
        ],
        &data::contracts(),
        false,
    )
    .unwrap();
    assert!(generated_rf.code.contains("pub enum ReceiverRefusal"));
    assert!(!generated_rf.code.contains("impl ReceiverRefusal"));
}

/// Exercises `hgl-ai-kit-gen` unit-level behavior (TOML parsing, recursive schema indexing,
/// identifier sanitization, `oneOf` unconstrained branches, and AND-overlay kind narrowing)
/// directly inside the gated `contracts` test binary.
#[test]
fn generator_handles_edge_schemas_identifiers_and_unit_toml() {
    let dir = OwnedDir::new("kit-gen-edges").unwrap();
    let root = dir.path().join("contracts");
    // Place schemas at both depth 2 and depth 3 to verify recursive indexing in `Store::open`.
    let nested = root.join("demo/nested");
    std::fs::create_dir_all(&nested).unwrap();

    // Schema testing:
    // - invalid PascalCase identifiers (`self`, `Self`, `_self`, `2fa`, `0`) as struct/enum names and enum/open-list variants
    // - Rust keywords as field names (`type`, `for`, `self`, `hgl-issues`)
    // - `oneOf` with an unconstrained `additionalProperties` branch, unconstrained `items` branch,
    //   unconstrained pure-map branch, and real array `oneOf` with distinct `items`
    // - AND-overlay kind narrowing (`number` + `integer` -> integer, `["integer", "string"]` + `const: "none"` -> String,
    //   `["string", "null"]` + `enum: ["a", "b"]` -> non-nullable enum, `type: "string"` + `enum: ["a", null]` -> non-nullable enum,
    //   disjoint types in a dead `oneOf` branch ignored)
    std::fs::write(
        nested.join("base.v1.schema.json"),
        serde_json::json!({
            "type": "object",
            "properties": {
                "num_to_int": { "type": "number" },
                "narrow_const": { "type": ["integer", "string"] },
                "narrow_enum": { "type": ["string", "null"] }
            }
        })
        .to_string(),
    )
    .unwrap();

    std::fs::write(
        nested.join("evt.demo.edge.v1.schema.json"),
        serde_json::json!({
            "type": "object",
            "required": ["self", "2fa", "type", "for", "hgl-issues", "kind_vals", "open_vals"],
            "properties": {
                "self": { "type": "object", "properties": { "x": { "type": "string" } } },
                "2fa": { "type": "object", "properties": { "code": { "type": "string" } } },
                "type": { "type": "string" },
                "for": { "type": "string" },
                "hgl-issues": { "type": "integer", "minimum": 0 },
                "kind_vals": { "type": "string", "enum": ["self", "Self", "2fa", "0", "group of two units"] },
                "open_vals": {
                    "type": "string",
                    "description": "Open list: `self`, `2fa`, `new-issues`; a reader takes any other as \"other\"."
                },
                "str_enum_with_null": { "type": "string", "enum": ["a", null] },
                "narrowed": {
                    "$ref": "base.v1.schema.json",
                    "properties": {
                        "num_to_int": { "type": "integer", "minimum": 0 },
                        "narrow_const": { "const": "none" },
                        "narrow_enum": { "enum": ["a", "b"] }
                    }
                },
                "dead_branch_union": {
                    "oneOf": [
                        { "type": "string" },
                        { "type": "string", "const": 42 }
                    ]
                },
                "obj_open_ap": {
                    "type": "object",
                    "oneOf": [
                        { "properties": { "a": { "type": "string" } }, "additionalProperties": { "type": "string" } },
                        { "properties": { "b": { "type": "integer" } } }
                    ]
                },
                "arr_open_items": {
                    "oneOf": [
                        { "type": "array", "items": { "type": "string" } },
                        { "type": "array" }
                    ]
                },
                "arr_distinct_items": {
                    "type": "array",
                    "oneOf": [
                        { "type": "array", "items": { "type": "string" } },
                        { "type": "array", "items": { "type": "integer" } }
                    ]
                },
                "map_open_ap": {
                    "oneOf": [
                        { "type": "object", "additionalProperties": { "type": "string" } },
                        { "type": "object", "required": ["any_key"] }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Test `unit.toml` parsing with comments, basic & literal strings, and missing `consumes`.
    let unit_toml = dir.path().join("unit.toml");
    std::fs::write(
        &unit_toml,
        r#"
# Comment
name = "demo"
job = "Does \"demo\" work."
platforms = ["linux-x86_64"]
provides = [
  'evt.demo.edge.v1', # inline comment
]
"#,
    )
    .unwrap();
    let out_dir = dir.path().join("out");
    hgl_ai_kit_gen::contracts(&unit_toml, &root, &out_dir).unwrap();
    let code = std::fs::read_to_string(out_dir.join("contracts.rs")).unwrap();

    // Valid sanitized type/variant identifiers (never `as Self;`, `as 2fa;`, or `Self,` variant).
    assert!(code.contains("as Self_;"), "{code}");
    assert!(code.contains("as V2fa;"), "{code}");
    assert!(!code.contains("as Self;"), "{code}");
    assert!(!code.contains("as 2fa;"), "{code}");
    assert!(!code.contains("            Self,\n"), "{code}");
    assert!(code.contains("V0,"), "{code}");
    assert!(code.contains("GroupOfTwoUnits,"), "{code}");

    // Rust keyword field names and renames.
    assert!(code.contains("pub r#type: std::string::String"), "{code}");
    assert!(code.contains("pub r#for: std::string::String"), "{code}");
    assert!(code.contains("pub self_: Self_"), "{code}");
    assert!(code.contains("pub _2fa: V2fa"), "{code}");
    assert!(code.contains("pub hgl_issues: u64"), "{code}");

    // Open list emitted as `Open<...>`.
    assert!(
        code.contains("pub open_vals: hgl_ai_kit::contract::Open<OpenVals>"),
        "{code}"
    );

    // AND-overlay narrowing:
    // - `number` + `integer` (minimum 0) -> `Option<u64>`, NOT `Option<f64>`
    assert!(
        code.contains("pub num_to_int: std::option::Option<u64>"),
        "{code}"
    );
    // - `["integer", "string"]` + `const: "none"` -> `Option<String>`, NOT `Value`
    assert!(
        code.contains("pub narrow_const: std::option::Option<std::string::String>"),
        "{code}"
    );
    // - `["string", "null"]` + `enum: ["a", "b"]` -> non-nullable enum `Option<T_>`, NOT `Option<Option<...>>`
    assert!(code.contains("as NarrowEnum;"), "{code}");
    assert!(
        code.contains("pub narrow_enum: std::option::Option<T"),
        "{code}"
    );
    assert!(
        !code.contains("pub narrow_enum: std::option::Option<std::option::Option<"),
        "{code}"
    );
    // - `type: "string"` + `enum: ["a", null]` -> `Option<StrEnumWithNull>`, NOT `Option<Option<...>>`
    assert!(
        code.contains("pub str_enum_with_null: std::option::Option<StrEnumWithNull>"),
        "{code}"
    );
    // - dead `oneOf` branch (`type: "string"` + `const: 42`) skipped -> `Option<String>`
    assert!(
        code.contains("pub dead_branch_union: std::option::Option<std::string::String>"),
        "{code}"
    );

    // Unconstrained `oneOf` branches stay `serde_json::Value`:
    assert!(
        code.contains("pub arr_open_items: std::option::Option<std::vec::Vec<serde_json::Value>>"),
        "{code}"
    );
    assert!(
        code.contains(
            "pub arr_distinct_items: std::option::Option<std::vec::Vec<serde_json::Value>>"
        ),
        "{code}"
    );
    assert!(
        code.contains(
            "pub map_open_ap: std::option::Option<std::collections::BTreeMap<std::string::String, serde_json::Value>>"
        ),
        "{code}"
    );
    // `ObjOpenAp` has an open branch without `additionalProperties`, so `extra` stays `Value` (not `String`).
    assert!(
        !code.contains(
            "pub extra: std::collections::BTreeMap<std::string::String, std::string::String>"
        ),
        "{code}"
    );

    // Contract id without `.v<N>` is refused.
    let bad_id = hgl_ai_kit_gen::generate_for_ids(&["no-version".to_owned()], &root, false);
    assert!(bad_id.is_err());

    // Missing `provides` and `consumes` in `unit.toml` defaults to empty and succeeds.
    let empty_toml = dir.path().join("empty.toml");
    std::fs::write(
        &empty_toml,
        "name = \"cap\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n",
    )
    .unwrap();
    let empty_out = dir.path().join("empty-out");
    hgl_ai_kit_gen::contracts(&empty_toml, &root, &empty_out).unwrap();
    let empty_code = std::fs::read_to_string(empty_out.join("contracts.rs")).unwrap();
    assert!(empty_code.contains("0 contract(s)"));
}

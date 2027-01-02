//! Whether a build or a test run was replaced, from the record and its reused source.
//!
//! No hub read is made here. Whether a missing record lets the work stand or refuses it
//! stays with the caller.

use serde_json::Value;

/// Which record caused the work to be replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// The record itself.
    Own,
    /// The record that it reuses (`reused.from`).
    Source,
}

/// Why a build or a test run no longer counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Replacement<'a> {
    which: Which,
    record: &'a Value,
    fenced: bool,
}

impl<'a> Replacement<'a> {
    /// Whether the replacement is on the record itself or on its reused source.
    pub fn which(&self) -> Which {
        self.which
    }

    /// True when the replacement came from the reused source rather than the record itself.
    pub fn is_source(&self) -> bool {
        self.which == Which::Source
    }

    /// The record whose replacement applies.
    pub fn record(&self) -> &'a Value {
        self.record
    }

    /// `record["id"]`, when present as a non-empty string.
    pub fn id(&self) -> Option<&'a str> {
        self.record["id"].as_str().filter(|id| !id.is_empty())
    }

    /// `record["replaced"]["by"]`, when present as a non-empty string.
    pub fn by(&self) -> Option<&'a str> {
        self.record["replaced"]["by"]
            .as_str()
            .filter(|by| !by.is_empty())
    }

    /// True when the record was fenced for a rebuild: `replaced.ready_run` without `override`
    /// on a build, or `ready_rebuild: true` on a test run.
    pub fn fenced(&self) -> bool {
        self.fenced
    }
}

/// Whether `build` or its reused `source` (`reused.from`) was replaced.
///
/// A fence (`replaced.ready_run` without `override`) on `source` replaces the work for
/// `source`'s own ask alone: a build of another ask still stands.
///
/// Unlike earlier unit-local checks that compared raw JSON fields and let a borrower with
/// missing ask fields compare unequal to `source`, this function fails closed: bypassing a
/// source fence requires a complete request ask (`asked.request.env.id` and
/// `asked.request.body.id`) on `source` and either a different complete request ask or a
/// complete event ask (`asked.event.kind`, `id`, and `body.id`) on `build`. That prevents
/// malformed or truncated records from bypassing a fence; all schema-valid build records
/// (`doc.builder.build.v2` through `v6`) carry these fields.
pub fn build<'a>(build: &'a Value, source: Option<&'a Value>) -> Option<Replacement<'a>> {
    if !build["replaced"].is_null() {
        return Some(Replacement {
            which: Which::Own,
            record: build,
            fenced: build_fenced(build),
        });
    }
    let source = source?;
    if source["replaced"].is_null() {
        return None;
    }
    let fenced = build_fenced(source);
    if fenced && other_ask(build, source) {
        return None;
    }
    Some(Replacement {
        which: Which::Source,
        record: source,
        fenced,
    })
}

/// Whether `run` or its reused `source` (`reused.from`) was replaced or fenced
/// (`ready_rebuild: true`).
pub fn run<'a>(run: &'a Value, source: Option<&'a Value>) -> Option<Replacement<'a>> {
    run_replaced(run, Which::Own).or_else(|| source.and_then(|s| run_replaced(s, Which::Source)))
}

fn run_replaced<'a>(record: &'a Value, which: Which) -> Option<Replacement<'a>> {
    let replaced = !record["replaced"].is_null();
    let fenced = record["ready_rebuild"] == true;
    (replaced || fenced).then_some(Replacement {
        which,
        record,
        fenced,
    })
}

fn build_fenced(record: &Value) -> bool {
    let link = &record["replaced"];
    link["ready_run"].as_str().is_some_and(|id| !id.is_empty()) && link["override"].is_null()
}

enum Ask<'a> {
    Request(&'a str, &'a str),
    Event,
}

fn build_ask(record: &Value) -> Option<Ask<'_>> {
    let asked = &record["asked"];
    let request = asked.get("request").filter(|v| !v.is_null());
    let event = asked.get("event").filter(|v| !v.is_null());
    match (request, event) {
        (Some(request), None) => {
            let env = request["env"]["id"].as_str().filter(|id| !id.is_empty())?;
            let body = request["body"]["id"].as_str().filter(|id| !id.is_empty())?;
            Some(Ask::Request(env, body))
        }
        (None, Some(event)) => {
            event["kind"].as_str().filter(|kind| !kind.is_empty())?;
            event["id"].as_str().filter(|id| !id.is_empty())?;
            event["body"]["id"].as_str().filter(|id| !id.is_empty())?;
            Some(Ask::Event)
        }
        _ => None,
    }
}

fn other_ask(build: &Value, source: &Value) -> bool {
    let Some(Ask::Request(env, body)) = build_ask(source) else {
        return false;
    };
    match build_ask(build) {
        Some(Ask::Request(b_env, b_body)) => (b_env, b_body) != (env, body),
        Some(Ask::Event) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const B1: &str = "20261228-051000-6509ba";
    const B2: &str = "20261228-052000-6509bc";
    const B3: &str = "20261228-053000-6509bd";
    const R1: &str = "20261228-051300-6509bb";
    const R2: &str = "20261228-052300-6509be";

    fn example(path: &str) -> Value {
        let full = crate::testing::data::contracts().join(path);
        serde_json::from_slice(&std::fs::read(full).unwrap()).unwrap()
    }

    fn requested(id: &str, env: &str, body: &str) -> Value {
        json!({
            "id": id,
            "asked": {"request": {"env": {"id": env}, "body": {"id": body}}},
        })
    }

    #[test]
    fn build_own_replacement_always_counts_before_source() {
        let mut own = requested(B1, "ask-a", B1);
        let source = requested(B2, "ask-b", B2);
        assert_eq!(build(&own, None), None);
        assert_eq!(build(&own, Some(&source)), None);

        // An override replaces the build itself.
        own["replaced"] = json!({"by": B3, "override": "evt-1"});
        let r = build(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert!(!r.is_source());
        assert_eq!(r.record(), &own);
        assert_eq!(r.id(), Some(B1));
        assert_eq!(r.by(), Some(B3));
        assert!(!r.fenced());

        // A fence on the build itself replaces it too, even when the source is also replaced.
        own["replaced"] = json!({"by": B3, "ready_run": R1});
        let mut bad_source = source;
        bad_source["replaced"] = json!({"by": B3, "override": "evt-2"});
        let r = build(&own, Some(&bad_source)).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert_eq!(r.id(), Some(B1));
        assert_eq!(r.by(), Some(B3));
        assert!(r.fenced());

        // A malformed non-null replaced still counts, with no successor id.
        own["replaced"] = json!({});
        let r = build(&own, None).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert_eq!(r.by(), None);
        assert!(!r.fenced());

        // Explicit null means not replaced.
        own["replaced"] = Value::Null;
        assert_eq!(build(&own, None), None);
    }

    #[test]
    fn build_source_fence_applies_to_its_own_ask_alone() {
        let mut source = requested(B1, "ask-a", B1);
        source["replaced"] = json!({"by": B2, "ready_run": R1});

        // Another ask stands.
        let other_env = requested(B3, "ask-b", B1);
        assert_eq!(build(&other_env, Some(&source)), None);
        let other_body = requested(B3, "ask-a", B3);
        assert_eq!(build(&other_body, Some(&source)), None);

        // An event-started build (such as an artifact from landed) stands too.
        let event_build = json!({
            "id": B3,
            "asked": {"event": {"kind": "evt.lander.landed", "id": "evt-1", "body": {"id": B3}}},
        });
        assert_eq!(build(&event_build, Some(&source)), None);

        // A rebuild of the same ask is replaced.
        let same_ask = requested(B2, "ask-a", B1);
        let r = build(&same_ask, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(r.is_source());
        assert_eq!(r.record(), &source);
        assert_eq!(r.id(), Some(B1));
        assert_eq!(r.by(), Some(B2));
        assert!(r.fenced());

        // An override on the source replaces borrowers of other asks too.
        let mut overridden = source.clone();
        overridden["replaced"] = json!({"by": B2, "override": "evt-1"});
        let r = build(&other_env, Some(&overridden)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(!r.fenced());

        // Both ready_run and override is no fence exception.
        let mut both = source.clone();
        both["replaced"] = json!({"by": B2, "ready_run": R1, "override": "evt-1"});
        let r = build(&other_env, Some(&both)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(!r.fenced());

        // A self-replacement without ready_run (such as an unstamped artifact) replaces borrowers.
        let mut unstamped = source.clone();
        unstamped["replaced"] = json!({"by": B2});
        let r = build(&other_env, Some(&unstamped)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(!r.fenced());

        // Empty or non-string ready_run is no fence exception.
        for bad_ready_run in [json!(""), json!(true), json!(1)] {
            let mut bad = source.clone();
            bad["replaced"] = json!({"by": B2, "ready_run": bad_ready_run});
            let r = build(&other_env, Some(&bad)).unwrap();
            assert_eq!(r.which(), Which::Source);
            assert!(!r.fenced());
        }
    }

    #[test]
    fn missing_or_incomplete_ask_never_bypasses_a_source_fence() {
        let mut valid_source = requested(B1, "ask-a", B1);
        valid_source["replaced"] = json!({"by": B2, "ready_run": R1});

        for incomplete in [
            json!({"id": B3}),
            json!({"id": B3, "asked": {}}),
            json!({"id": B3, "asked": {"request": {"env": {"id": "ask-b"}}}}),
            json!({"id": B3, "asked": {"request": {"env": {"id": ""}, "body": {"id": B3}}}}),
            json!({"id": B3, "asked": {"request": {"env": {"id": "ask-b"}, "body": {"id": ""}}}}),
            json!({"id": B3, "asked": {"event": {}}}),
            json!({"id": B3, "asked": {"event": {"kind": "evt.lander.landed", "id": ""}}}),
            json!({"id": B3, "asked": {"event": {"kind": "", "id": "evt-1"}}}),
            json!({"id": B3, "asked": {"event": {"kind": "evt.lander.landed", "id": "evt-1"}}}),
            json!({
                "id": B3,
                "asked": {"event": {"kind": "evt.lander.landed", "id": "evt-1", "body": true}},
            }),
            json!({
                "id": B3,
                "asked": {"event": {"kind": "evt.lander.landed", "id": "evt-1", "body": {}}},
            }),
            json!({
                "id": B3,
                "asked": {
                    "event": {"kind": "evt.lander.landed", "id": "evt-1", "body": {"id": ""}},
                },
            }),
            json!({
                "id": B3,
                "asked": {
                    "request": {"env": {"id": "ask-b"}, "body": {"id": B3}},
                    "event": {"kind": "evt.lander.landed", "id": "evt-1"},
                }
            }),
        ] {
            let r = build(&incomplete, Some(&valid_source)).unwrap();
            assert_eq!(r.which(), Which::Source, "{incomplete}");
            assert!(r.fenced(), "{incomplete}");
        }

        // A missing build record never bypasses a source fence either.
        let r = build(&Value::Null, Some(&valid_source)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(r.fenced());

        let borrower = requested(B3, "ask-b", B3);
        for unknown_source in [
            json!({"id": B1, "replaced": {"by": B2, "ready_run": R1}}),
            json!({
                "id": B1,
                "asked": {
                    "event": {"kind": "evt.lander.landed", "id": "evt-1", "body": {"id": B1}},
                },
                "replaced": {"by": B2, "ready_run": R1},
            }),
            json!({
                "id": B1,
                "asked": {"request": {"env": {"id": "ask-a"}}},
                "replaced": {"by": B2, "ready_run": R1},
            }),
        ] {
            let r = build(&borrower, Some(&unknown_source)).unwrap();
            assert_eq!(r.which(), Which::Source, "{unknown_source}");
            assert!(r.fenced(), "{unknown_source}");
        }

        // Null records (when a caller passes Value::Null for a missing document) stand.
        assert_eq!(build(&Value::Null, None), None);
        assert_eq!(build(&Value::Null, Some(&Value::Null)), None);
        assert_eq!(build(&borrower, Some(&Value::Null)), None);
    }

    #[test]
    fn run_replacement_and_fence_apply_to_own_and_source() {
        let mut own = json!({"id": R1});
        let mut source = json!({"id": R2});
        assert_eq!(run(&own, None), None);
        assert_eq!(run(&own, Some(&source)), None);

        // Fenced run itself.
        own["ready_rebuild"] = json!(true);
        let r = run(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert_eq!(r.id(), Some(R1));
        assert_eq!(r.by(), None);
        assert!(r.fenced());

        // Non-true ready_rebuild does not replace.
        own["ready_rebuild"] = json!(false);
        assert_eq!(run(&own, Some(&source)), None);
        own["ready_rebuild"] = json!("true");
        assert_eq!(run(&own, Some(&source)), None);

        // Replaced run itself wins over replaced source.
        own["replaced"] = json!({"by": R2, "override": "evt-1"});
        source["replaced"] = json!({"by": R1, "override": "evt-2"});
        let r = run(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert_eq!(r.id(), Some(R1));
        assert_eq!(r.by(), Some(R2));
        assert!(!r.fenced());

        // Replaced source counts when own is not replaced.
        own.as_object_mut().unwrap().remove("replaced");
        let r = run(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert_eq!(r.id(), Some(R2));
        assert_eq!(r.by(), Some(R1));
        assert!(!r.fenced());

        // Fenced source counts too.
        source.as_object_mut().unwrap().remove("replaced");
        source["ready_rebuild"] = json!(true);
        let r = run(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert_eq!(r.id(), Some(R2));
        assert_eq!(r.by(), None);
        assert!(r.fenced());

        // Runs have no other-ask fence exception.
        source.as_object_mut().unwrap().remove("ready_rebuild");
        source["replaced"] = json!({"by": R1, "ready_run": R2});
        let r = run(&own, Some(&source)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert_eq!(r.by(), Some(R1));
        assert!(!r.fenced());
    }

    #[test]
    fn contract_examples_follow_the_rule() {
        let fenced_build =
            example("builder/doc.builder.build.v2.examples/ok/ready-replaced-after-absence.json");
        let rebuilt =
            example("builder/doc.builder.build.v2.examples/ok/ready-rebuilt-after-absence.json");
        let gate_replaced =
            example("builder/doc.builder.build.v2.examples/ok/gate-pass-replaced.json");
        let artifact_replaced = example(
            "builder/doc.builder.build.v2.examples/ok/artifact-replaced-without-stamp.json",
        );
        let artifact_from_event =
            example("builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed.json");
        let main_from_event = example("builder/doc.builder.build.v6.examples/ok/passed.json");
        let ready_worker = example("builder/doc.builder.build.v2.examples/ok/ready-worker.json");

        // The fenced build itself is replaced; its same-ask rebuild cannot reuse it.
        let own = build(&fenced_build, None).unwrap();
        assert_eq!(own.which(), Which::Own);
        assert_eq!(own.by(), Some("20261228-052000-6509bc"));
        assert!(own.fenced());

        let same = build(&rebuilt, Some(&fenced_build)).unwrap();
        assert_eq!(same.which(), Which::Source);
        assert!(same.fenced());

        // Another Ready ask and event-started builds both stand when reusing it.
        assert_eq!(build(&ready_worker, Some(&fenced_build)), None);
        assert_eq!(build(&artifact_from_event, Some(&fenced_build)), None);
        assert_eq!(build(&main_from_event, Some(&fenced_build)), None);

        // An overridden gate and an unstamped artifact replace any borrower.
        for source in [&gate_replaced, &artifact_replaced] {
            let r = build(&ready_worker, Some(source)).unwrap();
            assert_eq!(r.which(), Which::Source);
            assert!(!r.fenced());
            assert!(r.by().is_some());
        }

        // Test run examples: fenced and overridden.
        let fenced_run =
            example("tester/doc.tester.run.v2.examples/ok/ready-fenced-after-absence.json");
        let replaced_run = example("tester/doc.tester.run.v2.examples/ok/release-replaced.json");
        let clean_run = example("tester/doc.tester.run.v2.examples/ok/ready-worker.json");

        assert_eq!(run(&clean_run, None), None);
        let r = run(&fenced_run, None).unwrap();
        assert_eq!(r.which(), Which::Own);
        assert!(r.fenced());
        assert_eq!(r.by(), None);

        let r = run(&clean_run, Some(&fenced_run)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(r.fenced());

        let r = run(&clean_run, Some(&replaced_run)).unwrap();
        assert_eq!(r.which(), Which::Source);
        assert!(!r.fenced());
        assert_eq!(r.by(), Some("20261218-190000-1f2e3d"));
    }
}

//! `hgl-ai coordinator triage` CLI parsing, filtering, rendering and relay read (#5575).
use hgl_ai_coordinator::triage::{self, Asked};
use hgl_ai_kit::clock::{Clock, Time};
use hgl_ai_kit::command;
use hgl_ai_kit::hub::{
    self, Answer, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions, Seat,
    SendReceipt, key_token, memory::MemoryHub,
};
use hgl_ai_kit::testing::relay::PlayedRelay;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io, path::Path, sync::Arc};

fn ctx(args: &[&str]) -> command::Ctx {
    command::Ctx {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    }
}

fn triage_key(repo: &str) -> String {
    let token = key_token(repo).unwrap();
    format!("doc.coordinator.triage.{token}")
}

fn idle_doc(repo: &str, opened: &[u64]) -> Value {
    json!({
        "repo": repo,
        "opened": opened
    })
}

fn in_flight_doc(repo: &str, note: &str, to: &str, cause: &str, opened: &[u64]) -> Value {
    json!({
        "repo": repo,
        "pass": {
            "note": note,
            "to": to,
            "cause": cause,
            "at": "20261225T060003Z",
            "place": 120411,
            "since": "20261224T060002Z",
            "opened": 3
        },
        "opened": opened
    })
}

fn ended_doc(repo: &str, note: &str, cause: &str, how: &str, opened: &[u64]) -> Value {
    json!({
        "repo": repo,
        "pass": {
            "note": note,
            "to": "triage",
            "cause": cause,
            "at": "20261225T050000Z",
            "place": 120100,
            "since": "20261224T050000Z",
            "opened": 4,
            "ended": {
                "at": "20261225T052140Z",
                "how": how
            }
        },
        "opened": opened
    })
}

async fn seeded_hub() -> (MemoryHub, Arc<dyn Hub>) {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");

    // Rev 1: ended pass on beta.
    let key = triage_key("beta");
    let doc = ended_doc("beta", "triage-beta-1", "new-issues", "done", &[31, 34]);
    coord.doc_create(&key, doc).await.unwrap();

    // Rev 2 -> 3: create then update hgl-ai to an in-flight pass with unsorted opened issues.
    let key = triage_key("hgl-ai");
    let initial = idle_doc("hgl-ai", &[5, 2]);
    let rev = coord.doc_create(&key, initial).await.unwrap();
    let active = in_flight_doc("hgl-ai", "triage-inflight-1", "triage", "daily", &[7, 3, 3]);
    coord.doc_update(&key, active, rev).await.unwrap();

    // Rev 4: repository with dot and underscore, no pass yet.
    let key = triage_key("alpha.repo_1");
    let doc = idle_doc("alpha.repo_1", &[12]);
    coord.doc_create(&key, doc).await.unwrap();

    // Rev 5: ended pass with optional `to` omitted and open-list cause/how.
    let key = triage_key("gamma");
    let doc = json!({
        "repo": "gamma",
        "pass": {
            "note": "triage-gamma-1",
            "cause": "after-release",
            "at": "20261225T180000Z",
            "place": 120977,
            "ended": {
                "at": "20261225T180500Z",
                "how": "withdrawn"
            }
        },
        "opened": []
    });
    coord.doc_create(&key, doc).await.unwrap();

    let reader: Arc<dyn Hub> = Arc::new(memory.connect("operator"));
    (memory, reader)
}

#[test]
fn argument_parsing_accepts_valid_forms_and_rejects_bad_invocations_with_usage() {
    let got = triage::asked(&ctx(&["triage"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let got = triage::asked(&ctx(&["coordinator", "triage"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let got = triage::asked(&ctx(&["triage", "--repo", "hgl-ai"])).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            repo: Some("hgl-ai".into()),
        })
    );
    let args = ["coordinator", "triage", "--repo=alpha.repo_1"];
    let got = triage::asked(&ctx(&args)).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            repo: Some("alpha.repo_1".into()),
        })
    );
    for args in [
        &["triage", "--repo", "-leading"][..],
        &["triage", "--repo=-leading"],
    ] {
        let got = triage::asked(&ctx(args)).unwrap();
        assert_eq!(
            got,
            Some(Asked {
                repo: Some("-leading".into()),
            }),
            "{args:?}"
        );
    }
    let args = ["triage", "--repo=--name"];
    let got = triage::asked(&ctx(&args)).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            repo: Some("--name".into()),
        })
    );

    // Unrelated verbs return None so other handlers run.
    for other in [
        &[][..],
        &["serve"],
        &["coordinator"],
        &["accounts"],
        &["blocked"],
        &["coordinator", "blocked", "--repo", "hgl-ai"],
        &["why", "hgl-ai#1"],
        &["again", "d-1", "--reason", "go"],
    ] {
        let got = triage::asked(&ctx(other)).unwrap();
        assert_eq!(got, None, "{other:?}");
    }

    // --request is refused with Usage before touching the hub.
    let mut with_req = ctx(&["triage"]);
    with_req.request = Some(json!({}));
    let err = triage::asked(&with_req).unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_USAGE);
    let msg = err.to_string();
    assert!(msg.contains("no request file"), "{msg}");

    for bad in [
        &["triage", "--repo"][..],
        &["triage", "--repo", "--unknown"],
        &["triage", "--repo", "--repo"],
        &["triage", "--repo", "--repo", "hgl-ai"],
        &["triage", "--repo", ""],
        &["triage", "--repo="],
        &["triage", "--repo", "a/b"],
        &["triage", "--repo", ".hidden"],
        &["triage", "--repo=a*b"],
        &["triage", "--repo", "hgl-ai", "--repo", "other"],
        &["triage", "--json=true"],
        &["triage", "--unknown"],
        &["triage", "extra"],
        &["coordinator", "triage", "extra"],
    ] {
        let err = triage::asked(&ctx(bad)).unwrap_err();
        let code = command::exit_code_for(&err);
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}");
        let msg = err.to_string();
        assert!(msg.contains("coordinator triage"), "{bad:?}: {msg}");
    }
}

#[tokio::test]
async fn empty_state_returns_clear_message_and_empty_json() {
    let (memory, _) = MemoryHub::scripted();
    let reader = memory.connect("operator");

    let all = triage::show(&reader, &Asked::default()).await.unwrap();
    assert_eq!(all.text, "no triage state\n");
    assert_eq!(all.value, json!({ "triage": [], "errors": [] }));

    let by_repo = triage::show(
        &reader,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(by_repo.text, "no triage state for hgl-ai\n");
    assert_eq!(by_repo.value, json!({ "triage": [], "errors": [] }));
}

#[tokio::test]
async fn multiple_repos_deterministic_order_repo_filtering_and_revisions() {
    let (_memory, reader) = seeded_hub().await;
    let hub = reader.as_ref();

    let all = triage::show(hub, &Asked::default()).await.unwrap();
    assert_eq!(all.value["errors"], json!([]));
    let list = all.value["triage"].as_array().unwrap();
    let repos: Vec<&str> = list
        .iter()
        .map(|row| row["repo"].as_str().unwrap())
        .collect();
    assert_eq!(repos, ["alpha.repo_1", "beta", "gamma", "hgl-ai"]);

    // alpha.repo_1: idle (no pass yet), rev 4.
    assert_eq!(list[0]["revision"], 4);
    assert_eq!(list[0]["state"], "idle");
    assert_eq!(list[0]["in_flight"], false);
    assert_eq!(list[0]["opened_count"], 1);
    assert_eq!(list[0]["opened"], json!([12]));
    assert!(list[0].get("pass").is_none());

    // beta: ended (done), rev 1.
    assert_eq!(list[1]["revision"], 1);
    assert_eq!(list[1]["state"], "ended");
    assert_eq!(list[1]["in_flight"], false);
    assert_eq!(list[1]["opened_count"], 2);
    assert_eq!(list[1]["opened"], json!([31, 34]));
    assert_eq!(list[1]["pass"]["to"], "triage");
    assert_eq!(list[1]["pass"]["cause"], "new-issues");
    assert_eq!(list[1]["pass"]["ended"]["how"], "done");

    // gamma: ended, optional `to` omitted, unfamiliar cause/how normalized to "other", rev 5.
    assert_eq!(list[2]["revision"], 5);
    assert_eq!(list[2]["state"], "ended");
    assert_eq!(list[2]["in_flight"], false);
    assert_eq!(list[2]["opened_count"], 0);
    assert_eq!(list[2]["opened"], json!([]));
    assert!(list[2]["pass"].get("to").is_none());
    assert_eq!(list[2]["pass"]["cause"], "other");
    assert_eq!(list[2]["pass"]["ended"]["how"], "other");

    // hgl-ai: in-flight, rev 3, opened deduplicated and sorted.
    assert_eq!(list[3]["revision"], 3);
    assert_eq!(list[3]["state"], "in-flight");
    assert_eq!(list[3]["in_flight"], true);
    assert_eq!(list[3]["opened_count"], 2);
    assert_eq!(list[3]["opened"], json!([3, 7]));
    assert_eq!(list[3]["pass"]["note"], "triage-inflight-1");
    assert_eq!(list[3]["pass"]["to"], "triage");
    assert_eq!(list[3]["pass"]["cause"], "daily");
    assert!(list[3]["pass"].get("ended").is_none());

    // Table header and rows in deterministic order.
    let lines: Vec<&str> = all.text.lines().collect();
    assert_eq!(lines.len(), 5, "{}", all.text);
    assert!(lines[0].contains("REPO") && lines[0].contains("STATE"));
    assert!(lines[0].contains("SEAT") && lines[0].contains("TRIGGER"));
    assert!(lines[0].contains("LAST PASS") && lines[0].contains("ENDED"));
    assert!(lines[0].contains("OPENED") && lines[0].contains("NOTE"));
    assert!(
        lines[1].starts_with("alpha.repo_1")
            && lines[1].contains("idle")
            && lines[1].contains(" 1 "),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("beta")
            && lines[2].contains("ended (done)")
            && lines[2].contains("new-issues")
            && lines[2].contains("triage-beta-1"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].starts_with("gamma")
            && lines[3].contains("ended (other)")
            && lines[3].contains(" other ")
            && lines[3].contains("triage-gamma-1")
            && !lines[3].contains("after-release")
            && !lines[3].contains("withdrawn"),
        "{}",
        lines[3]
    );
    assert!(
        lines[4].starts_with("hgl-ai")
            && lines[4].contains("in-flight")
            && lines[4].contains("daily")
            && lines[4].contains("20261225T060003Z")
            && lines[4].contains("triage-inflight-1"),
        "{}",
        lines[4]
    );

    // Filter by --repo hgl-ai.
    let hgl = triage::show(
        hub,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    let hgl_list = hgl.value["triage"].as_array().unwrap();
    assert_eq!(hgl_list.len(), 1);
    assert_eq!(hgl_list[0]["repo"], "hgl-ai");
    assert_eq!(hgl_list[0]["in_flight"], true);

    // Filter by repository containing '.' and '_'.
    let special = triage::show(
        hub,
        &Asked {
            repo: Some("alpha.repo_1".into()),
        },
    )
    .await
    .unwrap();
    let special_list = special.value["triage"].as_array().unwrap();
    assert_eq!(special_list.len(), 1);
    assert_eq!(special_list[0]["repo"], "alpha.repo_1");

    // Filter matching no repository.
    let none = triage::show(
        hub,
        &Asked {
            repo: Some("missing".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(none.value, json!({ "triage": [], "errors": [] }));
    assert_eq!(none.text, "no triage state for missing\n");
}

#[tokio::test]
async fn contract_examples_match_valid_and_invalid_decoding() {
    let base = Path::new("../../contracts/coordinator/doc.coordinator.triage.v1.examples");

    let mut ok_count = 0usize;
    for entry in fs::read_dir(base.join("ok")).unwrap() {
        let path = entry.unwrap().path();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let (memory, _) = MemoryHub::scripted();
        let coord = memory.connect("coordinator");
        let reader = memory.connect("operator");
        let key = triage_key("demo");
        coord.doc_create(&key, value).await.unwrap();
        let done = triage::show(&reader, &Asked::default()).await.unwrap();
        assert_eq!(done.value["errors"], json!([]), "{}", path.display());
        let rows = done.value["triage"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{}", path.display());
        ok_count += 1;
    }
    assert!(ok_count > 0);

    let mut bad_count = 0usize;
    for entry in fs::read_dir(base.join("bad")).unwrap() {
        let path = entry.unwrap().path();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let (memory, _) = MemoryHub::scripted();
        let coord = memory.connect("coordinator");
        let reader = memory.connect("operator");
        let key = triage_key("demo");
        coord.doc_create(&key, value).await.unwrap();
        let done = triage::show(&reader, &Asked::default()).await.unwrap();
        assert_eq!(done.value["triage"], json!([]), "{}", path.display());
        let errs = done.value["errors"].as_array().unwrap();
        assert_eq!(errs.len(), 1, "{}", path.display());
        bad_count += 1;
    }
    assert!(bad_count > 0);
}

#[tokio::test]
async fn skips_deleted_docs_and_surfaces_invalid_docs_without_hiding_others() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");

    // Valid document.
    let key = triage_key("hgl-ai");
    let doc = in_flight_doc("hgl-ai", "triage-1", "triage", "daily", &[42]);
    coord.doc_create(&key, doc).await.unwrap();

    // Deleted document must not appear.
    let key = triage_key("deleted-repo");
    let doc = idle_doc("deleted-repo", &[1]);
    let rev = coord.doc_create(&key, doc).await.unwrap();
    coord.doc_delete(&key, rev).await.unwrap();

    // Invalid documents that must be surfaced without hiding hgl-ai.
    let key = triage_key("bad-zero");
    let doc = idle_doc("bad-zero", &[0, 2]);
    coord.doc_create(&key, doc).await.unwrap();

    let key = triage_key("bad-mismatch");
    let doc = idle_doc("someone-else", &[1]);
    coord.doc_create(&key, doc).await.unwrap();

    let key = triage_key("bad-place");
    let mut bad_place = in_flight_doc("bad-place", "triage-2", "triage", "daily", &[]);
    bad_place["pass"]["place"] = json!(0);
    coord.doc_create(&key, bad_place).await.unwrap();

    let key = triage_key("bad-stamp");
    let mut bad_stamp = in_flight_doc("bad-stamp", "triage-3", "triage", "daily", &[]);
    bad_stamp["pass"]["at"] = json!("2026-12-25T06:00:03Z");
    coord.doc_create(&key, bad_stamp).await.unwrap();

    let key = triage_key("bad-seat");
    let bad_seat = in_flight_doc("bad-seat", "triage-4", "BAD SEAT!", "daily", &[]);
    coord.doc_create(&key, bad_seat).await.unwrap();

    let key = triage_key("bad-note");
    let bad_note = in_flight_doc("bad-note", "bad id", "triage", "daily", &[]);
    coord.doc_create(&key, bad_note).await.unwrap();

    let key = triage_key("bad-note-len");
    let long_note = "a".repeat(161);
    let bad_note_len = in_flight_doc("bad-note-len", &long_note, "triage", "daily", &[]);
    coord.doc_create(&key, bad_note_len).await.unwrap();

    let key = triage_key("bad-cause");
    let bad_cause = in_flight_doc("bad-cause", "triage-5", "triage", "Daily", &[]);
    coord.doc_create(&key, bad_cause).await.unwrap();

    let key = triage_key("bad-how");
    let bad_how = ended_doc("bad-how", "triage-6", "daily", "bad_outcome", &[]);
    coord.doc_create(&key, bad_how).await.unwrap();

    let key = triage_key("bad-null-pass");
    let null_pass = json!({ "repo": "bad-null-pass", "pass": null, "opened": [] });
    coord.doc_create(&key, null_pass).await.unwrap();

    let key = triage_key("other");
    coord.doc_create(&key, json!("corrupt")).await.unwrap();

    // Malformed key under the prefix.
    let bad_key = "doc.coordinator.triage.hgl-ai.extra";
    let doc = idle_doc("hgl-ai", &[]);
    coord.doc_create(bad_key, doc).await.unwrap();

    let all = triage::show(&reader, &Asked::default()).await.unwrap();
    let valid = all.value["triage"].as_array().unwrap();
    assert_eq!(valid.len(), 1);
    assert_eq!(valid[0]["repo"], "hgl-ai");
    let errors = all.value["errors"].as_array().unwrap();
    let err_keys: Vec<&str> = errors.iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(
        err_keys,
        [
            "doc.coordinator.triage.bad-cause",
            "doc.coordinator.triage.bad-how",
            "doc.coordinator.triage.bad-mismatch",
            "doc.coordinator.triage.bad-note",
            "doc.coordinator.triage.bad-note-len",
            "doc.coordinator.triage.bad-null-pass",
            "doc.coordinator.triage.bad-place",
            "doc.coordinator.triage.bad-seat",
            "doc.coordinator.triage.bad-stamp",
            "doc.coordinator.triage.bad-zero",
            "doc.coordinator.triage.hgl-ai.extra",
            "doc.coordinator.triage.other",
        ]
    );
    let text = &all.text;
    assert!(text.contains("hgl-ai"), "{text}");
    for key in &err_keys {
        let want = format!("warning: unreadable document {key}:");
        assert!(text.contains(&want), "missing {want:?} in:\n{text}");
    }

    // --repo hgl-ai keeps hgl-ai's valid doc and its malformed key, skipping other repos.
    let filtered = triage::show(
        &reader,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(filtered.value["triage"].as_array().unwrap().len(), 1);
    let filtered_keys: Vec<&str> = filtered.value["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["key"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_keys, ["doc.coordinator.triage.hgl-ai.extra"]);
}

#[tokio::test]
async fn leading_hyphen_repo_can_be_listed_and_filtered() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");

    let key = triage_key("-leading");
    let doc = idle_doc("-leading", &[3]);
    coord.doc_create(&key, doc).await.unwrap();

    let key = triage_key("--double");
    let doc = idle_doc("--double", &[5]);
    coord.doc_create(&key, doc).await.unwrap();

    let key = triage_key("other");
    let doc = idle_doc("other", &[4]);
    coord.doc_create(&key, doc).await.unwrap();

    let filter = triage::asked(&ctx(&["triage", "--repo=-leading"]))
        .unwrap()
        .unwrap();
    let done = triage::show(&reader, &filter).await.unwrap();
    let list = done.value["triage"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "-leading");
    assert_eq!(list[0]["opened"], json!([3]));
    assert!(done.text.contains("-leading"), "{}", done.text);

    let filter = triage::asked(&ctx(&["triage", "--repo=--double"]))
        .unwrap()
        .unwrap();
    let done = triage::show(&reader, &filter).await.unwrap();
    let list = done.value["triage"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "--double");
    assert_eq!(list[0]["opened"], json!([5]));
    assert!(done.text.contains("--double"), "{}", done.text);
}

struct FaultyReadHub {
    inner: Arc<dyn Hub>,
    list_error: Option<HubError>,
    extra_keys: Vec<String>,
    faults: BTreeMap<String, HubError>,
}

#[async_trait::async_trait]
impl Hub for FaultyReadHub {
    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn host(&self) -> Option<&str> {
        self.inner.host()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }

    async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
        self.inner.publish(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> hub::Result<SendReceipt> {
        self.inner.send_note(seat, note).await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> hub::Result<SendReceipt> {
        self.inner.send_note_to(seat, note).await
    }

    async fn request(&self, request: Draft, until: Time) -> hub::Result<Answer> {
        self.inner.request(request, until).await
    }

    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.inner.requests(unit).await
    }

    async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
        self.inner.pass(request, host).await
    }

    async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.inner.answer(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.inner.consume(durable, filters).await
    }

    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.inner.fetch(id).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.inner.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        if let Some(err) = self.faults.get(name) {
            return Err(err.clone());
        }
        self.inner.doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.inner.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        self.inner.doc_create(name, value).await
    }

    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: Revision,
    ) -> hub::Result<Revision> {
        self.inner.doc_update(name, value, revision).await
    }

    async fn doc_watch(&self, name: &str) -> hub::Result<Revisions> {
        self.inner.doc_watch(name).await
    }

    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        if let Some(err) = &self.list_error {
            return Err(err.clone());
        }
        let mut keys = self.inner.doc_keys(prefix).await?;
        for extra in &self.extra_keys {
            if extra.starts_with(prefix) && !keys.contains(extra) {
                keys.push(extra.clone());
            }
        }
        Ok(keys)
    }
}

#[tokio::test]
async fn per_key_read_errors_preserve_other_rows_and_list_unreachable_fails() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");

    let key_a = triage_key("alpha");
    let doc_a = idle_doc("alpha", &[1]);
    coord.doc_create(&key_a, doc_a).await.unwrap();

    let key_z = triage_key("zeta");
    let doc_z = idle_doc("zeta", &[2]);
    coord.doc_create(&key_z, doc_z).await.unwrap();

    let key_b = triage_key("beta");
    let key_c = triage_key("gamma");
    let key_d = triage_key("delta");

    let mut faults = BTreeMap::new();
    faults.insert(
        key_b.clone(),
        HubError::Unreachable {
            url: "relay://turn".into(),
            reason: "the relay closed without an answer".into(),
        },
    );
    faults.insert(
        key_c.clone(),
        HubError::Denied {
            subject: key_c.clone(),
            who: "operator".into(),
        },
    );

    let inner: Arc<dyn Hub> = Arc::new(memory.connect("operator"));
    let hub = FaultyReadHub {
        inner: inner.clone(),
        list_error: None,
        extra_keys: vec![key_b.clone(), key_c.clone(), key_d],
        faults,
    };

    let done = triage::show(&hub, &Asked::default()).await.unwrap();
    let repos: Vec<&str> = done.value["triage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["repo"].as_str().unwrap())
        .collect();
    assert_eq!(repos, ["alpha", "zeta"]);

    let errors = done.value["errors"].as_array().unwrap();
    let err_keys: Vec<&str> = errors.iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(err_keys, [key_b.as_str(), key_c.as_str()]);
    assert!(
        errors[0]["error"]
            .as_str()
            .unwrap()
            .contains("closed without an answer"),
        "{errors:?}"
    );
    assert!(
        done.text.contains("alpha")
            && done.text.contains("zeta")
            && done
                .text
                .contains(&format!("warning: unreadable document {key_b}:"))
            && done
                .text
                .contains(&format!("warning: unreadable document {key_c}:")),
        "{}",
        done.text
    );

    // If listing keys itself fails with Unreachable, the command returns EXIT_UNREACHABLE.
    let down = FaultyReadHub {
        inner,
        list_error: Some(HubError::Unreachable {
            url: "nats://hub".into(),
            reason: "connection refused".into(),
        }),
        extra_keys: Vec::new(),
        faults: BTreeMap::new(),
    };
    let err = triage::show(&down, &Asked::default()).await.unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_UNREACHABLE);
}

#[tokio::test]
async fn untrusted_text_is_redacted_and_escaped_in_text_and_json() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");
    let secret = ["sk-", "ant-secret0123456789abcdef"].concat();
    let home = ["/", "home", "/alice/keys/id"].concat();

    // Schema-valid token-shaped note ID is redacted in rendered output.
    let key = triage_key("hgl-ai");
    let doc = ended_doc("hgl-ai", &secret, "daily", "done", &[1]);
    coord.doc_create(&key, doc).await.unwrap();

    // Dirty note/cause/how with control chars are rejected by schema validation.
    let dirty_note = format!("note\n\x1b[31m {secret} {home}");
    let key = triage_key("dirty-note");
    let dirty_doc = ended_doc("dirty-note", &dirty_note, "daily", "done", &[1]);
    coord.doc_create(&key, dirty_doc).await.unwrap();

    // Invalid doc diagnostics redact untrusted values and escape controls.
    let bad_opened = format!("bad\n\x1b[31m {secret} {home}");
    let bad_doc = json!({
        "repo": "broken",
        "opened": bad_opened
    });
    let key = triage_key("broken");
    coord.doc_create(&key, bad_doc).await.unwrap();

    let done = triage::show(&reader, &Asked::default()).await.unwrap();
    let rows = done.value["triage"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["repo"], "hgl-ai");
    assert_eq!(rows[0]["pass"]["note"], "[redacted]");
    let errs = done.value["errors"].as_array().unwrap();
    assert_eq!(errs.len(), 2);

    let text = &done.text;
    assert!(!text.contains(&secret), "{text}");
    assert!(!text.contains(&home), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    // Exactly 4 lines: header, hgl-ai row, and warnings for broken and dirty-note.
    assert_eq!(text.lines().count(), 4, "{text}");

    let json_text = done.value.to_string();
    assert!(!json_text.contains(&secret), "{json_text}");
    assert!(!json_text.contains(&home), "{json_text}");
    assert!(!json_text.contains('\x1b'), "{json_text}");
}

// PlayedRelay exercises coordinator's command::hub turn-relay transport without a host file;
// live bridge relay policy for doc.coordinator.triage.* is tracked separately in #5587.
#[tokio::test]
async fn works_through_a_turns_relay_without_a_host_file() {
    let (memory, _) = seeded_hub().await;
    let bridge: Arc<dyn Hub> = Arc::new(memory.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "deputy", "deputy", &[])
        .await
        .unwrap();
    let turn = command::Ctx {
        args: ["coordinator", "triage", "--repo", "beta"]
            .map(str::to_owned)
            .to_vec(),
        env: relay.env(),
        ..Default::default()
    };
    let filter = triage::asked(&turn).unwrap().unwrap();
    let hub = command::hub(&turn, || anyhow::bail!("a turn reads no host file"))
        .await
        .unwrap();
    let done = triage::show(hub.as_ref(), &filter).await.unwrap();
    let list = done.value["triage"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "beta");
    assert_eq!(list[0]["state"], "ended");
    assert!(!relay.exchanges().is_empty());
}

struct PanicRead;

impl io::Read for PanicRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("stdin must not be read when --request is rejected");
    }
}

struct TriageCmd {
    hub: Arc<dyn Hub>,
    runtime: tokio::runtime::Runtime,
    runs: std::cell::Cell<usize>,
}

impl command::Command for TriageCmd {
    fn unit(&self) -> &str {
        "coordinator"
    }

    fn version(&self) -> &str {
        "test"
    }

    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        let filter = triage::asked(ctx)?.expect("triage command");
        self.runs.set(self.runs.get() + 1);
        let read = triage::show(self.hub.as_ref(), &filter);
        self.runtime.block_on(read)
    }
}

fn run_cmd(cmd: &TriageCmd, args: &[&str], stdin: &mut dyn io::Read) -> (i32, String, String) {
    use command::run_parsed;
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let parsed = triage::parse_args(&args, stdin);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_parsed(cmd, &args, parsed, stdin, &mut out, &mut err);
    let text = |b| String::from_utf8(b).unwrap();
    (code, text(out), text(err))
}

#[test]
fn command_path_selects_text_or_json_and_rejects_raw_duplicates_and_request() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_memory, reader) = runtime.block_on(seeded_hub());
    let cmd = TriageCmd {
        hub: reader,
        runtime,
        runs: std::cell::Cell::new(0),
    };

    // Text mode prints concise table and not JSON.
    let args = ["coordinator", "triage"];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.starts_with("REPO"), "{out}");
    assert!(out.contains("hgl-ai") && out.contains("in-flight"), "{out}");
    assert!(
        out.contains("beta") && out.contains("ended (done)"),
        "{out}"
    );
    assert!(serde_json::from_str::<Value>(&out).is_err());

    // --json mode prints valid JSON with filtered triage state.
    let args = ["coordinator", "triage", "--repo", "hgl-ai", "--json"];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let list = parsed["triage"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "hgl-ai");
    assert_eq!(list[0]["revision"], 3);
    assert_eq!(list[0]["state"], "in-flight");
    assert_eq!(list[0]["in_flight"], true);
    assert_eq!(list[0]["opened_count"], 2);
    assert_eq!(list[0]["opened"], json!([3, 7]));
    assert_eq!(parsed["errors"], json!([]));

    // Raw duplicate global flags and --request fail with EXIT_USAGE before touching hub or stdin.
    let before = cmd.runs.get();
    for bad in [
        &["triage", "--json", "--json"][..],
        &["--json", "coordinator", "triage", "--json"],
        &["triage", "--host-file", "a", "--host-file", "b"],
        &["triage", "--host-file"],
        &["triage", "--request", "missing.json"],
        &["triage", "--request=missing.json"],
        &["triage", "--request"],
        &["--request", "missing.json", "triage"],
    ] {
        let (code, out, err) = run_cmd(&cmd, bad, &mut io::empty());
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}: {err}");
        assert_eq!(out, "", "{bad:?}");
        assert!(err.contains("coordinator triage"), "{err}");
    }
    let req_stdin = ["triage", "--request", "-"];
    let (code, out, err) = run_cmd(&cmd, &req_stdin, &mut PanicRead);
    assert_eq!(code, command::EXIT_USAGE, "{err}");
    assert_eq!(out, "");
    assert!(err.contains("no request file"), "{err}");
    assert_eq!(cmd.runs.get(), before);

    // Non-triage invocations are ignored by check_raw, including a file named "triage".
    for other in [
        &["blocked", "--json", "--json"][..],
        &["--host-file", "triage"],
        &["accounts", "--json"],
    ] {
        let raw: Vec<String> = other.iter().map(|a| (*a).to_owned()).collect();
        assert!(!triage::check_raw(&raw).unwrap(), "{other:?}");
    }
}

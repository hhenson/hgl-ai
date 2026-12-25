//! `hgl-ai coordinator blocked` CLI parsing, filtering, rendering and relay read (#5533).
use hgl_ai_coordinator::blocked::{self, Asked};
use hgl_ai_kit::clock::{Clock, Time};
use hgl_ai_kit::command;
use hgl_ai_kit::hub::{
    self, Answer, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions, Seat,
    SendReceipt, key_token, memory::MemoryHub,
};
use hgl_ai_kit::testing::relay::PlayedRelay;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, sync::Arc};

fn ctx(args: &[&str]) -> command::Ctx {
    command::Ctx {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    }
}

fn blocked_key(repo: &str, issue: u64) -> String {
    let token = key_token(repo).unwrap();
    format!("doc.coordinator.blocked.{token}.{issue}")
}

fn held_doc(repo: &str, issue: u64, host: &str, seat: &str) -> Value {
    json!({
        "task": { "repo": repo, "issue": issue },
        "item": issue.to_string(),
        "host": host,
        "assignment": {
            "seat": seat,
            "tree_host": host,
            "handoff_seq": null,
            "created_at": "20261218T160000Z"
        },
        "waiver": null,
        "start": null,
        "state": "blocked",
        "reasons": [
            {
                "code": "dispatch_hold",
                "reference": "7",
                "since": "20261218T160000Z",
                "detail": "hold 7: disk check",
                "clears": "clear the dispatch hold"
            }
        ]
    })
}

fn waits_doc(repo: &str, issue: u64, reference: &str) -> Value {
    json!({
        "task": { "repo": repo, "issue": issue },
        "item": issue.to_string(),
        "host": null,
        "assignment": null,
        "waiver": null,
        "start": null,
        "state": "blocked",
        "reasons": [
            {
                "code": "waits_on_change",
                "reference": reference,
                "since": "20261218T170000Z",
                "detail": "waiting on prerequisite change",
                "clears": "the change lands"
            }
        ]
    })
}

async fn seeded_hub() -> (MemoryHub, Arc<dyn Hub>) {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");

    let key = blocked_key("beta", 1);
    let doc = waits_doc("beta", 1, "beta#99");
    coord.doc_create(&key, doc).await.unwrap();

    let key = blocked_key("hgl-ai", 10);
    let mut doc = held_doc("hgl-ai", 10, "build-1", "impl-2");
    doc["waiver"] = json!("waiver-1");
    coord.doc_create(&key, doc).await.unwrap();

    // Create then update hgl-ai#2 (bucket revs 3 -> 4) to test updated revisions and numeric sort.
    let key = blocked_key("hgl-ai", 2);
    let initial = waits_doc("hgl-ai", 2, "hgl-ai#1");
    let rev = coord.doc_create(&key, initial).await.unwrap();
    let updated = held_doc("hgl-ai", 2, "build-2", "impl-1");
    coord.doc_update(&key, updated, rev).await.unwrap();

    // Repository name with dot and underscore plus multiple reasons.
    let key = blocked_key("alpha.repo_1", 5);
    let mut multi = waits_doc("alpha.repo_1", 5, "alpha.repo_1#4");
    multi["reasons"].as_array_mut().unwrap().push(json!({
        "code": "owner_question",
        "reference": "q-12",
        "since": "20261218T180000Z",
        "detail": "awaiting owner decision",
        "clears": "owner answers q-12"
    }));
    coord.doc_create(&key, multi).await.unwrap();

    let reader: Arc<dyn Hub> = Arc::new(memory.connect("operator"));
    (memory, reader)
}

#[test]
fn argument_parsing_accepts_valid_forms_and_rejects_bad_invocations_with_usage() {
    let got = blocked::asked(&ctx(&["blocked"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let got = blocked::asked(&ctx(&["coordinator", "blocked"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let got = blocked::asked(&ctx(&["blocked", "--repo", "hgl-ai"])).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            repo: Some("hgl-ai".into()),
        })
    );
    let args = ["coordinator", "blocked", "--repo=alpha.repo_1"];
    let got = blocked::asked(&ctx(&args)).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            repo: Some("alpha.repo_1".into()),
        })
    );
    // Leading hyphen is valid in kit::hub::is_repo and doc.coordinator.blocked.v1;
    // literal double-dash names are passed inline via --repo=--name.
    for args in [
        &["blocked", "--repo", "-leading"][..],
        &["blocked", "--repo=-leading"],
    ] {
        let got = blocked::asked(&ctx(args)).unwrap();
        assert_eq!(
            got,
            Some(Asked {
                repo: Some("-leading".into()),
            }),
            "{args:?}"
        );
    }
    let args = ["blocked", "--repo=--name"];
    let got = blocked::asked(&ctx(&args)).unwrap();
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
        &["coordinator", "accounts", "--blocked"],
        &["why", "hgl-ai#1"],
        &["again", "d-1", "--reason", "go"],
    ] {
        let got = blocked::asked(&ctx(other)).unwrap();
        assert_eq!(got, None, "{other:?}");
    }

    // --request is refused with Usage before touching the hub.
    let mut with_req = ctx(&["blocked"]);
    with_req.request = Some(json!({}));
    let err = blocked::asked(&with_req).unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_USAGE);
    let msg = err.to_string();
    assert!(msg.contains("no request file"), "{msg}");

    for bad in [
        &["blocked", "--repo"][..],
        &["blocked", "--repo", "--unknown"],
        &["blocked", "--repo", "--repo"],
        &["blocked", "--repo", "--repo", "hgl-ai"],
        &["blocked", "--repo", ""],
        &["blocked", "--repo="],
        &["blocked", "--repo", "a/b"],
        &["blocked", "--repo", ".hidden"],
        &["blocked", "--repo=a*b"],
        &["blocked", "--repo", "hgl-ai", "--repo", "other"],
        &["blocked", "--json=true"],
        &["blocked", "--unknown"],
        &["blocked", "extra"],
    ] {
        let err = blocked::asked(&ctx(bad)).unwrap_err();
        let code = command::exit_code_for(&err);
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}");
        let msg = err.to_string();
        assert!(msg.contains("coordinator blocked"), "{bad:?}: {msg}");
    }
}

#[tokio::test]
async fn empty_state_returns_clear_message_and_empty_json() {
    let (memory, _) = MemoryHub::scripted();
    let reader = memory.connect("operator");

    let all = blocked::show(&reader, &Asked::default()).await.unwrap();
    assert_eq!(all.text, "no blocked tasks\n");
    assert_eq!(all.value, json!({ "blocked": [], "errors": [] }));

    let by_repo = blocked::show(
        &reader,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(by_repo.text, "no blocked tasks for hgl-ai\n");
    assert_eq!(by_repo.value, json!({ "blocked": [], "errors": [] }));
}

#[tokio::test]
async fn multiple_repos_deterministic_order_repo_filtering_and_revisions() {
    let (_memory, reader) = seeded_hub().await;
    let hub = reader.as_ref();

    let all = blocked::show(hub, &Asked::default()).await.unwrap();
    assert_eq!(all.value["errors"], json!([]));
    let list = all.value["blocked"].as_array().unwrap();
    let ids: Vec<String> = list
        .iter()
        .map(|row| {
            let repo = row["task"]["repo"].as_str().unwrap();
            let issue = row["task"]["issue"].as_u64().unwrap();
            format!("{repo}#{issue}")
        })
        .collect();
    assert_eq!(ids, ["alpha.repo_1#5", "beta#1", "hgl-ai#2", "hgl-ai#10"]);
    assert_eq!(list[0]["revision"], 5);
    assert_eq!(list[1]["revision"], 1);
    assert_eq!(list[2]["revision"], 4);
    assert_eq!(list[2]["host"], "build-2");
    assert_eq!(list[2]["assignment"]["seat"], "impl-1");
    assert_eq!(list[3]["revision"], 2);
    assert_eq!(list[3]["waiver"], "waiver-1");
    assert_eq!(list[0]["reasons"].as_array().unwrap().len(), 2);

    let text = &all.text;
    for part in [
        "alpha.repo_1#5 (rev 5) item 5\n",
        "  waits_on_change alpha.repo_1#4 since 20261218T170000Z: waiting on prerequisite change; clears when: the change lands\n",
        "  owner_question q-12 since 20261218T180000Z: awaiting owner decision; clears when: owner answers q-12\n",
        "beta#1 (rev 1) item 1\n",
        "hgl-ai#2 (rev 4) item 2, host build-2, seat impl-1\n",
        "hgl-ai#10 (rev 2) item 10, host build-1, seat impl-2, waiver waiver-1\n",
    ] {
        assert!(text.contains(part), "missing {part:?} in:\n{text}");
    }

    // Filter by --repo hgl-ai.
    let hgl = blocked::show(
        hub,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    let hgl_ids: Vec<u64> = hgl.value["blocked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["task"]["issue"].as_u64().unwrap())
        .collect();
    assert_eq!(hgl_ids, [2, 10]);

    // Filter by repository containing '.' and '_'.
    let special = blocked::show(
        hub,
        &Asked {
            repo: Some("alpha.repo_1".into()),
        },
    )
    .await
    .unwrap();
    let special_list = special.value["blocked"].as_array().unwrap();
    assert_eq!(special_list.len(), 1);
    assert_eq!(special_list[0]["task"]["repo"], "alpha.repo_1");
    assert_eq!(special_list[0]["task"]["issue"], 5);

    // Filter matching no blocked tasks.
    let none = blocked::show(
        hub,
        &Asked {
            repo: Some("missing".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(none.value, json!({ "blocked": [], "errors": [] }));
    let text = &none.text;
    assert!(text.contains("no blocked tasks for missing"), "{text}");
}

#[tokio::test]
async fn skips_withdrawn_and_deleted_docs_and_surfaces_invalid_docs_without_hiding_others() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");

    // Valid blocked document.
    let key = blocked_key("hgl-ai", 10);
    let doc = held_doc("hgl-ai", 10, "build-1", "impl-1");
    coord.doc_create(&key, doc).await.unwrap();

    // Withdrawn document must be skipped silently.
    let key = blocked_key("hgl-ai", 11);
    coord
        .doc_create(&key, json!({ "withdrawn": true }))
        .await
        .unwrap();

    // Deleted document is absent and must not appear.
    let key = blocked_key("hgl-ai", 12);
    let doc = waits_doc("hgl-ai", 12, "hgl-ai#1");
    let rev = coord.doc_create(&key, doc).await.unwrap();
    coord.doc_delete(&key, rev).await.unwrap();

    // Invalid documents that must be surfaced without hiding hgl-ai#10.
    let key = blocked_key("hgl-ai", 13);
    let mut bad_state = waits_doc("hgl-ai", 13, "hgl-ai#1");
    bad_state["state"] = json!("eligible");
    coord.doc_create(&key, bad_state).await.unwrap();

    let key = blocked_key("hgl-ai", 14);
    let no_reasons = json!({
        "task": { "repo": "hgl-ai", "issue": 14 },
        "item": "14",
        "state": "blocked"
    });
    coord.doc_create(&key, no_reasons).await.unwrap();

    let key = blocked_key("hgl-ai", 15);
    let no_clears = json!({
        "task": { "repo": "hgl-ai", "issue": 15 },
        "item": "15",
        "state": "blocked",
        "reasons": [
            {
                "code": "waits_on_change",
                "reference": "hgl-ai#1",
                "since": "20261218T170000Z",
                "detail": "missing clears"
            }
        ]
    });
    coord.doc_create(&key, no_clears).await.unwrap();

    // Task mismatch against key.
    let key = blocked_key("hgl-ai", 16);
    let mismatch = waits_doc("hgl-ai", 999, "hgl-ai#1");
    coord.doc_create(&key, mismatch).await.unwrap();

    // Assignment missing required nullable handoff_seq field.
    let key = blocked_key("hgl-ai", 17);
    let mut missing_handoff = held_doc("hgl-ai", 17, "build-1", "impl-1");
    missing_handoff["assignment"]
        .as_object_mut()
        .unwrap()
        .remove("handoff_seq");
    coord.doc_create(&key, missing_handoff).await.unwrap();

    // Assignment with negative handoff_seq violates minimum: 0.
    let key = blocked_key("hgl-ai", 18);
    let mut neg_handoff = held_doc("hgl-ai", 18, "build-1", "impl-1");
    neg_handoff["assignment"]["handoff_seq"] = json!(-1);
    coord.doc_create(&key, neg_handoff).await.unwrap();

    // Invalid key under the prefix.
    let bad_key = "doc.coordinator.blocked.hgl-ai.notanumber";
    let stub = json!({ "state": "blocked" });
    coord.doc_create(bad_key, stub).await.unwrap();

    // Invalid document in another repository (must be excluded by --repo hgl-ai).
    let key = blocked_key("other", 20);
    coord.doc_create(&key, json!("corrupt")).await.unwrap();

    let all = blocked::show(&reader, &Asked::default()).await.unwrap();
    let valid = all.value["blocked"].as_array().unwrap();
    assert_eq!(valid.len(), 1);
    assert_eq!(valid[0]["task"], json!({ "repo": "hgl-ai", "issue": 10 }));
    let errors = all.value["errors"].as_array().unwrap();
    let err_keys: Vec<&str> = errors.iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(
        err_keys,
        [
            "doc.coordinator.blocked.hgl-ai.13",
            "doc.coordinator.blocked.hgl-ai.14",
            "doc.coordinator.blocked.hgl-ai.15",
            "doc.coordinator.blocked.hgl-ai.16",
            "doc.coordinator.blocked.hgl-ai.17",
            "doc.coordinator.blocked.hgl-ai.18",
            "doc.coordinator.blocked.hgl-ai.notanumber",
            "doc.coordinator.blocked.other.20",
        ]
    );
    let text = &all.text;
    assert!(text.contains("hgl-ai#10 (rev 1)"), "{text}");
    for key in &err_keys {
        let want = format!("warning: unreadable document {key}:");
        assert!(text.contains(&want), "missing {want:?} in:\n{text}");
    }

    // --repo hgl-ai skips other's invalid doc but keeps hgl-ai's valid and invalid docs.
    let filtered = blocked::show(
        &reader,
        &Asked {
            repo: Some("hgl-ai".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(filtered.value["blocked"].as_array().unwrap().len(), 1);
    let filtered_keys: Vec<&str> = filtered.value["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["key"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_keys.len(), 7);
    assert!(!filtered_keys.contains(&"doc.coordinator.blocked.other.20"));
}

#[tokio::test]
async fn leading_hyphen_repo_can_be_listed_and_filtered() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");

    let key = blocked_key("-leading", 3);
    let doc = waits_doc("-leading", 3, "-leading#2");
    coord.doc_create(&key, doc).await.unwrap();

    let key = blocked_key("--double", 5);
    let doc = waits_doc("--double", 5, "--double#1");
    coord.doc_create(&key, doc).await.unwrap();

    let key = blocked_key("other", 4);
    let doc = waits_doc("other", 4, "other#1");
    coord.doc_create(&key, doc).await.unwrap();

    let filter = blocked::asked(&ctx(&["blocked", "--repo=-leading"]))
        .unwrap()
        .unwrap();
    let done = blocked::show(&reader, &filter).await.unwrap();
    let list = done.value["blocked"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["task"], json!({ "repo": "-leading", "issue": 3 }));
    assert!(done.text.contains("-leading#3 (rev 1)"), "{}", done.text);

    let filter = blocked::asked(&ctx(&["blocked", "--repo=--double"]))
        .unwrap()
        .unwrap();
    let done = blocked::show(&reader, &filter).await.unwrap();
    let list = done.value["blocked"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["task"], json!({ "repo": "--double", "issue": 5 }));
    assert!(done.text.contains("--double#5 (rev 2)"), "{}", done.text);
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

    let key_a = blocked_key("hgl-ai", 1);
    let doc_a = waits_doc("hgl-ai", 1, "hgl-ai#100");
    coord.doc_create(&key_a, doc_a).await.unwrap();

    let key_e = blocked_key("hgl-ai", 5);
    let doc_e = waits_doc("hgl-ai", 5, "hgl-ai#101");
    coord.doc_create(&key_e, doc_e).await.unwrap();

    let key_b = blocked_key("hgl-ai", 2);
    let key_c = blocked_key("hgl-ai", 3);
    let key_d = blocked_key("hgl-ai", 4);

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

    let done = blocked::show(&hub, &Asked::default()).await.unwrap();
    let issues: Vec<u64> = done.value["blocked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["task"]["issue"].as_u64().unwrap())
        .collect();
    assert_eq!(issues, [1, 5]);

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
        done.text.contains("hgl-ai#1 (rev 1)")
            && done.text.contains("hgl-ai#5 (rev 2)")
            && done
                .text
                .contains(&format!("warning: unreadable document {key_b}:"))
            && done
                .text
                .contains(&format!("warning: unreadable document {key_c}:")),
        "{}",
        done.text
    );

    // If listing keys itself fails with Unreachable, the command still returns EXIT_UNREACHABLE.
    let down = FaultyReadHub {
        inner,
        list_error: Some(HubError::Unreachable {
            url: "nats://hub".into(),
            reason: "connection refused".into(),
        }),
        extra_keys: Vec::new(),
        faults: BTreeMap::new(),
    };
    let err = blocked::show(&down, &Asked::default()).await.unwrap_err();
    assert_eq!(command::exit_code_for(&err), command::EXIT_UNREACHABLE);
}

#[tokio::test]
async fn untrusted_text_is_redacted_and_escaped_in_text_and_json() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");
    let secret = ["sk-", "ant-secret0123456789abcdef"].concat();
    let home = ["/", "home", "/alice/keys/id"].concat();
    let dirty = format!("line1\n\x1b[31m {secret} {home}");

    let host = format!("host\n{secret}");
    let mut doc = held_doc("hgl-ai", 42, &host, "impl-1");
    doc["reasons"][0]["detail"] = json!(dirty);
    doc["reasons"][0]["clears"] = json!(format!("clear {home}\r\nnow"));
    let key = blocked_key("hgl-ai", 42);
    coord.doc_create(&key, doc).await.unwrap();

    // Also verify invalid doc diagnostics redact untrusted values and escape controls.
    let bad_state = format!("bad\n\x1b[31m {secret} {home}");
    let bad_doc = json!({
        "task": { "repo": "hgl-ai", "issue": 43 },
        "item": "43",
        "state": bad_state,
        "reasons": []
    });
    let key = blocked_key("hgl-ai", 43);
    coord.doc_create(&key, bad_doc).await.unwrap();

    let done = blocked::show(&reader, &Asked::default()).await.unwrap();
    let text = &done.text;
    assert!(!text.contains(&secret), "{text}");
    assert!(!text.contains(&home), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    // Exactly 3 lines: header, reason, and warning.
    assert_eq!(text.lines().count(), 3, "{text}");

    let json_text = done.value.to_string();
    assert!(!json_text.contains(&secret), "{json_text}");
    assert!(!json_text.contains(&home), "{json_text}");
    assert!(!json_text.contains('\x1b'), "{json_text}");
}

// PlayedRelay exercises coordinator's command::hub turn-relay transport without a host file;
// live bridge relay policy for doc.coordinator.blocked.* is tracked separately in #5569.
#[tokio::test]
async fn works_through_a_turns_relay_without_a_host_file() {
    let (memory, _) = seeded_hub().await;
    let bridge: Arc<dyn Hub> = Arc::new(memory.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "deputy", "deputy", &[])
        .await
        .unwrap();
    let turn = command::Ctx {
        args: ["coordinator", "blocked", "--repo", "beta"]
            .map(str::to_owned)
            .to_vec(),
        env: relay.env(),
        ..Default::default()
    };
    let filter = blocked::asked(&turn).unwrap().unwrap();
    let hub = command::hub(&turn, || anyhow::bail!("a turn reads no host file"))
        .await
        .unwrap();
    let done = blocked::show(hub.as_ref(), &filter).await.unwrap();
    let list = done.value["blocked"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["task"], json!({ "repo": "beta", "issue": 1 }));
    assert!(!relay.exchanges().is_empty());
}

struct PanicRead;

impl io::Read for PanicRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("stdin must not be read when --request is rejected");
    }
}

struct BlockedCmd {
    hub: Arc<dyn Hub>,
    runtime: tokio::runtime::Runtime,
    runs: std::cell::Cell<usize>,
}

impl command::Command for BlockedCmd {
    fn unit(&self) -> &str {
        "coordinator"
    }

    fn version(&self) -> &str {
        "test"
    }

    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        let filter = blocked::asked(ctx)?.expect("blocked command");
        self.runs.set(self.runs.get() + 1);
        let read = blocked::show(self.hub.as_ref(), &filter);
        self.runtime.block_on(read)
    }
}

fn run_cmd(cmd: &BlockedCmd, args: &[&str], stdin: &mut dyn io::Read) -> (i32, String, String) {
    use command::run_parsed;
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let parsed = blocked::parse_args(&args, stdin);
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
    let cmd = BlockedCmd {
        hub: reader,
        runtime,
        runs: std::cell::Cell::new(0),
    };

    // Text mode prints concise summary and not JSON.
    let args = ["coordinator", "blocked"];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("hgl-ai#2 (rev 4)"), "{out}");
    assert!(out.contains("beta#1 (rev 1)"), "{out}");
    assert!(serde_json::from_str::<Value>(&out).is_err());

    // --json mode prints valid JSON with filtered blocked tasks and revisions.
    let args = ["coordinator", "blocked", "--repo", "hgl-ai", "--json"];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let list = parsed["blocked"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["task"], json!({ "repo": "hgl-ai", "issue": 2 }));
    assert_eq!(list[0]["revision"], 4);
    assert_eq!(list[1]["task"], json!({ "repo": "hgl-ai", "issue": 10 }));
    assert_eq!(list[1]["revision"], 2);
    assert_eq!(parsed["errors"], json!([]));

    // Raw duplicate global flags and --request fail with EXIT_USAGE before touching hub or stdin.
    let before = cmd.runs.get();
    for bad in [
        &["blocked", "--json", "--json"][..],
        &["--json", "coordinator", "blocked", "--json"],
        &["blocked", "--host-file", "a", "--host-file", "b"],
        &["blocked", "--host-file"],
        &["blocked", "--request", "missing.json"],
        &["blocked", "--request=missing.json"],
        &["blocked", "--request"],
        &["--request", "missing.json", "blocked"],
    ] {
        let (code, out, err) = run_cmd(&cmd, bad, &mut io::empty());
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}: {err}");
        assert_eq!(out, "", "{bad:?}");
        assert!(err.contains("coordinator blocked"), "{err}");
    }
    let req_stdin = ["blocked", "--request", "-"];
    let (code, out, err) = run_cmd(&cmd, &req_stdin, &mut PanicRead);
    assert_eq!(code, command::EXIT_USAGE, "{err}");
    assert_eq!(out, "");
    assert!(err.contains("no request file"), "{err}");
    assert_eq!(cmd.runs.get(), before);

    // Non-blocked invocations are ignored by check_raw.
    let other: Vec<String> = ["accounts", "--blocked", "--json", "--json"]
        .map(str::to_owned)
        .to_vec();
    assert!(!blocked::check_raw(&other).unwrap());
}

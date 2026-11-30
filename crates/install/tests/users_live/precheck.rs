use super::*;

#[tokio::test]
async fn precheck_rules_account_boundary_and_cas() {
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    let writer = hub.bus("precheck-rules").await;
    let seat = hub.bus("build-1").await;
    let coord = hub.bus("hub-coord").await;
    let screen = hub.bus("screen").await;
    let (_, old) = seat.precheck_rules_get().await.unwrap().unwrap();
    let revision = writer
        .precheck_rules_set("{\"rules\":[],\"reason\":\"test\"}", old)
        .await
        .unwrap();
    assert!(matches!(
        writer.precheck_rules_set("{}", old).await,
        Err(BusError::Conflict { .. })
    ));
    for reader in [&seat, &coord, &screen] {
        assert_eq!(
            reader.precheck_rules_get().await.unwrap().unwrap().1,
            revision
        );
        assert!(reader.precheck_rules_set("{}", revision).await.is_err());
    }
    assert_eq!(
        seat.precheck_rules_get().await.unwrap().unwrap().1,
        revision
    );
    let (client, mut denied) = spy(&hub, "precheck-rules").await;
    let subjects = [
        "$KV.HGL_STATE.forbidden",
        "$KV.HGL_PRECHECK.counter.forbidden",
        "$KV.HGL_SCREEN.rule.forbidden",
        "hgl.notes.w1",
    ];
    for subject in subjects {
        client
            .publish(local_subject(subject), "no".into())
            .await
            .unwrap();
    }
    client.flush().await.unwrap();
    for subject in subjects {
        assert!(!stored(&admin, subject).await, "{subject}");
    }
    // A denial may be reported either by the local permission check or by no account import.
    let _ = &mut denied;
}

#[tokio::test]
async fn precheck_rules_initial_creation() {
    let Some(hub) = Hub::accounts() else { return };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let seat = hub.bus("build-1").await;
    let writer = hub.bus("precheck-rules").await;
    assert!(seat.precheck_rules_get().await.unwrap().is_none());
    let rev = writer
        .precheck_rules_set("{\"rules\":[],\"reason\":\"initial\"}", 0)
        .await
        .unwrap();
    assert_eq!(seat.precheck_rules_get().await.unwrap().unwrap().1, rev);
    assert!(matches!(
        writer.precheck_rules_set("{}", 0).await,
        Err(BusError::Conflict { .. })
    ));
}

#[tokio::test]
async fn precheck_both_layouts_roles_admin_and_tombstones() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let writer = hub.bus("precheck-rules").await;
        let reader = hub.bus("build-1").await;
        assert!(reader.precheck_rules_get().await.unwrap().is_none());
        let revision = writer.precheck_rules_set("first", 0).await.unwrap();
        assert_eq!(
            writer.precheck_rules_get().await.unwrap().unwrap(),
            ("first".into(), revision)
        );
        assert_eq!(
            admin.precheck_rules_get().await.unwrap().unwrap(),
            ("first".into(), revision)
        );
        assert_eq!(
            reader.precheck_rules_get().await.unwrap().unwrap().1,
            revision
        );
        let next = admin.precheck_rules_set("second", revision).await.unwrap();
        assert_eq!(reader.precheck_rules_get().await.unwrap().unwrap().1, next);
        let js = hub.admin_js().await;
        let kv = js.get_key_value(hgl_ai_proto::KV_PRECHECK).await.unwrap();
        kv.delete("rules").await.unwrap();
        assert!(reader.precheck_rules_get().await.unwrap().is_none());
        let deleted = writer.precheck_rules_set("recreated", 0).await.unwrap();
        assert_eq!(
            reader.precheck_rules_get().await.unwrap().unwrap(),
            ("recreated".into(), deleted)
        );
        assert!(matches!(
            writer.precheck_rules_set("overwrite", 0).await,
            Err(BusError::Conflict { .. })
        ));
        kv.purge("rules").await.unwrap();
        assert!(reader.precheck_rules_get().await.unwrap().is_none());
        let purged = writer.precheck_rules_set("after-purge", 0).await.unwrap();
        assert_eq!(
            reader.precheck_rules_get().await.unwrap().unwrap().1,
            purged
        );
    }
}

#[tokio::test]
async fn precheck_single_account_coord_and_console_boundaries() {
    let Some(hub) = Hub::start() else { return };
    let admin = seeded(&hub).await;
    let coord = hub.raw("hub-coord").await;
    let js = jetstream::new(coord);
    js.publish("$KV.HGL_PRECHECK.counter.PC-1", "counter".into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(stored(&admin, "$KV.HGL_PRECHECK.counter.PC-1").await);
    let (console, mut denied) = spy(&hub, "console").await;
    for key in ["rules", "counter.PC-1"] {
        let subject = format!("$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.{key}");
        console.publish(subject, "".into()).await.unwrap();
    }
    console.flush().await.unwrap();
    assert_eq!(refusals(&mut denied, 2).await.len(), 2);
}

#[tokio::test]
async fn precheck_concurrent_writers_compare_revision() {
    let Some(hub) = Hub::accounts() else { return };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let first = hub.bus("precheck-rules").await;
    let second = hub.bus("precheck-rules").await;
    let reader = hub.bus("build-1").await;
    let base = first.precheck_rules_set("base", 0).await.unwrap();
    let (a, b) = tokio::join!(
        first.precheck_rules_set("a", base),
        second.precheck_rules_set("b", base)
    );
    assert!(a.is_ok() ^ b.is_ok());
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(BusError::Conflict { .. })) | (Err(BusError::Conflict { .. }), Ok(_))
    ));
    let (value, revision) = reader.precheck_rules_get().await.unwrap().unwrap();
    assert_eq!(revision, a.or(b).unwrap());
    assert!(value == "a" || value == "b");
    let js = hub.admin_js().await;
    js.get_key_value(hgl_ai_proto::KV_PRECHECK)
        .await
        .unwrap()
        .delete("rules")
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        first.precheck_rules_set("a", 0),
        second.precheck_rules_set("b", 0)
    );
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(BusError::Conflict { .. })) | (Err(BusError::Conflict { .. }), Ok(_))
    ));
    assert_eq!(
        reader.precheck_rules_get().await.unwrap().unwrap().1,
        a.or(b).unwrap()
    );
}

#[tokio::test]
async fn precheck_writer_reads_only_the_rule_key_on_both_layouts() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = seeded(&hub).await;
        let writer = hub.bus("precheck-rules").await;
        assert_eq!(
            writer.precheck_rules_get().await.unwrap().unwrap().0,
            "seed"
        );
        let store = admin
            .get_key_value(hgl_ai_proto::KV_PRECHECK)
            .await
            .unwrap();
        store.put("counter.PC-1", "counter".into()).await.unwrap();
        store.put("other", "private".into()).await.unwrap();
        let (client, mut denied) = spy(&hub, "precheck-rules").await;
        for key in ["counter.PC-1", "other"] {
            let subject = format!("$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.{key}");
            client
                .publish(
                    if accounts {
                        local_subject(&subject)
                    } else {
                        subject
                    },
                    "".into(),
                )
                .await
                .unwrap();
        }
        client.flush().await.unwrap();
        assert_eq!(refusals(&mut denied, 2).await.len(), 2);
    }
}

#[tokio::test]
async fn precheck_mailbox_authenticates_writers_and_reuses_replies_on_both_layouts() {
    use hgl_ai_proto::precheck::{ModelBinding, ModelStatus, RunId, RunReply, RunRequest};
    use hgl_ai_proto::{Family, KV_PRECHECK_RUNS, Runtime};

    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = seeded(&hub).await;
        let coord = hub.bus("hub-coord").await;
        let seat = hub.bus("build-1").await;
        let first = hub.bus("precheck").await;
        let second = hub.bus("precheck").await;
        let request = RunRequest {
            id: RunId {
                digest: "a".repeat(40),
                binding: Seat::new("fast").unwrap(),
            },
            model: ModelBinding {
                runtime: Runtime::Claude,
                family: Family::Claude,
                model: "fast".into(),
                effort: None,
            },
            prompt: "Redacted diff".into(),
        };
        let id = &request.id;
        let reply = RunReply {
            status: ModelStatus::Complete,
            text: "first result".into(),
            tokens: None,
        };
        assert!(first.precheck_request_create(&request).await.is_err());
        assert!(seat.precheck_request_create(&request).await.is_err());
        coord.precheck_request_create(&request).await.unwrap();
        assert_eq!(first.precheck_requests().await.unwrap(), vec![id.clone()]);
        let before = first.precheck_request_get(id).await.unwrap().unwrap();
        assert_eq!(before.request.prompt, request.prompt);
        assert!(seat.precheck_request_get(id).await.is_err());
        assert!(coord.precheck_claim(id).await.is_err());
        assert!(coord.precheck_reply_create(id, &reply).await.is_err());
        assert!(first.precheck_reply_get(id).await.is_err());
        let (a, b) = tokio::join!(first.precheck_claim(id), second.precheck_claim(id));
        assert_ne!(a.unwrap(), b.unwrap());
        assert!(first.precheck_reply_create(id, &reply).await.unwrap());
        drop(first);
        drop(second);
        drop(coord);

        let worker = hub.bus("precheck").await;
        let coord = hub.bus("hub-coord").await;
        coord.precheck_request_create(&request).await.unwrap();
        assert_eq!(
            worker
                .precheck_request_get(id)
                .await
                .unwrap()
                .unwrap()
                .created,
            before.created
        );
        assert!(!worker.precheck_claim(id).await.unwrap());
        assert!(
            !worker
                .precheck_reply_create(id, &RunReply::unavailable(ModelStatus::Failed))
                .await
                .unwrap()
        );

        let reply_key = format!(
            "$KV.{KV_PRECHECK_RUNS}.precheck.reply.{}.{}",
            id.digest, id.binding
        );
        let (client, mut denied) = spy(&hub, "precheck").await;
        let route = |s: &str| {
            if accounts {
                local_subject(s)
            } else {
                s.to_owned()
            }
        };
        // Even a publish bypassing the library's revision precondition cannot overwrite.
        let js = jetstream::new(client.clone());
        assert!(
            js.publish(route(&reply_key), "{}".into())
                .await
                .unwrap()
                .await
                .is_err()
        );
        assert_eq!(
            coord.precheck_reply_get(id).await.unwrap().unwrap().text,
            reply.text
        );

        let oversized = RunId {
            digest: "b".repeat(40),
            binding: id.binding.clone(),
        };
        let oversized_key = format!(
            "$KV.{KV_PRECHECK_RUNS}.precheck.reply.{}.{}",
            oversized.digest, oversized.binding,
        );
        let oversized_reply = RunReply {
            status: ModelStatus::Complete,
            text: "x".repeat(hgl_ai_proto::precheck::MAX_REPLY_BYTES + 1),
            tokens: None,
        };
        assert!(
            worker
                .precheck_reply_create(&oversized, &oversized_reply)
                .await
                .is_err()
        );
        js.publish(
            route(&oversized_key),
            serde_json::to_vec(&oversized_reply).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        assert!(matches!(
            coord.precheck_reply_get(&oversized).await,
            Err(BusError::Undecodable { .. })
        ));

        let subjects = [
            "$KV.HGL_STATE.forbidden",
            "$KV.HGL_PRECHECK.rules",
            "$KV.HGL_USAGE.forbidden",
            "hgl.notes.w1",
            "$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.rules",
            "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.seed.a",
            "$JS.API.STREAM.MSG.GET.HGL_NOTES",
        ];
        for subject in subjects {
            client
                .publish(route(subject), "forged".into())
                .await
                .unwrap();
        }
        client.flush().await.unwrap();
        assert_eq!(
            refusals(&mut denied, subjects.len()).await.len(),
            subjects.len()
        );
        for subject in [
            "$KV.HGL_STATE.forbidden",
            "$KV.HGL_USAGE.forbidden",
            "hgl.notes.w1",
        ] {
            assert!(!stored(&admin, subject).await, "{subject}");
        }
        assert_eq!(coord.precheck_rules_get().await.unwrap().unwrap().0, "seed");
    }
}

use super::*;

/// Every role reads and writes all its row gives it, across the account boundary: the
/// hub's account info, buckets by key, by sequence and through a pull consumer, streams
/// through a durable with acknowledgement, its feed, `HGL_OWNER` by sequence, and every
/// write by publish and by bucket put.
#[tokio::test]
async fn accounts_every_role_reads_and_writes_its_rows() {
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    let state = admin.get_key_value(hgl_ai_proto::KV_STATE).await.unwrap();
    for key in [
        "coord.gate-speed.seed",
        hgl_ai_proto::GATE_SPEED_CONSOLE,
        "owner-land.seed.1",
    ] {
        state.put(key, "seed".into()).await.unwrap();
    }
    for _ in 0..2 {
        admin
            .publish(hgl_ai_proto::GATE_SPEED_PAGE, "seed".into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    let rows = access_table();
    let mut expected_caps = "seed";
    for (role, who) in ROLE_USERS {
        let (conn, mut rx) = spy(&hub, who).await;
        let js = jetstream::with_prefix(conn.clone(), hgl_ai_proto::HUB_API_PREFIX);
        for row in &rows {
            if matches!(&row.target, Target::Keys { bucket, .. } if bucket == hgl_ai_proto::KV_PRECHECK_RUNS || bucket == hgl_ai_proto::KV_PRECHECK_REQUESTS)
            {
                continue; // The dedicated mailbox test uses immutable, typed records.
            }
            let a = row.of(role);
            let what = format!("{who} ({role}) {:?} {a:?}", row.target);
            if a.reads() {
                match &row.target {
                    Target::AccountInfo => {
                        assert!(js.query_account().await.unwrap().streams > 0, "{what}");
                    }
                    Target::StreamInfo(stream) => {
                        js.get_stream(stream).await.expect(&what);
                    }
                    Target::Keys { bucket, keys }
                        if matches!(
                            keys.as_str(),
                            "idle-intake.>"
                                | "idle-intake-ack.>"
                                | hgl_ai_proto::capacity::KEY
                                | hgl_ai_proto::KEY_COORD_OPERATOR
                                | hgl_ai_proto::KEY_COORD_TASK_HEADS
                        ) =>
                    {
                        let store = js.get_key_value(bucket).await.expect(&what);
                        for key in [sample(keys, "seed"), "seed.a".into()] {
                            let expected = if key == hgl_ai_proto::capacity::KEY
                                || key == hgl_ai_proto::KEY_COORD_OPERATOR
                                || key == hgl_ai_proto::KEY_COORD_TASK_HEADS
                            {
                                expected_caps
                            } else {
                                "seed"
                            };
                            assert_eq!(
                                store.get(&key).await.expect(&what).as_deref(),
                                Some(expected.as_bytes()),
                                "{what}: {key}"
                            );
                        }
                    }
                    Target::Keys { bucket, keys } if keys != ">" => {
                        // Some keys: a direct get by subject, and no more: no other key,
                        // no stream state (counts, key names), no consumer.
                        let p = hgl_ai_proto::HUB_API_PREFIX;
                        let s = format!("KV_{bucket}");
                        let direct_subject =
                            |key: &str| format!("{p}.DIRECT.GET.{s}.$KV.{bucket}.{key}");
                        let (key, private) = match keys.as_str() {
                            "rules" => ("rules", "counter.seed"),
                            "counter.>" => ("counter.seed", "rules"),
                            "rule.>" => ("rule.seed", "other"),
                            "log.>" => ("log.seed", "other"),
                            "intake.>" => ("intake.seed", "other"),
                            "decisions.log" => ("decisions.log", "seed.a"),
                            "authors.>" => ("authors.seed", "seed.a"),
                            "controller.runbook" => ("controller.runbook", "seed.a"),
                            "controller.runbook.>" => ("controller.runbook.r1", "seed.a"),
                            "forge.findings.>" => ("forge.findings.seed", "seed.a"),
                            hgl_ai_proto::KEY_FORGE_FIXES => {
                                (hgl_ai_proto::KEY_FORGE_FIXES, "seed.a")
                            }
                            hgl_ai_proto::GATE_SPEED_KEYS => ("coord.gate-speed.seed", "seed.a"),
                            hgl_ai_proto::GATE_SPEED_CONSOLE => (keys.as_str(), "seed.a"),
                            hgl_ai_proto::OWNER_LAND_KEYS => ("owner-land.seed.1", "seed.a"),
                            "inbox.release.>" => ("inbox.release.seed", "seed.a"),
                            "schedule.>" => ("schedule.seed", "seed.a"),
                            hgl_ai_proto::SEQUENCE_STATE_KEYS => ("sequence.seed", "seed.a"),
                            hgl_ai_proto::usage_dispatch::KEY => (keys.as_str(), "seed.a"),
                            "st.>" => ("st.seed", "seed.a"),
                            "hb" => ("hb", "seed.a"),
                            // One token: a thread ID; a two-token key is another row's.
                            "*" => ("seed", "seed.a"),
                            "timer.generator" => ("timer.generator", "seed.a"),
                            _ => ("links.a.b", "d.a.b.c"),
                        };
                        let value = if keys == "decisions.log" {
                            "ok"
                        } else {
                            "seed"
                        };
                        let got = conn
                            .request(direct_subject(key), "".into())
                            .await
                            .ok()
                            .map(|m| String::from_utf8_lossy(&m.payload).into_owned());
                        // Exact-key rows already hold a preceding role's `ok` or the seed.
                        if keys == hgl_ai_proto::KEY_FORGE_FIXES {
                            assert!(
                                matches!(got.as_deref(), None | Some("")),
                                "{what}: a new log starts absent"
                            );
                        } else if matches!(
                            keys.as_str(),
                            "rules"
                                | "controller.runbook"
                                | "timer.generator"
                                | hgl_ai_proto::usage_dispatch::KEY
                                | hgl_ai_proto::GATE_SPEED_CONSOLE
                        ) {
                            assert!(
                                matches!(got.as_deref(), Some("seed") | Some("ok")),
                                "{what}: {got:?}"
                            );
                        } else {
                            assert_eq!(got.as_deref(), Some(value), "{what}");
                        }
                        // A narrower row can restrict writes while the broader read grant
                        // still permits other keys and stream reads.
                        if rows.iter().any(|r| {
                            r.of(role).reads()
                                && matches!(&r.target, Target::Keys { bucket: whole, keys } if whole == bucket && keys == ">")
                        }) {
                            continue;
                        }
                        if bucket != hgl_ai_proto::KV_PRECHECK || role == Role::PrecheckRules {
                            let subject = direct_subject(private);
                            expect_denied(
                                &mut rx,
                                &subject,
                                &what,
                                conn.request(subject.clone(), "".into()),
                            )
                            .await;
                        }
                        let stream_info = (role != Role::ScreenRules || bucket != KV_SCREEN)
                            && role != Role::ForgeBackup
                            && (role != Role::Scheduler
                                || (bucket != hgl_ai_proto::KV_LOCKS
                                    && bucket != hgl_ai_proto::KV_STATE))
                            && bucket != hgl_ai_bus::timers::KV_TIMERS;
                        if stream_info {
                            let subject = format!("{p}.STREAM.INFO.{s}");
                            expect_denied(
                                &mut rx,
                                &subject,
                                &what,
                                conn.request(
                                    subject.clone(),
                                    serde_json::json!({"subjects_filter": ">"})
                                        .to_string()
                                        .into(),
                                ),
                            )
                            .await;
                        }
                        for (subject, body) in [
                            (format!("{p}.DIRECT.GET.{s}"), serde_json::json!({"seq": 1})),
                            (
                                format!("{p}.STREAM.MSG.GET.{s}"),
                                serde_json::json!({"seq": 1}),
                            ),
                            (
                                format!("{p}.CONSUMER.CREATE.{s}"),
                                serde_json::json!({"stream_name": s, "config": {}}),
                            ),
                        ] {
                            expect_denied(
                                &mut rx,
                                &subject,
                                &what,
                                conn.request(subject.clone(), body.to_string().into()),
                            )
                            .await;
                        }
                    }
                    Target::Keys { bucket, .. } => {
                        let store = js.get_key_value(bucket).await.expect(&what);
                        assert_eq!(
                            store.get("seed.a").await.expect(&what).unwrap(),
                            "seed",
                            "{what}"
                        );
                        {
                            let s = js.get_stream(format!("KV_{bucket}")).await.unwrap();
                            let first = s.cached_info().state.first_sequence;
                            s.direct_get(first).await.expect(&what);
                            s.get_raw_message(first).await.expect(&what);
                            let c = s
                                .create_consumer(consumer::pull::Config {
                                    ack_policy: consumer::AckPolicy::None,
                                    filter_subject: format!("$KV.{bucket}.seed.>"),
                                    ..Default::default()
                                })
                                .await
                                .expect(&what);
                            assert_eq!(pull(&c, 2).await.len(), 2, "a batch: {what}");
                        }
                    }
                    Target::DirectKeys { bucket, .. } => {
                        let store = js.get_key_value(bucket).await.expect(&what);
                        assert_eq!(
                            store.get("seed.a").await.expect(&what).unwrap(),
                            "seed",
                            "{what}"
                        );
                        let p = hgl_ai_proto::HUB_API_PREFIX;
                        let sn = format!("KV_{bucket}");
                        let subject = format!("{p}.CONSUMER.CREATE.{sn}");
                        expect_denied(
                            &mut rx,
                            &subject,
                            &what,
                            conn.request(
                                subject.clone(),
                                serde_json::json!({"stream_name": sn, "config": {}})
                                    .to_string()
                                    .into(),
                            ),
                        )
                        .await;
                    }
                    Target::LastForSubject { stream, subject } => {
                        let subject = sample(subject, "seed");
                        admin
                            .publish(subject.clone(), "seed".into())
                            .await
                            .unwrap()
                            .await
                            .unwrap();
                        let entry = js
                            .get_stream_no_info(stream)
                            .await
                            .expect(&what)
                            .direct_get_last_for_subject(&subject)
                            .await
                            .expect(&what);
                        assert_eq!(entry.payload, "seed", "{what}");
                    }
                    Target::Canary(bucket) => {
                        // Keys by direct get, a lookup by subject; no consumer of any form,
                        // no listing.
                        let store = js.get_key_value(bucket).await.expect(&what);
                        assert_eq!(store.get("seed.a").await.expect(&what).unwrap(), "seed");
                        let s = js.get_stream(format!("KV_{bucket}")).await.unwrap();
                        s.get_last_raw_message_by_subject(&format!("$KV.{bucket}.seed.a"))
                            .await
                            .expect(&what);
                        let p = hgl_ai_proto::HUB_API_PREFIX;
                        let sn = format!("KV_{bucket}");
                        for (subject, body) in [
                            (
                                format!("{p}.CONSUMER.CREATE.{sn}"),
                                serde_json::json!({"stream_name": sn, "config": {}}),
                            ),
                            (
                                format!("{p}.CONSUMER.CREATE.{sn}.x.$KV.{bucket}.seed.a"),
                                serde_json::json!({"stream_name": sn, "config": {"name": "x", "filter_subject": format!("$KV.{bucket}.seed.a")}}),
                            ),
                            (
                                format!("{p}.CONSUMER.DURABLE.CREATE.{sn}.d"),
                                serde_json::json!({"stream_name": sn, "config": {"durable_name": "d"}}),
                            ),
                            (format!("{p}.CONSUMER.LIST.{sn}"), serde_json::json!({})),
                        ] {
                            expect_denied(
                                &mut rx,
                                &subject,
                                &what,
                                conn.request(subject.clone(), body.to_string().into()),
                            )
                            .await;
                        }
                    }
                    Target::Stream(name)
                    | Target::BySequence(name)
                    | Target::Feed { stream: name, .. } => {
                        let s = js.get_stream(name).await.expect(&what);
                        if !matches!(row.target, Target::Feed { .. }) {
                            s.get_raw_message(1).await.expect(&what);
                        }
                        let durable = match &row.target {
                            Target::Feed { consumer, .. } => Some(consumer.clone()),
                            Target::Stream(_) => Some(format!("probe-{role}")),
                            _ => None,
                        };
                        let Some(durable) = durable else { continue };
                        let c = s
                            .create_consumer(consumer::pull::Config {
                                durable_name: Some(durable.clone()),
                                ack_policy: consumer::AckPolicy::Explicit,
                                ..Default::default()
                            })
                            .await
                            .expect(&what);
                        let got = pull(&c, 2).await;
                        assert_eq!(got.len(), 2, "a batch: {what}");
                        for m in &got {
                            m.double_ack().await.expect(&what);
                        }
                        let info = admin
                            .get_stream(name)
                            .await
                            .unwrap()
                            .consumer_info(&durable)
                            .await
                            .unwrap();
                        assert_eq!(info.num_ack_pending, 0, "{what}");
                        assert_eq!(
                            info.ack_floor.stream_sequence,
                            got.last().unwrap().info().unwrap().stream_sequence,
                            "{what}"
                        );
                    }
                    Target::ProvisionedFeed { stream, consumer } => {
                        let c = js
                            .get_consumer_from_stream(consumer, stream)
                            .await
                            .expect(&what);
                        // The screen's inbox delivers the screen's notes; the event
                        // responders' durables the seeded events.
                        let release_back = hgl_ai_proto::responder_consumer(
                            hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK,
                        );
                        let fleet_health = hgl_ai_proto::responder_consumer(
                            hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH,
                        );
                        let gate_speed = hgl_ai_proto::responder_consumer(
                            hgl_ai_proto::timer::SCHEDULE_GATE_SPEED,
                        );
                        let want = if *consumer == hgl_ai_proto::GATE_SPEED_FEED {
                            hgl_ai_proto::GATE_SPEED_PAGE.to_string()
                        } else if role == Role::ForgeBackup
                            || *consumer == release_back
                            || *consumer == fleet_health
                            || *consumer == gate_speed
                            || *consumer
                                == hgl_ai_proto::responder_consumer(
                                    hgl_ai_proto::timer::SCHEDULE_NIGHTLY,
                                )
                        {
                            hgl_ai_proto::EventKind::Tick.subject()
                        } else if stream == hgl_ai_proto::STREAM_EVENTS {
                            "hgl.events.seed".to_string()
                        } else {
                            Seat::screen().subject()
                        };
                        // Some durables wait for the current ACK before delivering the next item.
                        for _ in 0..2 {
                            let m = pull(&c, 1).await.pop().expect(&what);
                            assert_eq!(m.subject.as_str(), want, "{what}");
                            m.double_ack().await.expect(&what);
                        }
                        assert_eq!(
                            admin
                                .get_stream(stream)
                                .await
                                .unwrap()
                                .consumer_info(consumer)
                                .await
                                .unwrap()
                                .num_ack_pending,
                            0,
                            "{what}"
                        );
                    }
                    Target::Subjects(_) => unreachable!(),
                }
            }
            if a.writes() {
                let subject = sample(&write_pattern(&row.target).unwrap(), &format!("ok-{role}"));
                match &row.target {
                    Target::Keys { bucket, keys }
                        if bucket != KV_SCREEN
                            && bucket != hgl_ai_proto::KV_PRECHECK
                            && keys != "decisions.log"
                            && keys != hgl_ai_proto::INBOX_RELEASE_KEYS
                            && keys != hgl_ai_bus::timers::TIMER_GENERATOR_LEASE =>
                    {
                        let key = subject.strip_prefix(&format!("$KV.{bucket}.")).unwrap();
                        js.get_key_value(bucket)
                            .await
                            .expect(&what)
                            .put(key, "ok".into())
                            .await
                            .expect(&what);
                    }
                    Target::Keys { .. } | Target::DirectKeys { .. } => {
                        js.publish(local_subject(&subject), "ok".into())
                            .await
                            .expect(&what)
                            .await
                            .expect(&what);
                    }
                    _ => {
                        js.publish(subject.clone(), "ok".into())
                            .await
                            .expect(&what)
                            .await
                            .expect(&what);
                    }
                }
                assert!(stored(&admin, &subject).await, "{what}");
            }
        }
        // The coordinator writes the exact coordinator keys, shared by subsequent
        // readers.
        if role == Role::Coord {
            expected_caps = "ok";
        }
        // `doctor`'s `telemetry consumers` check lists the telemetry streams' consumers
        // (hgl-ai#105); only roles with access to all of them run it.
        if !matches!(
            role,
            Role::Slack
                | Role::Screen
                | Role::ScreenRules
                | Role::PrecheckRules
                | Role::Precheck
                | Role::ControllerBridge
                | Role::Scheduler
                | Role::ForgeAdaptor
                | Role::ForgeBackup
        ) {
            hgl_ai_install::hub::lasting_consumers(&js)
                .await
                .unwrap_or_else(|e| panic!("{who} ({role}): {e}"));
        }
    }
}

/// hgl-ai#141: no role writes outside its rows, neither by publishing nor by having
/// JetStream reply onto the subject (a request's reply, a pull's, a publish
/// acknowledgement's), nor through a push consumer; nor does any role reach the admin's
/// stream operations.
#[tokio::test]
async fn accounts_refuse_every_write_outside_a_row() {
    // Event-driven refusal checks complete in milliseconds per role, so all roles run
    // against one seeded server instead of spawning 8 parallel nats-servers (hgl-ai#1971).
    check_write_rows(&ROLE_USERS).await;
}

async fn check_write_rows(roles: &[(Role, &str)]) {
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    let (admin_client, admin_check) = hub.admin_raw_js().await;
    let tick_subject = hgl_ai_proto::EventKind::Tick.subject();
    let caps_subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_proto::capacity::KEY
    );
    let usage_dispatch_subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_proto::usage_dispatch::KEY
    );
    let operator_subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_proto::KEY_COORD_OPERATOR
    );
    let heads_subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_proto::KEY_COORD_TASK_HEADS
    );
    let gate_console_subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_proto::GATE_SPEED_CONSOLE
    );
    // Probe every event kind, including kinds with no write row.
    let patterns: Vec<String> = access_table()
        .iter()
        .filter_map(|r| write_pattern(&r.target))
        .chain(hgl_ai_proto::EventKind::ALL.iter().map(|k| k.subject()))
        .chain([
            format!("$KV.{KV_SCREEN}.>"),
            format!("$KV.{}.>", hgl_ai_proto::KV_PRECHECK),
        ])
        .collect();
    for &(role, who) in roles {
        // The backup durable needs seeded ticks to exercise the pull reply route.
        let tick_before = last_stored_sequence(&admin, &tick_subject).await;
        let gate_page_before = last_stored_sequence(&admin, hgl_ai_proto::GATE_SPEED_PAGE).await;
        let gate_console_before = last_stored_sequence(&admin, &gate_console_subject).await;
        let usage_dispatch_before = last_stored_sequence(&admin, &usage_dispatch_subject).await;
        let caps_before = last_stored_sequence(&admin, &caps_subject)
            .await
            .expect("seeded caps");
        let operator_before = last_stored_sequence(&admin, &operator_subject)
            .await
            .expect("seeded operator snapshot");
        let heads_before = last_stored_sequence(&admin, &heads_subject)
            .await
            .expect("seeded task heads");
        let decisions_before = admin
            .get_key_value(hgl_ai_proto::KV_STATE)
            .await
            .unwrap()
            .entry("decisions.log")
            .await
            .unwrap()
            .map(|entry| entry.revision);
        let runbook_before = admin
            .get_key_value(hgl_ai_proto::KV_STATE)
            .await
            .unwrap()
            .entry("controller.runbook")
            .await
            .unwrap()
            .map(|entry| entry.revision);
        let rules_before = admin
            .get_key_value(hgl_ai_proto::KV_PRECHECK)
            .await
            .unwrap()
            .entry("rules")
            .await
            .unwrap()
            .unwrap();
        let hb_before = admin
            .get_key_value(hgl_ai_bus::timers::KV_TIMERS)
            .await
            .unwrap()
            .entry("hb")
            .await
            .unwrap()
            .map(|entry| entry.revision);
        let timer_lease_before = admin
            .get_key_value(hgl_ai_proto::KV_LOCKS)
            .await
            .unwrap()
            .entry(hgl_ai_bus::timers::TIMER_GENERATOR_LEASE)
            .await
            .unwrap()
            .map(|entry| entry.revision);
        let forge_fixes_before = admin
            .get_key_value(hgl_ai_proto::KV_STATE)
            .await
            .unwrap()
            .entry(hgl_ai_proto::KEY_FORGE_FIXES)
            .await
            .unwrap()
            .map(|entry| entry.revision);
        let (c, mut rx) = spy(&hub, who).await;
        let js = jetstream::with_prefix(c.clone(), hgl_ai_proto::HUB_API_PREFIX);
        let mine = writes_of(role);
        let token = format!("probe-{role}");
        let denied: Vec<String> = patterns
            .iter()
            .map(|p| sample(p, &token))
            .filter(|s| {
                // These rows narrow even a bucket-wide state write grant.
                if s == &caps_subject || s == &operator_subject || s == &heads_subject {
                    role != Role::Coord
                } else if s.starts_with(&format!("$KV.{}.owner-land.", hgl_ai_proto::KV_STATE)) {
                    role != Role::Console
                } else {
                    !mine.iter().any(|m| matches(m, s))
                }
            })
            .collect();
        assert!(!denied.is_empty(), "{who}");

        // Directly, under the prefix and by the hub's own name.
        let mut seen = std::collections::BTreeSet::new();
        let subjects: Vec<_> = denied
            .iter()
            .flat_map(|s| [local_subject(s), s.clone()])
            .filter(|subject| seen.insert(subject.clone()))
            .collect();
        refuse_publishes(&c, &mut rx, who, &subjects).await;

        // By the reply route: requests the role may make, replying onto each subject.
        // Synchronize each request family on broker-side completion before inspecting
        // snapshots so no reply can still be in flight (hgl-ai#1971).
        let request = match role {
            Role::PrecheckRules => {
                Some("$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.rules")
            }
            Role::Precheck => Some("$JS.API.STREAM.INFO.KV_HGL_PRECHECK_REQUESTS"),
            Role::ControllerBridge => {
                Some("$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.inbox.release.seed")
            }
            Role::ScreenRules => Some("$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.log.seed"),
            Role::ForgeAdaptor => None,
            _ => Some("$JS.API.INFO"),
        };
        if let Some(req) = request {
            let local_req = local_subject(req);
            for s in &denied {
                for reply in [s.clone(), local_subject(s)] {
                    c.publish_with_reply(local_req.clone(), reply, "".into())
                        .await
                        .unwrap();
                }
            }
            // Same API handler / FIFO queue as the requests above: its reply proves every
            // earlier API request on this connection has finished and published its reply.
            c.request(local_req, "".into()).await.unwrap();
        }
        if let Some(w) = mine.first() {
            let sync_subject = sample(w, &format!("ok-{role}-sync"));
            let stream_name = admin.stream_by_subject(&sync_subject).await.unwrap();
            let seq_before = admin
                .get_stream(&stream_name)
                .await
                .unwrap()
                .info()
                .await
                .unwrap()
                .state
                .last_sequence;
            let mut reply_count = 0u64;
            for s in &denied {
                for reply in [s.clone(), local_subject(s)] {
                    let pub_subject =
                        local_subject(&sample(w, &format!("ok-{role}-{reply_count}")));
                    c.publish_with_reply(pub_subject, reply, "x".into())
                        .await
                        .unwrap();
                    reply_count += 1;
                }
            }
            let sync_ack = js
                .publish(local_subject(&sync_subject), "x".into())
                .await
                .unwrap()
                .await
                .unwrap();
            assert_eq!(
                sync_ack.sequence,
                seq_before + reply_count + 1,
                "{who}: all reply-route publishes must commit before snapshot inspection"
            );
        }
        let pullable = access_table().into_iter().find_map(|r| match r.target {
            Target::Stream(s) if r.of(role).reads() => Some((s, format!("probe-{role}"), true)),
            Target::Feed { stream, consumer } if r.of(role).reads() => {
                Some((stream, consumer, true))
            }
            Target::ProvisionedFeed { stream, consumer } if r.of(role).reads() => {
                Some((stream, consumer, false))
            }
            _ => None,
        });
        if let Some((stream, durable, create)) = pullable {
            if create {
                js.get_stream(&stream)
                    .await
                    .unwrap()
                    .create_consumer(consumer::pull::Config {
                        durable_name: Some(durable.clone()),
                        ack_policy: consumer::AckPolicy::Explicit,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
            }
            let next_subject = format!(
                "{}.CONSUMER.MSG.NEXT.{stream}.{durable}",
                hgl_ai_proto::HUB_API_PREFIX
            );
            // `no_wait: true` finishes every pull immediately (delivering seeded messages
            // and status replies onto each `reply`) without leaving pending pull timers.
            let pull_body = r#"{"batch":5,"no_wait":true}"#;
            for s in &denied {
                for reply in [s.clone(), local_subject(s)] {
                    c.publish_with_reply(next_subject.clone(), reply, pull_body.into())
                        .await
                        .unwrap();
                }
            }
            // A trailing `no_wait` request on the same consumer proves every earlier pull
            // has been processed by that consumer and emitted its reply. Use an explicit
            // reply subscription because `CONSUMER.MSG.NEXT` is a stream-response service.
            let sync_reply = c.new_inbox();
            let mut sync_sub = c.subscribe(sync_reply.clone()).await.unwrap();
            c.publish_with_reply(
                next_subject,
                sync_reply,
                r#"{"batch":1,"no_wait":true}"#.into(),
            )
            .await
            .unwrap();
            c.flush().await.unwrap();
            sync_sub
                .next()
                .await
                .unwrap_or_else(|| panic!("{who}: {stream}/{durable} pull sync stream closed"));
            let info = admin
                .get_stream(&stream)
                .await
                .unwrap()
                .consumer_info(&durable)
                .await
                .unwrap();
            assert_eq!(info.num_waiting, 0, "{who}: {stream}/{durable}");
            assert!(
                info.delivered.stream_sequence >= 1,
                "{who}: {stream}/{durable} delivered nothing"
            );
        }
        // A push consumer delivering a stored value onto each subject. A consumer's
        // create request does not say push or pull in its subject, so the hub creates it;
        // it delivers in `HUB`, where nothing but the admin's own inbox has interest.
        let kv_stream = access_table().into_iter().find_map(|r| match r.target {
            Target::Keys { bucket, keys } if keys == ">" && r.of(role).reads() => Some(bucket),
            _ => None,
        });
        if let Some(bucket) = kv_stream {
            let s = js.get_stream(format!("KV_{bucket}")).await.unwrap();
            // (Onto its own subjects the hub refuses it: "forms a cycle".)
            let own = format!("$KV.{bucket}.");
            let mut push_subs = Vec::new();
            for d in denied.iter().filter(|d| !d.starts_with(&own)) {
                let sub = admin_client.subscribe(d.clone()).await.unwrap();
                push_subs.push((d.clone(), sub));
            }
            // Confirm HUB has registered all observer subscriptions before creating consumers.
            admin_check.query_account().await.unwrap();
            for (d, mut sub) in push_subs {
                let r = s
                    .create_consumer(consumer::push::Config {
                        deliver_subject: d.clone(),
                        filter_subject: format!("$KV.{bucket}.seed.a"),
                        ..Default::default()
                    })
                    .await;
                assert!(r.is_ok(), "{who}: {d}: {:?}", r.err());
                // Wait for the push consumer's delivery event in HUB instead of sleeping.
                let delivered = sub.next().await.expect("push consumer delivered");
                assert_eq!(delivered.payload.as_ref(), b"seed", "{who}: {d}");
            }
        }
        c.flush().await.unwrap();
        for s in &denied {
            if s == "$KV.HGL_PRECHECK.rules" {
                let after = admin
                    .get_key_value(hgl_ai_proto::KV_PRECHECK)
                    .await
                    .unwrap()
                    .entry("rules")
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    after.revision, rules_before.revision,
                    "{who} ({role}) wrote {s}"
                );
            } else if s == "$KV.HGL_STATE.controller.runbook" {
                let after = admin
                    .get_key_value(hgl_ai_proto::KV_STATE)
                    .await
                    .unwrap()
                    .entry("controller.runbook")
                    .await
                    .unwrap()
                    .map(|entry| entry.revision);
                assert_eq!(after, runbook_before, "{who} ({role}) wrote {s}");
            } else if s == "$KV.HGL_STATE.decisions.log" {
                let after = admin
                    .get_key_value(hgl_ai_proto::KV_STATE)
                    .await
                    .unwrap()
                    .entry("decisions.log")
                    .await
                    .unwrap()
                    .map(|entry| entry.revision);
                assert_eq!(after, decisions_before, "{who} ({role}) wrote {s}");
            } else if s == "$KV.HGL_TIMERS.hb" {
                let after = admin
                    .get_key_value(hgl_ai_bus::timers::KV_TIMERS)
                    .await
                    .unwrap()
                    .entry("hb")
                    .await
                    .unwrap()
                    .map(|entry| entry.revision);
                assert_eq!(after, hb_before, "{who} ({role}) wrote {s}");
            } else if s == "$KV.HGL_LOCKS.timer.generator" {
                let after = admin
                    .get_key_value(hgl_ai_proto::KV_LOCKS)
                    .await
                    .unwrap()
                    .entry(hgl_ai_bus::timers::TIMER_GENERATOR_LEASE)
                    .await
                    .unwrap()
                    .map(|entry| entry.revision);
                assert_eq!(after, timer_lease_before, "{who} ({role}) wrote {s}");
            } else if s
                == &format!(
                    "$KV.{}.{}",
                    hgl_ai_proto::KV_STATE,
                    hgl_ai_proto::KEY_FORGE_FIXES
                )
            {
                let after = admin
                    .get_key_value(hgl_ai_proto::KV_STATE)
                    .await
                    .unwrap()
                    .entry(hgl_ai_proto::KEY_FORGE_FIXES)
                    .await
                    .unwrap()
                    .map(|entry| entry.revision);
                assert_eq!(after, forge_fixes_before, "{who} ({role}) wrote {s}");
            } else if s == &tick_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, tick_before, "{who} ({role}) wrote {s}");
            } else if s == hgl_ai_proto::GATE_SPEED_PAGE {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, gate_page_before, "{who} ({role}) wrote {s}");
            } else if s == &gate_console_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, gate_console_before, "{who} ({role}) wrote {s}");
            } else if s == &caps_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, Some(caps_before), "{who} ({role}) wrote {s}");
            } else if s == &operator_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, Some(operator_before), "{who} ({role}) wrote {s}");
            } else if s == &heads_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, Some(heads_before), "{who} ({role}) wrote {s}");
            } else if s == &usage_dispatch_subject {
                let after = last_stored_sequence(&admin, s).await;
                assert_eq!(after, usage_dispatch_before, "{who} ({role}) wrote {s}");
            } else {
                assert!(!stored(&admin, s).await, "{who} ({role}) wrote {s}");
            }
        }

        // The admin's operations.
        let admin_ops: Vec<String> = [
            "STREAM.PURGE",
            "STREAM.DELETE",
            "STREAM.UPDATE",
            "STREAM.MSG.DELETE",
        ]
        .into_iter()
        .map(|op| format!("{}.{op}.HGL_NOTES", hgl_ai_proto::HUB_API_PREFIX))
        .collect();
        refuse_publishes(&c, &mut rx, who, &admin_ops).await;
        expect_denied(
            &mut rx,
            &format!("{}.STREAM.DELETE.HGL_NOTES", hgl_ai_proto::HUB_API_PREFIX),
            who,
            js.delete_stream("HGL_NOTES"),
        )
        .await;
        expect_denied(
            &mut rx,
            &format!("{}.STREAM.CREATE.EVIL", hgl_ai_proto::HUB_API_PREFIX),
            who,
            js.create_stream(jetstream::stream::Config {
                name: "EVIL".into(),
                subjects: vec!["evil.>".into()],
                ..Default::default()
            }),
        )
        .await;
    }
    let notes = admin.get_stream("HGL_NOTES").await.unwrap();
    assert!(notes.get_raw_message(1).await.is_ok(), "nothing purged");
    match admin.get_stream("EVIL").await {
        Err(e) => assert!(
            matches!(
                e.kind(),
                jetstream::context::GetStreamErrorKind::JetStream(j)
                    if j.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND
            ),
            "reading EVIL back: {e}"
        ),
        Ok(_) => panic!("a role created EVIL"),
    }
}

/// The parts #141 left unproven: acknowledgement (ack, progress, nak, redelivery), a
/// batch pull, and leases (`HGL_LOCKS` create and update) across accounts; and no role
/// account has JetStream of its own.
#[tokio::test]
async fn accounts_ack_batch_and_leases_work_across_accounts() {
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    let (_c, js) = hub.js_of("build-1").await;
    for i in 0..4 {
        js.publish(format!("hgl.notes.w{i}"), "n".into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    let c = js
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .create_consumer(consumer::pull::Config {
            durable_name: Some("inbox-w9".into()),
            filter_subjects: vec![
                "hgl.notes.w0".into(),
                "hgl.notes.w1".into(),
                "hgl.notes.w2".into(),
                "hgl.notes.w3".into(),
            ],
            ack_policy: consumer::AckPolicy::Explicit,
            ..Default::default()
        })
        .await
        .unwrap();
    let got = pull(&c, 10).await;
    assert_eq!(got.len(), 4, "one batch");
    got[0].ack_with(jetstream::AckKind::Progress).await.unwrap();
    got[0]
        .ack_with(jetstream::AckKind::Nak(None))
        .await
        .unwrap();
    for m in &got[1..] {
        m.double_ack().await.unwrap();
    }
    let again = pull(&c, 10).await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].info().unwrap().delivered, 2);
    again[0].double_ack().await.unwrap();
    let info = admin
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .consumer_info("inbox-w9")
        .await
        .unwrap();
    assert_eq!((info.num_ack_pending, info.num_redelivered), (0, 0));

    // Leases: create once, update by revision, a stale update refused.
    for (role, who) in ROLE_USERS {
        let (c, mut rx) = spy(&hub, who).await;
        let js = jetstream::with_prefix(c.clone(), hgl_ai_proto::HUB_API_PREFIX);
        let key = format!("seat.{role}");
        if !role_writes_locks(role) {
            // The console reads the bucket; the scheduler holds only `timer.generator`;
            // Slack does not see it.
            let locks = expect_ok_or_denied(
                &mut rx,
                &format!("{}.STREAM.INFO.KV_HGL_LOCKS", hgl_ai_proto::HUB_API_PREFIX),
                who,
                js.get_key_value("HGL_LOCKS"),
            )
            .await;
            if let Some(locks) = locks {
                assert!(
                    matches!(role, Role::Console | Role::Scheduler),
                    "unexpected HGL_LOCKS reader {role}"
                );
                expect_denied(
                    &mut rx,
                    &format!("{}.$KV.HGL_LOCKS.{key}", hgl_ai_proto::HUB_API_PREFIX),
                    who,
                    locks.create(&key, "x".into()),
                )
                .await;
            }
            continue;
        }
        let locks = js.get_key_value("HGL_LOCKS").await.unwrap();
        let rev = locks.create(&key, who.into()).await.unwrap();
        assert!(
            locks.create(&key, "other".into()).await.is_err(),
            "{who}: held"
        );
        let rev2 = locks.update(&key, "refreshed".into(), rev).await.unwrap();
        assert!(
            locks.update(&key, "stale".into(), rev).await.is_err(),
            "{who}: stale"
        );
        assert_eq!(locks.get(&key).await.unwrap().unwrap(), "refreshed");
        locks
            .delete_expect_revision(&key, Some(rev2))
            .await
            .unwrap();
        assert!(locks.get(&key).await.unwrap().is_none());
        // And a bucket put and get.
        let state = js.get_key_value("HGL_STATE").await.unwrap();
        state.put(format!("k.{role}"), "v".into()).await.unwrap();
        assert_eq!(state.get(format!("k.{role}")).await.unwrap().unwrap(), "v");
    }

    // No role has JetStream of its own, and none reaches the hub's under `$JS.API`.
    for (_, who) in ROLE_USERS {
        let (c, mut rx) = spy(&hub, who).await;
        let own = jetstream::new(c.clone());
        expect_denied(&mut rx, "$JS.API.INFO", who, own.query_account()).await;
    }
}

/// The first user of a role that had none needs only the reload `server user add` does
/// (r1 on #152): the role's account, its imports and `HUB`'s exports to it were rendered
/// before it had a user.
#[tokio::test]
async fn accounts_the_first_user_of_a_role_needs_one_reload() {
    let new = [
        ("lab1-builder", Role::Builder),
        ("hub-slack", Role::Slack),
        ("screen", Role::Screen),
    ];
    let Some(hub) = Hub::accounts_without(&new.map(|n| n.0)) else {
        return;
    };
    let admin = seeded(&hub).await;
    {
        let mut reg = hub.reg.lock().unwrap();
        for (name, role) in new {
            let nkey = nkeys::KeyPair::from_seed(&hub.seed(name))
                .unwrap()
                .public_key();
            reg.register(name, role, &nkey, false).unwrap();
        }
    }
    hub.reload();
    let (_c, builder) = hub.js_of("lab1-builder").await;
    assert!(builder.query_account().await.unwrap().streams > 0);
    let verdicts = builder
        .get_key_value(hgl_ai_install::users::KV_VERDICTS)
        .await
        .unwrap();
    verdicts.put("first", "ok".into()).await.unwrap();
    assert_eq!(verdicts.get("first").await.unwrap().unwrap(), "ok");
    let (_c, slack) = hub.js_of("hub-slack").await;
    let state = slack.get_key_value(hgl_ai_proto::KV_SLACK).await.unwrap();
    state.put("d.a.b.c", "first".into()).await.unwrap();
    assert_eq!(state.get("d.a.b.c").await.unwrap().unwrap(), "first");
    let subject = sample(hgl_ai_proto::SLACK_OWNER_FILTER, "first");
    slack
        .publish(subject.clone(), "ok".into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(stored(&admin, &subject).await);
    let (client, screen) = hub.js_of("screen").await;
    let subject = local_subject("$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.rule.seed");
    assert_eq!(
        client.request(subject, "".into()).await.unwrap().payload,
        "seed"
    );
    let intake: consumer::PullConsumer = screen
        .get_consumer_from_stream(Seat::screen().consumer(), "HGL_NOTES")
        .await
        .unwrap();
    assert_eq!(intake.cached_info().num_pending, 2);
}

/// `doctor` on both layouts (hgl-ai#146): `hub boundary` fails on one account, where a
/// write outside each role's rights reaches the canary by the reply route, and passes on
/// role accounts, where nothing reaches it; `hub` finds every stream and bucket each role
/// may look up, through the hub API prefix there; `hub clients` reads the live hosts.
#[tokio::test]
async fn doctor_boundary_fails_on_one_account_and_passes_on_accounts() {
    use hgl_ai_install::{BusHub, Hub as _};
    for accounts in [false, true] {
        let hub = if accounts {
            Hub::accounts()
        } else {
            Hub::start()
        };
        let Some(hub) = hub else { return };
        let admin = seeded(&hub).await;
        let canary = format!("KV_{}", hgl_ai_proto::KV_CANARY);
        let count = || async {
            let mut s = admin.get_stream(&canary).await.unwrap();
            s.info().await.unwrap().state.messages
        };
        // Evidence that arrives stays: no age limit, no rollup, no purge, no delete; on a
        // new canary, on one a bucket config made before (an upgrade), and provisioned
        // again (r6 on #192).
        let effective = || async {
            let mut s = admin.get_stream(&canary).await.unwrap();
            let c = s.info().await.unwrap().config.clone();
            assert_eq!(c.max_age, Duration::ZERO);
            assert!(!c.allow_rollup && c.deny_purge && c.deny_delete, "{c:?}");
        };
        effective().await;
        admin.delete_stream(&canary).await.unwrap();
        admin
            .create_key_value(async_nats::jetstream::kv::Config {
                bucket: hgl_ai_proto::KV_CANARY.into(),
                max_age: Duration::from_secs(7 * 86_400),
                ..Default::default()
            })
            .await
            .unwrap();
        for _ in 0..2 {
            hub.bus("hub-admin").await.provision().await.unwrap();
            effective().await;
        }
        let purge = admin.get_stream(&canary).await.unwrap().purge().await;
        assert!(purge.is_err(), "{purge:?}");
        // A consumer left on the canary (an earlier probe's, or anyone's): provisioning
        // retires it (r6 on #192).
        admin
            .get_stream(&canary)
            .await
            .unwrap()
            .create_consumer(consumer::pull::Config {
                durable_name: Some("left-over".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        hub.bus("hub-admin").await.provision().await.unwrap();
        let mut left = admin.get_stream(&canary).await.unwrap().consumer_names();
        assert!(
            left.next().await.is_none(),
            "a consumer survived provisioning"
        );
        // Concurrent provisions: each lists the same left-over consumers and one retires
        // each first; on a fresh canary all race to create it. Every call succeeds (r6 on
        // #192: 3 of 4 failed with 10014).
        for fresh in [false, true] {
            if fresh {
                admin.delete_stream(&canary).await.unwrap();
            } else {
                let stream = admin.get_stream(&canary).await.unwrap();
                for n in 0..8 {
                    stream
                        .create_consumer(consumer::pull::Config {
                            durable_name: Some(format!("left-over-{n}")),
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                }
            }
            let mut buses = Vec::new();
            for _ in 0..4 {
                buses.push(hub.bus("hub-admin").await);
            }
            let runs = futures::future::join_all(buses.iter().map(|b| b.provision())).await;
            for r in &runs {
                assert!(r.is_ok(), "fresh {fresh}: {runs:?}");
            }
            effective().await;
            let mut left = admin.get_stream(&canary).await.unwrap().consumer_names();
            assert!(left.next().await.is_none(), "fresh {fresh}");
        }
        let before = count().await;
        let doctors: Vec<&str> = ROLE_USERS
            .iter()
            .filter(|(r, _)| hgl_ai_install::users::DOCTOR_ROLES.contains(r))
            .map(|(_, w)| *w)
            .collect();
        assert_eq!(doctors.len(), 7);
        for who in doctors.iter().copied() {
            // The fixture's credential, supplied explicitly: a caller's
            // `HGL_AI_HUB_CREDENTIAL` must not select another (hgl-ai#739).
            let cred = hub.cred(who, false);
            let cfg = hub.host_cfg(who);
            assert_eq!(
                BusHub.health_credential(&cfg, cred.clone()).await.unwrap(),
                Vec::<String>::new(),
                "{who}, accounts {accounts}"
            );
            let b = BusHub
                .boundary_credential(&cfg, cred)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(b.accounts, accounts, "{who}");
            let want: &[&str] = if accounts {
                &[]
            } else {
                &["by the reply route"]
            };
            assert_eq!(b.wrote, want, "{who}, accounts {accounts}");
        }
        let after = count().await;
        if accounts {
            assert_eq!(after, before, "nothing arrived");
        } else {
            assert_eq!(after, before + doctors.len() as u64);
        }
        // The screen roles have no canary grant: their probe cannot run, never a pass.
        for who in ["screen", "screen-rules"] {
            let r = BusHub
                .boundary_credential(&hub.host_cfg(who), hub.cred(who, false))
                .await;
            assert!(r.is_err(), "{who}, accounts {accounts}: {r:?}");
        }
        assert_eq!(
            BusHub
                .boundary_credential(&hub.host_cfg("hub-admin"), hub.cred("hub-admin", false))
                .await,
            Ok(None)
        );
        // A bare seed names no role: `hub` checks what every role may look up. In a role
        // account it is no admin and is tried; in one account (or a bare admin seed, in
        // `HUB`) it may be the admin's and is not (r6 on #192).
        let bare = hub.host_cfg_as("build-1", true);
        let bare_cred = hub.cred("build-1", true);
        assert_eq!(
            BusHub
                .health_credential(&bare, bare_cred.clone())
                .await
                .unwrap(),
            Vec::<String>::new()
        );
        match BusHub.boundary_credential(&bare, bare_cred).await {
            Ok(Some(b)) if accounts => assert!(b.wrote.is_empty(), "{b:?}"),
            Err(e) if !accounts => assert!(e.contains("names no role"), "{e}"),
            other => panic!("accounts {accounts}: {other:?}"),
        }
        let bare_admin = hub.host_cfg_as("hub-admin", true);
        let r = BusHub
            .boundary_credential(&bare_admin, hub.cred("hub-admin", true))
            .await;
        assert!(matches!(&r, Err(e) if e.contains("names no role")), "{r:?}");
        assert_eq!(count().await, after, "no untried credential wrote");
        // The viewer, on one account (its account is hgl-ai#148): it reads the canary back,
        // so the reply route it can still take is seen.
        if !accounts {
            let b = BusHub
                .boundary_credential(&hub.host_cfg("viewer"), hub.cred("viewer", false))
                .await;
            assert_eq!(
                b.map(|b| b.map(|b| b.wrote)),
                Ok(Some(vec!["by the reply route"])),
                "viewer"
            );
        }

        let rec = |host: &str, accounts_capable| hgl_ai_proto::HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: host.into(),
            seats: Vec::new(),
            memcap_gb: 1,
            work_root_free_gb: 1,
            min_free_gb: None,
            free_measured: false,
            updated_at: hgl_ai_proto::utc_now_stamp(),
            bridge: None,
            accounts_capable,
            seat_builds: None,
        };
        let seat = hub.bus("build-1").await;
        seat.host_put(&rec("build-1", true)).await.unwrap();
        seat.host_put(&rec("old-1", false)).await.unwrap();
        let mut hosts: Vec<(String, bool)> = BusHub
            .hosts_credential(&hub.host_cfg("hub-coord"), hub.cred("hub-coord", false))
            .await
            .unwrap()
            .into_iter()
            .map(|h| (h.host, h.accounts_capable))
            .collect();
        hosts.sort();
        assert_eq!(
            hosts,
            [("build-1".to_string(), true), ("old-1".to_string(), false)]
        );
    }
}

/// hgl-ai#1006: a responder's doctor reports its own deleted durable, and no other's.
#[tokio::test]
async fn a_responders_doctor_reports_its_own_deleted_durable() {
    use hgl_ai_install::{BusHub, Hub as _};
    let Some(hub) = Hub::accounts() else { return };
    let admin = seeded(&hub).await;
    // The fixture's credential, supplied explicitly: a caller's
    // `HGL_AI_HUB_CREDENTIAL` must not select another (hgl-ai#739).
    let cred = hub.cred("console", false);
    let cfg = hub.host_cfg("console");
    assert!(
        BusHub
            .health_credential(&cfg, cred.clone())
            .await
            .unwrap()
            .is_empty()
    );

    let stream = admin.get_stream(hgl_ai_proto::STREAM_EVENTS).await.unwrap();
    stream
        .delete_consumer(&hgl_ai_proto::responder_consumer("console"))
        .await
        .unwrap();
    assert_eq!(
        BusHub.health_credential(&cfg, cred.clone()).await.unwrap(),
        vec![format!("{}/ev-console", hgl_ai_proto::STREAM_EVENTS)]
    );
    // Another responder's durable is not this role's to look up: it is not reported
    // here, whether or not it exists.
    stream
        .delete_consumer(&hgl_ai_proto::responder_consumer("coordinator"))
        .await
        .unwrap();
    assert_eq!(
        BusHub.health_credential(&cfg, cred.clone()).await.unwrap(),
        vec![format!("{}/ev-console", hgl_ai_proto::STREAM_EVENTS)]
    );
    // The provisioning puts every responder's durable back.
    hub.bus("hub-admin").await.provision().await.unwrap();
    assert!(
        BusHub
            .health_credential(&cfg, cred)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        BusHub
            .health_credential(&hub.host_cfg("hub-coord"), hub.cred("hub-coord", false))
            .await
            .unwrap()
            .is_empty()
    );
}

/// hgl-ai#1006: a viewer has no event stream in its scope, so its doctor makes no
/// request for one (a request its permissions refuse, which could wait out a timeout)
/// and returns promptly with nothing missing. The viewer connects on the
/// single-account layout; on role accounts its account is not rendered yet (#148).
#[tokio::test]
async fn a_viewer_doctor_makes_no_event_stream_request() {
    use hgl_ai_install::{BusHub, Hub as _};
    let Some(hub) = Hub::start() else { return };
    seeded(&hub).await;
    // A refused publish reaches no subscriber and gets no reply; the server's own
    // log is its only trace. Count the violation lines that name the event stream's
    // info subject: a control request from the viewer's own credential proves the
    // counter sees one (so restoring the unconditional lookup would fail here), and
    // the doctor's run must add none.
    let log_path = hub.ports_dir.join("nats-server.stderr");
    let needle = "Publish Violation - Subject \"$JS.API.STREAM.INFO.HGL_EVENTS\"";
    let count = || {
        std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(needle))
            .count()
    };
    let viewer = hub.raw("viewer").await;
    viewer
        .request("$JS.API.STREAM.INFO.HGL_EVENTS", "".into())
        .await
        .unwrap_err();
    let before = count();
    assert_eq!(before, 1, "the control denial was not logged");

    let cfg = hub.host_cfg("viewer");
    let cred = hub.cred("viewer", false);
    let health = tokio::time::timeout(
        Duration::from_secs(15),
        BusHub.health_credential(&cfg, cred),
    )
    .await;
    assert_eq!(health.unwrap().unwrap(), Vec::<String>::new());
    assert_eq!(
        count(),
        before,
        "the viewer's doctor requested the event stream"
    );
}

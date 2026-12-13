use super::*;

/// PROTO-24: of hosts reporting one login, the newest observation stays, and only the
/// records that won their key reach the history.
async fn usage_keeps_the_newest_observation(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    assert!(bus.usage().await.unwrap().is_empty());
    assert!(matches!(
        bus.usage_put(&usage("host-1", "20261127T100000Z"))
            .await
            .unwrap(),
        UsagePut::Written { history_seq: 1, .. }
    ));
    assert_eq!(
        bus.usage_put(&usage("host-2", "20261127T090000Z"))
            .await
            .unwrap(),
        UsagePut::Stale {
            host: "host-1".into(),
            observed_at: "20261127T100000Z".into()
        }
    );
    // The same observation again is stale too.
    assert!(matches!(
        bus.usage_put(&usage("host-2", "20261127T100000Z"))
            .await
            .unwrap(),
        UsagePut::Stale { .. }
    ));
    assert!(matches!(
        bus.usage_put(&usage("host-2", "20261127T110000Z"))
            .await
            .unwrap(),
        UsagePut::Written { history_seq: 2, .. }
    ));
    let got = bus.usage().await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].host, "host-2");

    // Racing writers: the newest wins, whatever the order.
    let mut set = tokio::task::JoinSet::new();
    for h in 12..20 {
        let b = hub.bus().await;
        set.spawn(async move {
            b.usage_put(&usage(&format!("host-{h}"), &format!("20261127T{h}0000Z")))
                .await
                .unwrap()
        });
    }
    let won = set
        .join_all()
        .await
        .into_iter()
        .filter(|p| matches!(p, UsagePut::Written { .. }))
        .count();
    let got = bus.usage().await.unwrap();
    assert_eq!(
        (got[0].host.as_str(), got[0].observed_at.as_str()),
        ("host-19", "20261127T190000Z")
    );
    let history = bus
        .history(
            hgl_ai_proto::STREAM_USAGE,
            "hgl.usage.>",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(history.len(), 2 + won);
    assert_eq!(history[0].subject, got[0].subject());

    // Labels apply to records at once, and come off.
    let account = got[0].account.clone();
    bus.usage_label(&account, Some("max-1")).await.unwrap();
    assert_eq!(
        bus.usage().await.unwrap()[0].label.as_deref(),
        Some("max-1")
    );
    assert_eq!(bus.usage_labels().await.unwrap().len(), 1);
    bus.usage_label(&account, None).await.unwrap();
    assert_eq!(bus.usage().await.unwrap()[0].label, None);
    assert!(bus.usage_label("not-hex", Some("x")).await.is_err());
    assert!(bus.usage_label(&account, Some("a@b")).await.is_err());

    // A later publisher keeps the previous account's reset evidence without changing
    // the current provider reading. A pre-reset observation cannot clear it.
    let mut spent = usage("host-19", "20261128T190000Z");
    spent.buckets[0].used_pct = 100.0;
    spent.buckets[0].resets_at = Some("20261128T200000Z".into());
    bus.usage_put(&spent).await.unwrap();
    let low = usage("host-20", "20261128T195959Z");
    bus.usage_put(&low).await.unwrap();
    let held = bus
        .usage_observation(low.runtime, &account)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.buckets, low.buckets);
    assert_eq!(held.exhaustion[0].resets_at, "20261128T200000Z");
    bus.usage_put(&usage("host-20", "20261128T200000Z"))
        .await
        .unwrap();
    let reset = bus
        .usage_observation(low.runtime, &account)
        .await
        .unwrap()
        .unwrap();
    assert!(reset.exhaustion.is_empty());
}

/// A label removed after a record embedded it is gone from `usage` at once (r1 finding 2),
/// and a record the KV holds but the history missed (a crash between the two writes) reaches
/// the history when the same observation comes again, once (r1 minor 1).
async fn usage_labels_come_off_and_history_catches_up(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let mut rec = usage("host-1", "20261127T100000Z");
    rec.label = Some("old".into());
    bus.usage_put(&rec).await.unwrap();
    // The label written into a record is history; `usage` shows the one in force.
    assert_eq!(bus.usage().await.unwrap()[0].label, None);
    bus.usage_label(&rec.account, Some("max-1")).await.unwrap();
    bus.usage_label(&rec.account, None).await.unwrap();
    assert_eq!(bus.usage().await.unwrap()[0].label, None);

    // The KV written, the history not.
    let js = hub.raw().await;
    let kv = js.get_key_value(hgl_ai_proto::KV_USAGE).await.unwrap();
    let later = usage("host-1", "20261127T110000Z");
    kv.put(later.key(), serde_json::to_vec(&later).unwrap().into())
        .await
        .unwrap();
    let count = || async {
        bus.history(
            hgl_ai_proto::STREAM_USAGE,
            "hgl.usage.>",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap()
        .len()
    };
    assert_eq!(count().await, 1);
    for _ in 0..2 {
        assert!(matches!(
            bus.usage_put(&usage("host-2", "20261127T110000Z"))
                .await
                .unwrap(),
            UsagePut::Stale { .. }
        ));
    }
    assert_eq!(count().await, 2, "sent once, the second deduplicated");
    let events = bus
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Usage.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 2, "history repair also publishes its event");
}

/// Publishing one turn's refusal again within JetStream's duplicate window returns the
/// first sequence and leaves only one refusal in history.
async fn usage_quota_refusal_deduplicates_a_turn(layout: Layout) {
    use hgl_ai_proto::QuotaRefusal;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let rec = usage("host-1", "20261127T100000Z");
    let refusal = QuotaRefusal {
        profile: None,
        runtime: rec.runtime,
        account: rec.account.clone(),
        host: "host-1".into(),
        seat: Seat::new("w1").unwrap(),
        family: Family::Gpt,
        model: "model".into(),
        at: "20261127T101000Z".into(),
    };
    let first = bus.usage_quota_refusal(&refusal, "turn-a").await.unwrap();
    assert_eq!(
        bus.usage_quota_refusal(&refusal, "turn-a").await.unwrap(),
        first
    );
    let history = bus
        .history(
            hgl_ai_proto::STREAM_USAGE,
            &rec.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(history.len(), 1, "the duplicate publish was not stored");
    assert_eq!(
        serde_json::from_slice::<QuotaRefusal>(&history[0].payload).unwrap(),
        refusal
    );
}

/// Shorten the usage history's and the events' duplicate windows to 200 ms.
async fn short_duplicate_windows(js: &jetstream::Context) {
    for stream in [hgl_ai_proto::STREAM_USAGE, hgl_ai_proto::STREAM_EVENTS] {
        let mut cfg = js
            .get_stream(stream)
            .await
            .unwrap()
            .info()
            .await
            .unwrap()
            .config
            .clone();
        cfg.duplicate_window = Duration::from_millis(200);
        js.update_stream(&cfg).await.unwrap();
    }
}

/// Wait until both duplicate windows have passed.
async fn expire_duplicate_windows(js: &jetstream::Context) {
    for (stream, prefix) in [
        (hgl_ai_proto::STREAM_USAGE, hgl_ai_proto::USAGE_PREFIX),
        (hgl_ai_proto::STREAM_EVENTS, hgl_ai_proto::EVENTS_PREFIX),
    ] {
        observe_duplicate_window_expiry(js, stream, format!("{prefix}.window-probe")).await;
    }
}

/// The usage records in the history of `subject`, oldest first.
async fn usage_rows(bus: &Bus, subject: &str) -> Vec<hgl_ai_proto::UsageRecord> {
    bus.history(
        hgl_ai_proto::STREAM_USAGE,
        subject,
        chrono::DateTime::UNIX_EPOCH,
        100,
    )
    .await
    .unwrap()
    .iter()
    .map(|m| serde_json::from_slice(&m.payload).unwrap())
    .collect()
}

/// The usage events, oldest first.
async fn usage_events(bus: &Bus) -> Vec<hgl_ai_proto::Event> {
    bus.history(
        hgl_ai_proto::STREAM_EVENTS,
        &hgl_ai_proto::EventKind::Usage.subject(),
        chrono::DateTime::UNIX_EPOCH,
        100,
    )
    .await
    .unwrap()
    .iter()
    .map(|m| serde_json::from_slice(&m.payload).unwrap())
    .collect()
}

async fn observe_duplicate_window_expiry(js: &jetstream::Context, stream: &str, subject: String) {
    let publish = || {
        let subject = subject.clone();
        let message_id = format!("window-probe.{stream}");
        async move {
            js.send_publish(
                subject,
                jetstream::context::Publish::build()
                    .message_id(message_id)
                    .payload(Vec::new().into()),
            )
            .await
            .unwrap()
            .await
            .unwrap()
        }
    };
    let first = publish().await;
    assert!(!first.duplicate);
    within(
        LONG.as_secs(),
        "JetStream duplicate window expiry",
        async || {
            let next = publish().await;
            if next.duplicate {
                assert_eq!(next.sequence, first.sequence);
                false
            } else {
                assert!(next.sequence > first.sequence);
                true
            }
        },
    )
    .await;
}

/// Quota refusals share the observation's subject. Recollecting an equal observation
/// after them still leaves it in history only once, even past the dedup window.
async fn usage_history_never_repeats_an_observation(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    use hgl_ai_proto::QuotaRefusal;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let js = hub.raw().await;
    short_duplicate_windows(&js).await;
    let rec = usage("host-1", "20261127T100000Z");
    let refusal = QuotaRefusal {
        profile: None,
        runtime: rec.runtime,
        account: rec.account.clone(),
        host: "host-1".into(),
        seat: Seat::new("w1").unwrap(),
        family: Family::Gpt,
        model: "model".into(),
        at: "20261127T101000Z".into(),
    };
    bus.usage_quota_refusal(&refusal, "turn-a").await.unwrap();
    assert!(bus.usage().await.unwrap().is_empty());
    assert!(matches!(
        bus.usage_put(&rec).await.unwrap(),
        UsagePut::Written { .. }
    ));
    bus.usage_quota_refusal(&refusal, "turn-b").await.unwrap();
    bus.usage_quota_refusal(&refusal, "turn-c").await.unwrap();
    assert_eq!(bus.usage().await.unwrap(), std::slice::from_ref(&rec));
    expire_duplicate_windows(&js).await;
    for _ in 0..2 {
        assert!(matches!(
            bus.usage_put(&rec).await.unwrap(),
            UsagePut::Stale { .. }
        ));
    }
    let history = bus
        .history(
            hgl_ai_proto::STREAM_USAGE,
            &rec.subject(),
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(
        serde_json::from_slice::<hgl_ai_proto::UsageRecord>(&history[1].payload).unwrap(),
        rec
    );
    for msg in [&history[0], &history[2], &history[3]] {
        assert_eq!(msg.subject, rec.subject());
        let value: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(value["kind"], "quota_refusal");
        assert_eq!(
            serde_json::from_value::<QuotaRefusal>(value).unwrap(),
            refusal
        );
    }
    let events = bus
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Usage.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        events.len(),
        1,
        "stale polls do not republish after the event dedup window"
    );
}

/// hgl-ai#1219: a host's report of its current login marks its other logins of the runtime
/// replaced; a login with a profile, another host's, and another runtime's are left; a newer
/// observation of a replaced login clears the mark; `usage_forget` deletes by account.
async fn usage_supersedes_a_hosts_other_logins_and_forgets(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let login = |host: &str, id: &str, at: &str| {
        let mut r = usage(host, at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let old = login("host-1", "old", "20261127T100000Z");
    let elsewhere = login("host-2", "elsewhere", "20261127T100000Z");
    let mut profiled = login("host-1", "profiled", "20261127T100000Z");
    profiled.profile = Some("demo".into());
    let mut other_runtime = login("host-1", "other", "20261127T100000Z");
    other_runtime.runtime = Runtime::Codex;
    for r in [&old, &elsewhere, &profiled, &other_runtime] {
        bus.usage_put(r).await.unwrap();
        assert!(bus.usage_supersede(r).await.unwrap().is_empty());
    }
    // The profiled login is one of several the host holds: it replaces nothing.
    let current = login("host-1", "current", "20261127T110000Z");
    bus.usage_put(&current).await.unwrap();
    assert_eq!(
        bus.usage_supersede(&current).await.unwrap(),
        [old.key()],
        "only host-1's other profile-less claude login"
    );
    // Marked once: the same report again marks nothing.
    assert!(bus.usage_supersede(&current).await.unwrap().is_empty());
    let by_key = |all: Vec<hgl_ai_proto::UsageRecord>| {
        all.into_iter()
            .map(|r| (r.key(), r))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let all = by_key(bus.usage().await.unwrap());
    assert_eq!(all.len(), 5);
    assert_eq!(
        all[&old.key()].replaced_by.as_deref(),
        Some(current.account.as_str())
    );
    // Marking keeps the observation it marks.
    assert_eq!(all[&old.key()].observed_at, old.observed_at);
    for r in [&elsewhere, &profiled, &other_runtime, &current] {
        assert_eq!(all[&r.key()].replaced_by, None, "{}", r.key());
    }

    // The host signs back in to the old login: its newer observation clears the mark and
    // marks the one it replaces.
    let back = login("host-1", "old", "20261127T120000Z");
    bus.usage_put(&back).await.unwrap();
    assert_eq!(bus.usage_supersede(&back).await.unwrap(), [current.key()]);
    let all = by_key(bus.usage().await.unwrap());
    assert_eq!(all[&old.key()].replaced_by, None);
    assert_eq!(
        all[&current.key()].replaced_by.as_deref(),
        Some(back.account.as_str())
    );

    // Forget deletes the account's records, whatever the runtime; the label stays.
    bus.usage_label(&other_runtime.account, Some("keep"))
        .await
        .unwrap();
    assert_eq!(
        bus.usage_forget(&current.account).await.unwrap(),
        [current.key()]
    );
    assert!(bus.usage_forget(&current.account).await.unwrap().is_empty());
    let mut shared = login("host-1", "shared", "20261127T130000Z");
    bus.usage_put(&shared).await.unwrap();
    shared.runtime = Runtime::Codex;
    bus.usage_put(&shared).await.unwrap();
    assert_eq!(bus.usage_forget(&shared.account).await.unwrap().len(), 2);
    assert_eq!(bus.usage().await.unwrap().len(), 4);
    assert_eq!(bus.usage_labels().await.unwrap().len(), 1);
    assert!(bus.usage_forget("not-hex").await.is_err());
    // A forgotten login a host still holds comes back at its next report.
    assert!(matches!(
        bus.usage_put(&current).await.unwrap(),
        hgl_ai_bus::UsagePut::Written { .. }
    ));
}

/// hgl-ai#1586: a record the KV holds but the history missed (a stop between the two
/// writes) reaches the history, in order, before a newer observation replaces it.
async fn usage_history_keeps_a_record_a_newer_observation_replaces(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let first = usage("host-1", "20261127T100000Z");
    bus.usage_put(&first).await.unwrap();
    // The KV written, the history not.
    let js = hub.raw().await;
    let kv = js.get_key_value(hgl_ai_proto::KV_USAGE).await.unwrap();
    let stranded = usage("host-1", "20261127T110000Z");
    kv.put(
        stranded.key(),
        serde_json::to_vec(&stranded).unwrap().into(),
    )
    .await
    .unwrap();
    // A newer observation comes before any recovery of the same one.
    let newer = usage("host-2", "20261127T120000Z");
    assert!(matches!(
        bus.usage_put(&newer).await.unwrap(),
        UsagePut::Written { history_seq: 3, .. }
    ));
    assert_eq!(
        usage_rows(&bus, &first.subject()).await,
        [first.clone(), stranded.clone(), newer.clone()]
    );
    assert_eq!(
        usage_events(&bus).await,
        [&first, &stranded, &newer].map(hgl_ai_proto::Event::for_usage),
        "the repaired record has its event too"
    );
    // Nothing more to repair: a newer observation adds only itself.
    assert!(matches!(
        bus.usage_put(&usage("host-1", "20261127T130000Z"))
            .await
            .unwrap(),
        UsagePut::Written { history_seq: 4, .. }
    ));
}

/// hgl-ai#1922 review: a writer that read the held record before another writer replaced
/// it, past both duplicate windows, sees the newer observation in the history and never
/// publishes the replaced one again; it retries from fresh state and is stale.
async fn usage_a_stale_read_never_republishes_a_replaced_observation(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let js = hub.raw().await;
    short_duplicate_windows(&js).await;
    let a = usage("host-1", "20261127T100000Z");
    bus.usage_put(&a).await.unwrap();
    expire_duplicate_windows(&js).await;

    // The slow writer reads `a` from the KV, then stops before its history read.
    let proxy = SlowAck::start(&hub.url).await;
    let slow = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let api = match layout {
        Layout::Accounts => HUB_API_PREFIX,
        _ => "$JS.API",
    };
    let (seen, release) = proxy.hold_next_outbound(format!(
        "{api}.STREAM.MSG.GET.{}",
        hgl_ai_proto::STREAM_USAGE
    ));
    let between = usage("host-3", "20261127T103000Z");
    let task = tokio::spawn(async move { slow.usage_put(&between).await });
    tokio::time::timeout(LONG, seen)
        .await
        .expect("the slow writer reads the history")
        .unwrap();
    // Another writer advances the KV and the history meanwhile.
    let b = usage("host-2", "20261127T110000Z");
    assert!(matches!(
        bus.usage_put(&b).await.unwrap(),
        UsagePut::Written { .. }
    ));
    release.send(()).unwrap();
    assert_eq!(
        task.await.unwrap().unwrap(),
        UsagePut::Stale {
            host: "host-2".into(),
            observed_at: b.observed_at.clone()
        }
    );
    assert_eq!(usage_rows(&bus, &a.subject()).await, [a.clone(), b.clone()]);
    assert_eq!(
        usage_events(&bus).await,
        [&a, &b].map(hgl_ai_proto::Event::for_usage)
    );
}

/// hgl-ai#1922 review: only a valid record under its own key won that key. A record of
/// another login stored under the key, or one with an unreadable stamp, is overwritten
/// and reaches no history and no event.
async fn usage_only_a_winning_record_reaches_the_history(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let kv = hub
        .raw()
        .await
        .get_key_value(hgl_ai_proto::KV_USAGE)
        .await
        .unwrap();
    let login = |id: &str, at: &str| {
        let mut r = usage("host-1", at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let x = login("x", "20261127T100000Z");
    let y = login("y", "20261127T100000Z");
    kv.put(x.key(), serde_json::to_vec(&y).unwrap().into())
        .await
        .unwrap();
    let mut z = login("z", "20261127T100000Z");
    z.observed_at = "2026-11-27".into();
    kv.put(z.key(), serde_json::to_vec(&z).unwrap().into())
        .await
        .unwrap();
    let newer_x = login("x", "20261127T110000Z");
    let newer_z = login("z", "20261127T110000Z");
    for r in [&newer_x, &newer_z] {
        assert!(matches!(
            bus.usage_put(r).await.unwrap(),
            UsagePut::Written { .. }
        ));
    }
    assert!(usage_rows(&bus, &y.subject()).await.is_empty());
    assert_eq!(
        usage_rows(&bus, &x.subject()).await,
        std::slice::from_ref(&newer_x)
    );
    assert_eq!(
        usage_rows(&bus, &z.subject()).await,
        std::slice::from_ref(&newer_z)
    );
    assert_eq!(
        usage_events(&bus).await,
        [&newer_x, &newer_z].map(hgl_ai_proto::Event::for_usage)
    );
}

/// hgl-ai#1922 review: a record the history missed and a later login marks replaced
/// reaches the history as it won the key, unmarked, byte for byte, with its own event.
async fn usage_a_mark_never_changes_the_recovered_observation(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let login = |id: &str, at: &str| {
        let mut r = usage("host-1", at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    // The KV written, the history not.
    let a = login("a", "20261127T100000Z");
    let won = serde_json::to_vec(&a).unwrap();
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_USAGE)
        .await
        .unwrap()
        .put(a.key(), won.clone().into())
        .await
        .unwrap();
    let b = login("b", "20261127T110000Z");
    bus.usage_put(&b).await.unwrap();
    assert_eq!(bus.usage_supersede(&b).await.unwrap(), [a.key()]);
    let newer_a = login("a", "20261127T120000Z");
    assert!(matches!(
        bus.usage_put(&newer_a).await.unwrap(),
        UsagePut::Written { .. }
    ));
    let rows = bus
        .history(
            hgl_ai_proto::STREAM_USAGE,
            &a.subject(),
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(&rows[0].payload[..], won.as_slice());
    assert_eq!(
        usage_rows(&bus, &a.subject()).await,
        [a.clone(), newer_a.clone()]
    );
    let event = hgl_ai_proto::Event::for_usage(&a);
    assert_eq!(bus.event_find(&event.id).await.unwrap(), Some(event));
}

/// hgl-ai#1922 review round 2: the history outlives `usage_forget`, so a newer row there
/// does not make stale an older record that won the recreated key and stopped before its
/// publish: it reaches the history before a newer observation replaces it.
async fn usage_a_winner_after_forget_reaches_the_history(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let noon = usage("host-1", "20261127T120000Z");
    bus.usage_put(&noon).await.unwrap();
    assert_eq!(bus.usage_forget(&noon.account).await.unwrap(), [noon.key()]);
    // Another host's 11:00 reading wins the empty key, and its writer stops before the
    // history publish.
    let eleven = usage("host-2", "20261127T110000Z");
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_USAGE)
        .await
        .unwrap()
        .put(eleven.key(), serde_json::to_vec(&eleven).unwrap().into())
        .await
        .unwrap();
    let one = usage("host-1", "20261127T130000Z");
    assert!(matches!(
        bus.usage_put(&one).await.unwrap(),
        UsagePut::Written { .. }
    ));
    assert_eq!(
        usage_rows(&bus, &one.subject()).await,
        [noon.clone(), eleven.clone(), one.clone()]
    );
    assert_eq!(
        usage_events(&bus).await,
        [&noon, &eleven, &one].map(hgl_ai_proto::Event::for_usage)
    );
}

/// hgl-ai#1922 review round 3: `usage_forget` publishes a winner whose writer is held
/// before its history publish, then purges only that revision; a newer observation on
/// the recreated key and the resumed writer leave each row and event once.
async fn usage_forget_publishes_a_held_winner_first(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let eleven = usage("host-2", "20261127T110000Z");
    let proxy = SlowAck::start(&hub.url).await;
    let slow = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let (seen, release) = proxy.hold_next_outbound(eleven.subject());
    let task = {
        let eleven = eleven.clone();
        tokio::spawn(async move { slow.usage_put(&eleven).await })
    };
    tokio::time::timeout(LONG, seen)
        .await
        .expect("the writer publishes after its KV commit")
        .unwrap();
    assert_eq!(
        bus.usage_forget(&eleven.account).await.unwrap(),
        [eleven.key()]
    );
    let noon = usage("host-1", "20261127T120000Z");
    assert!(matches!(
        bus.usage_put(&noon).await.unwrap(),
        UsagePut::Written { .. }
    ));
    release.send(()).unwrap();
    assert!(matches!(
        task.await.unwrap().unwrap(),
        UsagePut::Written { .. }
    ));
    assert_eq!(
        usage_rows(&bus, &eleven.subject()).await,
        [eleven.clone(), noon.clone()]
    );
    assert_eq!(
        usage_events(&bus).await,
        [&eleven, &noon].map(hgl_ai_proto::Event::for_usage)
    );
    assert_eq!(bus.usage().await.unwrap(), std::slice::from_ref(&noon));
}

/// hgl-ai#1922 review round 2: a writer held after its KV commit, at its history
/// publish, while another login publishes and marks its record and a newer observation
/// of the login follows, resumes past both duplicate windows without a second row or
/// event.
async fn usage_a_resumed_writer_never_duplicates_its_row(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let js = hub.raw().await;
    short_duplicate_windows(&js).await;
    let login = |id: &str, at: &str| {
        let mut r = usage("host-1", at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let a = login("a", "20261127T100000Z");
    let proxy = SlowAck::start(&hub.url).await;
    let slow = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let (seen, release) = proxy.hold_next_outbound(a.subject());
    let task = {
        let a = a.clone();
        tokio::spawn(async move { slow.usage_put(&a).await })
    };
    tokio::time::timeout(LONG, seen)
        .await
        .expect("the writer publishes after its KV commit")
        .unwrap();
    // Another login of the host publishes `a` and marks it; a newer `a` follows.
    let b = login("b", "20261127T110000Z");
    bus.usage_put(&b).await.unwrap();
    assert_eq!(bus.usage_supersede(&b).await.unwrap(), [a.key()]);
    let newer_a = login("a", "20261127T120000Z");
    assert!(matches!(
        bus.usage_put(&newer_a).await.unwrap(),
        UsagePut::Written { .. }
    ));
    expire_duplicate_windows(&js).await;
    release.send(()).unwrap();
    let put = task.await.unwrap().unwrap();
    assert_eq!(
        usage_rows(&bus, &a.subject()).await,
        [a.clone(), newer_a.clone()]
    );
    assert_eq!(
        usage_events(&bus).await,
        [&b, &a, &newer_a].map(hgl_ai_proto::Event::for_usage)
    );
    assert!(
        matches!(put, UsagePut::Written { history_seq: 0, .. }),
        "{put:?}"
    );

    // Round 3: the held 12:00 writer's record is published and marked, its key forgotten
    // and an older 11:00 written there; resumed, it adds nothing to [12:00, 11:00].
    let login2 = |id: &str, at: &str| {
        let mut r = usage("host-2", at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let noon = login2("c", "20261127T120000Z");
    let slow = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let (seen, release) = proxy.hold_next_outbound(noon.subject());
    let task = {
        let noon = noon.clone();
        tokio::spawn(async move { slow.usage_put(&noon).await })
    };
    tokio::time::timeout(LONG, seen)
        .await
        .expect("the writer publishes after its KV commit")
        .unwrap();
    let d = login2("d", "20261127T130000Z");
    bus.usage_put(&d).await.unwrap();
    assert_eq!(bus.usage_supersede(&d).await.unwrap(), [noon.key()]);
    assert_eq!(bus.usage_forget(&noon.account).await.unwrap(), [noon.key()]);
    let eleven = login2("c", "20261127T110000Z");
    assert!(matches!(
        bus.usage_put(&eleven).await.unwrap(),
        UsagePut::Written { .. }
    ));
    expire_duplicate_windows(&js).await;
    release.send(()).unwrap();
    let put = task.await.unwrap().unwrap();
    assert_eq!(
        usage_rows(&bus, &noon.subject()).await,
        [noon.clone(), eleven.clone()]
    );
    assert_eq!(
        usage_events(&bus).await,
        [&b, &a, &newer_a, &d, &noon, &eleven].map(hgl_ai_proto::Event::for_usage)
    );
    assert!(
        matches!(put, UsagePut::Written { history_seq: 0, .. }),
        "{put:?}"
    );
}

/// hgl-ai#1585: a host's report marks only its logins it observed before it, so a late or
/// stale report never hides the login the host reported last, whatever order the reports
/// complete in; in one second, the later write is the current login (hgl-ai#1922).
async fn usage_late_logins_never_supersede_the_current_one(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let login = |host: &str, id: &str, at: &str| {
        let mut r = usage(host, at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let marks = |all: Vec<hgl_ai_proto::UsageRecord>| {
        all.into_iter()
            .map(|r| (r.key(), r.replaced_by))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let report = async |r: &hgl_ai_proto::UsageRecord| {
        let put = bus.usage_put(r).await.unwrap();
        (put, bus.usage_supersede(r).await.unwrap())
    };

    // Out of order: the host saw `a` at 10:00 and `b` at 11:00; `b`'s report lands first.
    let a = login("host-1", "a", "20261127T100000Z");
    let b = login("host-1", "b", "20261127T110000Z");
    assert!(report(&b).await.1.is_empty());
    assert_eq!(
        report(&a).await.1,
        [a.key()],
        "a late report marks its own record replaced (hgl-ai#1923)"
    );
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(all[&b.key()], None, "the current login stays current");
    assert_eq!(
        all[&a.key()].as_deref(),
        Some(b.account.as_str()),
        "the late login is marked replaced by the current one"
    );

    // Stale: another host holds a newer observation of `a`; host-1's late report of it
    // still marks nothing it observed later.
    let a_elsewhere = login("host-2", "a", "20261127T120000Z");
    report(&a_elsewhere).await;
    let late = login("host-1", "a", "20261127T103000Z");
    let (put, marked) = report(&late).await;
    assert!(matches!(put, UsagePut::Stale { .. }));
    assert!(marked.is_empty());
    assert_eq!(marks(bus.usage().await.unwrap())[&b.key()], None);

    // In order, the later report still marks the earlier one.
    let c = login("host-1", "c", "20261127T130000Z");
    assert_eq!(report(&c).await.1, [b.key()]);

    // The same second (hgl-ai#1922): the login written to the KV later is the current one.
    let d = login("host-3", "d", "20261127T140000Z");
    let e = login("host-3", "e", "20261127T140000Z");
    assert!(report(&d).await.1.is_empty());
    assert_eq!(report(&e).await.1, [d.key()]);
    // The earlier one again is stale and already replaced: it marks nothing.
    let (put, marked) = report(&d).await;
    assert!(matches!(put, UsagePut::Stale { .. }));
    assert!(marked.is_empty());
    // A stale report of the same second, its login held from a newer observation
    // elsewhere, marks nothing either.
    report(&login("host-4", "f", "20261127T150000Z")).await;
    let (put, marked) = report(&login("host-3", "f", "20261127T140000Z")).await;
    assert!(matches!(put, UsagePut::Stale { .. }));
    assert!(marked.is_empty());
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(all[&d.key()].as_deref(), Some(e.account.as_str()));
    assert_eq!(all[&e.key()], None);

    // Concurrent: an earlier and a later report race, each its put then its supersede;
    // whatever the interleaving, the later login is never marked.
    for round in 0..8u32 {
        let host = format!("race-{round}");
        let earlier = login(&host, &format!("early-{round}"), "20261127T150000Z");
        let later = login(&host, &format!("late-{round}"), "20261127T160000Z");
        // The earlier login is already held, from before both reports.
        let mut held = earlier.clone();
        held.observed_at = "20261127T090000Z".into();
        held.collected_at = held.observed_at.clone();
        bus.usage_put(&held).await.unwrap();
        let mut set = tokio::task::JoinSet::new();
        for r in [earlier.clone(), later.clone()] {
            let b = hub.bus().await;
            set.spawn(async move {
                b.usage_put(&r).await.unwrap();
                b.usage_supersede(&r).await.unwrap()
            });
        }
        for marked in set.join_all().await {
            assert!(!marked.contains(&later.key()), "round {round}: {marked:?}");
        }
        let all = marks(bus.usage().await.unwrap());
        assert_eq!(all[&later.key()], None, "round {round}");
        assert_eq!(
            all[&earlier.key()].as_deref(),
            Some(later.account.as_str()),
            "round {round}: earlier login is marked replaced whatever the interleaving"
        );
    }

    // Concurrent in the same second: exactly one of the two is marked, by the other.
    for round in 0..8u32 {
        let host = format!("tie-{round}");
        let pair = [
            login(&host, &format!("p-{round}"), "20261127T170000Z"),
            login(&host, &format!("q-{round}"), "20261127T170000Z"),
        ];
        let mut set = tokio::task::JoinSet::new();
        for r in pair.clone() {
            let b = hub.bus().await;
            set.spawn(async move {
                b.usage_put(&r).await.unwrap();
                b.usage_supersede(&r).await.unwrap()
            });
        }
        set.join_all().await;
        let all = marks(bus.usage().await.unwrap());
        let [p, q] = pair.each_ref().map(|r| all[&r.key()].clone());
        assert!(
            p.as_deref() == Some(pair[1].account.as_str()) && q.is_none()
                || q.as_deref() == Some(pair[0].account.as_str()) && p.is_none(),
            "round {round}: {p:?} {q:?}"
        );
    }
}

/// hgl-ai#1923: when a host already holds a newer profile-less login of the runtime, a
/// late report marks its own record `replaced_by` the newest of them if the KV still holds
/// that exact observation; out-of-order, same-second, concurrent and history-repair cases.
async fn usage_late_report_marks_its_own_record_replaced(layout: Layout) {
    use hgl_ai_bus::UsagePut;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let login = |host: &str, id: &str, at: &str| {
        let mut r = usage(host, at);
        r.account = hgl_ai_proto::account_fingerprint(id);
        r
    };
    let marks = |all: Vec<hgl_ai_proto::UsageRecord>| {
        all.into_iter()
            .map(|r| (r.key(), r.replaced_by))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let report = async |r: &hgl_ai_proto::UsageRecord| {
        let put = bus.usage_put(r).await.unwrap();
        (put, bus.usage_supersede(r).await.unwrap())
    };

    // Out-of-order with multiple newer logins: picks the newest (12:00 over 11:00) and
    // leaves an already-marked older login (09:00) pointing at the newest, not downgraded.
    let z = login("host-multi", "z", "20261127T090000Z");
    let b = login("host-multi", "b", "20261127T110000Z");
    let c = login("host-multi", "c", "20261127T120000Z");
    let a = login("host-multi", "a", "20261127T100000Z");
    report(&z).await;
    report(&b).await;
    report(&c).await;
    assert_eq!(report(&a).await.1, [a.key()]);
    assert!(
        bus.usage_supersede(&a).await.unwrap().is_empty(),
        "idempotent once marked"
    );
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(all[&a.key()].as_deref(), Some(c.account.as_str()));
    assert_eq!(all[&z.key()].as_deref(), Some(c.account.as_str()));
    assert_eq!(all[&b.key()].as_deref(), Some(c.account.as_str()));
    assert_eq!(all[&c.key()], None);

    // Out-of-order against two newer logins of the same second: the replaced one got a
    // higher KV revision when marked, yet the late report picks the current unmarked login.
    let s1 = login("host-tie-newer", "s1", "20261127T110000Z");
    let s2 = login("host-tie-newer", "s2", "20261127T110000Z");
    let early = login("host-tie-newer", "early", "20261127T100000Z");
    report(&s1).await;
    assert_eq!(report(&s2).await.1, [s1.key()]);
    assert_eq!(report(&early).await.1, [early.key()]);
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(
        all[&early.key()].as_deref(),
        Some(s2.account.as_str()),
        "picks the current same-second login over the marked one"
    );
    assert_eq!(all[&s1.key()].as_deref(), Some(s2.account.as_str()));
    assert_eq!(all[&s2.key()], None);

    // Isolation: a newer profiled login, another host's login, or another runtime's login
    // never marks this host's profile-less record replaced.
    let mut profiled = login("host-iso", "prof", "20261127T120000Z");
    profiled.profile = Some("work".into());
    let other_host = login("host-other", "oh", "20261127T120000Z");
    let mut other_rt = login("host-iso", "ort", "20261127T120000Z");
    other_rt.runtime = Runtime::Codex;
    let solo = login("host-iso", "solo", "20261127T100000Z");
    for r in [&profiled, &other_host, &other_rt] {
        report(r).await;
    }
    assert!(report(&solo).await.1.is_empty());
    assert_eq!(marks(bus.usage().await.unwrap())[&solo.key()], None);

    // Stale own record on the same host (a newer observation of the same login already
    // won the KV): a late report for the old observation marks nothing.
    let newer_self = login("host-self-stale", "u", "20261127T120000Z");
    let mid_other = login("host-self-stale", "v", "20261127T110000Z");
    let old_self = login("host-self-stale", "u", "20261127T100000Z");
    report(&mid_other).await;
    report(&newer_self).await;
    let (put, marked) = report(&old_self).await;
    assert!(matches!(put, UsagePut::Stale { .. }));
    assert!(marked.is_empty());
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(all[&newer_self.key()], None);
    assert_eq!(
        all[&mid_other.key()].as_deref(),
        Some(newer_self.account.as_str())
    );

    // Same-second out-of-order supersede: `d` is put before `e`, then `d` supersedes
    // before `e` does. `d` marks itself replaced by `e`, and `e` then sees `d` already
    // marked (even with `d`'s higher KV revision) and leaves `e` unmarked.
    let d = login("host-same-sec", "d", "20261127T140000Z");
    let e = login("host-same-sec", "e", "20261127T140000Z");
    bus.usage_put(&d).await.unwrap();
    bus.usage_put(&e).await.unwrap();
    assert_eq!(bus.usage_supersede(&d).await.unwrap(), [d.key()]);
    assert!(bus.usage_supersede(&e).await.unwrap().is_empty());
    let all = marks(bus.usage().await.unwrap());
    assert_eq!(all[&d.key()].as_deref(), Some(e.account.as_str()));
    assert_eq!(all[&e.key()], None);

    // History repair before marking own record: a stranded late record in KV reaches the
    // history unmarked, byte for byte, with its event before the mark updates the KV.
    let hist_new = login("host-hist", "hn", "20261127T110000Z");
    report(&hist_new).await;
    let hist_old = login("host-hist", "ho", "20261127T100000Z");
    let won = serde_json::to_vec(&hist_old).unwrap();
    hub.raw()
        .await
        .get_key_value(hgl_ai_proto::KV_USAGE)
        .await
        .unwrap()
        .put(hist_old.key(), won.clone().into())
        .await
        .unwrap();
    assert_eq!(
        bus.usage_supersede(&hist_old).await.unwrap(),
        [hist_old.key()]
    );
    let rows = bus
        .history(
            hgl_ai_proto::STREAM_USAGE,
            &hist_old.subject(),
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(&rows[0].payload[..], won.as_slice());
    let event = hgl_ai_proto::Event::for_usage(&hist_old);
    assert_eq!(bus.event_find(&event.id).await.unwrap(), Some(event));
    assert_eq!(
        marks(bus.usage().await.unwrap())[&hist_old.key()].as_deref(),
        Some(hist_new.account.as_str())
    );

    // Deterministic race: a late report's own-mark KV update is held while a newer
    // observation of that same login lands; CAS retries, sees the newer observation, and
    // leaves it unmarked.
    let race_b = login("host-cas", "rb", "20261127T110000Z");
    let race_a = login("host-cas", "ra", "20261127T100000Z");
    report(&race_b).await;
    bus.usage_put(&race_a).await.unwrap();
    let proxy = SlowAck::start(&hub.url).await;
    let slow = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let own_subject = match layout {
        Layout::Accounts => format!(
            "{HUB_API_PREFIX}.$KV.{}.{}",
            hgl_ai_proto::KV_USAGE,
            race_a.key()
        ),
        _ => format!("$KV.{}.{}", hgl_ai_proto::KV_USAGE, race_a.key()),
    };
    let (seen, release) = proxy.hold_next_outbound(own_subject);
    let task = {
        let race_a = race_a.clone();
        tokio::spawn(async move { slow.usage_supersede(&race_a).await })
    };
    seen.await.unwrap();
    let race_a_newer = login("host-cas", "ra", "20261127T120000Z");
    assert!(matches!(
        bus.usage_put(&race_a_newer).await.unwrap(),
        UsagePut::Written { .. }
    ));
    release.send(()).unwrap();
    assert!(
        task.await.unwrap().unwrap().is_empty(),
        "CAS sees the newer observation and marks nothing"
    );
    assert_eq!(marks(bus.usage().await.unwrap())[&race_a.key()], None);

    // Concurrent 3-way out-of-order: only the latest observation remains unmarked.
    for round in 0..8u32 {
        let host = format!("race3-{round}");
        let t1 = login(&host, &format!("r1-{round}"), "20261127T140000Z");
        let t2 = login(&host, &format!("r2-{round}"), "20261127T150000Z");
        let t3 = login(&host, &format!("r3-{round}"), "20261127T160000Z");
        let mut set = tokio::task::JoinSet::new();
        for r in [t3.clone(), t1.clone(), t2.clone()] {
            let b = hub.bus().await;
            set.spawn(async move {
                b.usage_put(&r).await.unwrap();
                b.usage_supersede(&r).await.unwrap()
            });
        }
        for marked in set.join_all().await {
            assert!(!marked.contains(&t3.key()), "round {round}: {marked:?}");
        }
        let all = marks(bus.usage().await.unwrap());
        assert_eq!(all[&t3.key()], None, "round {round}");
        assert!(all[&t1.key()].is_some(), "round {round}: t1 unmarked");
        assert!(all[&t2.key()].is_some(), "round {round}: t2 unmarked");
    }

    // Concurrent 3-way same-second: exactly one of the three stays unmarked.
    for round in 0..8u32 {
        let host = format!("tie3-{round}");
        let triple = [
            login(&host, &format!("x-{round}"), "20261127T180000Z"),
            login(&host, &format!("y-{round}"), "20261127T180000Z"),
            login(&host, &format!("z-{round}"), "20261127T180000Z"),
        ];
        let mut set = tokio::task::JoinSet::new();
        for r in triple.clone() {
            let b = hub.bus().await;
            set.spawn(async move {
                b.usage_put(&r).await.unwrap();
                b.usage_supersede(&r).await.unwrap()
            });
        }
        set.join_all().await;
        let all = marks(bus.usage().await.unwrap());
        let states = triple.each_ref().map(|r| all[&r.key()].clone());
        let unmarked = states.iter().filter(|m| m.is_none()).count();
        assert_eq!(unmarked, 1, "round {round}: {states:?}");
    }
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    usage_keeps_the_newest_observation,
    usage_labels_come_off_and_history_catches_up,
    usage_quota_refusal_deduplicates_a_turn,
    usage_history_never_repeats_an_observation,
    usage_supersedes_a_hosts_other_logins_and_forgets,
    usage_history_keeps_a_record_a_newer_observation_replaces,
    usage_late_logins_never_supersede_the_current_one,
    usage_late_report_marks_its_own_record_replaced,
    usage_a_stale_read_never_republishes_a_replaced_observation,
    usage_only_a_winning_record_reaches_the_history,
    usage_a_mark_never_changes_the_recovered_observation,
    usage_a_winner_after_forget_reaches_the_history,
    usage_a_resumed_writer_never_duplicates_its_row,
    usage_forget_publishes_a_held_winner_first,
} }

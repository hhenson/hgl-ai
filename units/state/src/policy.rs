//! Operating limits from the state section of the existing rules record.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Policy {
    pub shown: Shown,
    pub beside: BesideReads,
    pub attempts: rebuild::Attempts,
    pub event_keep_days: i64,
    pub day_lines: usize,
    pub day_bytes: usize,
    pub text_chars: usize,
    pub points: usize,
    pub near: usize,
    pub turn: usize,
    pub lag_ms: i64,
    pub index_reads: usize,
    pub usual_bytes: usize,
    /// Of one saved picture with its points, as it is stored.
    pub picture_bytes: u64,
    /// The events between two saves, and so about the most that a start reads.
    pub save_events: u64,
    /// The least time between two saves of one process.
    pub save_minutes: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            shown: Shown::default(),
            beside: BesideReads::default(),
            attempts: rebuild::Attempts::default(),
            event_keep_days: 14,
            day_lines: 2_000,
            day_bytes: 512 * 1024,
            text_chars: 300,
            points: 8,
            near: 1_000,
            turn: 64,
            lag_ms: 100,
            index_reads: 64,
            usual_bytes: 512 * 1024,
            picture_bytes: 1 << 30,
            save_events: 1_000,
            save_minutes: 10,
        }
    }
}

impl Policy {
    fn from_rules(rules: &Value, mut policy: Self) -> Result<Self> {
        ensure!(rules.is_object(), "invalid rules document");
        let Some(state) = rules.get("state") else {
            return Ok(policy);
        };
        // Before the contract's check, whose refusal names no key.
        let within = |key: &str, default, limits: std::ops::RangeInclusive<u64>| {
            let Some(v) = state.get(key) else {
                return Ok(default);
            };
            let known = v.as_u64().filter(|n| limits.contains(n));
            let (least, most) = limits.into_inner();
            known.with_context(|| format!("state.{key} is {v}, and not from {least} to {most}"))
        };
        policy.picture_bytes = within("picture_bytes", policy.picture_bytes, 1 << 20..=1 << 40)?;
        policy.save_events = within("save_events", policy.save_events, 1..=u32::MAX.into())?;
        policy.save_minutes = within("save_minutes", policy.save_minutes, 0..=24 * 60)?;
        ensure!(
            schema::accepts("doc.rules.v2", &json!({"state":state})),
            "invalid state operating rules"
        );
        if let Some(n) = state["usual_durations"].as_i64() {
            policy.shown = Shown::new(n)?;
        }
        if let Some(n) = state["beside_reads_per_second"].as_i64() {
            policy.beside = BesideReads::new(n)?;
        }
        if let Some(n) = state["rebuild_attempts"].as_i64() {
            policy.attempts = rebuild::Attempts::new(n)?;
        }
        let count = |key: &str, default| state[key].as_u64().map_or(default, |n| n as usize);
        policy.event_keep_days = state["event_keep_days"]
            .as_i64()
            .unwrap_or(policy.event_keep_days);
        policy.day_lines = count("day_lines", policy.day_lines);
        policy.day_bytes = count("day_bytes", policy.day_bytes);
        policy.text_chars = count("text_chars", policy.text_chars);
        policy.points = count("points", policy.points);
        policy.near = count("near", policy.near);
        policy.turn = count("turn", policy.turn);
        policy.lag_ms = state["lag_ms"].as_i64().unwrap_or(policy.lag_ms);
        policy.index_reads = count("index_reads", policy.index_reads);
        policy.usual_bytes = count("usual_bytes", policy.usual_bytes);
        Ok(policy)
    }

    pub async fn read(hub: &dyn Hub, defaults: Self) -> Result<Self> {
        match hub.doc_get("doc.rules.rules").await? {
            Some(doc) => Self::from_rules(&doc.value, defaults),
            None => Ok(defaults),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test]
    async fn state_refreshes_rules_and_keeps_the_last_valid_policy() {
        let (bus, _) = MemoryHub::scripted();
        let writer = bus.connect("rules");
        let reader = bus.connect("state");
        let projector = Projector::default();
        let name = "doc.rules.rules";
        let defaults = Policy::default();
        assert_eq!(projector.limits(&reader, true).await.policy, defaults);

        let first = writer
            .doc_create(
                name,
                json!({"state":{
                    "usual_durations": 7, "beside_reads_per_second": 40, "rebuild_attempts": 3,
                    "event_keep_days": 4, "day_lines": 17, "day_bytes": 4096, "text_chars": 30,
                    "points": 2, "near": 11, "turn": 4, "lag_ms": 8, "index_reads": 3,
                    "usual_bytes": 4096, "picture_bytes": 2097152, "save_events": 5,
                    "save_minutes": 0
                }}),
            )
            .await
            .unwrap();
        let changed = projector.limits(&reader, true).await.policy;
        assert_eq!(
            changed,
            Policy {
                shown: Shown::new(7).unwrap(),
                beside: BesideReads::new(40).unwrap(),
                attempts: rebuild::Attempts::new(3).unwrap(),
                event_keep_days: 4,
                day_lines: 17,
                day_bytes: 4096,
                text_chars: 30,
                points: 2,
                near: 11,
                turn: 4,
                lag_ms: 8,
                index_reads: 3,
                usual_bytes: 4096,
                picture_bytes: 2_097_152,
                save_events: 5,
                save_minutes: 0,
            }
        );

        let bad = writer
            .doc_update(name, json!({"state":{"day_lines":2,"lag_ms":0}}), first)
            .await
            .unwrap();
        assert_eq!(projector.limits(&reader, true).await.policy, changed);

        writer
            .doc_update(name, json!({"state":{"lag_ms":9}}), bad)
            .await
            .unwrap();
        assert_eq!(
            projector.limits(&reader, true).await.policy,
            Policy {
                lag_ms: 9,
                ..defaults
            }
        );
    }

    #[test]
    fn the_limits_of_a_save_are_checked() {
        let read = |state: Value| Policy::from_rules(&json!({"state":state}), Policy::default());
        for (key, good, bad) in [
            (
                "picture_bytes",
                [1 << 20, 1 << 40],
                [(1 << 20) - 1, (1 << 40) + 1],
            ),
            (
                "save_events",
                [1, u64::from(u32::MAX)],
                [0, u64::from(u32::MAX) + 1],
            ),
            ("save_minutes", [0, 1_440], [1_441, u64::MAX]),
        ] {
            for n in good {
                assert!(read(json!({key: n})).is_ok(), "{key} {n}");
            }
            for n in bad {
                let why = read(json!({key: n})).unwrap_err().to_string();
                assert!(why.contains(key), "{why}");
            }
            for wrong in [json!("1"), json!(1.5), json!(-1), json!(null)] {
                let why = read(json!({key: wrong})).unwrap_err().to_string();
                assert!(why.contains(key), "{why}");
            }
        }
    }

    #[tokio::test]
    async fn a_rules_event_changes_the_day_projection_without_a_restart() {
        let (bus, clock) = MemoryHub::scripted();
        let writer = bus.connect("rules");
        let ctx = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        let projector = Projector::default();
        let name = "doc.rules.rules";
        let day = format!("doc.state.day.{}", ctx.hub.clock().now().format("%Y-%m-%d"));
        let deliver = |seq| {
            let mut event: Value = serde_json::from_slice(include_bytes!(
                "../../../contracts/rules/evt.rules.changed.v1.examples/ok/set.json"
            ))
            .unwrap();
            event["env"]["id"] = json!(format!("rules-rev-{seq}"));
            event["body"]["revision"] = json!(seq);
            Message::decode(
                &serde_json::to_vec(&event).unwrap(),
                Place::new(EVENTS, seq).with_accepted_at(ctx.hub.clock().now()),
            )
            .unwrap()
        };

        assert_eq!(projector.handle(&ctx, &deliver(1)).await, Handled::Done);
        assert_eq!(projector.handle(&ctx, &deliver(2)).await, Handled::Done);
        clock.advance(chrono::Duration::days(1));
        let revision = writer
            .doc_create(name, json!({"state":{"day_lines":1,"text_chars":4}}))
            .await
            .unwrap();
        assert_eq!(projector.handle(&ctx, &deliver(3)).await, Handled::Done);
        let doc = ctx.hub.doc_get(&day).await.unwrap().unwrap().value;
        assert_eq!(doc["cut"], 1);
        assert_eq!(doc["lines"][0]["text"], "cap…");

        let revision = writer
            .doc_update(name, json!({"state":{"day_lines":0}}), revision)
            .await
            .unwrap();
        assert_eq!(projector.handle(&ctx, &deliver(4)).await, Handled::Done);
        let doc = ctx.hub.doc_get(&day).await.unwrap().unwrap().value;
        assert_eq!(doc["cut"], 1);

        writer.doc_update(name, json!({}), revision).await.unwrap();
        assert_eq!(projector.handle(&ctx, &deliver(5)).await, Handled::Done);
        let doc = ctx.hub.doc_get(&day).await.unwrap().unwrap().value;
        assert!(doc.get("cut").is_none());
        assert_eq!(rows(&doc["lines"]).len(), 2);
        assert!(text(&doc["lines"][0]["text"]).starts_with("caps.impl-1"));
    }
}

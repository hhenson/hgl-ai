//! Operating overrides from the same document as the decision destination.
use super::*;
use hgl_ai_kit::settings;
use std::sync::RwLock;

pub(crate) const RECORD: &str = "doc.rules.rules";
const REFRESH_S: i64 = 30;

#[derive(Default)]
pub(super) struct Rules {
    last: RwLock<(Figures, Option<String>)>,
}

#[derive(Default)]
pub(super) struct Figures {
    pub events: Option<Vec<String>>,
    pub standby: Option<StandbyFigures>,
    pub comparison: Option<ComparisonFigures>,
    pub refused: Option<RefusedFigures>,
    pub risk: Option<super::Figures>,
    pub read: Option<ReadFigures>,
    pub tier: Option<TierFigures>,
    pub landed: Option<LandedFigures>,
    pub decided: Option<DecidedFigures>,
    pub write: Option<WriteFigures>,
    pub receipt: Option<ReceiptFigures>,
    pub find: Option<FindFigures>,
}

/// The listed fields are the only ones a rules update can replace.
macro_rules! patched {
    ($section:expr, $local:expr, $($field:ident),+ $(,)?) => {{
        $section.map(|section| -> crate::Result<_> {
            let mut figures = ToOwned::to_owned(&$local);
            $(
                if let Some(value) = section.get(stringify!($field)) {
                    figures.$field = serde_json::from_value(value.clone())
                        .map_err(|_| invalid(concat!("invalid forge rules field ", stringify!($field))))?;
                }
            )+
            Ok(figures)
        }).transpose()?
    }};
}

/// Check just this unit's section. Other services validate their own effective settings.
fn forge(document: &Value) -> crate::Result<Option<&Value>> {
    let fields = document
        .as_object()
        .ok_or_else(|| invalid("doc.rules.rules must be an object"))?;
    let section = fields.get("forge");
    if let Some(section) = section
        && !crate::schema::accepts("doc.rules.v2", &serde_json::json!({"forge": section}))
    {
        return Err(invalid("invalid forge section of doc.rules.v2"));
    }
    Ok(section)
}

pub(crate) fn command_wait(
    document: &Value,
    local: crate::way::Figures,
) -> crate::Result<Option<crate::way::Figures>> {
    patched!(
        forge(document)?.and_then(|forge| forge.get("overrides")),
        local,
        answer_wait_s
    )
    .map(crate::way::Figures::valid)
    .transpose()
}

impl Figures {
    fn read(document: Option<&Value>, local: &Settings, timeout_s: u32) -> Result<Self> {
        let empty = Value::Null;
        let forge = document.map(forge).transpose()?.flatten().unwrap_or(&empty);
        let events = forge
            .get("events")
            .map(|value| -> Result<_> {
                let events: Vec<String> = serde_json::from_value(value.clone())
                    .map_err(|_| invalid("invalid forge events"))?;
                validate_events(&events)?;
                Ok(events)
            })
            .transpose()?;

        macro_rules! figures {
            ($name:ident, $($field:ident),+ $(,)?) => {
                {
                    let replacement = patched!(forge.get(stringify!($name)), local.$name, $($field),+);
                    match replacement {
                        Some(figures) => Some(figures.valid()?),
                        None => {
                            ToOwned::to_owned(&local.$name).valid()?;
                            None
                        }
                    }
                }
            };
        }

        let write = match patched!(
            forge.get("write"),
            local.write,
            retry_s,
            settle_s,
            limit_s,
            skew_s
        ) {
            Some(figures) => Some(figures.valid_for(timeout_s)?),
            None => {
                local.write.valid_for(timeout_s)?;
                None
            }
        };
        let find = figures!(
            find,
            pace_ms,
            every_s,
            visibility_s,
            visibility_looks,
            retry_s,
            skew_s,
            comment_tries,
            rows,
            hits,
            hit_chars,
            side_chars,
            answer_bytes,
            slow_ms,
            answer_wait_s,
        );
        if find
            .as_ref()
            .is_some_and(|figures| figures.public_for_s() > local.find.public_for_s())
        {
            return Err(invalid(
                "forge.find visibility exceeds the local public-cache lifetime",
            ));
        }
        Ok(Self {
            events,
            standby: figures!(standby, look_again_ms, return_after_s, drain_s),
            comparison: figures!(
                comparison,
                max_boundary,
                max_pages,
                max_page_bytes,
                max_bytes
            ),
            refused: figures!(refused, shown, quoted, unproved_s),
            risk: figures!(
                risk,
                references,
                retry_s,
                hub_retry_s,
                kept_retry_s,
                asks,
                result_bytes
            ),
            read: figures!(read, retry_s, every_s),
            tier: figures!(tier, retry_s),
            landed: figures!(landed, retry_s, shown),
            decided: figures!(decided, retry_s, quoted, most_quoted, short),
            write,
            receipt: figures!(receipt, retry_s),
            find,
        })
    }
}

pub(super) fn validate_events(events: &[String]) -> Result<()> {
    if events
        .iter()
        .any(|event| Delivery::supports_subscription(event))
    {
        Ok(())
    } else {
        Err(invalid("no supported webhook subscriptions"))
    }
}

impl Rules {
    pub fn get<T: Clone>(&self, pick: fn(&Figures) -> &Option<T>) -> Option<T> {
        pick(&self.last.read().unwrap().0).clone()
    }

    pub fn check(&self, subscriptions: &[String]) -> Check {
        let last = self.last.read().unwrap();
        let events = last.0.events.as_deref().unwrap_or(subscriptions);
        let events: std::collections::BTreeSet<&str> = events
            .iter()
            .map(String::as_str)
            .filter(|event| Delivery::supports_subscription(event))
            .collect();
        let shown = events.into_iter().collect::<Vec<_>>().join(", ");
        let detail = format!("webhook subscriptions: {shown}");
        match &last.1 {
            None => Check::ok("forge-rules", detail),
            Some(why) => Check::warn(
                "forge-rules",
                format!("{detail}; {why}"),
                "check the forge section of the rules and the local figures",
            ),
        }
    }

    fn update(&self, result: std::result::Result<Figures, String>) {
        let mut last = self.last.write().unwrap();
        match result {
            Ok(figures) => *last = (figures, None),
            Err(why) => last.1 = Some(why),
        }
    }

    pub async fn refresh(
        &self,
        hub: &dyn Hub,
        initial: &Settings,
        file: Option<&Path>,
        timeout_s: u32,
    ) {
        let read = async {
            let doc = hub
                .doc_get(RECORD)
                .await
                .map_err(|_| "cannot read the rules record".to_owned())?;
            let local;
            let base = if let Some(file) = file {
                local = settings::load_from::<Settings>(file, ROLE)
                    .map_err(|_| "cannot read the local forge settings".to_owned())?;
                &local
            } else {
                initial
            };
            let document = doc.as_ref().map(|doc| &doc.value);
            Figures::read(document, base, timeout_s).map_err(|err| err.to_string())
        };
        self.update(read.await);
    }

    pub async fn follow(
        &self,
        hub: &dyn Hub,
        initial: &Settings,
        file: Option<&Path>,
        timeout_s: u32,
    ) {
        loop {
            read::pause(hub, REFRESH_S).await;
            self.refresh(hub, initial, file, timeout_s).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    fn host_settings() -> Value {
        json!({
            "hub": {"url":"nats://hub.example", "credential":"forge.creds"},
            "url":"http://127.0.0.1/hooks",
            "events":["issues"],
            "secret_file":"secret", "token_file":"token",
            "api_base":"https://forge.example/api/v1",
            "owner":"owner", "repositories":["demo"], "main_branch":"main",
            "review_bot":"bot",
            "decided":{"quoted":100, "most_quoted":120, "console_url":"https://console.example"}
        })
    }

    #[tokio::test(start_paused = true)]
    async fn overrides_change_reject_and_restore_the_local_values() {
        let local: Settings = serde_json::from_value(host_settings()).unwrap();
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect(ROLE);
        let writer = bus.connect("rules");
        let rules = Arc::new(Rules::default());
        let mut decided = figures::Source::new(local.decided.clone(), None, |cfg| {
            cfg.decided.clone().valid()
        });
        decided.follow(&rules, |f| &f.decided);

        let mut revision = writer
            .doc_create(
                RECORD,
                json!({"forge":{
                    "decided":{"quoted":110,"console_url":"https://other.example"},
                    "events":["issue_comment"]
                }}),
            )
            .await
            .unwrap();
        rules.refresh(&hub, &local, None, 30).await;
        assert_eq!(decided.now().0.quoted, 110);
        assert_eq!(decided.now().0.console_url, local.decided.console_url);
        assert_eq!(rules.get(|f| &f.events).unwrap(), ["issue_comment"]);

        revision = writer
            .doc_update(
                RECORD,
                json!({"forge":{"decided":{"quoted":115}}}),
                revision,
            )
            .await
            .unwrap();
        rules.refresh(&hub, &local, None, 30).await;
        assert_eq!(decided.now().0.quoted, 115);
        assert_eq!(rules.get(|f| &f.events), None);

        revision = writer
            .doc_update(
                RECORD,
                json!({"forge":{
                    "decided":{"quoted":121}, "events":["issues"]
                }}),
                revision,
            )
            .await
            .unwrap();
        rules.refresh(&hub, &local, None, 30).await;
        assert_eq!(decided.now().0.quoted, 115);
        assert_eq!(rules.get(|f| &f.events), None);
        assert!(rules.check(&local.events).detail.contains("quoted"));

        revision = writer
            .doc_update(
                RECORD,
                json!({"forge":{"find":{"visibility_looks":4}}}),
                revision,
            )
            .await
            .unwrap();
        rules.refresh(&hub, &local, None, 30).await;
        assert_eq!(decided.now().0.quoted, 115);
        assert!(
            rules
                .check(&local.events)
                .detail
                .contains("public-cache lifetime")
        );

        for malformed in [Value::Null, json!([]), json!(12)] {
            revision = writer
                .doc_update(RECORD, malformed, revision)
                .await
                .unwrap();
            rules.refresh(&hub, &local, None, 30).await;
            assert_eq!(decided.now().0.quoted, 115);
            assert!(
                rules
                    .check(&local.events)
                    .detail
                    .contains("must be an object")
            );
        }

        writer
            .doc_update(RECORD, json!({}), revision)
            .await
            .unwrap();
        rules.refresh(&hub, &local, None, 30).await;
        assert_eq!(decided.now().0.quoted, 100);
        assert_eq!(rules.get(|f| &f.events), None);
        assert!(rules.last.read().unwrap().1.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn lowering_the_local_ceiling_bounds_a_retained_search_override() {
        let mut host = host_settings();
        let local: Settings = serde_json::from_value(host.clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let write_host = |host: &Value| {
            std::fs::write(&file, toml::to_string(&json!({"forge":host})).unwrap()).unwrap();
        };
        write_host(&host);
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect(ROLE);
        bus.connect("rules")
            .doc_create(
                RECORD,
                json!({"forge":{"find":{"visibility_looks":2,"hits":8}}}),
            )
            .await
            .unwrap();
        let rules = Arc::new(Rules::default());
        let mut find = figures::Source::new(local.find.clone(), Some(file.clone()), |cfg| {
            cfg.find.clone().valid()
        });
        find.follow(&rules, |f| &f.find);
        find.limit_by_local(FindFigures::limit_visibility);

        rules.refresh(&hub, &local, Some(&file), 30).await;
        assert_eq!(find.now().0.public_for_s(), 120);
        host["find"] = json!({"visibility_looks":1});
        write_host(&host);
        assert_eq!(find.now().0.public_for_s(), 60);

        rules.refresh(&hub, &local, Some(&file), 30).await;
        let effective = find.now().0;
        assert_eq!(effective.public_for_s(), 60);
        assert_eq!(effective.hits, 8);
        assert!(effective.to_string().contains("public_cache_s 60, hits 8"));
        assert!(
            rules
                .check(&local.events)
                .detail
                .contains("public-cache lifetime")
        );
    }

    #[test]
    fn published_forge_examples_match_the_reader() {
        let good: Value = serde_json::from_str(include_str!(
            "../../../../contracts/rules/doc.rules.v2.examples/ok/operating-services.json"
        ))
        .unwrap();
        assert!(forge(&good).unwrap().is_some());
        let bad: Value = serde_json::from_str(include_str!(
            "../../../../contracts/rules/doc.rules.v2.examples/bad/forge-risk-too-many-asks.json"
        ))
        .unwrap();
        assert!(forge(&bad).is_err());
    }
}

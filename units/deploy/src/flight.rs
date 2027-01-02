use super::*;
use hgl_ai_kit::{key_token, read_key_token};
use proto::{Operation, SignedOrder};

const PREFIX: &str = "doc.deploy.flight.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub host: String,
    pub unit: String,
}

impl Key {
    pub fn of(flight: &Flight) -> Self {
        let op = flight.op();
        Self {
            host: op.host.clone(),
            unit: op.unit.clone(),
        }
    }

    fn name(&self) -> Result<String> {
        Ok(format!(
            "{PREFIX}{}.{}",
            key_token(&self.host).map_err(anyhow::Error::msg)?,
            key_token(&self.unit).map_err(anyhow::Error::msg)?
        ))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Flight {
    pub signed: SignedOrder,
    pub prior_build: String,
    pub platform: String,
    pub without: Vec<String>,
    pub force: Option<String>,
    pub request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

impl Flight {
    pub fn op(&self) -> &Operation {
        &self.signed.order.operation
    }

    pub fn id(&self) -> &str {
        &self.signed.order.id
    }
}

pub(crate) fn host_prefix(host: &str) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}.",
        key_token(host).map_err(anyhow::Error::msg)?
    ))
}

fn parse(name: &str) -> Result<Key> {
    let rest = name.strip_prefix(PREFIX).context("wrong flight prefix")?;
    let (host, unit) = rest.split_once('.').context("incomplete flight key")?;
    ensure!(!unit.contains('.'), "too many flight key parts");
    Ok(Key {
        host: read_key_token(host).map_err(anyhow::Error::msg)?,
        unit: read_key_token(unit).map_err(anyhow::Error::msg)?,
    })
}

async fn read(h: &dyn Hub, prefix: &str) -> Result<Vec<(Key, Flight, Revision)>> {
    let mut flights = Vec::new();
    for name in h.doc_keys(prefix).await? {
        let Some(doc) = h.doc_get(&name).await? else {
            continue;
        };
        flights.push((
            parse(&name)?,
            serde_json::from_value(doc.value)?,
            doc.revision,
        ));
    }
    Ok(flights)
}

pub async fn open(h: &dyn Hub, key: &Key, flight: &Flight) -> Result<Option<Revision>> {
    match h
        .doc_create(&key.name()?, serde_json::to_value(flight)?)
        .await
    {
        Ok(revision) => Ok(Some(revision)),
        Err(HubError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub async fn end(h: &dyn Hub, key: &Key, at: Revision) -> Result<()> {
    h.doc_delete(&key.name()?, at).await?;
    Ok(())
}

pub async fn of_host(h: &dyn Hub, host: &str) -> Result<Vec<(Key, Flight, Revision)>> {
    let mut flights = read(h, &host_prefix(host)?).await?;
    flights.sort_by_key(|(_, _, revision)| *revision);
    Ok(flights)
}

async fn set_is_at(h: &dyn Hub, at: Revision) -> Result<bool> {
    Ok(h.doc_get(SET).await?.is_some_and(|doc| doc.revision == at))
}

fn matches(
    documents: &[(Key, Flight, Revision)],
    wanted: Option<&Key>,
    value: Option<&Value>,
) -> Result<bool> {
    match (wanted, value) {
        (None, None) => Ok(documents.is_empty()),
        (Some(key), Some(value)) => Ok(documents.len() == 1
            && &documents[0].0 == key
            && serde_json::to_value(&documents[0].1)? == *value),
        _ => Ok(false),
    }
}

pub(crate) async fn after_set_save(h: &dyn Hub) -> Result<()> {
    'sync: loop {
        let set = h.doc_get(SET).await?.context("deploy set disappeared")?;
        let at = set.revision;
        let flight: Option<Flight> = serde_json::from_value(set.value["flight"].clone())?;
        let wanted = flight.as_ref().map(Key::of);
        let value = flight.as_ref().map(serde_json::to_value).transpose()?;
        for (key, existing, revision) in read(h, PREFIX).await? {
            let unchanged = wanted.as_ref() == Some(&key)
                && value.as_ref() == Some(&serde_json::to_value(existing)?);
            if unchanged {
                continue;
            }
            if !set_is_at(h, at).await? {
                continue 'sync;
            }
            match end(h, &key, revision).await {
                Ok(()) => {}
                Err(e) if conflict(&e) => continue 'sync,
                Err(e) => return Err(e),
            }
        }
        if let (Some(key), Some(flight)) = (wanted.as_ref(), flight.as_ref()) {
            if !set_is_at(h, at).await? {
                continue;
            }
            open(h, key, flight).await?;
        }
        let documents = read(h, PREFIX).await?;
        if !set_is_at(h, at).await? {
            continue;
        }
        if matches(&documents, wanted.as_ref(), value.as_ref())? {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use proto::Order;

    fn order(host: &str, unit: &str) -> Flight {
        Flight {
            signed: SignedOrder {
                order: Order {
                    id: format!("order-{host}-{unit}"),
                    operation: Operation {
                        unit: unit.into(),
                        host: host.into(),
                        version: "a".repeat(40),
                        prior: "b".repeat(40),
                        build: "20261218-021501-7f3a01".into(),
                    },
                },
                signer: "signer".into(),
                signature: "signature".into(),
            },
            prior_build: "20261218-021500-7f3a02".into(),
            platform: "linux-x86_64".into(),
            without: vec![],
            force: None,
            request: None,
            proof: None,
            blocked: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn every_plan_save_makes_the_flight_document_equal_to_the_set() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let mut plan = Plan {
            flight: Some(order("host/a", "unit/b")),
            ..Plan::default()
        };
        let mut revision = plan.save(&hub, Revision(0)).await.unwrap();

        for save in 0..3 {
            let key = Key::of(plan.flight.as_ref().unwrap());
            let set = hub.doc_get(SET).await.unwrap().unwrap();
            let document = hub.doc_get(&key.name().unwrap()).await.unwrap().unwrap();
            assert_eq!(document.value, set.value["flight"], "save {save}");
            match save {
                0 => plan.flight.as_mut().unwrap().blocked = Some("waiting for health".into()),
                1 => plan.flight = Some(order("host/c", "unit/d")),
                _ => {}
            }
            revision = plan.save(&hub, revision).await.unwrap();
        }

        let old = Key::of(&order("host/a", "unit/b"));
        assert!(hub.doc_get(&old.name().unwrap()).await.unwrap().is_none());
        plan.flight = None;
        plan.save(&hub, revision).await.unwrap();
        let set = hub.doc_get(SET).await.unwrap().unwrap();
        assert_eq!(set.value["flight"], Value::Null);
        let current = Key::of(&order("host/c", "unit/d"));
        assert!(
            hub.doc_get(&current.name().unwrap())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_set_conflict_leaves_the_newer_flight_document() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let first = Plan {
            flight: Some(order("host/a", "unit/b")),
            ..Plan::default()
        };
        let revision = first.save(&hub, Revision(0)).await.unwrap();
        let newer = Plan {
            flight: Some(order("host/c", "unit/d")),
            ..Plan::default()
        };
        newer.save(&hub, revision).await.unwrap();
        let stale = Plan {
            flight: Some(order("host/e", "unit/f")),
            ..Plan::default()
        };

        let error = stale.save(&hub, revision).await.unwrap_err();
        assert!(conflict(&error), "{error:#}");
        let set = hub.doc_get(SET).await.unwrap().unwrap();
        let documents = read(&hub, PREFIX).await.unwrap();
        assert_eq!(documents.len(), 1);
        assert_eq!(json!(documents[0].1), set.value["flight"]);
        assert_eq!(set.value["flight"], json!(newer.flight));
    }

    #[tokio::test(start_paused = true)]
    async fn a_save_that_finished_after_a_newer_clear_cannot_resurrect_a_flight() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let first = Plan {
            flight: Some(order("host/a", "unit/b")),
            ..Plan::default()
        };
        let revision = first.save(&hub, Revision(0)).await.unwrap();
        let next = Plan {
            flight: Some(order("host/c", "unit/d")),
            ..Plan::default()
        };
        let gate = memory.gate(&format!("wrote:{SET}"));
        let saving = next.save(&hub, revision);
        tokio::pin!(saving);
        tokio::select! {
            () = gate.reached() => {}
            result = &mut saving => panic!("save passed its gated set write: {result:?}"),
        }

        let at = hub.doc_get(SET).await.unwrap().unwrap().revision;
        let cleared = Plan {
            flight: None,
            ..Plan::default()
        };
        cleared.save(&hub, at).await.unwrap();
        gate.open();
        saving.await.unwrap();

        let set = hub.doc_get(SET).await.unwrap().unwrap();
        assert_eq!(set.value["flight"], Value::Null);
        assert!(read(&hub, PREFIX).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn agent_loads_prefer_its_oldest_open_flight_and_read_escaped_key_parts() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let in_set = order("set/host", "set/unit");
        let plan = Plan {
            flight: Some(in_set.clone()),
            ..Plan::default()
        };
        put(&hub, SET, json!(plan), Revision(0)).await.unwrap();
        let flight = order("host/a", "unit/b");
        let other = order("host/c", "unit/d");
        let key = Key::of(&flight);
        let revision = open(&hub, &key, &flight).await.unwrap().unwrap();
        assert!(open(&hub, &key, &flight).await.unwrap().is_none());
        open(&hub, &Key::of(&other), &other).await.unwrap();

        let found = of_host(&hub, "host/a").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, key);
        assert_eq!(json!(found[0].1), json!(flight));
        let (plan, _) = Plan::load(&hub).await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(in_set.clone())));
        let (plan, _) = Plan::load_agent(&hub, "host/a").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(flight.clone())));
        let (plan, _) = Plan::load_agent(&hub, "host/c").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(other)));
        let (plan, _) = Plan::load_agent(&hub, "set/host").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(in_set.clone())));

        let later = order("host/a", "unit/later");
        let later_key = Key::of(&later);
        let later_revision = open(&hub, &later_key, &later).await.unwrap().unwrap();
        let found = of_host(&hub, "host/a").await.unwrap();
        assert_eq!(found.len(), 2);
        assert!(found[0].2 < found[1].2);
        let (plan, _) = Plan::load_agent(&hub, "host/a").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(flight.clone())));

        end(&hub, &key, revision).await.unwrap();
        let (plan, _) = Plan::load_agent(&hub, "host/a").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(later)));
        end(&hub, &later_key, later_revision).await.unwrap();
        assert!(of_host(&hub, "host/a").await.unwrap().is_empty());
        let (plan, _) = Plan::load_agent(&hub, "host/a").await.unwrap();
        assert_eq!(json!(plan.flight), json!(Some(in_set)));
    }
}

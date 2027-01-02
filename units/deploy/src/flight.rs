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
    read(h, &host_prefix(host)?).await
}

pub(crate) async fn current(h: &dyn Hub) -> Result<Option<Flight>> {
    let mut flights = read(h, PREFIX).await?;
    ensure!(flights.len() <= 1, "more than one flight is open");
    Ok(flights.pop().map(|(_, flight, _)| flight))
}

pub(crate) async fn before_set_save(h: &dyn Hub, current: Option<&Flight>) -> Result<()> {
    let wanted = current.map(Key::of);
    let value = current.map(serde_json::to_value).transpose()?;
    for (key, flight, revision) in read(h, PREFIX).await? {
        let unchanged =
            wanted.as_ref() == Some(&key) && value.as_ref() == Some(&serde_json::to_value(flight)?);
        if !unchanged {
            end(h, &key, revision).await?;
        }
    }
    Ok(())
}

pub(crate) async fn after_set_save(h: &dyn Hub, current: Option<&Flight>) -> Result<()> {
    let Some(flight) = current else {
        return Ok(());
    };
    let key = Key::of(flight);
    if open(h, &key, flight).await?.is_none() {
        let doc = h
            .doc_get(&key.name()?)
            .await?
            .context("open flight disappeared")?;
        ensure!(
            doc.value == serde_json::to_value(flight)?,
            "the open flight document names another order"
        );
    }
    Ok(())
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
                    id: "order-1".into(),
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
    async fn loads_prefer_the_open_flight_and_read_escaped_key_parts() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let in_set = order("set/host", "set/unit");
        let plan = Plan {
            flight: Some(in_set.clone()),
            ..Plan::default()
        };
        put(&hub, SET, json!(plan), Revision(0)).await.unwrap();
        let flight = order("host/a", "unit/b");
        let key = Key::of(&flight);
        let revision = open(&hub, &key, &flight).await.unwrap().unwrap();
        assert!(open(&hub, &key, &flight).await.unwrap().is_none());

        let found = of_host(&hub, "host/a").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, key);
        assert_eq!(found[0].1.id(), flight.id());
        let (plan, _) = Plan::load(&hub).await.unwrap();
        assert_eq!(plan.flight.unwrap().id(), in_set.id());
        let (plan, _) = Plan::load_agent(&hub).await.unwrap();
        assert_eq!(plan.flight.unwrap().id(), flight.id());

        end(&hub, &key, revision).await.unwrap();
        assert!(of_host(&hub, "host/a").await.unwrap().is_empty());
        let (plan, _) = Plan::load_agent(&hub).await.unwrap();
        assert_eq!(plan.flight.unwrap().id(), in_set.id());
    }
}

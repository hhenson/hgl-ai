//! A drain answer binds a restart to a boot, not to the lifetime of a hold.
use super::*;
use hgl_ai_kit::Time;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum Restart {
    Waiting(String),
    Rebooting(String),
    Refused,
    Done,
}
impl Restart {
    pub(crate) fn finished(&self) -> bool {
        matches!(self, Self::Done | Self::Refused)
    }
}

pub async fn request(h: &dyn Hub, host: &str) -> Result<Value> {
    ensure!(h.doc_get(&host_key(host)).await?.is_some(), "unknown host");
    let doc = h.doc_get(RULES).await?.context("rules missing")?;
    let holds = &doc.value["dispatch_hold"];
    let id = match holds["next"].as_u64() {
        Some(next) => next,
        None => holds["holds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["id"].as_u64())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("hold ids exhausted")?,
    };
    let reason = "planned host restart";
    let row =
        json!({"id":id,"host":host,"reason":reason,"by":"deploy","at":stamp(h),"restart":true});
    let body = json!({"key":format!("dispatch_hold.{id}"),"value":row,"if_revision":doc.revision.0,"reason":reason,"by":"deploy"});
    ask(h, Draft::new("req.rules.set", body)).await?;
    use futures::StreamExt;
    let key = host_key(host);
    let mut reports = h.doc_watch(&key).await?;
    while let Some(doc) = reports.next().await {
        let doc = doc?;
        if doc.name != key {
            continue;
        }
        let state = &doc.value["restarts"][id.to_string()];
        if state.is_null() {
            continue;
        }
        ensure!(
            state != "Refused",
            "bridge did not stop under hold {id}, restart refused"
        );
        return Ok(json!({"host":host,"hold":id,"restart":state}));
    }
    bail!("host report watch ended")
}

fn decide(
    host: &Host,
    answer: Option<&Value>,
    prior: Option<&Restart>,
    up: Option<&Map<String, Value>>,
) -> Option<Restart> {
    if prior.is_some_and(Restart::finished) {
        return None;
    }
    let boot = match prior {
        Some(Restart::Rebooting(b) | Restart::Waiting(b)) => b.as_str(),
        _ if host.services.contains("bridge") => {
            let a = answer?;
            if a["outcome"] != "stopped" {
                return Some(Restart::Refused);
            }
            a["boot"].as_str()?
        }
        _ => host.boot.as_str(),
    };
    match host.boot.as_str().cmp(boot) {
        std::cmp::Ordering::Less => None,
        std::cmp::Ordering::Equal if prior.is_some() => None,
        std::cmp::Ordering::Equal => Some(Restart::Rebooting(boot.into())),
        std::cmp::Ordering::Greater
            if host.services.iter().all(|name| {
                up.and_then(|m| m.get(name))
                    .is_some_and(|v| v["boot"] == host.boot)
            }) =>
        {
            Some(Restart::Done)
        }
        _ => Some(Restart::Waiting(boot.into())),
    }
}

/// The restarts that the rules ask of this host.
pub(crate) fn holds(rules: &Value, host: &str) -> Result<Set<u64>> {
    let rows = rules["dispatch_hold"]["holds"].as_array();
    rows.into_iter()
        .flatten()
        .filter(|hold| hold["host"] == host && hold["restart"] == true && hold["until"].is_null())
        .map(|hold| hold["id"].as_u64().context("bad hold"))
        .collect()
}

pub async fn step(
    h: &dyn Hub,
    host: &mut Host,
    p: &Plan,
    options: &Options,
) -> Result<Option<PathBuf>> {
    let rules = h.doc_get(RULES).await?.context("missing rules")?;
    let ids = holds(&rules.value, &options.host)?;
    let answers = p.drains.get(&options.host);
    host.drop_restarts(&ids, answers);
    let mut pending = ids.clone();
    if host.services.contains("bridge") {
        pending.extend(answers.into_iter().flat_map(|m| m.keys().copied()));
    }
    pending.extend(host.restarts.keys().copied());
    for id in pending {
        let answer = answers.and_then(|m| m.get(&id));
        let Some(action) = decide(
            host,
            answer,
            host.restarts.get(&id),
            p.up.get(&options.host),
        ) else {
            continue;
        };
        if action == Restart::Done && ids.contains(&id) {
            // Every successful clear advances the document revision. A
            // refused one leaves it, so the count makes the next ID.
            let rules = h.doc_get(RULES).await?.context("missing rules")?;
            let body = json!({"key":format!("dispatch_hold.{id}"),"value":null,"by":"deploy","reason":"services up after reboot","if_revision":rules.revision.0});
            let refused = host.refused_clears.get(&id).copied();
            let request = match refused {
                None => digest(("clear", id, rules.revision)),
                Some(n) => digest(("clear", id, rules.revision, n)),
            };
            match ask(h, Draft::new("req.rules.set", body).id(request)).await {
                Err(e) if e.is::<Refusal>() => {
                    tracing::warn!(hold = id, error = %e, "cannot clear the hold");
                    host.refused_clears
                        .insert(id, refused.unwrap_or_default() + 1);
                    continue;
                }
                answer => answer?,
            };
        }
        host.refused_clears.remove(&id);
        if action == Restart::Refused {
            tracing::warn!(hold = id, "bridge did not stop");
        }
        let reboot = matches!(action, Restart::Rebooting(_));
        host.restarts.insert(id, action);
        if reboot {
            return Ok(Some(
                options
                    .agent
                    .as_ref()
                    .context("missing agent")?
                    .reboot
                    .clone(),
            ));
        }
    }
    Ok(None)
}

/// Page identities survive coordinator restarts. The coordinator and notifier
/// own delivery. Clearing a condition removes it from the active list.
#[derive(Default, Serialize, Deserialize)]
pub struct FleetHealth {
    behind: Map<String, (String, i64)>,
    // Host to the revision of its report and the first round that found it. Each round
    // saves the set, which wakes the agent. So this counts only the time in which it
    // had a round to answer, and not one in which the service was away.
    #[serde(default)]
    unanswered: Map<String, (u64, i64)>,
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    missing: Set<String>,
    pub active: Map<String, Set<String>>,
}
impl FleetHealth {
    pub fn observe(
        &mut self,
        name: &str,
        host: Option<&Host>,
        main: &str,
        wanted: &Map<String, String>,
        now: Time,
        limits: &limits::Limits,
    ) {
        let mut issues = Set::new();
        let units = host.map(|h| &h.units);
        let records = units.into_iter().flat_map(|u| u.values());
        let at = (host.map_or(0, |h| h.revision), now.timestamp());
        let first = self.unanswered.entry(name.into()).or_insert(at);
        if first.0 != at.0 {
            *first = at;
        }
        let silent = u64::try_from(at.1 - first.1).unwrap_or_default();
        if units.is_none_or(|u| u.is_empty()) || silent > limits.missing_round_seconds {
            issues.insert(format!("missing-round-{main}"));
            self.missing.insert(name.into());
        } else {
            self.missing.remove(name);
        }
        if records.clone().any(|r| r.state == State::Broken) {
            issues.insert(format!("broken-{main}"));
        }
        let lagging = units.is_some_and(|units| {
            units.iter().any(|(unit, r)| {
                wanted
                    .get(unit)
                    .is_some_and(|version| r.installed.as_ref() != Some(version))
            })
        });
        if !main.is_empty() && lagging {
            let (head, since) = self
                .behind
                .entry(name.into())
                .or_insert((main.into(), now.timestamp()));
            if head != main {
                *head = main.into();
            }
            if now.timestamp() - *since > 3600 && records.clone().all(|r| r.work.is_none()) {
                issues.insert(format!("behind-{main}"));
            }
        } else {
            self.behind.remove(name);
        }
        self.active.insert(name.into(), issues);
    }

    /// The one meaning of a host that is gone: health has `missing-round` for it.
    pub fn missing(&self, name: &str) -> bool {
        self.missing.contains(name)
    }

    /// Forget hosts whose report was deleted.
    pub fn retain(&mut self, known: impl Fn(&str) -> bool) {
        self.unanswered.retain(|name, _| known(name));
        self.missing.retain(|name| known(name));
        self.active.retain(|name, _| known(name));
        self.behind.retain(|name, _| known(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::parse_stamp;
    #[tokio::test(start_paused = true)]
    async fn each_cleared_hold_uses_the_latest_rules_revision() {
        use futures::StreamExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.only("req.rules.set", &["deploy"]);
        let rules = hub.connect("rules");
        let deploy = hub.connect("deploy");
        let mut host = Host {
            boot: B.into(),
            ..Default::default()
        };
        let mut rows = Vec::new();
        for id in [0, 1] {
            rows.push(json!({"host":"demo","restart":true,"id":id}));
            host.restarts.insert(id, Restart::Rebooting(A.into()));
        }
        let mut rev = rules
            .doc_create(RULES, json!({"dispatch_hold":{"holds":rows}}))
            .await
            .unwrap();
        let opts = Options {
            repo: String::new(),
            host: "demo".into(),
            contracts: PathBuf::new(),
            manifests: PathBuf::new(),
            keys: Default::default(),
            hub: String::new(),
            credential: PathBuf::new(),
            signer: None,
            agent: None,
            file: None,
        };
        let mut stream = rules.requests("rules").await.unwrap();
        let plan = Plan::default();
        let (result, ()) = tokio::join!(step(&deploy, &mut host, &plan, &opts), async {
            for id in [0, 1] {
                let delivery = stream.next().await.unwrap().unwrap();
                let msg = delivery.message.as_ref().unwrap();
                assert_eq!(msg.body["if_revision"], rev.0);
                assert_eq!(msg.body["key"], format!("dispatch_hold.{id}"));
                rows.remove(0);
                rev = rules
                    .doc_update(RULES, json!({"dispatch_hold":{"holds":rows}}), rev)
                    .await
                    .unwrap();
                rules
                    .answer(
                        msg,
                        Reply::value(json!({"changed":rev.0})).body(&msg.env.id),
                    )
                    .await
                    .unwrap();
                delivery.ack().await.unwrap();
            }
        });
        assert_eq!(result.unwrap(), None);
        assert!(host.restarts.values().all(|r| *r == Restart::Done));
    }

    const A: &str = "20261218T000000Z";
    const B: &str = "20261218T010000Z";

    #[test]
    fn stopped_protects_only_its_own_boot() {
        let mut host = Host {
            boot: A.into(),
            ..Default::default()
        };
        assert_eq!(
            decide(&host, None, None, None),
            Some(Restart::Rebooting(A.into()))
        );
        host.services = Set::from(["bridge".into(), "builder".into()]);
        let answer = json!({"outcome":"stopped","boot":A});
        assert_eq!(decide(&host, None, None, None), None);
        assert_eq!(
            decide(
                &host,
                Some(&json!({"outcome":"not-stopped","boot":A})),
                None,
                None
            ),
            Some(Restart::Refused)
        );
        let intent = decide(&host, Some(&answer), None, None);
        assert_eq!(intent, Some(Restart::Rebooting(A.into())));
        assert_eq!(decide(&host, Some(&answer), intent.as_ref(), None), None);
        host.boot = B.into();
        let mut up = Map::from([
            ("bridge".into(), json!({"boot":B})),
            ("builder".into(), json!({"boot":A})),
        ]);
        assert_eq!(
            decide(&host, Some(&answer), None, Some(&up)),
            Some(Restart::Waiting(A.into()))
        );
        up.insert("builder".into(), json!({"boot":B}));
        assert_eq!(
            decide(&host, Some(&answer), intent.as_ref(), Some(&up)),
            Some(Restart::Done)
        );
    }

    #[test]
    fn fleet_pages_once_per_condition_and_commit_across_restart() {
        let mut host = Host::default();
        let r = Record {
            deploy: DeployRecord {
                installed: Some("old".into()),
                last_round: A.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        host.units.insert("unit".into(), r);
        let mut health = FleetHealth::default();
        let desired = Map::from([("unit".into(), "main".into())]);
        let now = parse_stamp(A).unwrap();
        let check = |h: &mut FleetHealth, host: Option<&Host>, seconds: i64, want: &[&str]| {
            h.observe(
                "demo",
                host,
                "main",
                &desired,
                now + chrono::Duration::seconds(seconds),
                &limits::Limits::default(),
            );
            assert_eq!(
                h.active["demo"],
                want.iter().map(|name| format!("{name}-main")).collect()
            );
        };
        check(&mut health, Some(&host), 0, &[]);
        check(&mut health, Some(&host), 900, &[]);
        check(&mut health, Some(&host), 901, &["missing-round"]);
        let mut health: FleetHealth = serde_json::from_value(json!(health)).unwrap();
        check(&mut health, Some(&host), 3600, &["missing-round"]);
        host.revision += 1;
        check(&mut health, Some(&host), 3601, &["behind"]);
        let r = host.units.get_mut("unit").unwrap();
        r.state = State::Broken;
        r.work = Some("main".into());
        check(&mut health, Some(&host), 3602, &["broken"]);
        let r = host.units.get_mut("unit").unwrap();
        r.state = State::Idle;
        r.work = None;
        r.installed = Some("main".into());
        check(&mut health, Some(&host), 3603, &[]);
        check(&mut health, None, 3604, &["missing-round"]);
    }
}

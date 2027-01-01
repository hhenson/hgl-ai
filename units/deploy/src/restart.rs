//! A drain answer binds a restart to a boot, not to the lifetime of a hold.
use super::*;
use hgl_ai_kit::Time;
use std::cmp::Ordering;

/// A boot of a host: when it was, by a clock that can be set, and which one, where the
/// platform says so (hgl-ai#2983). Saved as `STAMP` or `STAMP ID`: a service or an agent
/// from before the ID reads both, and orders them as the stamps alone.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(from = "String", into = "String")]
pub struct Boot {
    pub at: String,
    pub id: Option<String>,
}
impl From<String> for Boot {
    fn from(s: String) -> Self {
        match s.split_once(' ') {
            Some((at, id)) => Self {
                at: at.into(),
                id: Some(id.into()),
            },
            None => Self { at: s, id: None },
        }
    }
}
impl From<Boot> for String {
    fn from(b: Boot) -> Self {
        match b.id {
            Some(id) => format!("{} {id}", b.at),
            None => b.at,
        }
    }
}
impl Boot {
    /// Of an `up` or a drain answer.
    pub(crate) fn of(v: &Value) -> Option<Self> {
        Some(Self {
            at: v["boot"].as_str()?.into(),
            id: v["boot_id"].as_str().map(String::from),
        })
    }
    /// This one, the present boot, against another one of the host. Two IDs say only
    /// whether it is the same, and then the present one is the later. The stamps count
    /// only where a side has no ID.
    pub(crate) fn since(&self, then: &Self) -> Ordering {
        match (&self.id, &then.id) {
            (Some(now), Some(then)) if now == then => Ordering::Equal,
            (Some(_), Some(_)) => Ordering::Greater,
            _ => self.at.cmp(&then.at),
        }
    }
    /// The record `v` is of this boot.
    pub(crate) fn has(&self, v: &Value) -> bool {
        Self::of(v).is_some_and(|of| self.since(&of) == Ordering::Equal)
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum Restart {
    Waiting(Boot),
    Rebooting(Boot),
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
    ask(h, ask_wait(h).await, Draft::new("req.rules.set", body)).await?;
    use futures::StreamExt;
    let key = host_key(host);
    let mut reports = h.doc_watch(&key).await?;
    let mut rules = h.doc_watch(RULES).await?;
    let mut cleared = false;
    loop {
        let report = tokio::select! {
            biased;
            next = reports.next() => next.context("host report watch ended")??,
            next = rules.next() => {
                let now = next.context("rules watch ended")??;
                // The first one can be from before the hold.
                if now.name != RULES
                    || now.revision <= doc.revision
                    || self::holds(&now.value, host)?.contains(&id)
                {
                    continue;
                }
                cleared = true;
                h.doc_get(&key).await?.context("unknown host")?
            }
        };
        if report.name != key {
            continue;
        }
        let state = &report.value["restarts"][id.to_string()];
        if state.is_null() {
            // The agent goes by the bridge's answer also without the hold, for as long as
            // the host has a bridge.
            ensure!(
                !cleared || answered(h, host, id, &report.value).await?,
                "hold {id} is gone, and {host} has not reported a restart for it. One can still \
                 come, or be over: see `restarts` of {host} in `hgl-ai deploy status` before \
                 you ask for another"
            );
            continue;
        }
        ensure!(
            state != "Refused",
            "bridge did not stop under hold {id}, restart refused: \
             `hgl-ai restart {host}` asks again"
        );
        return Ok(json!({"host":host,"hold":id,"restart":state}));
    }
}

/// The bridge has answered this hold, so the agent still reports what became of it. As in
/// `step`: the answers count only on a host with a bridge.
async fn answered(h: &dyn Hub, host: &str, id: u64, report: &Value) -> Result<bool> {
    let services = report["services"].as_array();
    if !services.is_some_and(|services| services.contains(&json!("bridge"))) {
        return Ok(false);
    }
    let (p, _) = Plan::load(h).await?;
    let answers = p.drains.get(host);
    Ok(answers.is_some_and(|answers| answers.contains_key(&id)))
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
    let now = host.boot();
    let boot = match prior {
        Some(Restart::Rebooting(b) | Restart::Waiting(b)) => b.clone(),
        _ if host.services.contains("bridge") => {
            let a = answer?;
            if a["outcome"] != "stopped" {
                return Some(Restart::Refused);
            }
            Boot::of(a)?
        }
        _ => now.clone(),
    };
    match now.since(&boot) {
        Ordering::Less => None,
        Ordering::Equal if prior.is_some() => None,
        // With the ID of the host, where the answer has none.
        Ordering::Equal => Some(Restart::Rebooting(now)),
        Ordering::Greater
            if host
                .services
                .iter()
                .all(|name| up.and_then(|m| m.get(name)).is_some_and(|v| now.has(v))) =>
        {
            Some(Restart::Done)
        }
        _ => Some(Restart::Waiting(boot)),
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
            let draft = Draft::new("req.rules.set", body).id(request);
            match ask(h, host.limits.ask_wait(), draft).await {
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
        // Its agent can wait for longer than the service's own file would let it.
        let own = host.map_or(0, |h| h.limits.missing_round_seconds);
        let most = limits.missing_round_seconds.max(own);
        if units.is_none_or(|u| u.is_empty()) || silent > most {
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
            let late = now.timestamp() - *since;
            if u64::try_from(late).is_ok_and(|late| late > limits.behind_seconds)
                && records.clone().all(|r| r.work.is_none())
            {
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
    async fn only_an_answer_of_the_bridge_keeps_a_cleared_restart_due() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let bridge = json!({"services":["bridge"]});
        assert!(!answered(&deploy, "demo", 7, &bridge).await.unwrap());
        let mut p = Plan::default();
        let answers = p.drains.entry("demo".into()).or_default();
        answers.insert(7, json!({"outcome":"stopped"}));
        p.save(&deploy, Revision(0)).await.unwrap();
        assert!(answered(&deploy, "demo", 7, &bridge).await.unwrap());
        assert!(!answered(&deploy, "demo", 8, &bridge).await.unwrap());
        assert!(!answered(&deploy, "other", 7, &bridge).await.unwrap());
        let none = json!({"services":["builder"]});
        assert!(!answered(&deploy, "demo", 7, &none).await.unwrap());
    }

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
            host.restarts.insert(id, Restart::Rebooting(boot(A, None)));
        }
        let mut rev = rules
            .doc_create(RULES, json!({"dispatch_hold":{"holds":rows}}))
            .await
            .unwrap();
        let opts = Options {
            repo: String::new(),
            host: "demo".into(),
            manifests: PathBuf::new(),
            taken: None,
            keys: Default::default(),
            hub: String::new(),
            credential: PathBuf::new(),
            signer: None,
            installer: None,
            agent: None,
            held: false,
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

    fn boot(at: &str, id: Option<&str>) -> Boot {
        Boot {
            at: at.into(),
            id: id.map(String::from),
        }
    }
    fn at(host: &mut Host, boot: &Boot) {
        (host.boot, host.boot_id) = (boot.at.clone(), boot.id.clone());
    }
    fn says(boot: &Boot) -> Value {
        let mut v = json!({"outcome":"stopped","boot":boot.at});
        if let Some(id) = &boot.id {
            v["boot_id"] = json!(id);
        }
        v
    }

    #[test]
    fn a_clock_step_is_no_reboot_and_a_reboot_needs_no_later_clock() {
        let mut host = Host {
            services: Set::from(["bridge".into()]),
            ..Default::default()
        };
        // The clock was set after the bridge answered, either way.
        for (then, now) in [(A, B), (B, A)] {
            at(&mut host, &boot(now, Some("x")));
            let answer = says(&boot(then, Some("x")));
            let intent = decide(&host, Some(&answer), None, None);
            assert_eq!(intent, Some(Restart::Rebooting(boot(now, Some("x")))));
            // And again before the host goes down.
            at(&mut host, &boot(then, Some("x")));
            let up = Map::from([("bridge".into(), says(&boot(then, Some("x"))))]);
            assert_eq!(
                decide(&host, Some(&answer), intent.as_ref(), Some(&up)),
                None
            );
            // The next boot, whatever its clock says.
            at(&mut host, &boot(then, Some("y")));
            let waiting = decide(&host, Some(&answer), intent.as_ref(), Some(&up));
            assert_eq!(
                waiting,
                Some(Restart::Waiting(boot(now, Some("x")))),
                "the service is of the old boot"
            );
            let up = Map::from([("bridge".into(), says(&boot(now, Some("y"))))]);
            let done = decide(&host, Some(&answer), waiting.as_ref(), Some(&up));
            assert_eq!(done, Some(Restart::Done));
        }
    }

    #[test]
    fn a_side_without_an_id_is_compared_by_its_stamp() {
        let saved: Restart = serde_json::from_value(json!({"Rebooting":A})).unwrap();
        assert_eq!(saved, Restart::Rebooting(boot(A, None)));
        let mut host = Host::default();
        at(&mut host, &boot(A, Some("x")));
        assert_eq!(decide(&host, None, Some(&saved), None), None);
        at(&mut host, &boot(B, Some("y")));
        assert_eq!(decide(&host, None, Some(&saved), None), Some(Restart::Done));
        // The bridge gives no ID yet.
        host.services = Set::from(["bridge".into()]);
        let intent = decide(&host, Some(&says(&boot(B, None))), None, None);
        assert_eq!(intent, Some(Restart::Rebooting(boot(B, Some("y")))));
        // An older deploy orders the saved text as the stamps.
        let text = json!(intent)["Rebooting"].as_str().unwrap().to_owned();
        assert_eq!(text, format!("{B} y"));
        assert!(B < text.as_str() && text.as_str() < "20261218T010001Z");
        assert_eq!(
            serde_json::from_value::<Restart>(json!(intent)).ok(),
            intent
        );
    }

    #[test]
    fn stopped_protects_only_its_own_boot() {
        let mut host = Host {
            boot: A.into(),
            ..Default::default()
        };
        assert_eq!(
            decide(&host, None, None, None),
            Some(Restart::Rebooting(boot(A, None)))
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
        assert_eq!(intent, Some(Restart::Rebooting(boot(A, None))));
        assert_eq!(decide(&host, Some(&answer), intent.as_ref(), None), None);
        host.boot = B.into();
        let mut up = Map::from([
            ("bridge".into(), json!({"boot":B})),
            ("builder".into(), json!({"boot":A})),
        ]);
        assert_eq!(
            decide(&host, Some(&answer), None, Some(&up)),
            Some(Restart::Waiting(boot(A, None)))
        );
        up.insert("builder".into(), json!({"boot":B}));
        assert_eq!(
            decide(&host, Some(&answer), intent.as_ref(), Some(&up)),
            Some(Restart::Done)
        );
    }

    #[test]
    fn a_host_is_behind_after_the_time_in_force() {
        let mut host = Host::default();
        host.units.insert("unit".into(), Record::default());
        let wanted = Map::from([("unit".into(), "main".into())]);
        let limits = limits::Limits {
            behind_seconds: 10,
            ..Default::default()
        };
        let mut health = FleetHealth::default();
        let start = parse_stamp(A).unwrap();
        for (seconds, behind) in [(0, false), (10, false), (11, true)] {
            let now = start + chrono::Duration::seconds(seconds);
            health.observe("demo", Some(&host), "main", &wanted, now, &limits);
            let active = &health.active["demo"];
            assert_eq!(active.contains("behind-main"), behind, "{seconds}");
        }
    }

    #[test]
    fn a_host_is_missing_after_the_longer_of_its_time_and_the_services() {
        let mut host = Host::default();
        host.units.insert("unit".into(), Record::default());
        host.limits.values.helper_seconds = 1200;
        host.limits.values.missing_round_seconds = 1500;
        let mut health = FleetHealth::default();
        let start = parse_stamp(A).unwrap();
        // The service's file changes while the host is silent.
        for (seconds, service, missing) in [
            (0, 900, false),
            (1000, 900, false),
            (1500, 2000, false),
            (1501, 2000, false),
            (1501, 900, true),
            (2001, 2000, true),
        ] {
            let limits = limits::Limits {
                missing_round_seconds: service,
                ..Default::default()
            };
            let now = start + chrono::Duration::seconds(seconds);
            health.observe("demo", Some(&host), "main", &Map::new(), now, &limits);
            assert_eq!(health.missing("demo"), missing, "{seconds} {service}");
        }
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

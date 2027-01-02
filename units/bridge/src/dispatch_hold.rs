//! v2 HoldView and Holds::holding, with the scopes of doc.rules and
//! ordered revisions in place of the cached state key.
use super::*;

#[derive(Clone)]
pub(super) struct SeatConfig {
    pub name: String,
    pub role: String,
    pub binding: Value,
    pub text: String,
}

impl SeatConfig {
    pub fn seat(&self) -> Value {
        json!(seat::parts(&self.name).expect("a checked seat name"))
    }

    pub fn stamp_binding(&self, event: &mut Value) {
        for key in ["host", "runtime", "family", "model", "account", "effort"] {
            if let Some(value) = self.binding.get(key) {
                event[key] = value.clone();
            }
        }
    }

    /// `place`: where the coordinator says that the seat serves. It goes before the row.
    fn resolve(
        row: &Value,
        rules: &Value,
        opts: &Options,
        place: Option<&Value>,
    ) -> Result<Option<Self>> {
        let placed = place.map(|place| place::placed(row, place));
        let row = placed.as_ref().unwrap_or(row);
        let host = opts.host.as_str();
        let name = row["name"].as_str().context("no name")?;
        ensure!(kit::hub::is_seat(name), "invalid seat name");
        let role = row["role"].as_str().context("no role")?;
        if !matches!(
            role,
            "controller" | "architect" | "designer" | "triage" | "screen"
        ) {
            return Ok(None);
        }
        let a = login_of(row, name);
        let (account, runtime) = if row["account"].is_string() {
            let account = &rules["accounts"][a];
            // A move is of one host at a time, whatever the account's row says by now.
            let on = place.map_or(&account["host"], |place| &place["host"]);
            ensure!(place.is_some() || account.is_object(), "unknown account");
            if on != host {
                return Ok(None);
            }
            (a, &account["runtime"])
        } else {
            let here = &rules["fleet"]["bridge_hosts"][host];
            if !here
                .as_array()
                .is_some_and(|seats| seats.contains(&row["name"]))
            {
                return Ok(None);
            }
            (a, &row["runtime"])
        };
        // The rules' models alone say whose a model is. A runtime only picks
        // the local model of a legacy row that names none; that model, too,
        // is the rules' or the row takes no work.
        let known = |model: &str| rules["models"][model]["family"].as_str();
        let vendor_family = runtime
            .as_str()
            .and_then(|name| {
                kit::adaptor::frame::vendors()
                    .iter()
                    .find(|vendor| vendor.runtime == name)
            })
            .map(|vendor| vendor.family.as_str())
            .context("unknown runtime")?;
        let local = row["family"].as_str().unwrap_or(vendor_family);
        let model = row["model"]
            .as_str()
            .or_else(|| {
                opts.models
                    .get(local)?
                    .get(row["tier"].as_str()?)
                    .map(String::as_str)
            })
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .context("unresolved model")?;
        let Some(family) = known(model) else {
            return Ok(None);
        };
        let mut binding = json!({"index":0,"host":host,"runtime":runtime,"family":family,"model":model,"account":account});
        for key in ["effort", "profile"] {
            if let Some(v) = row.get(key) {
                // Account rows use the runtime default for an empty optional
                // effort. Legacy profile bindings still require a value if set.
                if key == "effort" && v == "" && row["account"].is_string() && runtime != "kimi" {
                    continue;
                }
                ensure!(v != "", "empty {key}");
                binding[key] = v.clone();
            }
        }
        Ok(Some(Self {
            name: name.into(),
            role: role.into(),
            binding,
            text: rules["runbook"]["text"].as_str().unwrap_or_default().into(),
        }))
    }
}

/// The login of the control seat `name`, by its row in the rules. A seat that the fleet
/// table places names no account: it is its profile's, or its own.
pub(super) fn login_of<'a>(row: &'a Value, name: &'a str) -> &'a str {
    let named = row["account"].as_str().or(row["profile"].as_str());
    named.unwrap_or(name)
}

#[derive(Deserialize, Clone)]
pub(super) struct Hold {
    pub id: u64,
    pub reason: String,
    pub until: Option<String>,
    host: Option<String>,
    #[serde(default)]
    seats: Vec<String>,
    #[serde(default)]
    pub restart: bool,
    covers: Option<Value>,
}

impl Hold {
    pub fn restart_for(&self, host: &str) -> bool {
        self.restart && self.host.as_deref() == Some(host)
    }

    /// Whether this hold applies to the whole of `host` (rather than one seat,
    /// account, role, task, or the entire fleet).
    pub fn host_for(&self, host: &str) -> bool {
        if self.restart {
            return self.host.as_deref() == Some(host);
        }
        if let Some(scope) = &self.covers {
            return scope["kind"].as_str() == Some("host") && scope["host"].as_str() == Some(host);
        }
        self.host.as_deref() == Some(host) && self.seats.is_empty()
    }

    pub fn covers(&self, seat: &SeatConfig, task: &Value) -> bool {
        let host = &seat.binding["host"];
        if !self.restart
            && let Some(scope) = &self.covers
        {
            return match scope["kind"].as_str() {
                Some("fleet") => !deputy::is(seat),
                Some("host") => scope["host"] == *host,
                Some("account") => scope["account"] == seat.binding["account"],
                // A worker's role in the rules is the one in its name.
                Some("role") => {
                    let parts = seat.seat();
                    scope["role"]
                        == if parts["kind"] == "worker" {
                            parts["role"].clone()
                        } else {
                            json!(seat.role)
                        }
                }
                Some("task") => {
                    scope["task"]["repo"] == task["repo"] && scope["task"]["issue"] == task["issue"]
                }
                Some("seat") => serde_json::from_value::<kit::hub::Seat>(scope["seat"].clone())
                    .is_ok_and(|target| seat::parts(&seat.name).is_ok_and(|own| own == target)),
                _ => true,
            };
        }
        if self.host.as_ref().is_some_and(|h| host != h) {
            return false;
        }
        if self.seats.is_empty() {
            self.restart || (seat.role != "controller" && !deputy::is(seat))
        } else {
            self.seats.contains(&seat.name)
        }
    }
}

impl RunState {
    pub fn holding(&self, cfg: &SeatConfig, task: &Value) -> Option<&Hold> {
        self.holds.iter().find(|h| h.covers(cfg, task))
    }

    /// Whether a model may start for the seat now, and the vendor account
    /// fingerprint from the login reading that allows it (hgl-ai#5247).
    pub fn admit(
        &self,
        cfg: &SeatConfig,
        task: &Value,
        now: Time,
    ) -> std::result::Result<Option<String>, accounts::Bar> {
        self.logins.admit(cfg, task, self, now)
    }

    /// Why no model may start for the seat now, whatever holds there are.
    pub fn barred(&self, cfg: &SeatConfig, task: &Value, now: Time) -> Option<accounts::Bar> {
        self.logins.bar(cfg, task, self, now)
    }

    /// The state of a seat with no turn whose login allows none, and what its
    /// event says of why. A first reading that is still out is not shown.
    pub fn login_status(
        &self,
        cfg: &SeatConfig,
        task: &Value,
        queued: usize,
        now: Time,
    ) -> Option<(&'static str, Value)> {
        match self.barred(cfg, task, now)? {
            accounts::Bar::Unread => None,
            accounts::Bar::Spent(_) => Some(("limited", Value::Null)),
            accounts::Bar::Not(why) => Some(("held", json!({"reason":why,"queued":queued}))),
        }
    }
}

pub(super) fn holds(value: &Value) -> Result<Vec<Hold>> {
    let holds = value["dispatch_hold"]
        .get("holds")
        .cloned()
        .unwrap_or(json!([]));
    Ok(serde_json::from_value(holds)?)
}

impl Bridge {
    pub(super) fn read_rules(&self, value: &Value) -> Result<(Vec<SeatConfig>, Vec<Hold>)> {
        self.seats_from_rules(value, &self.state.model_pins)
    }

    fn seats_from_rules(
        &self,
        value: &Value,
        pins: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<(Vec<SeatConfig>, Vec<Hold>)> {
        let mut seats = Vec::new();
        let mut opts = self.opts.clone();
        opts.models = pins.clone();
        let mut names = std::collections::BTreeSet::new();
        for row in value["seat"].as_array().into_iter().flatten() {
            ensure!(
                names.insert(row["name"].as_str().unwrap()),
                "duplicate seat"
            );
            let place = self.state.places.of(row["name"].as_str().unwrap());
            match SeatConfig::resolve(row, value, &opts, place) {
                Ok(cfg) => seats.extend(cfg),
                // The rules lost the place, and the coordinator chooses again. The other
                // seats go on.
                Err(error) if place.is_some() => {
                    tracing::warn!("{} is not served at its place: {error:#}", row["name"]);
                }
                Err(error) => return Err(error),
            }
        }
        seats.extend(deputy::config(value, &self.opts.host));
        Ok((seats, holds(value)?))
    }

    pub(super) async fn reload(&mut self, doc: Doc) -> Result<()> {
        self.state.revision = doc.revision.0;
        let read = (|| -> Result<_> {
            self.bus.check("doc.rules.v2", &doc.value)?;
            let (pins, warning) =
                tuning::model_pins(&self.opts, &doc.value, &self.state.model_pins);
            let (seats, holds) = self.seats_from_rules(&doc.value, &pins)?;
            Ok((seats, holds, pins, warning))
        })();
        let (seats, holds, pins, mut warning) = match read {
            Ok(read) => read,
            Err(error) => {
                self.state.invalid = true;
                self.state.rules_error = Some(format!("bridge rules: {error}"));
                self.retune();
                self.update_offer();
                return Ok(());
            }
        };
        match kit::fleet::Hosts::read(&doc.value) {
            Ok(hosts) => self.state.hosts = hosts,
            Err(error) => {
                let msg = format!("bridge rules: {error}");
                warning = Some(match warning {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
        self.state.invalid = false;
        self.state.rules_error = warning;
        self.state.model_pins = pins;
        self.state.rules = doc.value;
        self.state.repositories.set(&self.state.rules);
        self.state.flow.set(&self.state.rules["flow"]);
        self.refresh_logins();
        self.state.holds = holds;
        // A restart can be cleared while even the first seat read is pending.
        self.remember_holds().await?;
        self.update_offer();
        self.assign(seats).await
    }

    /// Serve `seats` and no others: a seat that is not among them is let go once no turn
    /// of it runs.
    pub(super) async fn assign(&mut self, seats: Vec<SeatConfig>) -> Result<()> {
        for (name, seat) in &mut self.seats {
            seat.retiring = true;
            let next = seats.iter().find(|cfg| cfg.name == *name);
            if next.is_none_or(|next| !place::same(&next.binding, &seat.cfg.binding)) {
                seat.leaves();
            }
        }
        self.state.places.forget(&self.state.rules);
        self.state.unavailable.clear();
        self.take_seats(seats).await
    }

    pub(super) async fn take_seats(&mut self, seats: Vec<SeatConfig>) -> Result<()> {
        let bus = self.bus.waiting();
        for cfg in seats {
            if let Some(seat) = self.seats.get_mut(&cfg.name) {
                seat.retiring = false;
                seat.cfg = cfg;
                continue;
            }
            self.state.unread.remove(&cfg.name);
            let taken = match SeatRt::take_seat(&self.opts, &bus, cfg.clone()).await {
                Ok(taken) => taken,
                Err(error) => {
                    let error = seat::cause(&bus, &cfg.name, error).await;
                    self.hold_unread(error)?;
                    None
                }
            };
            if let Some(seat) = taken {
                self.seats.insert(seat.cfg.name.clone(), seat);
            } else {
                // A helper can commit our claim before our seat CAS returns
                // a conflict. Keep the key through assignment removal.
                let key = format!("{}{}", dispatch::CONTROL, cfg.name);
                if !self.state.retiring_docs.contains(&key) {
                    self.state.retiring_docs.push(key);
                }
                self.state.unavailable.push(cfg);
            }
        }
        Ok(())
    }

    /// A control seat whose document cannot be read is held alone, and looked at
    /// again at each beat. Any other error is the loop's.
    pub(super) fn hold_unread(&mut self, error: anyhow::Error) -> Result<()> {
        let unread = error.downcast::<seat::Unread>()?;
        tracing::warn!("{} is held: {unread}", unread.name);
        self.state.unread.insert(unread.name.clone(), unread);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v2 roles `tests/hold.rs`: a fleet hold does not stop the seat that can
    /// clear it, unless it names that seat.
    #[test]
    fn a_hold_that_names_no_seat_leaves_the_controller() {
        let seat = |name: &str, role: &str| SeatConfig {
            name: name.into(),
            role: role.into(),
            binding: json!({"host":"one"}),
            text: String::new(),
        };
        let (controller, desk) = (seat("lead", "controller"), seat("desk", "designer"));
        let hold = |extra: Value| {
            let mut hold = json!({"id":1,"reason":"maintenance"});
            hold.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<Hold>(hold).unwrap()
        };
        let fleet = hold(json!({}));
        assert!(fleet.covers(&desk, &Value::Null));
        assert!(!fleet.covers(&controller, &Value::Null));
        assert!(hold(json!({"seats":["lead"]})).covers(&controller, &Value::Null));
    }

    /// The deputy answers the owner while the fleet is held, unless the hold names it. A
    /// restart stops it with its host.
    #[test]
    fn a_hold_that_names_no_seat_leaves_the_deputy() {
        let seat = SeatConfig {
            name: "chat".into(),
            role: deputy::ROLE.into(),
            binding: json!({"host":"one","account":"login"}),
            text: String::new(),
        };
        let parts = seat.seat();
        for (extra, expected) in [
            (json!({}), false),
            (json!({"host":"one"}), false),
            (json!({"covers":{"kind":"fleet"}}), false),
            (json!({"seats":["desk"]}), false),
            (json!({"seats":["chat"]}), true),
            (json!({"covers":{"kind":"seat","seat":parts}}), true),
            (json!({"covers":{"kind":"role","role":"deputy"}}), true),
            (json!({"covers":{"kind":"host","host":"one"}}), true),
            (json!({"covers":{"kind":"account","account":"login"}}), true),
            (
                json!({"covers":{"kind":"account","account":"other"}}),
                false,
            ),
            (json!({"host":"one","restart":true}), true),
            (json!({"host":"two","restart":true}), false),
        ] {
            let mut hold = extra.clone();
            hold["id"] = json!(1);
            hold["reason"] = json!("maintenance");
            let hold = serde_json::from_value::<Hold>(hold).unwrap();
            assert_eq!(hold.covers(&seat, &Value::Null), expected, "{extra}");
        }
    }

    fn test_opts(models: BTreeMap<String, BTreeMap<String, String>>) -> Options {
        Options {
            host: "one".into(),
            roles: "roles".into(),
            data_dir: "data".into(),
            staged: None,
            tree: None,
            models,
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        }
    }

    #[test]
    fn a_control_row_takes_only_a_model_the_rules_give_a_family() {
        let opts = test_opts([("gpt".into(), [("high".into(), "model-b".into())].into())].into());
        let rules = json!({"accounts":{"login":{"host":"one","runtime":"codex"}},
            "models":{"model-a":{"family":"claude"}}});
        let row = |extra: Value| {
            let mut row = json!({"name":"desk","role":"designer","account":"login"});
            row.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            row
        };
        // The rules' family, never the runtime's.
        let cfg = SeatConfig::resolve(&row(json!({"model":"model-a"})), &rules, &opts, None)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.binding["family"], "claude");
        // An unmapped model takes no work, named or picked locally.
        let named = row(json!({"model":"model-b"}));
        assert!(
            SeatConfig::resolve(&named, &rules, &opts, None)
                .unwrap()
                .is_none()
        );
        let picked = row(json!({"tier":"high"}));
        assert!(
            SeatConfig::resolve(&picked, &rules, &opts, None)
                .unwrap()
                .is_none()
        );
        let mut mapped = rules.clone();
        mapped["models"]["model-b"] = json!({"family":"gpt"});
        let cfg = SeatConfig::resolve(&picked, &mapped, &opts, None)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.binding["model"], "model-b");
    }

    #[test]
    fn a_control_row_reads_each_vendors_family_from_the_table() {
        for vendor in kit::adaptor::frame::vendors() {
            let model = format!("model-{}", vendor.runtime);
            let opts = test_opts(
                [(
                    vendor.family.clone(),
                    [("high".into(), model.clone())].into(),
                )]
                .into(),
            );
            let rules = json!({
                "accounts": {"login": {"host": "one", "runtime": vendor.runtime}},
                "models": {model.clone(): {"family": vendor.family}},
            });
            let row =
                json!({"name": "desk", "role": "designer", "account": "login", "tier": "high"});
            let cfg = SeatConfig::resolve(&row, &rules, &opts, None)
                .unwrap()
                .unwrap();
            assert_eq!(cfg.binding["model"], model);
            assert_eq!(cfg.binding["family"], vendor.family);
        }
        let opts = test_opts([("gpt".into(), [("high".into(), "model-a".into())].into())].into());
        let rules = json!({
            "accounts": {"login": {"host": "one", "runtime": "unknown"}},
            "models": {"model-a": {"family": "gpt"}},
        });
        let row = json!({
            "name": "desk",
            "role": "designer",
            "account": "login",
            "family": "gpt",
            "tier": "high",
        });
        let error = SeatConfig::resolve(&row, &rules, &opts, None)
            .err()
            .expect("unknown runtime must fail");
        assert!(
            format!("{error:#}").contains("unknown runtime"),
            "{error:#}"
        );
    }
}

//! Durable decisions. Time and daemon observations are inputs, including on recovery.
use hgl_ai_proto::host::{Authority, HostKeys, Operation, Service, SignedOrder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const READY_SECONDS: i64 = 120;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Daemon {
    pub running_version: String,
    pub pid: u32,
    pub started_at: String,
    pub ready: bool,
    #[serde(default)]
    pub work: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Status {
    pub installed: String,
    pub previous: Option<String>,
    pub bridge: Option<Daemon>,
    pub builder: Option<Daemon>,
}

impl Status {
    /// A link change alone says nothing about daemon readiness.
    pub fn ready(&self) -> bool {
        [&self.bridge, &self.builder].into_iter().all(|daemon| {
            daemon
                .as_ref()
                .is_some_and(|d| d.ready && d.running_version == self.installed)
        })
    }

    fn daemon(&self, service: Service) -> Option<&Daemon> {
        match service {
            Service::Bridge => self.bridge.as_ref(),
            Service::Builder => self.builder.as_ref(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Status,
    Install(String),
    Rollback(String),
    Restart(Service, u32),
}

fn version(s: &str) -> Option<[u32; 3]> {
    let mut parts = s.split('.');
    let mut v = [0; 3];
    for field in &mut v {
        let part = parts.next()?;
        *field = part.parse().ok()?;
        if part != field.to_string() {
            return None;
        }
    }
    parts.next().is_none().then_some(v)
}

pub(super) fn valid_id(id: &str) -> bool {
    (1..=96).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Serialize, Deserialize)]
struct Change {
    id: String,
    prior: String,
    target: String,
    install: bool,
    reverting: bool,
    unready: [Option<i64>; 2],
}

#[derive(Serialize, Deserialize)]
struct Restart {
    id: String,
    // Persist before calling the helper so even a crash during restart is bounded.
    #[serde(default)]
    started_at: i64,
    service: Service,
    pid: u32,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub state: String,
    pub signer: Option<String>,
    pub operation: Option<Operation>,
    pub stopped_work: Vec<String>,
    pub signal: Option<String>,
    pub replacement: Option<Daemon>,
    pub repeated: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Journal {
    change: Option<Change>,
    restart: Option<Restart>,
    pub results: BTreeMap<String, Outcome>,
    #[serde(default)]
    refusals: BTreeMap<String, Outcome>,
    pub dirty: BTreeSet<String>,
}

impl Journal {
    pub fn idle(&self) -> bool {
        self.change.is_none() && self.restart.is_none()
    }

    pub fn active(&self) -> impl Iterator<Item = &str> {
        self.change
            .iter()
            .map(|c| c.id.as_str())
            .chain(self.restart.iter().map(|r| r.id.as_str()))
    }

    fn set(&mut self, id: &str, state: &str) {
        let result = self.results.entry(id.to_owned()).or_default();
        if result.state != state {
            result.state = state.into();
            self.dirty.insert(id.into());
        }
    }

    // Both kinds of report use the same hub key. Unverified input must never
    // overwrite an authenticated result or enter the replay check.
    pub fn report(&self, id: &str) -> &Outcome {
        self.results.get(id).unwrap_or_else(|| &self.refusals[id])
    }

    fn refuse(&mut self, id: &str, why: &str) {
        if self.results.contains_key(id) {
            return;
        }
        self.refusals.entry(id.into()).or_default().state = why.into();
        self.dirty.insert(id.into());
    }

    pub fn malformed(&mut self, payload: &[u8]) {
        // Even an unwrapped unsigned order should have a refusal under its ID.
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload)
            && let Some(id) = value
                .get("order")
                .unwrap_or(&value)
                .get("id")
                .and_then(|v| v.as_str())
            && valid_id(id)
        {
            self.refuse(id, "malformed or unsigned order");
        }
    }

    pub fn accept(
        &mut self,
        order: SignedOrder,
        label: &str,
        subject: &str,
        keys: &HostKeys,
        status: &Status,
        now: i64,
    ) -> Option<Action> {
        let id = &order.order.id;
        if !valid_id(id) {
            return None;
        }
        let signer = match order.verify(label, subject, keys) {
            Ok(authority) => {
                let list = match authority {
                    Authority::Install => "install",
                    Authority::Restart => "restart",
                };
                format!("{list}/{}", order.signer)
            }
            Err(why) => {
                self.refuse(id, why);
                return None;
            }
        };
        // Older journals also stored refusals in results, without a signer.
        if let Some(outcome) = self.results.get_mut(id)
            && outcome.signer.is_some()
        {
            outcome.repeated = true;
            self.dirty.insert(id.clone());
            return None;
        }
        self.results.insert(
            id.clone(),
            Outcome {
                signer: Some(signer),
                operation: Some(order.order.operation.clone()),
                ..Outcome::default()
            },
        );
        self.set(id, "applying");
        match self.plan(id, &order.order.operation, status, now) {
            Ok(action) => Some(action),
            Err(why) => {
                self.set(id, why);
                None
            }
        }
    }

    fn plan(
        &mut self,
        id: &str,
        op: &Operation,
        status: &Status,
        now: i64,
    ) -> Result<Action, &'static str> {
        if self.restart.is_some() {
            return Err("restart in progress");
        }
        if let Operation::Restart {
            service,
            pid,
            sent_at,
            reason,
        } = op
        {
            if !(0..=600).contains(&now.saturating_sub(*sent_at)) {
                return Err("stale or future restart");
            }
            if reason.trim().is_empty()
                || reason.len() > 512
                || reason.chars().any(char::is_control)
            {
                return Err("invalid reason");
            }
            let daemon = status
                .daemon(*service)
                .filter(|d| *pid != 0 && d.pid == *pid)
                .ok_or("PID changed")?;
            if let Some(change) = &self.change
                && (!change.install || change.reverting || daemon.running_version != change.prior)
            {
                return Err("change in progress");
            }
            self.results
                .get_mut(id)
                .unwrap()
                .stopped_work
                .clone_from(&daemon.work);
            self.restart = Some(Restart {
                id: id.into(),
                started_at: now,
                service: *service,
                pid: *pid,
            });
            return Ok(Action::Restart(*service, *pid));
        }

        if self.change.is_some() {
            return Err("change in progress");
        }
        let (Operation::Install {
            version: requested,
            prior,
        }
        | Operation::Rollback {
            version: requested,
            prior,
        }) = op
        else {
            unreachable!()
        };
        if prior != &status.installed {
            return Err("wrong prior version");
        }
        let installed = version(prior).ok_or("invalid prior version")?;
        let wanted = version(requested).ok_or("invalid version")?;
        let install = matches!(op, Operation::Install { .. });
        let (action, target) = if install {
            if wanted <= installed {
                return Err("version must increase");
            }
            (Action::Install(requested.clone()), requested.clone())
        } else {
            if wanted != installed {
                return Err("wrong rollback version");
            }
            let previous = status
                .previous
                .as_ref()
                .filter(|p| version(p).is_some())
                .ok_or("no previous version")?;
            (Action::Rollback(requested.clone()), previous.clone())
        };
        self.change = Some(Change {
            id: id.into(),
            prior: prior.clone(),
            target,
            install,
            reverting: false,
            unready: [None; 2],
        });
        Ok(action)
    }

    /// Persist the intent before invoking the helper. A crash across that
    /// boundary is reconciled by status, never by replaying a restart.
    pub fn called(&mut self, action: &Action, result: Result<String, String>) {
        if let Action::Restart(..) = action {
            let restart = self.restart.take().unwrap();
            if let Ok(signal) = result {
                self.results.get_mut(&restart.id).unwrap().signal = Some(signal);
                self.set(&restart.id, "waiting for replacement");
                self.restart = Some(restart);
            } else {
                self.set(&restart.id, "restart failed");
            }
        } else if result.is_err() {
            let change = self.change.take().unwrap();
            self.set(
                &change.id,
                if change.reverting {
                    "automatic rollback failed"
                } else {
                    "helper failed"
                },
            );
        }
    }

    pub fn observe(&mut self, status: &Status, now: i64) -> Option<Action> {
        if let Some(restart) = self.restart.take() {
            let daemon = status.daemon(restart.service);
            if let Some(replacement) = daemon.filter(|d| d.pid != restart.pid && d.ready) {
                self.results.get_mut(&restart.id).unwrap().replacement = Some(replacement.clone());
                self.set(&restart.id, "restarted");
            } else if self.results[&restart.id].state == "applying"
                && daemon.is_some_and(|d| d.pid == restart.pid)
            {
                self.set(&restart.id, "restart interrupted");
            } else if now.saturating_sub(restart.started_at) >= READY_SECONDS {
                self.set(&restart.id, "replacement readiness failed");
            } else {
                self.restart = Some(restart);
            }
        }
        let mut change = self.change.take()?;
        let id = &change.id;
        if change.reverting && status.installed == change.prior {
            self.set(id, "rolled back after readiness failure");
            return None;
        }
        if status.installed != change.target {
            self.set(id, "activation interrupted or superseded");
            return None;
        }
        let mut waiting = Vec::new();
        for (index, (name, daemon)) in [("bridge", &status.bridge), ("builder", &status.builder)]
            .into_iter()
            .enumerate()
        {
            let since = &mut change.unready[index];
            match daemon {
                Some(d) if d.running_version == change.target && d.ready => *since = None,
                Some(d) if d.running_version == change.target => {
                    let started = hgl_ai_proto::parse_stamp(&d.started_at)
                        .map_or(now, |t| t.timestamp().min(now));
                    since.get_or_insert(started);
                    waiting.push(format!("{name} starting"));
                }
                Some(_) => {
                    *since = None;
                    waiting.push(format!("{name} draining"));
                }
                None => {
                    // A process can exit between observations without ever reporting.
                    since.get_or_insert(now);
                    waiting.push(format!("{name} absent"));
                }
            }
        }
        if waiting.is_empty() && !change.reverting {
            self.set(id, "running");
            return None;
        }
        if change.reverting
            || change
                .unready
                .iter()
                .flatten()
                .any(|start| now.saturating_sub(*start) >= READY_SECONDS)
        {
            if !change.install {
                self.set(id, "rollback readiness failed");
                return None;
            }
            change.reverting = true;
            self.set(id, "rolling back");
            let action = Action::Rollback(change.target.clone());
            self.change = Some(change);
            return Some(action);
        }
        self.set(id, &format!("waiting: {}", waiting.join(", ")));
        self.change = Some(change);
        None
    }
}

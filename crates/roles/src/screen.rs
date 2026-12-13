//! The screen is a separate bridge service. It consumes a shadow feed and publishes
//! evidence for the controller, while the controller retains its own original delivery.

pub(super) mod delivery;
mod policy;
mod runtime;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, Delivery};
use hgl_ai_proto::screen::{ScreenAction, ScreenLog};
use hgl_ai_proto::{HostRecord, Kind, Note, Role, Seat, seat_lock_key};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinSet;

use hgl_ai_bridge::{Bridge, BridgeError, FETCH_POLL, Result, down, lock::FileLock};
use hgl_ai_seats::usage::UsageQueues;

/// How long a decision on a matter with no issue number stays a follow-up, and how long a
/// held note may wait: the back-test (hgl-ai#1762) applies the same expiry.
pub const CADENCE: Duration = Duration::from_secs(600);
const DIGEST_SIZE: usize = 10;

/// Use the host connection for the lease, account usage, and read-only observations.
/// All screen output and inbox acknowledgements use the screen connection.
pub async fn run_screen(
    bridge: Arc<Bridge<Bus>>,
    screen: Bus,
    controller: Seat,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let seat = Seat::screen();
    let path = bridge.config().seat_lock_path(&seat)?;
    let _seat_lock = FileLock::try_exclusive(&path)
        .map_err(|_| BridgeError::Invalid("could not take the local screen seat lock".into()))?
        .ok_or_else(|| BridgeError::Invalid("the local screen seat is already held".into()))?;
    let (timing, mut lease) = bridge.acquire_worker_lease(&seat).await?;
    let (stop, stopped) = watch::channel(false);
    let mut collectors = JoinSet::new();
    let (usage, refusals) = bridge.start_usage(
        bridge
            .config()
            .screen
            .iter()
            .flat_map(|s| &s.bindings)
            .map(|b| b.runtime)
            .filter(|r| *r == hgl_ai_proto::Runtime::Claude),
        &mut collectors,
        stopped,
    );
    let result = {
        let worker = Screen {
            bridge: &bridge,
            bus: &screen,
            controller,
            usage: &usage,
            cadence: CADENCE,
            #[cfg(test)]
            digest_due: None,
        };
        let (cancel, cancelled) = watch::channel(false);
        let work = worker.run(cancelled);
        tokio::pin!(work);
        let (reason, stopping) = tokio::select! {
            _ = down(&mut shutdown) => (Ok(()), true),
            r = &mut work => (r, false),
            r = async {
                let mut last = tokio::time::Instant::now();
                loop {
                    tokio::time::sleep(timing.every).await;
                    let update = tokio::time::timeout(timing.every, lease.refresh()).await;
                    if matches!(update, Ok(Ok(()))) {
                        last = tokio::time::Instant::now();
                    } else if matches!(update, Ok(Err(hgl_ai_bus::BusError::LeaseLost { .. })))
                        || last.elapsed() >= timing.deadline
                    {
                        return Err(BridgeError::Invalid("screen seat lease lost".into()));
                    }
                }
            } => (r, true),
        };
        if stopping {
            cancel.send_replace(true);
            reason.and(work.await)
        } else {
            reason
        }
    };
    if lease.release().await.is_err() {
        tracing::warn!("screen lease release failed");
    }
    stop.send_replace(true);
    while collectors.join_next().await.is_some() {}
    drop(usage);
    refusals.drain().await;
    result
}

struct Screen<'a> {
    bridge: &'a Bridge<Bus>,
    bus: &'a Bus,
    controller: Seat,
    usage: &'a UsageQueues,
    cadence: Duration,
    #[cfg(test)]
    digest_due: Option<Arc<tokio::sync::Notify>>,
}

impl Screen<'_> {
    async fn run(&self, mut stop: watch::Receiver<bool>) -> Result<()> {
        let mut inbox = self.bus.shadow_inbox(&self.controller).await?;
        while !*stop.borrow() {
            match self.step(&mut inbox, &mut stop).await {
                Ok(()) => {}
                Err(_) => {
                    // The controller already has the original. Retrying this feed only
                    // recovers the screen's audit and digest.
                    tracing::warn!("screen hub operation failed; retrying the audit");
                    tokio::select! {
                        _ = tokio::time::sleep(self.bridge.options().hub_retry) => {}
                        _ = down(&mut stop) => break,
                    }
                }
            }
        }
        Ok(())
    }

    async fn step(
        &self,
        inbox: &mut hgl_ai_bus::Inbox,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        let (mut digest, revision) = self
            .bus
            .screen_digest_get()
            .await?
            .unwrap_or_else(|| (Digest::default(), 0));
        if digest.due(self.cadence, Utc::now()) {
            self.flush(&mut digest, revision).await?;
            return Ok(());
        }
        #[cfg(test)]
        let wait = if self.digest_due.is_some() {
            Duration::MAX
        } else {
            digest.remaining(self.cadence, Utc::now()).min(FETCH_POLL)
        };
        #[cfg(not(test))]
        let wait = digest.remaining(self.cadence, Utc::now()).min(FETCH_POLL);
        if let Some(delivery) = inbox.fetch(1, wait).await?.pop() {
            let result = tokio::select! {
                biased;
                _ = down(stop) => None,
                result = async {
                    if delivery.seq > digest.through {
                        self.record(&mut digest, revision, &delivery).await?;
                    }
                    delivery.ack().await?;
                    Ok(())
                } => Some(result),
            };
            match result {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    let _ = delivery.nak(self.bridge.options().hub_retry).await;
                    return Err(e);
                }
                None => {
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(5), delivery.nak(Duration::ZERO))
                            .await,
                        Ok(Ok(()))
                    ) {
                        tracing::warn!(
                            seq = delivery.seq,
                            "screen redelivery request did not complete"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn record(&self, digest: &mut Digest, revision: u64, delivery: &Delivery) -> Result<()> {
        let mut revision = revision;
        let matter = policy::matter(&delivery.note);
        let log = match self.bus.screen_log_get(delivery.seq).await? {
            Some(saved) => saved,
            None => {
                let classify = self.classify(delivery, &matter);
                tokio::pin!(classify);
                let wait = digest.remaining(self.cadence, Utc::now());
                let due = async {
                    #[cfg(test)]
                    if let Some(due) = &self.digest_due {
                        due.notified().await;
                        return;
                    }
                    tokio::time::sleep(wait).await;
                };
                let checked = tokio::select! {
                    log = &mut classify => log,
                    _ = due, if digest.opened.is_some() => {
                        revision = self.flush(digest, revision).await?;
                        classify.await
                    }
                };
                self.bus.screen_log_put(&checked).await?;
                self.bus
                    .screen_log_get(delivery.seq)
                    .await?
                    .ok_or_else(|| {
                        BridgeError::Invalid("screen result missing after write".into())
                    })?
            }
        };
        // Every handled action marks its matter, so a later note on it is fixed-list item 7.
        if !matches!(log.action, ScreenAction::Wake | ScreenAction::Defer) {
            self.bus.screen_mark_answered(&matter, delivery.seq).await?;
        }
        digest.opened.get_or_insert_with(Utc::now);
        digest.through = delivery.seq;
        digest.rows.push(DigestRow {
            seq: delivery.seq,
            kind: delivery.note.kind,
            sender: delivery.note.sender.clone(),
            action: log.action,
            rule: log.rule,
        });
        self.bus.screen_digest_put(digest, revision).await?;
        Ok(())
    }

    async fn flush(&self, digest: &mut Digest, revision: u64) -> Result<u64> {
        use std::fmt::Write;
        let Some(first) = digest.rows.first() else {
            return Ok(revision);
        };
        let id = format!("screen-shadow.{}.{}", first.seq, digest.through);
        let mut body = String::from("[screen] Shadow digest\n");
        for row in &digest.rows {
            let action = match row.action {
                ScreenAction::Close => "would close",
                ScreenAction::Answer => "would answer",
                ScreenAction::Review => "would ask for review",
                ScreenAction::Sendback => "would send back",
                ScreenAction::LandAsk => "would ask to land",
                ScreenAction::Batch => "would batch",
                ScreenAction::Wake => "wake",
                ScreenAction::Defer => {
                    return Err(BridgeError::Invalid(
                        "delivery rule in shadow digest".into(),
                    ));
                }
            };
            let _ = write!(
                body,
                "seq {} | {} from {} | {action}",
                row.seq, row.kind, row.sender
            );
            if let Some(rule) = &row.rule {
                let _ = write!(body, " ({rule})");
            }
            body.push('\n');
        }
        let note = Note::new(Seat::screen(), self.controller.clone(), Kind::Note, body);
        self.bus
            .screen_send_digest(self.bridge.bus(), &note, &id)
            .await?;
        digest.rows.clear();
        digest.opened = None;
        Ok(self.bus.screen_digest_put(digest, revision).await?)
    }

    async fn classify(&self, delivery: &Delivery, matter: &str) -> ScreenLog {
        let seq = delivery.seq;
        let mut forward = policy::forward(seq);
        let Some(context) = self.context(delivery, matter).await else {
            return forward;
        };
        let Ok(prompt) = policy::prompt(&delivery.note, &context) else {
            return forward;
        };
        let remaining = CADENCE.saturating_sub(policy::age(delivery.published_at, Utc::now()));
        let Some((model, proposal)) = self.ask(seq, &prompt, remaining).await else {
            return forward;
        };
        forward.model = model.clone();
        let Some(proposal) = proposal else {
            return forward;
        };
        let Some(current) = self.context(delivery, matter).await else {
            return forward;
        };
        if policy::age(delivery.published_at, Utc::now()) >= CADENCE {
            return forward;
        }
        // The fixed list again, on the answer: nothing the model said can undo it.
        let Some(fixed) = self.forced(delivery, matter).await else {
            return forward;
        };
        policy::check(seq, &context, &current, fixed, proposal, model).unwrap_or(forward)
    }

    /// The fixed list's verdict (hgl-ai#1751): whether the note goes to the main
    /// controller at once. `None` when the records needed cannot be read.
    async fn forced(&self, delivery: &Delivery, matter: &str) -> Option<bool> {
        let handled_before = self
            .bus
            .screen_answered(matter)
            .await
            .ok()?
            .is_some_and(|answer| policy::is_followup(delivery, answer));
        let now = Utc::now();
        Some(policy::mandatory(
            &delivery.note,
            self.bridge.config(),
            &policy::Arrival {
                subject: &delivery.subject,
                published: delivery.published_at,
                now,
                handled_before,
            },
        ))
    }

    async fn context(&self, delivery: &Delivery, matter: &str) -> Option<policy::Context> {
        let note = &delivery.note;
        let now = Utc::now();
        if self.forced(delivery, matter).await? {
            return None;
        }
        let backlog = if note.issue == 0 {
            None
        } else {
            let backlog = self.bus.state_get("backlog").await.ok()??;
            if note.issue != 0
                && !note
                    .repo
                    .as_deref()
                    .is_some_and(|repo| policy::screenable(repo, note.issue, &backlog.value, now))
            {
                return None;
            }
            Some(backlog)
        };
        let role = match self.bridge.config().seat(note.sender.as_str()) {
            Some(seat) => seat.role,
            None if self.bridge.config().github.coord_seat == note.sender.as_str() => {
                hgl_ai_proto::Role::Controller
            }
            None => {
                let hosts = self.bridge.bus().hosts().await.ok()?;
                if let Some(role) = advertised_role(&hosts, &note.sender, None) {
                    role
                } else {
                    let lease = self
                        .bridge
                        .bus()
                        .lock_get(&seat_lock_key(&note.sender))
                        .await
                        .ok()??;
                    advertised_role(&hosts, &note.sender, Some(&lease.holder))?
                }
            }
        };
        let decisions = self
            .bus
            .decision_get()
            .await
            .ok()?
            .map(|e| e.value)
            .unwrap_or_default();
        let mut rules = Vec::new();
        for rule in self.bus.screen_rules().await.ok()? {
            if policy::eligible(&rule, note.kind, role, now) {
                let entry = self.bus.screen_rule_get(&rule.id).await.ok()??;
                if entry.rule == rule && entry.decision_at.is_none() {
                    rules.push((rule, entry.revision));
                }
            }
        }
        if rules.is_empty() {
            return None;
        }
        Some(policy::Context {
            rules,
            decisions: policy::tail(&decisions),
            role,
            backlog: backlog.map(|b| b.revision),
        })
    }
}

/// Two snapshots of the same host agreeing on a role describe the same sender.
/// On one host the lease identifies the current role if the snapshots disagree.
/// Claims spanning different hosts remain ambiguous.
fn advertised_role(hosts: &[HostRecord], sender: &Seat, holder: Option<&str>) -> Option<Role> {
    let claims = || {
        hosts.iter().flat_map(|host| {
            host.seats
                .iter()
                .filter(|seat| &seat.seat == sender)
                .map(move |seat| (host, seat.role))
        })
    };
    let (first, role) = claims().next()?;
    if claims().any(|(host, _)| host.host != first.host) {
        return None;
    }
    if claims().all(|(_, claim)| claim == role) {
        return Some(role);
    }
    let holder = holder?;
    let mut current = claims().filter_map(|(host, role)| {
        let bridge = host.bridge.as_ref()?;
        let (machine, _) = bridge.id.split_once('.')?;
        (holder == format!("{} pid {} (bridge) id {machine}", host.host, bridge.pid))
            .then_some(role)
    });
    let role = current.next()?;
    current.all(|claim| claim == role).then_some(role)
}

#[derive(Default, Serialize, Deserialize)]
struct Digest {
    through: u64,
    opened: Option<DateTime<Utc>>,
    rows: Vec<DigestRow>,
}

impl Digest {
    fn remaining(&self, cadence: Duration, now: DateTime<Utc>) -> Duration {
        self.opened
            .map_or(cadence, |at| cadence.saturating_sub(policy::age(at, now)))
    }

    fn due(&self, cadence: Duration, now: DateTime<Utc>) -> bool {
        self.rows.len() >= DIGEST_SIZE
            || self.opened.is_some() && self.remaining(cadence, now).is_zero()
    }
}

#[derive(Serialize, Deserialize)]
struct DigestRow {
    seq: u64,
    kind: Kind,
    sender: Seat,
    action: ScreenAction,
    rule: Option<String>,
}

#[cfg(test)]
mod tests;

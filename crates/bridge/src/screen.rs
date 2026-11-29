//! The screen is a separate bridge service. It consumes a shadow feed and publishes
//! evidence for the controller, while the controller retains its own original delivery.

mod policy;
mod runtime;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, Delivery};
use hgl_ai_proto::screen::{ScreenAction, ScreenLog};
use hgl_ai_proto::{Kind, Note, Seat, seat_lock_key};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::usage::UsageQueues;
use crate::{Bridge, BridgeError, LeaseTiming, Result, down};

const CADENCE: Duration = Duration::from_secs(600);
const DIGEST_SIZE: usize = 10;

impl Bridge<Bus> {
    /// Use the host connection for the lease, account usage, and read-only observations.
    /// All screen output and inbox acknowledgements use the screen connection.
    pub async fn run_screen(
        self: Arc<Self>,
        screen: Bus,
        controller: Seat,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let timing = LeaseTiming::of(self.bus.locks_max_age().await?, self.opts.heartbeat_every);
        let mut lease = self
            .bus
            .lock_acquire(
                &seat_lock_key(&Seat::screen()),
                &self.next_marker(&Seat::screen()),
            )
            .await?;
        let (stop, stopped) = watch::channel(false);
        let mut collectors = JoinSet::new();
        let (usage, refusals) = self.start_usage(&mut collectors, stopped);
        let result = {
            let worker = Screen {
                bridge: &self,
                bus: &screen,
                controller,
                usage: &usage,
                cadence: CADENCE,
            };
            tokio::select! {
                _ = down(&mut shutdown) => Ok(()),
                r = worker.run() => r,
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
                } => r,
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
}

struct Screen<'a> {
    bridge: &'a Bridge<Bus>,
    bus: &'a Bus,
    controller: Seat,
    usage: &'a UsageQueues,
    cadence: Duration,
}

impl Screen<'_> {
    async fn run(&self) -> Result<()> {
        let mut inbox = self.bus.shadow_inbox(&self.controller).await?;
        loop {
            match self.step(&mut inbox).await {
                Ok(()) => {}
                Err(_) => {
                    // The controller already has the original. Retrying this feed only
                    // recovers the screen's audit and digest.
                    tracing::warn!("screen hub operation failed; retrying the audit");
                    tokio::time::sleep(self.bridge.opts.hub_retry).await;
                }
            }
        }
    }

    async fn step(&self, inbox: &mut hgl_ai_bus::Inbox) -> Result<()> {
        let (mut digest, revision) = self
            .bus
            .screen_digest_get()
            .await?
            .unwrap_or_else(|| (Digest::default(), 0));
        if digest.due(self.cadence, Utc::now()) {
            self.flush(digest, revision).await?;
            return Ok(());
        }
        let wait = digest
            .remaining(self.cadence, Utc::now())
            .min(Duration::from_secs(5));
        if let Some(delivery) = inbox.fetch(1, wait).await?.pop() {
            if delivery.seq > digest.through
                && let Err(error) = self.record(&mut digest, revision, &delivery).await
            {
                let _ = delivery.nak(self.bridge.opts.hub_retry).await;
                return Err(error);
            }
            delivery.ack().await?;
        }
        Ok(())
    }

    async fn record(&self, digest: &mut Digest, revision: u64, delivery: &Delivery) -> Result<()> {
        let matter = policy::matter(&delivery.note);
        let log = match self.bus.screen_log_get(delivery.seq).await? {
            Some(saved) => saved,
            None => {
                let checked = self
                    .classify(
                        delivery,
                        &matter,
                        digest.remaining(self.cadence, Utc::now()),
                    )
                    .await;
                self.bus.screen_log_put(&checked).await?;
                self.bus
                    .screen_log_get(delivery.seq)
                    .await?
                    .ok_or_else(|| {
                        BridgeError::Invalid("screen result missing after write".into())
                    })?
            }
        };
        if log.action == ScreenAction::Answer {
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

    async fn flush(&self, mut digest: Digest, revision: u64) -> Result<()> {
        use std::fmt::Write;
        let Some(first) = digest.rows.first() else {
            return Ok(());
        };
        let id = format!("screen-shadow.{}.{}", first.seq, digest.through);
        let mut body = String::from("[screen] Shadow digest\n");
        for row in &digest.rows {
            let action = match row.action {
                ScreenAction::Close => "would close",
                ScreenAction::Answer => "would answer",
                ScreenAction::Forward => "forward",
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
            .screen_send_digest(&self.bridge.bus, &note, &id)
            .await?;
        digest.rows.clear();
        digest.opened = None;
        self.bus.screen_digest_put(&digest, revision).await?;
        Ok(())
    }

    async fn classify(
        &self,
        delivery: &Delivery,
        matter: &str,
        digest_wait: Duration,
    ) -> ScreenLog {
        let seq = delivery.seq;
        let mut forward = policy::forward(seq);
        let Some(context) = self.context(delivery, matter).await else {
            return forward;
        };
        let Ok(prompt) = policy::prompt(&delivery.note, &context) else {
            return forward;
        };
        let remaining = CADENCE.saturating_sub(policy::age(delivery.published_at, Utc::now()));
        let Some((model, proposal)) = self.ask(seq, &prompt, remaining.min(digest_wait)).await
        else {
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
        policy::check(seq, &delivery.note, &context, &current, proposal, model).unwrap_or(forward)
    }

    async fn context(&self, delivery: &Delivery, matter: &str) -> Option<policy::Context> {
        let note = &delivery.note;
        let now = Utc::now();
        if policy::mandatory(note, &self.bridge.cfg, delivery.published_at, now)
            || self
                .bus
                .screen_answered(matter)
                .await
                .ok()?
                .is_some_and(|seq| seq < delivery.seq)
        {
            return None;
        }
        let backlog = if note.issue == 0 && note.kind != Kind::Blocked {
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
        let role = match self.bridge.cfg.seat(note.sender.as_str()) {
            Some(seat) => seat.role,
            None if self.bridge.cfg.github.coord_seat == note.sender.as_str() => {
                hgl_ai_proto::Role::Controller
            }
            None => {
                let hosts = self.bridge.bus.hosts().await.ok()?;
                let mut seats = hosts
                    .iter()
                    .flat_map(|host| &host.seats)
                    .filter(|seat| seat.seat == note.sender);
                let seat = seats.next()?;
                if seats.next().is_some() {
                    return None;
                }
                seat.role
            }
        };
        let mut rules = Vec::new();
        for rule in self.bus.screen_rules().await.ok()? {
            if policy::eligible(
                &rule,
                note.kind,
                role,
                now,
                backlog.as_ref().map(|b| b.value.as_str()),
            ) {
                let entry = self.bus.screen_rule_get(&rule.id).await.ok()??;
                if entry.rule == rule && entry.decision_at.is_none() {
                    rules.push((rule, entry.revision));
                }
            }
        }
        if rules.is_empty() {
            return None;
        }
        let decisions = self
            .bus
            .decision_get()
            .await
            .ok()?
            .map(|e| e.value)
            .unwrap_or_default();
        let decisions = policy::tail(&decisions);
        Some(policy::Context {
            rules,
            decisions,
            backlog: backlog.map(|b| b.revision),
        })
    }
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

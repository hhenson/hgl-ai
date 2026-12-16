//! `hgl-ai console run`: the web server and its background work: connecting to the hub,
//! folding the owner channel into threads (and sending the owner's notes), notifying
//! the owner of new questions (OWN-9) and the controller's `tick` (OWN-1, OWN-7).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_notify::{Notification, Priority as NPriority};
use hgl_ai_owner::{self as owner, Applied, Priority, Thread};
use hgl_ai_proto::{
    CONSOLE_PREFIX, GATE_SPEED_CONSOLE, GATE_SPEED_PAGE, Kind, Note, OWNER_PREFIX, Seat,
};

use crate::{App, Error};

/// How long `run` waits for the hub before serving, to take back kept sign-ins.
const RESTORE_WAIT: Duration = Duration::from_secs(10);
/// A failed fold is tried again after this long.
pub const FOLD_RETRY: Duration = Duration::from_secs(2);
/// Between attempts to reach the hub.
const RECONNECT: Duration = Duration::from_secs(10);
/// The first wait before reading `disk.notices` again; it doubles up to the max.
const DISK_RESTORE_MIN: Duration = Duration::from_secs(2);
const DISK_RESTORE_MAX: Duration = Duration::from_secs(60);
/// After this many consecutive read failures, alert that disk restoration is stuck.
const DISK_RESTORE_ALERT: u32 = 3;
/// `p2` questions are batched into one notification this often (OWN-9).
pub const P2_BATCH: Duration = Duration::from_secs(3600);
/// How long TLS material is kept before it is read again (renewed certificates).
const TLS_RELOAD: Duration = Duration::from_secs(6 * 3600);

/// The first `every`-aligned instant after `now` (whole multiples since the epoch), so
/// ticks fall at the same times across restarts and a resent tick is a duplicate.
pub fn next_tick(now: DateTime<Utc>, every: Duration) -> DateTime<Utc> {
    let e = every.as_secs().max(60) as i64;
    let t = (now.timestamp() / e + 1) * e;
    Utc.timestamp_opt(t, 0).single().unwrap_or(now)
}

/// The `tick` note for the controller at `at` (OWN-7). It orders no status post: the
/// controller decides that in tick step 7 from the cadence of the runbook revision it runs
/// under, which the console's own configuration may not match (hgl-ai#721).
pub fn tick_note(controller: &Seat, at: DateTime<Utc>) -> Note {
    let body = "[console] Tick: run the tick checklist (OWN-7). Step 7 decides whether a \
                periodic status report is due, from your runbook's status cadence and \
                `hgl-ai status list` (OWN-1). Read `hgl-ai decision tail` and \
                `hgl-ai thread list --open` first (OWN-8).";
    let mut n = Note::new(Seat::console(), controller.clone(), Kind::Tick, body);
    n.created_at = hgl_ai_proto::utc_stamp(at);
    n
}

/// What to tell the owner about a new question: `p1` at once, `p2` in the hourly batch,
/// `p3` nothing (it shows in the console).
pub fn on_new_question(app: &App, t: &Thread) -> Option<Notification> {
    match t.priority {
        Some(Priority::P1) => Some(Notification {
            title: format!("p1 question: {}", t.title),
            priority: NPriority::Urgent,
            link: app.thread_link(&t.id),
        }),
        Some(Priority::P2) if status_channel(app).is_none() => {
            let mut p = app.pending_p2.lock().expect("pending");
            p.push((t.id.clone(), t.title.clone()));
            app.auth.persist(crate::auth::Persist::P2(p.clone()));
            None
        }
        _ => None,
    }
}

/// Send the coordinator's marked status alerts to the owner at once.
pub fn on_status(app: &App, payload: &[u8]) -> Option<Notification> {
    on_status_from(app, &owner::event::status_subject(), payload)
}

fn on_status_from(app: &App, subject: &str, payload: &[u8]) -> Option<Notification> {
    let s: owner::Status = serde_json::from_slice(payload).ok()?;
    if s.v != owner::EVENT_VERSION || s.sender.as_str() != app.cfg.github.coord_seat {
        return None;
    }
    let priority = if subject == GATE_SPEED_PAGE {
        let alert = serde_json::from_slice::<owner::event::GateSpeedAlert>(payload).ok()?;
        hgl_ai_proto::parse_stamp(&alert.gate_speed_lift)?;
        NPriority::Urgent
    } else {
        match owner::disk_alert(payload) {
            Some(owner::DiskAlert::Critical) => NPriority::Urgent,
            Some(owner::DiskAlert::Low) => NPriority::High,
            Some(owner::DiskAlert::Clear) => return None,
            None => {
                serde_json::from_slice::<owner::event::OperatorAlert>(payload).ok()?;
                NPriority::Urgent
            }
        }
    };
    // The title stops at the first sentence: bounded, one line.
    let first = s.body.split(". ").next().unwrap_or_default();
    let title: String = first
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    Some(Notification {
        title,
        priority,
        link: format!("{}/", app.auth.origin()),
    })
}

/// Notify the owner of a status report that calls for it ([`on_status`]), rule 12 of
/// PROTO-26: the report is recorded as handled and unsent with `put` (the hub's
/// `HGL_CONSOLE`), awaited, before the attempt, and the caller acknowledges the status only
/// once this returns `Ok`; a failed write is the caller's to retry (the status is handed
/// back). A redelivered status is not sent again; one no channel took is kept for
/// [`disk_retry`].
pub async fn tell_status<S: DiskStore>(
    app: &App,
    seq: u64,
    payload: &[u8],
    store: &S,
) -> Result<(), String> {
    record_notification(app, seq, on_status(app, payload), store).await
}

async fn record_notification<S: DiskStore>(
    app: &App,
    seq: u64,
    notification: Option<Notification>,
    store: &S,
) -> Result<(), String> {
    let Some(n) = notification else {
        return Ok(());
    };
    // One writer of the record at a time (PC-11): snapshot, write and memory together.
    let write = app.disk_write.lock().await;
    let next = {
        let d = app.disk.lock().expect("disk");
        if seq <= d.through {
            return Ok(());
        }
        let mut next = d.clone();
        next.through = seq;
        next.unsent.push((
            seq,
            n.title.clone(),
            matches!(n.priority, NPriority::Urgent),
        ));
        next
    };
    store.put(&next).await?;
    *app.disk.lock().expect("disk") = next;
    drop(write);
    send_disk(app, seq, n, store).await;
    Ok(())
}

/// Send the disk notification of status `seq` if it is still unsent and no other attempt
/// holds it (one sender per sequence, rule 12); taken, it leaves the unsent list, written
/// with `put` under the record's write lock.
async fn send_disk<S: DiskStore>(app: &App, seq: u64, n: Notification, store: &S) -> bool {
    {
        // Claimed only while still unsent: a notice another attempt delivered since a
        // retry listed it is not sent again.
        let mut sending = app.disk_sending.lock().expect("sending");
        let unsent = app
            .disk
            .lock()
            .expect("disk")
            .unsent
            .iter()
            .any(|(s, _, _)| *s == seq);
        if !unsent || !sending.insert(seq) {
            return false;
        }
    }
    let sent = notify(app, n).await;
    if sent {
        let _write = app.disk_write.lock().await;
        let left = {
            let mut d = app.disk.lock().expect("disk");
            d.unsent.retain(|(s, _, _)| *s != seq);
            d.clone()
        };
        // Kept unsent on the hub if this write fails: a restart may send it once more.
        if let Err(e) = store.put(&left).await {
            tracing::warn!("recording a delivered disk notification: {e}");
        }
    }
    app.disk_sending.lock().expect("sending").remove(&seq);
    sent
}

/// Send the kept disk notifications again; returns how many are still undelivered.
pub async fn disk_retry<S: DiskStore>(app: &App, store: &S) -> usize {
    let kept = app.disk.lock().expect("disk").unsent.clone();
    for (seq, title, urgent) in kept {
        let n = Notification {
            title,
            priority: if urgent {
                NPriority::Urgent
            } else {
                NPriority::High
            },
            link: format!("{}/", app.auth.origin()),
        };
        send_disk(app, seq, n, store).await;
    }
    app.disk.lock().expect("disk").unsent.len()
}

/// Where the disk notifications are kept (rule 12): the hub's `HGL_CONSOLE`, awaited.
pub trait DiskStore: Sync {
    fn get(
        &self,
    ) -> impl std::future::Future<Output = Result<Option<crate::DiskNotices>, String>> + Send;
    fn put(
        &self,
        d: &crate::DiskNotices,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

impl DiskStore for Bus {
    async fn get(&self) -> Result<Option<crate::DiskNotices>, String> {
        self.console_get(DISK_KEY).await.map_err(|e| e.to_string())
    }

    async fn put(&self, d: &crate::DiskNotices) -> Result<(), String> {
        self.console_put(DISK_KEY, d)
            .await
            .map_err(|e| e.to_string())
    }
}

/// The hourly notification of the `p2` questions that came in, if any.
pub fn p2_batch(app: &App) -> Option<Notification> {
    let pending = app.pending_p2.lock().expect("pending").clone();
    match pending.len() {
        0 => None,
        1 => Some(Notification {
            title: format!("p2 question: {}", pending[0].1),
            priority: NPriority::High,
            link: app.thread_link(&pending[0].0),
        }),
        n => Some(Notification {
            title: format!(
                "{n} p2 questions: {}",
                pending
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            priority: NPriority::High,
            link: format!("{}/questions", app.auth.origin()),
        }),
    }
}

/// Notify the owner of a new question by its priority; a `p1` no channel took is kept,
/// on the hub too, and retried with backoff ([`p1_retry`]).
pub async fn tell_new_question(app: &App, t: &Thread) {
    let Some(n) = on_new_question(app, t) else {
        return;
    };
    if !notify(app, n).await {
        let mut u = app.unsent_p1.lock().expect("unsent");
        if !u.iter().any(|(id, _)| id == &t.id) {
            u.push((t.id.clone(), t.title.clone()));
        }
        app.auth.persist(crate::auth::Persist::P1(u.clone()));
    }
}

/// Send the kept `p1` notifications again; those of questions no longer open are dropped.
/// Returns how many are still undelivered.
pub async fn p1_retry(app: &App, bus: Option<&Bus>) -> usize {
    let kept = app.unsent_p1.lock().expect("unsent").clone();
    let mut left = Vec::new();
    for (id, title) in &kept {
        if let Some(b) = bus
            && let Ok(t) = owner::show(b, id).await
            && !t.as_ref().is_some_and(Thread::is_open)
        {
            continue;
        }
        let n = Notification {
            title: format!("p1 question: {title}"),
            priority: NPriority::Urgent,
            link: app.thread_link(id),
        };
        if !notify(app, n).await {
            left.push((id.clone(), title.clone()));
        }
    }
    let mut u = app.unsent_p1.lock().expect("unsent");
    // Keep any added while this round ran.
    u.retain(|x| !kept.contains(x) || left.contains(x));
    if *u != kept {
        app.auth.persist(crate::auth::Persist::P1(u.clone()));
    }
    u.len()
}

/// The first wait before an undelivered `p1` is tried again; it doubles up to the max.
pub const P1_RETRY_MIN: Duration = Duration::from_secs(30);
pub const P1_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// The next wait: doubled after a failed round, back to the minimum once all went.
pub fn p1_backoff(prev: Duration, left: usize) -> Duration {
    if left == 0 {
        P1_RETRY_MIN
    } else {
        (prev * 2).min(P1_RETRY_MAX)
    }
}

async fn p1_loop(app: Arc<App>, bus: Arc<Bus>) {
    let mut wait = P1_RETRY_MIN;
    loop {
        tokio::time::sleep(wait).await;
        if app.unsent_p1.lock().expect("unsent").is_empty()
            && app.disk.lock().expect("disk").unsent.is_empty()
        {
            wait = P1_RETRY_MIN;
            continue;
        }
        let left = p1_retry(&app, Some(&bus)).await + disk_retry(&app, bus.as_ref()).await;
        wait = p1_backoff(wait, left);
    }
}

/// What the console shows while urgent notifications are undelivered.
pub fn undelivered(app: &App) -> Option<String> {
    let u = app.unsent_p1.lock().expect("unsent");
    if u.is_empty() {
        return None;
    }
    let titles: Vec<&str> = u.iter().map(|(_, t)| t.as_str()).collect();
    Some(format!(
        "Not delivered yet (no channel took it; retrying): p1 {}",
        titles.join("; ")
    ))
}

/// The questions of a sent batch leave it (and the hub's copy).
pub fn p2_sent(app: &App, sent: &[String]) {
    let mut p = app.pending_p2.lock().expect("pending");
    p.retain(|(id, _)| !sent.contains(id));
    app.auth.persist(crate::auth::Persist::P2(p.clone()));
}

/// Drop from the batch the questions no longer open (answered or withdrawn meanwhile).
pub async fn p2_prune(app: &App, bus: &Bus) {
    let ids: Vec<String> = app
        .pending_p2
        .lock()
        .expect("pending")
        .iter()
        .map(|(i, _)| i.clone())
        .collect();
    let mut gone = Vec::new();
    for id in ids {
        if let Ok(t) = owner::show(bus, &id).await
            && !t.as_ref().is_some_and(Thread::is_open)
        {
            gone.push(id);
        }
    }
    if !gone.is_empty() {
        p2_sent(app, &gone);
    }
}

/// Send a notification; whether a channel took it (none configured counts as sent:
/// there is nowhere else to wait for).
async fn notify(app: &App, n: Notification) -> bool {
    let Some(nt) = &app.notifier else {
        tracing::info!("no notification channel: {}", n.title);
        return true;
    };
    match nt.send(&n).await {
        Ok(kind) => {
            tracing::info!(channel = kind, "notified: {}", n.title);
            true
        }
        Err(e) => {
            tracing::warn!("notifying the owner failed: {e}");
            false
        }
    }
}

/// Fold one batch of the owner feed; returns how many messages it handled.
pub async fn fold_batch(
    app: &App,
    bus: &Bus,
    feed: &mut hgl_ai_bus::Feed,
    wait: Duration,
) -> hgl_ai_owner::Result<usize> {
    let msgs: Vec<_> = feed.next(wait).await?.into_iter().collect();
    for (i, m) in msgs.iter().enumerate() {
        #[cfg(test)]
        let applied = if app.fold_probe.fails(m.seq) {
            Err(hgl_ai_owner::Error::Invalid("injected failure".into()))
        } else {
            owner::apply(bus, &app.controller, m).await
        };
        #[cfg(not(test))]
        let applied = owner::apply(bus, &app.controller, m).await;
        #[cfg(test)]
        app.fold_probe.saw(m.seq, applied.is_ok());
        match applied {
            Ok(Applied::Folded {
                thread,
                new_question,
            }) => {
                tracing::info!(thread = %thread.id, seq = m.seq, "folded");
                if new_question.is_some() {
                    tell_new_question(app, &thread).await;
                }
                m.ack().await?;
            }
            Ok(Applied::Status) => {
                // Its notification state on the hub before the ack (rule 12): a write that
                // fails hands the status back, and nothing after it folds until it goes.
                if let Err(e) = tell_status(app, m.seq, &m.payload, bus).await {
                    tracing::warn!(
                        seq = m.seq,
                        "recording a status notification failed, retrying: {e}"
                    );
                    m.nak(FOLD_RETRY).await?;
                    for rest in &msgs[i + 1..] {
                        rest.nak(Duration::ZERO).await?;
                    }
                    return Ok(i);
                }
                m.ack().await?;
            }
            Ok(Applied::Skipped(why)) => {
                tracing::warn!(seq = m.seq, subject = %m.subject, "not folded: {why}");
                m.ack().await?;
            }
            Err(e) => {
                // Stop here: nothing after this event folds until it has. The feed has one
                // event in flight, so this is all of the batch; any other goes back as is.
                tracing::warn!(seq = m.seq, "folding failed, retrying: {e}");
                m.nak(FOLD_RETRY).await?;
                for rest in &msgs[i + 1..] {
                    rest.nak(Duration::ZERO).await?;
                }
                return Ok(i);
            }
        }
    }
    Ok(msgs.len())
}

/// The protected feed holds an undelivered page across a rollback. Its receipt key is
/// separate from the ordinary status checkpoint, whose sequence may advance independently.
async fn fold_gate_speed_page(
    app: &App,
    bus: &Bus,
    feed: &mut hgl_ai_bus::Feed,
    accepted: &mut Option<u64>,
) -> hgl_ai_bus::Result<()> {
    let Some(message) = feed.next(Duration::from_secs(5)).await? else {
        return Ok(());
    };
    deliver_gate_speed_page(app, bus, &message, accepted).await
}

const GATE_SPEED_ACK_KEY: &str = "gate-speed.page.delivered";

async fn deliver_gate_speed_page(
    app: &App,
    bus: &Bus,
    message: &hgl_ai_bus::StreamMsg,
    accepted: &mut Option<u64>,
) -> hgl_ai_bus::Result<()> {
    let Some(notice) = on_status_from(app, GATE_SPEED_PAGE, &message.payload)
        .filter(|_| message.subject == GATE_SPEED_PAGE)
    else {
        tracing::warn!(seq = message.seq, "invalid protected gate-speed page");
        return message.ack().await;
    };
    if bus.console_get::<u64>(GATE_SPEED_ACK_KEY).await? != Some(message.seq) {
        if *accepted != Some(message.seq) {
            if app.notifier.is_none() {
                tracing::warn!(
                    seq = message.seq,
                    "gate-speed page awaits a configured console notification channel"
                );
                return message.nak(Duration::from_secs(60)).await;
            }
            if !notify(app, notice).await {
                return message.nak(Duration::from_secs(60)).await;
            }
            *accepted = Some(message.seq);
        }
        #[cfg(test)]
        if app.fold_probe.fails(message.seq) {
            return Err(hgl_ai_bus::BusError::Nats(
                "injected page checkpoint failure".into(),
            ));
        }
        bus.console_put(GATE_SPEED_ACK_KEY, &message.seq).await?;
    }
    message.ack().await
}

async fn fold_loop(app: Arc<App>, bus: Arc<Bus>, gate_speed: bool) {
    let mut accepted_page = None;
    loop {
        let opened = if gate_speed {
            bus.gate_speed_feed().await
        } else {
            bus.owner_feed(
                owner::FEED,
                vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")],
            )
            .await
        };
        let mut feed = match opened {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(gate_speed, "opening the owner feed: {e}");
                tokio::time::sleep(RECONNECT).await;
                continue;
            }
        };
        let mut heartbeat = tokio::time::Instant::now();
        loop {
            if gate_speed && tokio::time::Instant::now() >= heartbeat {
                let state = if app.notifier.is_some() {
                    "ready"
                } else {
                    hgl_ai_proto::GATE_SPEED_NO_CHANNEL
                };
                if let Err(e) = bus.state_put(GATE_SPEED_CONSOLE, state).await {
                    tracing::warn!("gate-speed console heartbeat: {e}");
                }
                heartbeat = tokio::time::Instant::now() + Duration::from_secs(60);
            }
            let result = if gate_speed {
                fold_gate_speed_page(&app, &bus, &mut feed, &mut accepted_page)
                    .await
                    .map_err(hgl_ai_owner::Error::from)
            } else {
                fold_batch(&app, &bus, &mut feed, Duration::from_secs(5))
                    .await
                    .map(|_| ())
            };
            if let Err(e) = result {
                tracing::warn!(gate_speed, "owner feed: {e}");
                tokio::time::sleep(RECONNECT).await;
                break;
            }
        }
    }
}

async fn tick_loop(app: Arc<App>, bus: Arc<Bus>) {
    let every = app.console.status_every();
    loop {
        let at = next_tick(Utc::now(), every);
        let wait = (at - Utc::now()).to_std().unwrap_or(Duration::ZERO);
        tokio::time::sleep(wait).await;
        match bus.send(&tick_note(&app.controller, at)).await {
            Ok(r) => tracing::info!(seq = r.seq, "tick sent to {}", app.controller),
            Err(e) => tracing::warn!("sending the tick: {e}"),
        }
    }
}

/// One hourly batch: the questions still open, sent; cleared only once a channel took
/// it, else kept for the next hour. Whether anything was sent.
pub async fn p2_round(app: &App, bus: Option<&Bus>) -> bool {
    if status_channel(app).is_some() {
        return false;
    }
    if let Some(b) = bus {
        p2_prune(app, b).await;
    }
    let ids: Vec<String> = app
        .pending_p2
        .lock()
        .expect("pending")
        .iter()
        .map(|(i, _)| i.clone())
        .collect();
    let Some(n) = p2_batch(app) else {
        return false;
    };
    if notify(app, n).await {
        p2_sent(app, &ids);
        true
    } else {
        false
    }
}

async fn batch_loop(app: Arc<App>, bus: Arc<Bus>) {
    if let Some((team, channel)) = status_channel(&app) {
        crate::digest::run(&app, &bus, &hgl_ai_owner::digest::subject(team, channel)).await;
        return;
    }
    let mut every = tokio::time::interval(P2_BATCH);
    every.tick().await;
    loop {
        every.tick().await;
        p2_round(&app, Some(&bus)).await;
    }
}

fn status_channel(app: &App) -> Option<(&str, &str)> {
    let slack = app.cfg.slack.as_ref()?;
    Some((&slack.team, slack.status_channel.as_deref()?))
}

/// The key of the pending `p2` batch in `HGL_CONSOLE`.
const P2_KEY: &str = "p2.pending";
/// The key of the undelivered `p1` notifications in `HGL_CONSOLE`.
const P1_KEY: &str = "p1.unsent";
/// The key of the disk notifications handled and undelivered in `HGL_CONSOLE`.
const DISK_KEY: &str = "disk.notices";

// One write per key at a time; newer snapshots supersede failed writes. Independent
// keys can progress while another key is being retried.
async fn persist_loop<T, K, F, Fut, E>(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<T>,
    key: K,
    write: F,
    delay: Duration,
) where
    T: Clone + Send + 'static,
    K: Fn(&T) -> String,
    F: Fn(T) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Result<(), E>> + Send,
    E: std::fmt::Display + Send + 'static,
{
    let mut pending = std::collections::HashMap::<String, Option<T>>::new();
    let mut running = tokio::task::JoinSet::new();
    let mut open = true;
    loop {
        tokio::select! {
            item = rx.recv(), if open => match item {
                Some(item) => {
                    let k = key(&item);
                    if let Some(slot) = pending.get_mut(&k) {
                        *slot = Some(item);
                    } else {
                        pending.insert(k.clone(), None);
                        spawn_persist(&mut running, k, item, write.clone(), delay);
                    }
                }
                None => open = false,
            },
            result = running.join_next(), if !running.is_empty() => {
                let (k, item, ok) = result.expect("worker exists").expect("persistence worker panicked");
                let next = pending.get_mut(&k).expect("active key").take();
                if let Some(next) = next.or_else(|| (!ok).then_some(item)) {
                    spawn_persist(&mut running, k, next, write.clone(), delay);
                } else {
                    pending.remove(&k);
                }
            }
            else => break,
        }
    }
}

fn spawn_persist<T, F, Fut, E>(
    running: &mut tokio::task::JoinSet<(String, T, bool)>,
    key: String,
    item: T,
    write: F,
    delay: Duration,
) where
    T: Clone + Send + 'static,
    F: Fn(T) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), E>> + Send,
    E: std::fmt::Display + Send + 'static,
{
    running.spawn(async move {
        let ok = match write(item.clone()).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("keeping the console's state on the hub: {e}; retrying");
                drop(e);
                tokio::time::sleep(delay).await;
                false
            }
        };
        (key, item, ok)
    });
}

fn persist_key(p: &crate::auth::Persist) -> &str {
    use crate::auth::Persist;
    match p {
        Persist::Put(k, _) | Persist::Del(k) => k,
        Persist::P2(_) => P2_KEY,
        Persist::P1(_) => P1_KEY,
    }
}

/// Restore `disk.notices` before the owner feed starts. A missing record is a successful
/// empty restore; a failed read is retried so a new status cannot hide a kept notice.
async fn restore_disk<S: DiskStore>(app: &App, store: &S) {
    restore_disk_with(app, store, |n| notify(app, n)).await;
}

async fn restore_disk_with<S, F, Fut>(app: &App, store: &S, send_alert: F)
where
    S: DiskStore,
    F: Fn(Notification) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut wait = DISK_RESTORE_MIN;
    let mut failures = 0;
    let mut alert_sent = false;
    loop {
        match store.get().await {
            Ok(v) => {
                if let Some(v) = v {
                    let mut d = app.disk.lock().expect("disk");
                    d.through = d.through.max(v.through);
                    for x in v.unsent {
                        if !d.unsent.contains(&x) {
                            d.unsent.push(x);
                        }
                    }
                }
                if failures > 0 {
                    tracing::info!(failures, "disk notifications restored after retrying");
                }
                return;
            }
            Err(e) => {
                failures += 1;
                tracing::warn!(
                    failures,
                    "reading the disk notifications failed: {e}; retrying in {wait:?}"
                );
                if failures >= DISK_RESTORE_ALERT && !alert_sent {
                    if failures == DISK_RESTORE_ALERT {
                        tracing::error!("disk notification restoration is still failing");
                    }
                    alert_sent = send_alert(Notification {
                        title: format!(
                            "Console disk restoration failed {failures} reads; \
                                 new disk statuses are held while retrying"
                        ),
                        priority: NPriority::Urgent,
                        link: format!("{}/", app.auth.origin()),
                    })
                    .await;
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(DISK_RESTORE_MAX);
            }
        }
    }
}

/// Take the sessions and the pending `p2` batch kept on the hub, then keep them there.
pub async fn restore(app: &Arc<App>, bus: &Arc<Bus>) {
    let stored = match bus.console_list::<crate::auth::Session>("session.").await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("reading the kept sessions: {e}");
            Vec::new()
        }
    };
    match bus.console_get::<Vec<(String, String)>>(P2_KEY).await {
        Ok(Some(v)) => {
            let mut p = app.pending_p2.lock().expect("pending");
            for x in v {
                if !p.contains(&x) {
                    p.push(x);
                }
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("reading the pending p2 batch: {e}"),
    }
    match bus.console_get::<Vec<(String, String)>>(P1_KEY).await {
        Ok(Some(v)) => {
            let mut u = app.unsent_p1.lock().expect("unsent");
            for x in v {
                if !u.contains(&x) {
                    u.push(x);
                }
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("reading the undelivered p1 notifications: {e}"),
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tracing::info!("{} sessions kept on the hub", stored.len());
    app.auth.attach(stored, tx);
    let pending = app.pending_p2.lock().expect("pending").clone();
    if !pending.is_empty() {
        app.auth.persist(crate::auth::Persist::P2(pending));
    }
    let unsent = app.unsent_p1.lock().expect("unsent").clone();
    if !unsent.is_empty() {
        app.auth.persist(crate::auth::Persist::P1(unsent));
    }
    let b = bus.clone();
    let persisting = tokio::spawn(persist_loop(
        rx,
        |p| persist_key(p).to_owned(),
        move |p| {
            let b = b.clone();
            async move {
                use crate::auth::Persist;
                match &p {
                    Persist::Put(k, s) => b.console_put(k, s).await,
                    Persist::Del(k) => b.console_del(k).await,
                    Persist::P2(v) if v.is_empty() => b.console_del(P2_KEY).await,
                    Persist::P2(v) => b.console_put(P2_KEY, v).await,
                    Persist::P1(v) if v.is_empty() => b.console_del(P1_KEY).await,
                    Persist::P1(v) => b.console_put(P1_KEY, v).await,
                }
            }
        },
        RECONNECT,
    ));
    *app.persisting.lock().expect("persisting") = Some(persisting);
}

/// Connect to the hub (retrying), then start the background work.
pub async fn start_background(app: Arc<App>) {
    let bus = loop {
        if let Some(b) = app.hub() {
            break b.clone();
        }
        match Bus::connect(&app.cfg).await {
            Ok(b) => {
                tracing::info!("console connected to {} as {}", b.url(), b.who());
                let b = Arc::new(b);
                app.set_hub(b.clone());
                break b;
            }
            Err(e) => {
                tracing::warn!("hub: {e}; retrying");
                tokio::time::sleep(RECONNECT).await;
            }
        }
    };
    if !app.restored.swap(true, std::sync::atomic::Ordering::SeqCst) {
        restore(&app, &bus).await;
    }
    let fold_app = app.clone();
    let fold_bus = bus.clone();
    tokio::spawn(async move {
        restore_disk(&fold_app, fold_bus.as_ref()).await;
        fold_loop(fold_app, fold_bus, false).await;
    });
    tokio::spawn(fold_loop(app.clone(), bus.clone(), true));
    tokio::spawn(tick_loop(app.clone(), bus.clone()));
    tokio::spawn(batch_loop(app.clone(), bus.clone()));
    tokio::spawn(p1_loop(app, bus));
}

fn expand(p: &str) -> std::path::PathBuf {
    hgl_ai_config::expand(p).unwrap_or_else(|_| std::path::PathBuf::from(p))
}

async fn tls_config(cert: &str, key: &str) -> Result<axum_server::tls_rustls::RustlsConfig, Error> {
    let base = axum_server::tls_rustls::RustlsConfig::from_pem_file(expand(cert), expand(key))
        .await
        .map_err(|e| Error::Io(format!("TLS certificate {cert} and key {key}: {e}")))?;
    let mut sc = (*base.get_inner()).clone();
    sc.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(axum_server::tls_rustls::RustlsConfig::from_config(
        Arc::new(sc),
    ))
}

/// How long requests in flight may take to finish once the console is asked to stop.
pub const STOP_GRACE: Duration = Duration::from_secs(30);

/// Serve the console until `stop` resolves: HTTPS with the configured certificate, or
/// plain HTTP on loopback behind a TLS proxy. On `stop` (hgl-ai#1136: the binary was
/// replaced) it takes no new connection, lets the requests in flight finish within
/// [`STOP_GRACE`], then writes the state they changed to the hub ([`flush`]).
pub async fn run(
    cfg: hgl_ai_config::Config,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let app = Arc::new(App::new(cfg)?);
    let addr = app.console.listen_addr().map_err(Error::Config)?;
    // Take back sign-ins before the first request when the hub answers soon. Disk notices
    // stay out of this startup path: their retry gates only the background owner feed.
    if let Ok(Ok(b)) = tokio::time::timeout(RESTORE_WAIT, Bus::connect(&app.cfg)).await {
        let b = Arc::new(b);
        app.set_hub(b.clone());
        restore(&app, &b).await;
        app.restored
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    tokio::spawn(start_background(app.clone()));
    let router = crate::router(app.clone());
    match (&app.console.tls_cert, &app.console.tls_key) {
        (Some(c), Some(k)) => {
            let tls = tls_config(c, k).await?;
            let (c2, k2, t2) = (c.clone(), k.clone(), tls.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(TLS_RELOAD).await;
                    match tls_config(&c2, &k2).await {
                        Ok(n) => t2.reload_from_config(n.get_inner()),
                        Err(e) => tracing::warn!("reloading TLS: {e}"),
                    }
                }
            });
            eprintln!("console: https on {addr} for {}", app.auth.origin());
            let handle = axum_server::Handle::new();
            let stopping = handle.clone();
            tokio::spawn(async move {
                stop.await;
                stopping.graceful_shutdown(Some(STOP_GRACE));
            });
            axum_server::bind_rustls(addr, tls)
                .handle(handle)
                .serve(router.into_make_service())
                .await
                .map_err(|e| Error::Io(format!("serving on {addr}: {e}")))?;
        }
        _ => {
            let l = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| Error::Io(format!("listening on {addr}: {e}")))?;
            eprintln!(
                "console: http on {addr} (loopback, behind a TLS proxy) for {}",
                app.auth.origin()
            );
            serve_until(l, router, stop, STOP_GRACE)
                .await
                .map_err(|e| Error::Io(format!("serving on {addr}: {e}")))?;
        }
    }
    flush(&app, STOP_GRACE).await;
    Ok(())
}

/// Serve `router` on `l` until `stop`; then requests in flight get `grace` to finish.
async fn serve_until(
    l: tokio::net::TcpListener,
    router: axum::Router,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
    grace: Duration,
) -> std::io::Result<()> {
    let (stopped_tx, stopped) = tokio::sync::oneshot::channel::<()>();
    let signal = async move {
        stop.await;
        let _ = stopped_tx.send(());
    };
    let serving = axum::serve(l, router).with_graceful_shutdown(signal);
    let overdue = async {
        if stopped.await.is_ok() {
            tokio::time::sleep(grace).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        r = serving => r,
        () = overdue => {
            tracing::warn!(?grace, "stopping with requests still open");
            Ok(())
        }
    }
}

/// Write what is queued for the hub (sessions, the `p2` batch, undelivered `p1`) before
/// the process ends, within `grace`: later changes are not queued.
pub async fn flush(app: &App, grace: Duration) {
    app.auth.detach();
    let persisting = app.persisting.lock().expect("persisting").take();
    if let Some(p) = persisting
        && tokio::time::timeout(grace, p).await.is_err()
    {
        tracing::warn!(
            ?grace,
            "stopping before the console's state reached the hub"
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// hgl-ai#1136: a stop (the binary replaced) lets the request in flight finish and
    /// answer, then the server ends; it takes no new connection after the stop.
    #[tokio::test]
    async fn a_stop_finishes_the_request_in_flight() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (e, r) = (entered.clone(), release.clone());
        let router = axum::Router::new().route(
            "/slow",
            axum::routing::get(move || {
                let (e, r) = (e.clone(), r.clone());
                async move {
                    e.notify_one();
                    r.notified().await;
                    "done"
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = stop_rx.await;
        };
        let server = tokio::spawn(serve_until(l, router, stop, Duration::from_secs(3600)));
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        entered.notified().await;
        stop_tx.send(()).unwrap();
        // The listener closes at the stop, before the request in flight ends.
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            tokio::task::yield_now().await;
        }
        assert!(!server.is_finished(), "the server ended mid-request");
        release.notify_one();
        let mut answer = String::new();
        c.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("done"), "{answer}");
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn persistence_isolates_keys_and_replaces_failed_snapshots() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(&str, &str)>();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let worker = tokio::spawn(persist_loop(
            rx,
            |p| p.0.to_owned(),
            move |p| {
                let seen = seen_tx.clone();
                let gate = gate.clone();
                async move {
                    seen.send(p).unwrap();
                    if p.1 == "oversized" {
                        gate.notified().await;
                        Err("too large")
                    } else {
                        Ok(())
                    }
                }
            },
            Duration::from_millis(1),
        ));
        tx.send(("p1", "oversized")).unwrap();
        assert_eq!(seen_rx.recv().await.unwrap(), ("p1", "oversized"));
        tx.send(("p1", "smaller")).unwrap();
        tx.send(("session", "revoked")).unwrap();
        assert_eq!(seen_rx.recv().await.unwrap(), ("session", "revoked"));
        release.notify_one();
        assert_eq!(seen_rx.recv().await.unwrap(), ("p1", "smaller"));
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn persistence_retries_a_transient_failure() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<&str>();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let worker = tokio::spawn(persist_loop(
            rx,
            |p| (*p).to_owned(),
            move |_| {
                let count = count.clone();
                async move {
                    if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Err("unavailable")
                    } else {
                        Ok(())
                    }
                }
            },
            Duration::from_millis(1),
        ));
        tx.send("session").unwrap();
        drop(tx);
        worker.await.unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// One app's fold, for its own test: tests run at once, each on its own hub, and
    /// their sequences coincide, so nothing here is shared between apps.
    #[derive(Default)]
    pub(crate) struct FoldProbe {
        /// The fold of the event at this sequence fails once (a transient hub error).
        fail_once: std::sync::Mutex<Option<u64>>,
        /// Every event the fold was handed, in order, and whether it folded.
        seen: std::sync::Mutex<Vec<(u64, bool)>>,
    }

    impl FoldProbe {
        #[cfg(feature = "integration-tests")]
        pub(crate) fn fail_once(&self, seq: u64) {
            *self.fail_once.lock().unwrap() = Some(seq);
        }
        pub(crate) fn fails(&self, seq: u64) -> bool {
            let mut f = self.fail_once.lock().unwrap();
            if *f == Some(seq) {
                *f = None;
                return true;
            }
            false
        }
        pub(crate) fn saw(&self, seq: u64, folded: bool) {
            self.seen.lock().unwrap().push((seq, folded));
        }
        #[cfg(feature = "integration-tests")]
        pub(crate) fn seen(&self) -> Vec<(u64, bool)> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// A token hub from `PATH` on an ephemeral port, for the integration tier
    /// (hgl-ai#939): a missing `nats-server` panics.
    #[cfg(feature = "integration-tests")]
    fn hub() -> Option<(hgl_ai_test_hub::TestHub, String, String)> {
        let token = format!("t{}", std::process::id());
        // The installed hub's payload limit, so a note at the bus's limit goes through.
        let inner = hgl_ai_test_hub::HubOptions::flags()
            .auth_token(&token)
            .conf_snippet("max_payload: 4MB\n")
            .require(true)
            .try_start()?;
        let url = inner.url().to_string();
        Some((inner, url, token))
    }

    /// A thread past the bucket's value limit: two 600 KiB replies fold, the record stays
    /// bounded, later events still fold, and the whole thread reads back from the stream.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_long_thread_does_not_block_the_feed() {
        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let claude = Seat::new("claude").unwrap();
        let id = owner::ask(
            &bus,
            &claude,
            owner::Ask {
                title: "Long".into(),
                priority: Priority::P3,
                issue: None,
                context: String::new(),
                question: "Q?".into(),
                options: vec![],
                suggested: None,
            },
        )
        .await
        .unwrap();
        // Two different replies: the same event twice is one (the stream drops a resend).
        let big = "y".repeat(600 << 10);
        owner::reply(&bus, &claude, &id, &big).await.unwrap();
        owner::reply(&bus, &claude, &id, &"z".repeat(600 << 10))
            .await
            .unwrap();
        let last = owner::reply(&bus, &claude, &id, "the end").await.unwrap();
        let filters = vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")];
        let mut feed = bus.owner_feed(owner::FEED, filters).await.unwrap();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            // The service's own wait: a fetch for more than one event would sit out the
            // whole of it each time.
            fold_batch(&a, &bus, &mut feed, Duration::from_secs(5))
                .await
                .unwrap();
            if owner::show(&bus, &id)
                .await
                .unwrap()
                .is_some_and(|t| t.seq >= last)
            {
                break;
            }
        }
        let t = owner::show(&bus, &id).await.unwrap().unwrap();
        assert_eq!(t.seq, last, "every event folded");
        assert!(t.cut && t.encoded_len() <= owner::model::RECORD_MAX);
        // Four events, one in flight at a time, without waiting out each fetch.
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "{:?}",
            start.elapsed()
        );
        let full = owner::show_full(&bus, &id).await.unwrap().unwrap();
        assert_eq!(full.messages.len(), 3);
        assert_eq!(full.messages[0].body, big, "the stream has every word");
        assert_eq!(full.messages[2].body, "the end");
    }

    /// Carbon's probe: the answer's fold fails once while the thread's next event waits.
    /// The next event is not folded first, the answer is not lost, and its ruling reaches
    /// `decisions.log`.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_failed_fold_holds_the_threads_later_events() {
        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let claude = Seat::new("claude").unwrap();
        let id = owner::ask(
            &bus,
            &claude,
            owner::Ask {
                title: "Pick".into(),
                priority: Priority::P3,
                issue: Some("alpha#7".into()),
                context: String::new(),
                question: "Which?".into(),
                options: vec![owner::QOption::parse("a:One").unwrap()],
                suggested: Some("a".into()),
            },
        )
        .await
        .unwrap();
        // The console answers only a question it has filed.
        let filters = vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")];
        let mut feed = bus.owner_feed(owner::FEED, filters).await.unwrap();
        for _ in 0..20 {
            if owner::show(&bus, &id).await.unwrap().is_some() {
                break;
            }
            fold_batch(&a, &bus, &mut feed, Duration::from_millis(500))
                .await
                .unwrap();
        }
        let answer = owner::owner_event(
            &bus,
            &a.controller,
            &id,
            "owner@example.com",
            Some("This Dude"),
            owner::Body::Answer {
                choice: owner::Choice::Accept,
                option: None,
                text: String::new(),
                note: String::new(),
            },
        )
        .await
        .unwrap();
        let later = owner::owner_event(
            &bus,
            &a.controller,
            &id,
            "owner@example.com",
            Some("This Dude"),
            owner::Body::OwnerMessage {
                body: "And thanks.".into(),
            },
        )
        .await
        .unwrap();
        a.fold_probe.fail_once(answer);
        // Fetches go on while the answer waits out its retry: none hands over the message.
        for _ in 0..40 {
            fold_batch(&a, &bus, &mut feed, Duration::from_millis(500))
                .await
                .unwrap();
            let t = owner::show(&bus, &id).await.unwrap();
            if let Some(t) = &t {
                assert!(
                    t.messages.is_empty() || t.answer.is_some(),
                    "the message folded before the answer: {t:?}"
                );
            }
            if t.is_some_and(|t| t.seq >= later) {
                break;
            }
        }
        // What the fold was handed, in order: the ask, the answer (failed), the answer
        // again, then the message; never the message while the answer waited.
        let seen = a.fold_probe.seen();
        let (before, held) = seen.split_at(seen.len().saturating_sub(3));
        assert!(before.iter().all(|&(s, ok)| s < answer && ok), "{seen:?}");
        assert_eq!(
            held,
            [(answer, false), (answer, true), (later, true)],
            "{seen:?}"
        );
        let t = owner::show(&bus, &id).await.unwrap().unwrap();
        assert_eq!(t.state, owner::ThreadState::Answered, "{t:?}");
        assert_eq!(t.messages.last().unwrap().body, "And thanks.");
        let log = owner::decisions_tail(&bus, 5).await.unwrap();
        assert_eq!(log.iter().filter(|l| l.contains(&id)).count(), 1, "{log:?}");
        // The inbox got the answer and the message, once each.
        let mut inbox = bus.inbox(&claude).await.unwrap();
        let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
        let owner_notes: Vec<_> = got.iter().filter(|d| d.note.sender.is_owner()).collect();
        assert_eq!(
            owner_notes.len(),
            2,
            "{:?}",
            got.iter().map(|d| &d.note.body).collect::<Vec<_>>()
        );
        assert_eq!(owner_notes[0].note.kind, Kind::Answer, "in order");
    }

    /// Fold until the record of `id` has folded `seq`, a bounded number of rounds.
    #[cfg(feature = "integration-tests")]
    async fn fold_to(a: &App, bus: &Bus, feed: &mut hgl_ai_bus::Feed, id: &str, seq: u64) {
        for _ in 0..20 {
            if owner::show(bus, id)
                .await
                .unwrap()
                .is_some_and(|t| t.seq >= seq)
            {
                return;
            }
            fold_batch(a, bus, feed, Duration::from_millis(500))
                .await
                .unwrap();
        }
        panic!("{id} never folded event {seq}");
    }

    #[cfg(feature = "integration-tests")]
    async fn feed(bus: &Bus) -> hgl_ai_bus::Feed {
        let filters = vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")];
        bus.owner_feed(owner::FEED, filters).await.unwrap()
    }

    #[cfg(feature = "integration-tests")]
    fn question(title: &str, question: String, line: String) -> owner::Ask {
        owner::Ask {
            title: title.into(),
            priority: Priority::P3,
            issue: Some("alpha#7".into()),
            context: String::new(),
            question,
            options: vec![owner::QOption {
                label: "a".into(),
                line,
            }],
            suggested: Some("a".into()),
        }
    }

    /// The bot's probe: an owner message whose note would pass the bus's limit. The
    /// console refuses it unpublished; one it never checked folds with its note cut to
    /// fit, and the feed goes on to the next event.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn an_owner_note_too_large_is_refused_and_never_stops_the_feed() {
        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let claude = Seat::new("claude").unwrap();
        let id = owner::ask(
            &bus,
            &claude,
            question("Big", "Which?".into(), "One".into()),
        )
        .await
        .unwrap();
        let mut feed = feed(&bus).await;
        fold_to(&a, &bus, &mut feed, &id, 1).await;
        // The largest message the stream takes as an event: its note is larger.
        let mut ev = owner::Event {
            v: owner::EVENT_VERSION,
            id: id.clone(),
            sender: hgl_ai_proto::OWNER.into(),
            user: Some("owner@example.com".into()),
            handle: Some("This Dude".into()),
            at: hgl_ai_proto::utc_now_stamp(),
            body: owner::Body::OwnerMessage {
                body: String::new(),
            },
        };
        let room = hgl_ai_bus::MAX_NOTE_BYTES - serde_json::to_vec(&ev).unwrap().len();
        let big = "w".repeat(room);
        ev.body = owner::Body::OwnerMessage { body: big.clone() };
        let e = owner::owner_event(
            &bus,
            &a.controller,
            &id,
            "owner@example.com",
            Some("This Dude"),
            ev.body.clone(),
        )
        .await
        .unwrap_err();
        assert!(e.to_string().starts_with("too long to deliver"), "{e}");
        let events = bus
            .history(
                hgl_ai_proto::STREAM_OWNER,
                &format!("hgl.*.thread.{id}"),
                DateTime::UNIX_EPOCH,
                10,
            )
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "nothing published");
        let long = "x".repeat(owner::DECISION_LINE_MAX + 1);
        assert!(owner::decision_append(&bus, &long).await.is_err());
        // As an older console might have published it.
        let payload = serde_json::to_vec(&ev).unwrap();
        bus.publish_event(&ev.subject(), &payload, &ev.msg_id())
            .await
            .unwrap();
        let after = owner::owner_event(
            &bus,
            &a.controller,
            &id,
            "owner@example.com",
            Some("This Dude"),
            owner::Body::OwnerMessage {
                body: "After it.".into(),
            },
        )
        .await
        .unwrap();
        fold_to(&a, &bus, &mut feed, &id, after).await;
        let t = owner::show_full(&bus, &id).await.unwrap().unwrap();
        assert_eq!(t.messages.len(), 2);
        assert_eq!(t.messages[0].body, big, "the thread keeps every word");
        let mut inbox = bus.inbox(&claude).await.unwrap();
        let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
        let notes: Vec<_> = got.iter().filter(|d| d.note.sender.is_owner()).collect();
        assert_eq!(notes.len(), 2);
        let cut = &notes[0].note;
        assert!(serde_json::to_vec(cut).unwrap().len() <= hgl_ai_bus::MAX_NOTE_BYTES);
        assert!(cut.body.ends_with("reads it whole]"));
        assert!(notes[1].note.body.contains("After it."));
    }

    /// The bot's probe: a question and an option longer than the record keeps. The
    /// answer's note and its `decisions.log` line quote both whole, from the stream.
    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn an_answer_quotes_what_the_record_shortened() {
        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let claude = Seat::new("claude").unwrap();
        let q = format!("{}END-OF-QUESTION", "q".repeat(20 << 10));
        let line = format!("{}END-OF-OPTION", "o".repeat(2000));
        let id = owner::ask(&bus, &claude, question("Long", q.clone(), line.clone()))
            .await
            .unwrap();
        let mut feed = feed(&bus).await;
        fold_to(&a, &bus, &mut feed, &id, 1).await;
        let rec = owner::show(&bus, &id).await.unwrap().unwrap();
        assert!(
            rec.cut
                && !rec.question.contains("END-OF-")
                && !rec.options[0].line.contains("END-OF-")
        );
        let answer = owner::owner_event(
            &bus,
            &a.controller,
            &id,
            "owner@example.com",
            Some("This Dude"),
            owner::Body::Answer {
                choice: owner::Choice::Accept,
                option: None,
                text: String::new(),
                note: String::new(),
            },
        )
        .await
        .unwrap();
        fold_to(&a, &bus, &mut feed, &id, answer).await;
        let mut inbox = bus.inbox(&claude).await.unwrap();
        let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
        let n = &got
            .iter()
            .find(|d| d.note.kind == Kind::Answer)
            .unwrap()
            .note;
        assert!(
            n.body.contains(&format!("accept a: {line}")),
            "the option whole"
        );
        assert!(n.body.contains(&q), "the question whole");
        assert!(!n.body.contains("shortened"));
        let log = owner::decisions_tail(&bus, 5).await.unwrap();
        let l = log.iter().find(|l| l.contains(&id)).unwrap();
        assert!(l.contains(&line) && !l.contains("shortened"), "{l}");
        let t = owner::show(&bus, &id).await.unwrap().unwrap();
        assert_eq!(t.state, owner::ThreadState::Answered);
        assert!(t.messages.last().unwrap().body.contains(&line));
    }

    fn app(dir: &std::path::Path) -> App {
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.paths.data_dir = dir.display().to_string();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            ..hgl_ai_config::Console::default()
        });
        App::new(cfg).unwrap()
    }

    fn q(id: &str, p: Priority) -> Thread {
        Thread {
            id: id.into(),
            kind: hgl_ai_owner::ThreadKind::Question,
            title: format!("title {id}"),
            issue: None,
            priority: Some(p),
            state: hgl_ai_owner::ThreadState::Open,
            seat: "claude".into(),
            created_at: "20261127T000000Z".into(),
            updated_at: "20261127T000000Z".into(),
            context: "never sent".into(),
            question: "q".into(),
            options: vec![],
            suggested: None,
            answer: None,
            messages: vec![],
            seq: 1,
            older: 0,
            cut: false,
        }
    }

    #[test]
    fn email_goes_to_the_users_by_default() {
        let c = hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            users: vec![
                hgl_ai_config::User::person("a@example.com", "A"),
                hgl_ai_config::User::person("b@example.com", "B"),
            ],
            notify: vec![hgl_ai_config::Notify::Email {
                smtp: "127.0.0.1:2525".into(),
                tls: hgl_ai_config::SmtpTls::None,
                from: "console@example.com".into(),
                to: vec![],
                user: None,
                password_file: None,
            }],
            ..hgl_ai_config::Console::default()
        };
        c.validate().unwrap();
        match &crate::channels(&c)[0] {
            hgl_ai_config::Notify::Email { to, .. } => {
                assert_eq!(to, &["a@example.com", "b@example.com"])
            }
            other => panic!("{other:?}"),
        }
    }

    /// A `p1` no channel took is kept, shown and retried with backoff until one takes it.
    #[tokio::test]
    async fn an_undelivered_p1_is_kept_and_retried() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let down = Arc::new(AtomicBool::new(true));
        let hits = Arc::new(AtomicUsize::new(0));
        let (d2, h2) = (down.clone(), hits.clone());
        let topic = axum::Router::new().route(
            "/t",
            axum::routing::post(move || {
                let (d, h) = (d2.clone(), h2.clone());
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if d.load(Ordering::SeqCst) {
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        axum::http::StatusCode::OK
                    }
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, topic).await });
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.paths.data_dir = dir.path().display().to_string();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            notify: vec![hgl_ai_config::Notify::Ntfy {
                url: format!("http://{addr}/t"),
                token_file: None,
            }],
            ..hgl_ai_config::Console::default()
        });
        let a = App::new(cfg).unwrap();
        tell_new_question(&a, &q("q-00000001", Priority::P1)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(a.unsent_p1.lock().unwrap().len(), 1, "kept");
        assert!(undelivered(&a).unwrap().contains("title q-00000001"));
        assert_eq!(p1_retry(&a, None).await, 1, "still down");
        assert_eq!(p1_backoff(P1_RETRY_MIN, 1), P1_RETRY_MIN * 2);
        assert_eq!(p1_backoff(P1_RETRY_MAX, 1), P1_RETRY_MAX);
        down.store(false, Ordering::SeqCst);
        assert_eq!(p1_retry(&a, None).await, 0, "delivered");
        assert!(undelivered(&a).is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(p1_backoff(P1_RETRY_MAX, 0), P1_RETRY_MIN);
    }

    /// A batch that no channel took waits for the next hour; a sent one is cleared.
    #[tokio::test]
    async fn the_p2_batch_waits_until_a_channel_takes_it() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.paths.data_dir = d.path().display().to_string();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            notify: vec![hgl_ai_config::Notify::Ntfy {
                url: "http://127.0.0.1:1/nobody".into(),
                token_file: None,
            }],
            ..hgl_ai_config::Console::default()
        });
        let down = App::new(cfg).unwrap();
        on_new_question(&down, &q("q-00000002", Priority::P2));
        assert!(!p2_round(&down, None).await, "the channel refused");
        assert!(p2_batch(&down).is_some(), "kept for the next hour");
        let up = app(d.path());
        on_new_question(&up, &q("q-00000003", Priority::P2));
        assert!(p2_round(&up, None).await);
        assert!(p2_batch(&up).is_none());
    }

    #[test]
    fn only_marked_operator_alerts_from_the_coordinator_are_urgent() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let body = "operator silent - Land ask alpha#7 unacknowledged for over 20 minutes";
        let mut report = serde_json::json!({
            "v": 1, "sender": a.cfg.github.coord_seat, "at": "20261206T002001Z", "body": body
        });
        let notice = |r: &serde_json::Value| on_status(&a, &serde_json::to_vec(r).unwrap());
        assert!(notice(&report).is_none());
        report["operator_silent"] = serde_json::json!({"stream": "stream1", "seq": 10});
        let n = notice(&report).unwrap();
        assert_eq!(n.title, body);
        assert!(matches!(n.priority, NPriority::Urgent));
        report["sender"] = serde_json::json!(a.controller);
        assert!(notice(&report).is_none());
    }

    #[test]
    fn the_freeze_lift_status_pages_the_owner() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let mut report = serde_json::json!({
            "v": 1, "sender": a.cfg.github.coord_seat, "at": "20261215T080000Z",
            "body": "Compiler freeze-lift test passed on Linux and macOS.",
            "gate_speed_lift": "20261215T080000Z"
        });
        let notice = |r: &serde_json::Value| {
            on_status_from(&a, GATE_SPEED_PAGE, &serde_json::to_vec(r).unwrap())
        };
        assert!(on_status(&a, &serde_json::to_vec(&report).unwrap()).is_none());
        assert!(matches!(
            notice(&report).unwrap().priority,
            NPriority::Urgent
        ));
        report["sender"] = serde_json::json!(a.controller);
        assert!(notice(&report).is_none());
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_gate_speed_page_waits_for_a_channel_and_checkpoints_without_resending() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let Some((_srv, url, token)) = hub() else {
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let payload = serde_json::to_vec(&serde_json::json!({
            "v": 1, "sender": app.cfg.github.coord_seat, "at": "20261215T080000Z",
            "body": "Gate speed passed.", "gate_speed_lift": "20261215T080000Z"
        }))
        .unwrap();
        bus.publish_event_after_with_id(GATE_SPEED_PAGE, &payload, 0, Some("gate-speed-test"))
            .await
            .unwrap();
        let mut feed = bus.gate_speed_feed().await.unwrap();
        let message = feed.next(Duration::from_secs(30)).await.unwrap().unwrap();
        let mut accepted = None;
        deliver_gate_speed_page(&app, &bus, &message, &mut accepted)
            .await
            .unwrap();
        assert_eq!(accepted, None);
        assert_eq!(
            bus.console_get::<u64>(GATE_SPEED_ACK_KEY).await.unwrap(),
            None
        );

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let topic = axum::Router::new().route(
            "/t",
            axum::routing::post({
                let hits = hits.clone();
                move || async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::OK
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, topic).await });
        app.notifier = Some(
            hgl_ai_notify::Notifier::new(vec![hgl_ai_config::Notify::Ntfy {
                url: format!("http://{addr}/t"),
                token_file: None,
            }])
            .unwrap(),
        );
        app.fold_probe.fail_once(message.seq);
        assert!(
            deliver_gate_speed_page(&app, &bus, &message, &mut accepted)
                .await
                .is_err()
        );
        assert_eq!(accepted, Some(message.seq));
        assert_eq!(
            bus.console_get::<u64>(GATE_SPEED_ACK_KEY).await.unwrap(),
            None
        );
        deliver_gate_speed_page(&app, &bus, &message, &mut accepted)
            .await
            .unwrap();
        assert_eq!(
            bus.console_get::<u64>(GATE_SPEED_ACK_KEY).await.unwrap(),
            Some(message.seq)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn disk_reports_from_the_coordinator_notify() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let coord = Seat::new(a.cfg.github.coord_seat.clone()).unwrap();
        let report = |sender: &Seat, level: &str, body: &str| {
            serde_json::to_vec(&serde_json::json!({
                "v": 1, "sender": sender, "at": "20261130T120000Z", "body": body,
                "disk_alert": level,
            }))
            .unwrap()
        };
        let n = on_status(
            &a,
            &report(&coord, "critical", "Disk critical on hub: 150 GB free under work_root, below min_free_gb 200; more. Largest trees: x."),
        )
        .unwrap();
        assert_eq!(
            n.title,
            "Disk critical on hub: 150 GB free under work_root, below min_free_gb 200; more"
        );
        assert!(matches!(n.priority, NPriority::Urgent));
        assert_eq!(n.link, "https://console.example.com/");
        let n = on_status(&a, &report(&coord, "low", "Disk low\u{1b} on hub")).unwrap();
        assert!(matches!(n.priority, NPriority::High));
        assert!(!n.title.contains('\u{1b}'));
        assert!(on_status(&a, &report(&coord, "clear", "Disk clear on hub")).is_none());
        // Only the coordinator's reports, and only marked ones.
        assert!(on_status(&a, &report(&a.controller, "critical", "Disk critical")).is_none());
        let plain = serde_json::to_vec(&serde_json::json!({
            "v": 1, "sender": coord, "at": "20261130T120000Z", "body": "Disk critical",
        }))
        .unwrap();
        assert!(on_status(&a, &plain).is_none());
    }

    /// The hub's `HGL_CONSOLE` for the disk notifications: the last value written, and
    /// injected read and write failures.
    #[derive(Default)]
    struct MemStore {
        last: std::sync::Mutex<Option<crate::DiskNotices>>,
        down: std::sync::atomic::AtomicBool,
        reads: std::sync::atomic::AtomicUsize,
        read_failures: std::sync::atomic::AtomicUsize,
    }

    impl DiskStore for MemStore {
        async fn get(&self) -> Result<Option<crate::DiskNotices>, String> {
            let read = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if read < self.read_failures.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("hub read failed".into());
            }
            Ok(self.last.lock().unwrap().clone())
        }

        async fn put(&self, d: &crate::DiskNotices) -> Result<(), String> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("hub write failed".into());
            }
            *self.last.lock().unwrap() = Some(d.clone());
            Ok(())
        }
    }

    fn channel_down_app(d: &std::path::Path) -> App {
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.paths.data_dir = d.display().to_string();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://console.example.com".into(),
            notify: vec![hgl_ai_config::Notify::Ntfy {
                url: "http://127.0.0.1:1/nobody".into(),
                token_file: None,
            }],
            ..hgl_ai_config::Console::default()
        });
        App::new(cfg).unwrap()
    }

    fn disk_report(app: &App, level: &str) -> Vec<u8> {
        let coord = Seat::new(app.cfg.github.coord_seat.clone()).unwrap();
        serde_json::to_vec(&serde_json::json!({
            "v": 1, "sender": coord, "at": "20261130T120000Z",
            "body": "Disk critical on hub: 150 GB free. More.", "disk_alert": level,
        }))
        .unwrap()
    }

    /// Rule 12: a disk notification no channel took is kept on the hub before the status
    /// is acknowledged, and retried; a redelivered status is not handled twice.
    #[tokio::test]
    async fn disk_notifications_are_kept_until_delivered_and_sent_once() {
        let d = tempfile::tempdir().unwrap();
        let down = channel_down_app(d.path());
        let store = MemStore::default();
        let report = disk_report(&down, "critical");
        tell_status(&down, 7, &report, &store).await.unwrap();
        let kept = store.last.lock().unwrap().clone().unwrap();
        assert_eq!(kept.through, 7);
        assert_eq!(
            kept.unsent,
            [(7, "Disk critical on hub: 150 GB free".to_string(), true)]
        );
        assert_eq!(*down.disk.lock().unwrap(), kept);
        // Redelivered: handled already, not tried or kept again.
        tell_status(&down, 7, &report, &store).await.unwrap();
        assert_eq!(*down.disk.lock().unwrap(), kept);
        assert_eq!(disk_retry(&down, &store).await, 1, "still down");
        // A channel takes it (the test app has none, which takes everything).
        let up = app(d.path());
        *up.disk.lock().unwrap() = kept;
        assert_eq!(disk_retry(&up, &store).await, 0);
        assert!(
            store
                .last
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .unsent
                .is_empty()
        );
        tell_status(&up, 8, &report, &store).await.unwrap();
        let after = up.disk.lock().unwrap().clone();
        assert_eq!((after.through, after.unsent.len()), (8, 0));
    }

    /// Review 6123144403 (rule 12): the hub write failing, the status is not handled: the
    /// caller hands it back, and its redelivery is handled then.
    #[tokio::test]
    async fn a_failed_hub_write_leaves_the_status_unhandled() {
        let d = tempfile::tempdir().unwrap();
        let a = channel_down_app(d.path());
        let store = MemStore::default();
        store.down.store(true, std::sync::atomic::Ordering::SeqCst);
        let report = disk_report(&a, "low");
        assert!(tell_status(&a, 9, &report, &store).await.is_err());
        assert_eq!(*a.disk.lock().unwrap(), crate::DiskNotices::default());
        // The redelivery, the hub back.
        store.down.store(false, std::sync::atomic::Ordering::SeqCst);
        tell_status(&a, 9, &report, &store).await.unwrap();
        assert_eq!(a.disk.lock().unwrap().through, 9);
        assert_eq!(store.last.lock().unwrap().as_ref().unwrap().unsent.len(), 1);
    }

    /// hgl-ai#586: a transient read failure does not complete restoration with an empty
    /// queue. Retries use paused time, then a new status advances the restored record.
    #[tokio::test(start_paused = true)]
    async fn disk_restoration_retries_injected_read_failures() {
        let d = tempfile::tempdir().unwrap();
        let up = app(d.path());
        let store = MemStore::default();
        let kept = crate::DiskNotices {
            through: 7,
            unsent: vec![(7, "Disk low on hub".into(), false)],
        };
        *store.last.lock().unwrap() = Some(kept.clone());
        store
            .read_failures
            .store(3, std::sync::atomic::Ordering::SeqCst);

        restore_disk(&up, &store).await;

        assert_eq!(store.reads.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(*up.disk.lock().unwrap(), kept);
        tell_status(&up, 8, &disk_report(&up, "critical"), &store)
            .await
            .unwrap();
        let after = up.disk.lock().unwrap().clone();
        assert_eq!(after.through, 8);
        assert_eq!(after.unsent, kept.unsent);
        assert_eq!(disk_retry(&up, &store).await, 0);
    }

    /// A refused restoration alert stays pending while the read outage lasts, then stops
    /// after the first delivery instead of being repeated on every read failure. Delivery
    /// is injected so the paused clock never races a real HTTP server.
    #[tokio::test(start_paused = true)]
    async fn disk_restoration_alert_retries_until_delivered_once() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path());
        let store = MemStore::default();
        store.read_failures.store(5, Ordering::SeqCst);
        let alerts: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let sent = alerts.clone();

        restore_disk_with(&a, &store, move |n| {
            let sent = sent.clone();
            async move {
                let mut sent = sent.lock().unwrap();
                sent.push(n.title);
                sent.len() > 1
            }
        })
        .await;

        assert_eq!(store.reads.load(Ordering::SeqCst), 6);
        let alerts = alerts.lock().unwrap();
        assert_eq!(alerts.len(), 2, "refused, then one delivery");
        assert!(alerts[0].contains("failed 3 reads"));
        assert!(alerts[1].contains("failed 4 reads"));
    }

    /// Review 6123144403 (rule 12): while one attempt holds a sequence, the retry leaves it
    /// alone: one request per status at a time.
    #[tokio::test]
    async fn one_sender_holds_each_status() {
        let d = tempfile::tempdir().unwrap();
        let up = app(d.path());
        let store = MemStore::default();
        *up.disk.lock().unwrap() = crate::DiskNotices {
            through: 5,
            unsent: vec![(5, "Disk low on hub".into(), false)],
        };
        // The first attempt is still in its request.
        up.disk_sending.lock().unwrap().insert(5);
        assert_eq!(disk_retry(&up, &store).await, 1, "not sent a second time");
        assert!(store.last.lock().unwrap().is_none());
        up.disk_sending.lock().unwrap().remove(&5);
        assert_eq!(disk_retry(&up, &store).await, 0);
    }

    /// Review 6123558518 (P2): a notice another attempt delivered after a retry listed it is
    /// not sent again: the claim needs it still unsent.
    #[tokio::test]
    async fn a_delivered_notice_is_not_claimed_again() {
        let d = tempfile::tempdir().unwrap();
        let up = app(d.path());
        let store = MemStore::default();
        *up.disk.lock().unwrap() = crate::DiskNotices {
            through: 6,
            unsent: vec![],
        };
        let n = Notification {
            title: "Disk low on hub".into(),
            priority: NPriority::High,
            link: String::new(),
        };
        assert!(!send_disk(&up, 6, n, &store).await);
        assert!(store.last.lock().unwrap().is_none(), "nothing written");
    }

    /// A store whose first write waits until released: the write of a retry held while a
    /// new status is handled.
    #[derive(Default)]
    struct GateStore {
        last: std::sync::Mutex<Option<crate::DiskNotices>>,
        hold: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl DiskStore for GateStore {
        async fn get(&self) -> Result<Option<crate::DiskNotices>, String> {
            Ok(self.last.lock().unwrap().clone())
        }

        async fn put(&self, d: &crate::DiskNotices) -> Result<(), String> {
            if self.hold.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            *self.last.lock().unwrap() = Some(d.clone());
            Ok(())
        }
    }

    /// Review 6123558518 (P1, PC-11): a retry's write of its delivered notice, held while a
    /// new status is recorded, must not land over that status: one writer of the record at
    /// a time, so the hub ends with the new status handled.
    #[tokio::test(start_paused = true)]
    async fn a_retry_write_never_overwrites_a_newer_status() {
        let d = tempfile::tempdir().unwrap();
        let up = app(d.path());
        let store = GateStore::default();
        *up.disk.lock().unwrap() = crate::DiskNotices {
            through: 7,
            unsent: vec![(7, "Disk low on hub".into(), false)],
        };
        store.hold.store(true, std::sync::atomic::Ordering::SeqCst);
        let report = disk_report(&up, "critical");
        let retry = disk_retry(&up, &store);
        let status = async {
            store.entered.notified().await;
            // The new status, handled while the retry's write is held, then the release.
            let told = tell_status(&up, 8, &report, &store);
            let release = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                store.release.notify_one();
            };
            let (told, ()) = tokio::join!(told, release);
            told.unwrap();
        };
        tokio::join!(retry, status);
        let last = store.last.lock().unwrap().clone().unwrap();
        assert_eq!(last.through, 8, "{last:?}");
        assert!(last.unsent.is_empty(), "both delivered: {last:?}");
        assert_eq!(*up.disk.lock().unwrap(), last);
    }

    #[test]
    fn notification_policy() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let n = on_new_question(&a, &q("q-00000001", Priority::P1)).unwrap();
        assert_eq!(n.title, "p1 question: title q-00000001");
        assert_eq!(n.link, "https://console.example.com/t/q-00000001");
        assert!(matches!(n.priority, NPriority::Urgent));
        assert!(on_new_question(&a, &q("q-00000003", Priority::P3)).is_none());
        assert!(p2_batch(&a).is_none(), "p3 waits for nobody");
        assert!(on_new_question(&a, &q("q-00000002", Priority::P2)).is_none());
        let one = p2_batch(&a).unwrap();
        assert_eq!(one.link, "https://console.example.com/t/q-00000002");
        assert!(p2_batch(&a).is_some(), "not cleared until sent");
        p2_sent(&a, &["q-00000002".into()]);
        assert!(p2_batch(&a).is_none(), "the batch empties once sent");
        on_new_question(&a, &q("q-00000004", Priority::P2));
        on_new_question(&a, &q("q-00000005", Priority::P2));
        let two = p2_batch(&a).unwrap();
        assert_eq!(
            two.title,
            "2 p2 questions: title q-00000004; title q-00000005"
        );
        p2_sent(&a, &["q-00000004".into(), "q-00000005".into()]);
        assert_eq!(two.link, "https://console.example.com/questions");
        assert!(!two.title.contains("never sent"));
    }

    #[test]
    fn ticks_align() {
        let now = Utc.with_ymd_and_hms(2026, 11, 27, 3, 15, 0).unwrap();
        let t = next_tick(now, Duration::from_secs(7200));
        assert_eq!(t, Utc.with_ymd_and_hms(2026, 11, 27, 4, 0, 0).unwrap());
        let n = tick_note(&Seat::new("claude").unwrap(), t);
        assert_eq!(
            (n.kind, n.sender.as_str(), n.recipient.as_str()),
            (Kind::Tick, "console", "claude")
        );
        assert_eq!(n.created_at, "20261127T040000Z");
        assert_eq!(
            n.msg_id(),
            tick_note(&Seat::new("claude").unwrap(), t).msg_id()
        );
        n.validate().unwrap();
    }

    /// r6: the console's local cadence may differ from the published runbook's, so no
    /// tick orders a post; step 7 decides from the revision the controller runs under.
    #[test]
    fn no_tick_orders_a_status_post() {
        let c = Seat::new("claude").unwrap();
        for h in 0..7 {
            let at = Utc.with_ymd_and_hms(2026, 12, 2, h, 0, 0).unwrap();
            let n = tick_note(&c, at);
            n.validate().unwrap();
            assert!(n.body.contains("run the tick checklist"), "{}", n.body);
            assert!(n.body.contains("Step 7 decides"), "{}", n.body);
            assert!(!n.body.contains("is due (OWN-1)") && !n.body.contains("Post it"));
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn slack_digest_batches_reports_decisions_and_open_p2_once() {
        use hgl_ai_owner::digest::{self, Digest};

        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.cfg.slack = Some(hgl_ai_config::slack::Slack {
            team: "TTEST".into(),
            channel: "CQA".into(),
            design_channel: None,
            status_channel: Some("CSTATUS".into()),
            user: "UTEST".into(),
            handle: "Owner".into(),
            api_base: Some("https://api.example.test".into()),
            permalink_origins: vec![".example.test".into()],
        });
        let subject = digest::subject("TTEST", "CSTATUS");
        let report = owner::status_post(
            &bus,
            &app.controller,
            "Landed repo#1. Running repo#2. Blocked on repo#3.",
        )
        .await
        .unwrap();
        owner::status_post(
            &bus,
            &Seat::new("other").unwrap(),
            "Not from the controller",
        )
        .await
        .unwrap();
        let watchdog = bus
            .publish_event(
                &owner::event::status_subject(),
                &serde_json::to_vec(&serde_json::json!({
                    "v": owner::EVENT_VERSION,
                    "sender": app.cfg.github.coord_seat,
                    "at": hgl_ai_proto::utc_now_stamp(),
                    "body": "Controller inbox overdue",
                    "inbox_watch": Utc::now(),
                }))
                .unwrap(),
                "inbox-watch-test",
            )
            .await
            .unwrap()
            .seq;
        for n in 0..6 {
            owner::status_post(&bus, &app.controller, &format!("Routine report {n}"))
                .await
                .unwrap();
        }
        let decision = format!("{} controller: Proceed", hgl_ai_proto::utc_now_stamp());
        owner::decision_append(&bus, &decision).await.unwrap();
        let ask = |title: &str, priority| owner::Ask {
            title: title.into(),
            priority,
            issue: None,
            context: "Private question context".into(),
            question: "What should happen?".into(),
            options: vec![],
            suggested: None,
        };
        let open = owner::ask(&bus, &app.controller, ask("Open", Priority::P2))
            .await
            .unwrap();
        let closed = owner::ask(&bus, &app.controller, ask("Withdrawn", Priority::P2))
            .await
            .unwrap();
        owner::withdraw(&bus, &app.controller, &closed, "superseded")
            .await
            .unwrap();
        owner::ask(&bus, &app.controller, ask("Interrupt", Priority::P1))
            .await
            .unwrap();
        let mut feed = bus
            .owner_feed(
                owner::FEED,
                vec![format!("{CONSOLE_PREFIX}.>"), format!("{OWNER_PREFIX}.>")],
            )
            .await
            .unwrap();
        for _ in 0..13 {
            fold_batch(&app, &bus, &mut feed, Duration::from_millis(500))
                .await
                .unwrap();
        }
        assert!(p2_batch(&app).is_none());
        let p1 = on_new_question(&app, &q("q-00000001", Priority::P1)).unwrap();
        assert!(matches!(p1.priority, NPriority::Urgent));

        // The previous console may already have queued this question for notification.
        app.pending_p2
            .lock()
            .unwrap()
            .push((open.clone(), "Open".into()));
        assert!(!p2_round(&app, Some(&bus)).await);
        let through = DateTime::from_timestamp(Utc::now().timestamp() + 2, 0).unwrap();
        let (first, second) = tokio::join!(
            crate::digest::round(&app, &bus, &subject, through),
            crate::digest::round(&app, &bus, &subject, through),
        );
        assert_ne!(
            first.unwrap(),
            second.unwrap(),
            "one digest wins the compare-and-append"
        );
        assert!(p2_batch(&app).is_none());
        let stored = bus.owner_event_last(&subject).await.unwrap().unwrap();
        let batch: Digest = serde_json::from_slice(&stored.payload).unwrap();
        assert_eq!(batch.since, Some((through - P2_BATCH).timestamp()));
        assert_eq!(batch.through, through.timestamp());
        assert_eq!(batch.reports.len(), 6);
        assert_eq!(batch.more_reports, 2);
        assert_eq!(batch.reports[0].seq, watchdog);
        assert!(batch.reports.iter().all(|r| r.seq > report));
        assert!(batch.decisions.is_empty());
        assert_eq!(batch.questions.len(), 1);
        assert_eq!(batch.questions[0].id, open);
        assert_eq!(batch.questions[0].title, "Open");
        assert!(
            !String::from_utf8(stored.payload)
                .unwrap()
                .contains("Private question context")
        );

        // Standalone log lines have no structured answer to share with Slack.
        let late = "20261127T000000Z controller: Late ruling";
        owner::decision_append(&bus, late).await.unwrap();
        assert!(
            !crate::digest::round(&app, &bus, &subject, through + P2_BATCH)
                .await
                .unwrap()
        );
        assert_eq!(
            bus.owner_event_last(&subject).await.unwrap().unwrap().seq,
            stored.seq
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn slack_digest_redacts_console_answer_sign_in() {
        use hgl_ai_owner::digest::{self, Decision, Digest};

        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let mut feed = feed(&bus).await;
        let mut expected = Vec::new();
        let mut emails = Vec::new();
        for issue in ["alpha#7 trial run", "alpha#7 (x): trial run"] {
            for (email, handle) in [
                ("signed-owner@example.com", Some("This Dude")),
                ("unsigned-owner@example.com", None),
            ] {
                let mut ask = question("Choose", "Which?".into(), "Use the first rule".into());
                ask.issue = Some(issue.into());
                let id = owner::ask(&bus, &app.controller, ask).await.unwrap();
                fold_to(&app, &bus, &mut feed, &id, 0).await;
                let answer = owner::owner_event(
                    &bus,
                    &app.controller,
                    &id,
                    email,
                    handle,
                    owner::Body::Answer {
                        choice: owner::Choice::Other,
                        option: None,
                        text: "Use the second rule [approved]".into(),
                        note: String::new(),
                    },
                )
                .await
                .unwrap();
                fold_to(&app, &bus, &mut feed, &id, answer).await;
                let thread = owner::show(&bus, &id).await.unwrap().unwrap();
                expected.push(Decision {
                    thread: id.clone(),
                    preview: format!(
                        "{} {id} {issue} {}: other: Use the second rule [approved]",
                        thread.answer.unwrap().at,
                        handle.unwrap_or("owner")
                    ),
                });
                emails.push(email);
            }
        }

        let log = owner::decisions_tail(&bus, emails.len()).await.unwrap();
        assert_eq!(log.len(), emails.len());
        let subject = digest::subject("TTEST", "CSTATUS");
        let through = DateTime::from_timestamp(Utc::now().timestamp() + 2, 0).unwrap();
        let legacy = serde_json::json!({
            "v": 1, "through": (through - P2_BATCH).timestamp(), "decisions": log,
        });
        bus.publish_event_after(&subject, &serde_json::to_vec(&legacy).unwrap(), 0)
            .await
            .unwrap();
        assert!(
            crate::digest::round(&app, &bus, &subject, through)
                .await
                .unwrap()
        );
        let stored = bus.owner_event_last(&subject).await.unwrap().unwrap();
        let payload = String::from_utf8(stored.payload).unwrap();
        for (line, email) in log.iter().zip(emails) {
            assert!(line.contains(email));
            assert!(!payload.contains(email));
        }
        let batch: Digest = serde_json::from_str(&payload).unwrap();
        assert_eq!(batch.decisions, expected);
        assert!(
            !crate::digest::round(&app, &bus, &subject, through + P2_BATCH)
                .await
                .unwrap()
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn slack_digest_catches_up_to_open_p2_across_downtime() {
        use hgl_ai_owner::digest::{self, Digest};

        let Some((_srv, url, token)) = hub() else {
            eprintln!("skipped: nats-server is not on PATH");
            return;
        };
        let bus = Bus::connect_url(&url, Some(token)).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let first = app(dir.path());
        let subject = digest::subject("TTEST", "CSTATUS");
        let cutoff = DateTime::from_timestamp(Utc::now().timestamp() - 1, 0).unwrap();
        let ask = |title: &str| owner::Ask {
            title: title.into(),
            priority: Priority::P2,
            issue: None,
            context: String::new(),
            question: "What should happen?".into(),
            options: vec![],
            suggested: None,
        };

        let triage = Seat::new("triage").unwrap();
        let stale_open = owner::ask(&bus, &triage, ask("Open before downtime"))
            .await
            .unwrap();
        let mut feed = feed(&bus).await;
        fold_to(&first, &bus, &mut feed, &stale_open, 0).await;

        let migrated = owner::ask(&bus, &first.controller, ask("Already queued"))
            .await
            .unwrap();
        first
            .pending_p2
            .lock()
            .unwrap()
            .push((migrated.clone(), "Already queued".into()));
        assert!(
            !crate::digest::round(&first, &bus, &subject, cutoff)
                .await
                .unwrap()
        );
        let checkpoint = bus.owner_event_last(&subject).await.unwrap().unwrap();
        let empty: Digest = serde_json::from_slice(&checkpoint.payload).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.through, cutoff.timestamp());
        assert!(p2_batch(&first).is_none());
        drop(first);

        let queued_during_downtime = owner::ask(&bus, &triage, ask("While down")).await.unwrap();
        let never_indexed = owner::ask(&bus, &triage, ask("Asked and withdrawn while down"))
            .await
            .unwrap();
        owner::withdraw(&bus, &triage, &never_indexed, "superseded")
            .await
            .unwrap();
        owner::withdraw(&bus, &triage, &stale_open, "superseded")
            .await
            .unwrap();
        assert!(owner::show(&bus, &never_indexed).await.unwrap().is_none());
        assert!(
            owner::show(&bus, &stale_open)
                .await
                .unwrap()
                .unwrap()
                .is_open()
        );

        let restarted = app(dir.path());
        let next = cutoff + P2_BATCH * 3;
        assert!(
            crate::digest::round(&restarted, &bus, &subject, next)
                .await
                .unwrap()
        );
        let message = bus.owner_event_last(&subject).await.unwrap().unwrap();
        let batch: Digest = serde_json::from_slice(&message.payload).unwrap();
        let ids: std::collections::BTreeSet<_> = batch
            .questions
            .into_iter()
            .map(|question| question.id)
            .collect();
        assert_eq!(
            ids,
            [migrated, queued_during_downtime].into_iter().collect()
        );
        assert!(
            !crate::digest::round(&restarted, &bus, &subject, next + P2_BATCH)
                .await
                .unwrap()
        );
    }
}

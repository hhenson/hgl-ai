//! The Slack adapter (docs/owner.md). The hub keeps the event log,
//! delivery state, and thread mappings for questions and conversations.

mod digest;
mod interaction;
mod retry;
mod web;

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::{DateTime, Utc};
use futures::{SinkExt as _, StreamExt as _};
use hgl_ai_bus::upgrade::{until_stopped, work};
use hgl_ai_bus::{Bus, BusError, Credential, StreamMsg};
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_config::slack::{APP_TOKEN_FILE, BOT_TOKEN_FILE, Slack};
use hgl_ai_owner::{Body, Event, Origin, Thread, ThreadState, event, fold};
use hgl_ai_proto::{
    CONSOLE_PREFIX, OWNER, OWNER_PREFIX, SLACK_FEED, SLACK_OWNER_FILTER, Seat, utc_stamp,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::{Instant, sleep, timeout};
use tokio_websockets::Message;

use retry::{Backoff, RetryAfter};
use web::{ApiError, Bot, Marker, Web};

const FEED_POLL: Duration = Duration::from_secs(5);
const HEALTHY: Duration = Duration::from_secs(60);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(45);
const RETRY_AFTER: i64 = 30;
const CLOCK_SKEW: i64 = 5 * 60;
const SLACK_TEXT_LIMIT: usize = 40_000;

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "type")]
    kind: String,
    envelope_id: Option<String>,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    accepts_response_payload: bool,
}

#[derive(Deserialize)]
struct Callback {
    #[serde(rename = "type")]
    kind: String,
    team_id: Option<String>,
    event: Option<Incoming>,
}

#[derive(Deserialize)]
struct Incoming {
    #[serde(rename = "type")]
    kind: String,
    team: Option<String>,
    user_team: Option<String>,
    source_team: Option<String>,
    channel: Option<String>,
    channel_type: Option<String>,
    user: Option<String>,
    bot_id: Option<String>,
    bot_profile: Option<serde_json::Value>,
    app_id: Option<String>,
    subtype: Option<String>,
    #[serde(default)]
    hidden: bool,
    ts: Option<String>,
    thread_ts: Option<String>,
    text: Option<String>,
}

struct Reply {
    channel: String,
    parent: String,
    ts: String,
    at: DateTime<Utc>,
    text: String,
}

fn owner_reply(env: &Envelope, cfg: &Slack, bot: &Bot) -> Option<Reply> {
    let msg = owner_message(env, cfg, bot)?;
    if msg.kind != "message" || msg.channel_type.as_deref() != Some("group") {
        return None;
    }
    let parent = msg.thread_ts?;
    let root = slack_timestamp(&parent)?;
    let ts = msg.ts?;
    let at = slack_timestamp(&ts)?;
    let text = msg.text?;
    (at > root && valid_text(&text)).then_some(Reply {
        channel: msg.channel?,
        parent,
        ts,
        at,
        text,
    })
}

struct Topic {
    channel: String,
    ts: String,
    at: DateTime<Utc>,
    body: Body,
}

fn conversation_id(team: &str, channel: &str, ts: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let hash = Sha256::digest(format!("{team}:{channel}:{ts}"));
    format!("c-{}", hex::encode(&hash[..4]))
}

fn owner_topic(envelope: &Envelope, cfg: &Slack, bot: &Bot) -> Option<Topic> {
    let msg = owner_message(envelope, cfg, bot).filter(|msg| {
        msg.kind == "app_mention"
            && msg.thread_ts.is_none()
            && msg
                .channel_type
                .as_deref()
                .is_none_or(|kind| kind == "group")
    })?;
    let ts = msg.ts?;
    let at = slack_timestamp(&ts)?;
    let mention = format!("<@{}>", bot.user_id);
    let text = msg
        .text
        .as_deref()
        .and_then(|text| text.trim().strip_prefix(&mention))
        .map(str::trim)
        .filter(|text| valid_text(text))?;
    let (title, body) = text.split_once('\n').unwrap_or((text, text));
    if title.trim().is_empty() || title.trim().len() > 200 || body.trim().is_empty() {
        return None;
    }
    let channel = msg.channel?;
    let seat = if cfg.design_channel.as_ref() == Some(&channel) {
        Some(Seat::new("architect").expect("valid seat"))
    } else {
        None
    };
    Some(Topic {
        channel,
        ts,
        at,
        body: Body::Start {
            seat,
            title: title.trim().into(),
            issue: None,
            body: body.trim().into(),
        },
    })
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= SLACK_TEXT_LIMIT
}

fn owner_message(env: &Envelope, cfg: &Slack, bot: &Bot) -> Option<Incoming> {
    let payload = Callback::deserialize(&env.payload).ok()?;
    let msg = payload.event?;
    if env.kind != "events_api"
        || payload.kind != "event_callback"
        || payload.team_id.as_deref() != Some(cfg.team.as_str())
        || !msg
            .channel
            .as_deref()
            .is_some_and(|channel| cfg.owner_channel(channel))
        || msg.user.as_deref() != Some(cfg.user.as_str())
        || cfg.user == bot.user_id
        || [&msg.team, &msg.user_team, &msg.source_team]
            .into_iter()
            .flatten()
            .any(|team| team != &cfg.team)
        || msg.bot_id.is_some()
        || msg.bot_profile.is_some()
        || msg.app_id.is_some()
        || msg.subtype.is_some()
        || msg.hidden
    {
        return None;
    }
    Some(msg)
}

fn slack_timestamp(s: &str) -> Option<DateTime<Utc>> {
    let (seconds, micros) = s.split_once('.')?;
    if seconds.len() != 10
        || micros.len() != 6
        || !seconds
            .bytes()
            .chain(micros.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    DateTime::from_timestamp(seconds.parse().ok()?, micros.parse::<u32>().ok()? * 1000)
}

fn timestamp_key(ts: &str) -> String {
    ts.replace('.', "_")
}

fn secret(dir: &Path, name: &str, prefix: &str) -> Result<String> {
    let path = dir.join(name);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {name}"))?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid reads the calling process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_file() && metadata.mode() & 0o7777 == 0o600 && metadata.uid() == uid,
        "{name} must be a regular mode-0600 file owned by the server user"
    );
    let mut token = String::new();
    file.take(4097)
        .read_to_string(&mut token)
        .with_context(|| format!("reading {name}"))?;
    let value = token.trim();
    ensure!(
        token.len() <= 4096
            && value.starts_with(prefix)
            && value.len() > prefix.len()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "{name} does not contain a valid Slack token"
    );
    Ok(value.to_owned())
}

/// Run the Slack service. Tokens are read once and a service restart reloads them.
/// Serve until `stop` resolves (hgl-ai#1136: the binary was replaced); then return once
/// the deliveries and owner actions in progress are acknowledged.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    hub_url: &str,
    credential: Credential,
    cfg: Slack,
    controller: Seat,
    console_origin: &str,
    timezone: OwnerTimeZone,
    secret_dir: &Path,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    cfg.validate().map_err(anyhow::Error::msg)?;
    let api_base = cfg.api_base.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "missing [slack] api_base: a deployment value the adapter needs; \
             add it to the configuration (examples/hgl-host.toml); \
             `hgl-ai doctor` and `hgl-ai config check` report it"
        )
    })?;
    let app = secret(secret_dir, APP_TOKEN_FILE, "xapp-")?;
    let bot = secret(secret_dir, BOT_TOKEN_FILE, "xoxb-")?;
    let web = Web::new(
        api_base.trim_end_matches('/').into(),
        cfg.permalink_origins.clone(),
        app,
        bot,
    )?;
    let mut stop = std::pin::pin!(stop);
    let mut hub_retry = Backoff::default();
    let connect = async {
        loop {
            match Bus::connect_with(hub_url, Some(credential.clone())).await {
                Ok(bus) => break bus,
                Err(e) => {
                    pause(
                        &mut hub_retry,
                        Some(e.into()),
                        "connecting the Slack adapter to the hub",
                    )
                    .await
                }
            }
        }
    };
    // Nothing is in progress before the adapter starts: a stop ends the startup at once.
    let bus = tokio::select! {
        bus = connect => bus,
        () = &mut stop => return Ok(()),
    };
    let mut slack_retry = Backoff::default();
    let start = async {
        loop {
            match Adapter::new(
                &bus,
                cfg.clone(),
                controller.clone(),
                console_origin.into(),
                timezone,
                web.clone(),
            )
            .await
            {
                Ok(adapter) => {
                    break adapter;
                }
                Err(e) => {
                    let delay = startup_failure(&bus, &mut slack_retry, &e).await;
                    sleep(delay).await;
                }
            }
        }
    };
    let adapter = tokio::select! {
        adapter = start => adapter,
        () = &mut stop => return Ok(()),
    };
    let serving = async {
        tokio::join!(
            adapter.outbound_loop(None),
            adapter.socket_loop(),
            adapter.status_loop()
        )
    };
    Box::pin(until_stopped(work(), serving, stop)).await;
    Ok(())
}

// The API layer sanitizes its errors before they reach this point. Keep the
// original error for Retry-After while recording the same chain that is logged.
async fn startup_failure(bus: &Bus, retries: &mut Backoff, error: &anyhow::Error) -> Duration {
    let delay = retries.delay(Some(error));
    let message = format!("{error:#}");
    tracing::warn!(?delay, "Slack adapter startup: {message}");
    let _ = record_startup(bus, Some(message)).await;
    delay
}

async fn record_startup(bus: &Bus, error: Option<String>) -> bool {
    let value = error.as_deref().unwrap_or("ok");
    if let Err(error) = bus.state_put(hgl_ai_proto::SLACK_STARTUP_KEY, value).await {
        tracing::warn!("could not write Slack startup status to the hub: {error}");
        return false;
    }
    true
}

// A refused or temporarily unavailable status write must not stall the adapter.
async fn clear_startup(bus: &Bus) {
    let mut retry = Backoff::default();
    while !record_startup(bus, None).await {
        sleep(retry.delay(None)).await;
    }
}

fn retry_delay(retries: &mut Backoff, error: Option<anyhow::Error>, operation: &str) -> Duration {
    let delay = retries.delay(error.as_ref());
    if let Some(error) = error {
        tracing::warn!(?delay, "{operation}: {error}");
    }
    delay
}

async fn pause(retries: &mut Backoff, error: Option<anyhow::Error>, operation: &str) {
    sleep(retry_delay(retries, error, operation)).await;
}

struct Adapter<'a> {
    bus: &'a Bus,
    cfg: Slack,
    controller: Seat,
    console_origin: String,
    timezone: OwnerTimeZone,
    bot: Bot,
    web: Web,
}

struct Post<'a> {
    channel: &'a str,
    parent: Option<&'a str>,
    text: &'a str,
    blocks: &'a [Value],
    /// Posted without blocks when Slack permanently refuses the blocks.
    fallback: &'a str,
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    event: String,
    started: i64,
    attempted: i64,
    ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opening_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    // Older receipts were all for the configured Q&A channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
}

impl Delivery {
    fn pending(event: &str, opening_seq: Option<u64>) -> Self {
        let now = Utc::now().timestamp();
        Self {
            event: event.into(),
            started: now,
            attempted: now,
            ts: None,
            opening_seq,
            parent: None,
            channel: None,
        }
    }

    fn owner_channel<'a>(&'a self, cfg: &'a Slack) -> Option<&'a str> {
        let channel = self.channel.as_deref().unwrap_or(&cfg.channel);
        cfg.owner_channel(channel).then_some(channel)
    }

    fn thread_ts(&self) -> Option<&str> {
        self.parent.as_deref().or(self.ts.as_deref())
    }

    fn wait_for_recovery(&self) -> Result<()> {
        let seconds = (self.attempted + RETRY_AFTER - Utc::now().timestamp()).clamp(0, RETRY_AFTER);
        if seconds > 0 {
            return Err(RetryAfter(Duration::from_secs(seconds as u64)).into());
        }
        Ok(())
    }
}

impl<'a> Adapter<'a> {
    async fn new(
        bus: &'a Bus,
        cfg: Slack,
        controller: Seat,
        console_origin: String,
        timezone: OwnerTimeZone,
        web: Web,
    ) -> Result<Self> {
        cfg.validate().map_err(anyhow::Error::msg)?;
        let bot = web.identify().await?;
        ensure!(
            bot.team_id == cfg.team,
            "the Slack bot token belongs to a different workspace"
        );
        ensure!(
            bot.user_id != cfg.user,
            "the Slack owner must be a human account"
        );
        web.verify_channel(&cfg.channel).await?;
        if let Some(channel) = &cfg.design_channel {
            web.verify_channel(channel)
                .await
                .context("checking [slack] design_channel")?;
        }
        Ok(Self {
            bus,
            cfg,
            controller,
            console_origin,
            timezone,
            bot,
            web,
        })
    }

    fn key(&self, kind: &str, id: &str) -> String {
        format!("{}.{}.{kind}.{id}", self.cfg.team, self.cfg.channel)
    }

    fn thread_key(&self, channel: &str, ts: &str) -> String {
        format!("{}.{channel}.thread.{}", self.cfg.team, timestamp_key(ts))
    }

    async fn thread_for(&self, channel: &str, parent: &str) -> Result<Option<String>> {
        let key = self.thread_key(channel, parent);
        if let Some((id, _)) = self.bus.slack_get::<String>(&key).await? {
            return Ok(Some(id));
        }
        // A native root can be durable before its reverse mapping is saved.
        let id = conversation_id(&self.cfg.team, channel, parent);
        let subject = event::slack_subject(
            &id,
            &self.cfg.team,
            channel,
            &format!("start_{}", timestamp_key(parent)),
        );
        if self.bus.owner_event_last(&subject).await?.is_some() {
            return Ok(Some(id));
        }
        // A reply can arrive after Slack accepted a post but before we saved its ts.
        let Some(post) = self.web.message_at(channel, None, parent).await? else {
            return Ok(None);
        };
        let Some(marker) = post.marker(&self.bot) else {
            return Ok(None);
        };
        if hgl_ai_owner::check_id(&marker.question).is_err() {
            return Ok(None);
        }
        let delivery = self
            .bus
            .slack_get::<Delivery>(&self.root_key(&marker.question))
            .await?;
        Ok(delivery
            .filter(|(record, _)| {
                record.owner_channel(&self.cfg) == Some(channel)
                    && record.event == marker.event
                    && record.ts.as_deref().is_none_or(|ts| ts == parent)
            })
            .map(|_| marker.question))
    }

    async fn ingest_event(&self, envelope: &Envelope) -> Result<()> {
        let Some(reply) = owner_reply(envelope, &self.cfg, &self.bot) else {
            return self.ingest_start(envelope).await;
        };
        let Some(id) = self.thread_for(&reply.channel, &reply.parent).await? else {
            return Ok(());
        };
        self.publish_action(
            &reply.channel,
            &id,
            &timestamp_key(&reply.ts),
            reply.at,
            Body::OwnerMessage { body: reply.text },
        )
        .await?;
        Ok(())
    }

    async fn ingest_start(&self, envelope: &Envelope) -> Result<()> {
        let Some(Topic {
            channel,
            ts,
            at,
            body,
        }) = owner_topic(envelope, &self.cfg, &self.bot)
        else {
            return Ok(());
        };
        let id = conversation_id(&self.cfg.team, &channel, &ts);
        let key = format!("start_{}", timestamp_key(&ts));
        self.publish_action(&channel, &id, &key, at, body).await?;
        Ok(())
    }

    async fn publish_action(
        &self,
        channel: &str,
        id: &str,
        key: &str,
        at: DateTime<Utc>,
        body: Body,
    ) -> Result<bool> {
        let subject = event::slack_subject(id, &self.cfg.team, channel, key);
        let event = Event {
            v: event::EVENT_VERSION,
            id: id.into(),
            sender: OWNER.into(),
            user: Some(format!("slack:{}:{}", self.cfg.team, self.cfg.user)),
            handle: Some(self.cfg.handle.clone()),
            at: utc_stamp(at),
            body,
        };
        if matches!(event.body, Body::Start { .. }) {
            if !fold(None, &subject, 1, &event, &self.controller)
                .is_ok_and(|(_, effects)| effects.oversize.is_none())
            {
                return Ok(false);
            }
        } else if !matches!(event.body, Body::OwnerMessage { .. }) {
            let Some((root, _)) = self.bus.slack_get::<Delivery>(&self.root_key(id)).await? else {
                return Ok(false);
            };
            if root.owner_channel(&self.cfg) != Some(channel) {
                return Ok(false);
            }
            let opening = self.opening(&root).await?;
            let Ok((_, effects)) = fold(
                Some(&opening),
                &subject,
                opening.seq + 1,
                &event,
                &self.controller,
            ) else {
                return Ok(false);
            };
            if effects.oversize.is_some() {
                return Ok(false);
            }
            if self
                .bus
                .slack_get::<Delivery>(&self.key("state", id))
                .await?
                .is_some_and(|(edit, _)| edit.event != delivery_id(&event, &subject))
            {
                return Ok(false);
            }
        }
        self.bus
            .publish_slack_event(&subject, &serde_json::to_vec(&event)?)
            .await?;
        Ok(true)
    }

    async fn socket_loop(&self) {
        self.socket_loop_with_sleep(sleep).await;
    }

    async fn socket_loop_with_sleep<F, Fut>(&self, mut wait: F)
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (connected, ready) = tokio::sync::oneshot::channel();
        let status = async {
            if ready.await.is_ok() {
                clear_startup(self.bus).await;
            }
        };
        let sessions = async {
            let mut connected = Some(connected);
            let mut retries = Backoff::default();
            loop {
                let started = Instant::now();
                let result = self.socket_session(&mut connected).await;
                if started.elapsed() >= HEALTHY {
                    retries = Backoff::default();
                }
                let delay = match result {
                    Err(error) if connected.is_some() => {
                        startup_failure(self.bus, &mut retries, &error).await
                    }
                    result => retry_delay(&mut retries, result.err(), "Slack Socket Mode"),
                };
                wait(delay).await;
            }
        };
        tokio::join!(sessions, status);
    }

    async fn socket_session(
        &self,
        connected: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<()> {
        let mut socket = self.web.socket().await?;
        if let Some(connected) = connected.take() {
            let _ = connected.send(());
        }
        while let Some(frame) = timeout(Duration::from_secs(120), socket.next())
            .await
            .context("Slack Socket Mode went quiet")?
        {
            let frame = frame.map_err(|_| anyhow!("Slack Socket Mode receive failed"))?;
            if frame.is_close() {
                break;
            }
            let Some(text) = frame.as_text() else {
                continue;
            };
            let envelope: Envelope = match serde_json::from_str(text) {
                Ok(e) => e,
                Err(_) => {
                    tracing::warn!("unreadable Slack envelope");
                    continue;
                }
            };
            if envelope.kind == "disconnect" {
                break;
            }
            let Some(id) = &envelope.envelope_id else {
                continue;
            };
            // Saved and acknowledged before a stop (hgl-ai#1136); Slack retries an
            // envelope the process stopped before.
            let _unit = work().unit().await;
            let handled = match envelope.kind.as_str() {
                "events_api" => self.ingest_event(&envelope).await.map(|()| None),
                "interactive" => self.ingest_interaction(&envelope.payload).await,
                _ => Ok(None),
            };
            let payload = match handled {
                Ok(payload) => payload,
                Err(e) => {
                    // Slack retries an unacknowledged envelope.
                    tracing::warn!("saving Slack owner action: {e}");
                    continue;
                }
            };
            let mut ack = serde_json::json!({ "envelope_id": id });
            if envelope.accepts_response_payload
                && let Some(payload) = payload
            {
                ack["payload"] = payload;
            }
            socket
                .send(Message::text(ack.to_string()))
                .await
                .map_err(|_| anyhow!("Slack Socket Mode acknowledgement failed"))?;
        }
        Ok(())
    }

    async fn outbound_loop(&self, status_channel: Option<&str>) {
        let mut retries = Backoff::default();
        loop {
            let started = Instant::now();
            let result = self.drain_feed(status_channel).await;
            if started.elapsed() >= HEALTHY {
                retries = Backoff::default();
            }
            pause(&mut retries, result.err(), "Slack owner feed").await;
        }
    }

    async fn drain_feed(&self, status_channel: Option<&str>) -> Result<()> {
        let mut feed = match status_channel {
            Some(channel) => self.open_status_feed(channel).await?,
            None => self.open_feed().await?,
        };
        let mut retries = Backoff::default();
        loop {
            let Some(message) = feed.next(FEED_POLL).await? else {
                continue;
            };
            // A delivery and its acknowledgement finish before a stop (hgl-ai#1136); a
            // message taken but not started is redelivered to the next process.
            let unit = work().unit().await;
            let deliver = async {
                match status_channel {
                    Some(channel) => self.deliver_digest(channel, &message).await,
                    None => self.deliver(&message).await,
                }
            };
            let delivery = timeout(DELIVERY_TIMEOUT, deliver)
                .await
                .context("Slack delivery timed out")
                .and_then(|result| result);
            if let Err(error) = delivery {
                if ApiError::permanent(&error) {
                    tracing::error!(
                        seq = message.seq,
                        "Slack delivery refused permanently; acknowledging: {error}"
                    );
                    message.ack().await?;
                    retries = Backoff::default();
                } else {
                    let delay = retries.delay(Some(&error));
                    tracing::warn!(seq = message.seq, ?delay, "Slack delivery pending: {error}");
                    message.nak(delay).await?;
                    drop(unit);
                    sleep(delay).await;
                }
            } else {
                message.ack().await?;
                retries = Backoff::default();
            }
        }
    }

    async fn open_feed(&self) -> Result<hgl_ai_bus::Feed> {
        Ok(self
            .bus
            .owner_feed(
                SLACK_FEED,
                vec![
                    format!("{CONSOLE_PREFIX}.thread.*"),
                    format!("{OWNER_PREFIX}.thread.*"),
                    SLACK_OWNER_FILTER.into(),
                ],
            )
            .await?)
    }

    async fn deliver(&self, message: &StreamMsg) -> Result<()> {
        let Ok(ev) = serde_json::from_slice::<Event>(&message.payload) else {
            return Ok(());
        };
        if event::validate_event(&message.subject, &ev).is_err() {
            return Ok(());
        }
        let root_key = self.root_key(&ev.id);
        let event_id = delivery_id(&ev, &message.subject);
        let from_slack = ev.subject() != message.subject;
        let source = match (from_slack, ev.body.origin()) {
            (true, _) => "Slack",
            (false, Origin::Owner) => "Console",
            (false, Origin::Agent) => "hgl-ai",
        };
        let link = format!("{}/t/{}", self.console_origin, ev.id);
        let marker = Marker {
            event: event_id.clone(),
            question: ev.id.clone(),
            state_event: None,
        };
        match &ev.body {
            Body::Ask(_) | Body::Start { .. } => {
                let Ok((thread, _)) =
                    fold(None, &message.subject, message.seq, &ev, &self.controller)
                else {
                    return Ok(());
                };
                let (channel, parent) = match event::slack_source(&message.subject) {
                    Some((team, channel, key)) => {
                        if team != self.cfg.team || !self.cfg.owner_channel(channel) {
                            return Ok(());
                        }
                        let Some(parent) = key
                            .strip_prefix("start_")
                            .map(|ts| ts.replace('_', "."))
                            .filter(|ts| slack_timestamp(ts).is_some())
                        else {
                            return Ok(());
                        };
                        (channel, Some(parent))
                    }
                    None => (self.cfg.channel.as_str(), None),
                };
                let text = root_text(&thread, parent.is_none());
                let fallback = format!("{text}\n\n{link}");
                let mut blocks = interaction::root_blocks(&thread, &text);
                blocks.push(interaction::console_link(&link));
                let ts = self
                    .post_once(
                        &root_key,
                        marker,
                        Post {
                            channel,
                            parent: parent.as_deref(),
                            text: &text,
                            blocks: &blocks,
                            fallback: &fallback,
                        },
                        Some(message.seq),
                    )
                    .await?;
                self.map_thread(channel, &ev.id, &ts).await?;
                let parent = parent.as_deref().unwrap_or(&ts);
                self.map_thread(channel, &ev.id, parent).await?;
                self.store_link(channel, &ev.id, parent).await?;
            }
            Body::Message { body } | Body::OwnerMessage { body }
                if !from_slack && !body.trim().is_empty() =>
            {
                let Some((root, _)) = self.bus.slack_get::<Delivery>(&root_key).await? else {
                    return Ok(());
                };
                let Some(channel) = root.owner_channel(&self.cfg) else {
                    return Ok(());
                };
                let parent = root
                    .thread_ts()
                    .context("the Slack thread is still pending")?;
                let who = ev.handle.as_deref().unwrap_or(&ev.sender);
                let text = format!("{who} · {source}\n{body}");
                let fallback = format!("{text}\n\n{link}");
                let mut blocks = interaction::text_blocks(&text);
                blocks.push(interaction::console_link(&link));
                let key = self.key("out", &event_id);
                self.post_once(
                    &key,
                    marker,
                    Post {
                        channel,
                        parent: Some(parent),
                        text: &text,
                        blocks: &blocks,
                        fallback: &fallback,
                    },
                    None,
                )
                .await?;
            }
            Body::Answer { .. } | Body::Close | Body::Withdraw { .. } => {
                self.edit_state(message, &ev, &event_id, &link, source)
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    fn root_key(&self, id: &str) -> String {
        self.key("question", id)
    }

    async fn store_link(&self, channel: &str, id: &str, ts: &str) -> Result<()> {
        let key = self.cfg.link_key(id);
        if self.bus.slack_get::<String>(&key).await?.is_none() {
            let link = self.web.permalink(channel, ts).await?;
            match self.bus.slack_put(&key, &link, 0).await {
                Ok(_) | Err(BusError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    async fn opening(&self, root: &Delivery) -> Result<Thread> {
        let seq = root
            .opening_seq
            .context("the Slack thread has no opening event")?;
        let message = self.bus.owner_event_at(seq).await?;
        let ev: Event = serde_json::from_slice(&message.payload)?;
        ensure!(
            delivery_id(&ev, &message.subject) == root.event,
            "the Slack thread points to the wrong opening event"
        );
        Ok(fold(None, &message.subject, seq, &ev, &self.controller)?.0)
    }

    async fn edit_state(
        &self,
        message: &StreamMsg,
        ev: &Event,
        event_id: &str,
        link: &str,
        source: &str,
    ) -> Result<()> {
        let key = self.key("state", &ev.id);
        let prior = self.bus.slack_get::<Delivery>(&key).await?;
        if prior
            .as_ref()
            .is_some_and(|(edit, _)| edit.ts.is_some() || edit.event != event_id)
        {
            return Ok(());
        }
        let Some((root, _)) = self
            .bus
            .slack_get::<Delivery>(&self.root_key(&ev.id))
            .await?
        else {
            return Ok(());
        };
        let Some(channel) = root.owner_channel(&self.cfg) else {
            return Ok(());
        };
        let ts = root
            .ts
            .as_deref()
            .context("the Slack thread is still pending")?;
        let opening = self.opening(&root).await?;
        let Ok((thread, _)) = fold(
            Some(&opening),
            &message.subject,
            message.seq,
            ev,
            &self.controller,
        ) else {
            return Ok(());
        };
        let (mut edit, revision) = if let Some((edit, revision)) = prior {
            edit.wait_for_recovery()?;
            let posted = self
                .web
                .message_at(channel, root.parent.as_deref(), ts)
                .await?;
            if posted
                .and_then(|post| post.marker(&self.bot))
                .is_some_and(|marker| {
                    marker.event == root.event && marker.state_event.as_deref() == Some(event_id)
                })
            {
                self.record_post(&key, revision, edit, ts.into()).await?;
                return Ok(());
            }
            (edit, revision)
        } else {
            (Delivery::pending(event_id, None), 0)
        };
        edit.attempted = Utc::now().timestamp();
        let claim = self.bus.slack_put(&key, &edit, revision).await?;
        let marker = Marker {
            event: root.event.clone(),
            question: ev.id.clone(),
            state_event: Some(event_id.into()),
        };
        let text = terminal_text(
            &opening,
            &thread,
            root.parent.is_none(),
            source,
            self.timezone,
        );
        let fallback = escaped_text(&format!("{text}\n\n{link}"), 4_000);
        let mut blocks = interaction::text_blocks(&text);
        blocks.push(interaction::console_link(link));
        let text = escaped_text(&text, 4_000);
        if let Err(error) = self
            .web
            .update(channel, ts, marker.clone(), &text, &blocks)
            .await
        {
            if !blocks.is_empty() && ApiError::permanent(&error) {
                tracing::error!(
                    "Slack refused the edit blocks permanently; updating text only: {error}"
                );
                self.web.update(channel, ts, marker, &fallback, &[]).await?;
            } else {
                return Err(error);
            }
        }
        self.record_post(&key, claim, edit, ts.into()).await?;
        Ok(())
    }

    async fn map_thread(&self, channel: &str, id: &str, ts: &str) -> Result<()> {
        let key = self.thread_key(channel, ts);
        match self.bus.slack_put(&key, &id, 0).await {
            Ok(_) => Ok(()),
            Err(BusError::Conflict { .. }) => {
                let route = self.bus.slack_get::<String>(&key).await?;
                ensure!(
                    route.is_some_and(|(stored, _)| stored == id),
                    "conflicting Slack thread mapping"
                );
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Post once with blocks. When Slack permanently refuses the blocks, log
    /// it once and post the text-only fallback so the feed is not blocked.
    async fn post_with_fallback(
        &self,
        channel: &str,
        parent: Option<&str>,
        marker: &Marker,
        text: &str,
        blocks: &[Value],
        fallback: &str,
    ) -> Result<String> {
        let result = self
            .web
            .post(
                channel,
                parent,
                marker.clone(),
                &escaped_text(text, SLACK_TEXT_LIMIT),
                blocks,
            )
            .await;
        match result {
            Err(error) if !blocks.is_empty() && ApiError::permanent(&error) => {
                tracing::error!(
                    "Slack refused the message blocks permanently; posting text only: {error}"
                );
                self.web
                    .post(
                        channel,
                        parent,
                        marker.clone(),
                        &escaped_text(fallback, SLACK_TEXT_LIMIT),
                        &[],
                    )
                    .await
            }
            result => result,
        }
    }

    async fn post_once(
        &self,
        key: &str,
        marker: Marker,
        post: Post<'_>,
        opening_seq: Option<u64>,
    ) -> Result<String> {
        let (mut delivery, revision) = match self.bus.slack_get::<Delivery>(key).await? {
            Some((delivery, revision)) => {
                if let Some(ts) = delivery.ts {
                    return Ok(ts);
                }
                ensure!(
                    delivery.event == marker.event,
                    "the original Slack post is still pending"
                );
                delivery.wait_for_recovery()?;
                let oldest = (delivery.started - CLOCK_SKEW).to_string();
                if let Some(ts) = self
                    .web
                    .find(post.channel, post.parent, &oldest, &marker.event, &self.bot)
                    .await?
                {
                    return self.record_post(key, revision, delivery, ts).await;
                }
                (delivery, revision)
            }
            None => (Delivery::pending(&marker.event, opening_seq), 0),
        };
        delivery.attempted = Utc::now().timestamp();
        delivery.channel = Some(post.channel.into());
        delivery.parent = post.parent.map(str::to_string);
        let claim = self.bus.slack_put(key, &delivery, revision).await?;
        let ts = self
            .post_with_fallback(
                post.channel,
                post.parent,
                &marker,
                post.text,
                post.blocks,
                post.fallback,
            )
            .await?;
        self.record_post(key, claim, delivery, ts).await
    }

    async fn record_post(
        &self,
        key: &str,
        revision: u64,
        mut delivery: Delivery,
        ts: String,
    ) -> Result<String> {
        delivery.ts = Some(ts.clone());
        self.bus.slack_put(key, &delivery, revision).await?;
        Ok(ts)
    }
}

fn root_text(thread: &Thread, include_opening_message: bool) -> String {
    let mut text = thread.id.clone();
    if let Some(priority) = thread.priority {
        text.push_str(&format!(" · {priority}"));
    }
    text.push_str(&format!(" · {}", thread.title));
    if let Some(issue) = &thread.issue {
        text.push_str(&format!(" ({issue})"));
    }
    if let Some(message) = thread.messages.first() {
        let who = message
            .handle
            .as_deref()
            .or(message.user.as_deref())
            .unwrap_or(&message.sender);
        text.push_str(&format!("\n\n{who} · {}", message.source()));
        if include_opening_message {
            text.push_str(&format!("\n{}", message.body));
        }
    } else {
        text.push_str(&format!("\n\n{}", thread.question));
    }
    for option in &thread.options {
        let suggested = if thread.suggested.as_deref() == Some(&option.label) {
            " (suggested)"
        } else {
            ""
        };
        text.push_str(&format!("\n{}{}  {}", option.label, suggested, option.line));
    }
    if !thread.context.trim().is_empty() {
        text.push_str(&format!("\n\n{}", thread.context));
    }
    text
}

fn terminal_text(
    opening: &Thread,
    thread: &Thread,
    include_opening_message: bool,
    source: &str,
    timezone: OwnerTimeZone,
) -> String {
    let state = match thread.state {
        ThreadState::Answered => "Answered",
        ThreadState::Closed => "Closed",
        ThreadState::Withdrawn => "Withdrawn",
        ThreadState::Open => "Open",
    };
    let detail = thread.answer.as_ref().map(|answer| {
        let who = answer.handle.as_deref().unwrap_or(&answer.user);
        format!(
            "{} [{who}, {}]",
            thread.answer_content(answer),
            timezone.stamp(&answer.at)
        )
    });
    let detail = detail
        .as_deref()
        .or_else(|| thread.messages.last().map(|m| m.body.as_str()));
    let mut text = root_text(opening, include_opening_message);
    if let Some(detail) = detail.filter(|detail| !detail.eq_ignore_ascii_case(state)) {
        text = format!("{detail}\n\n{text}");
    }
    format!("{state} · {source}\n\n{text}")
}

fn delivery_id(ev: &Event, subject: &str) -> String {
    let id = ev.msg_id();
    if ev.subject() == subject {
        id
    } else {
        let source = subject.rsplit('.').next().unwrap_or_default();
        format!("{id}-{source}")
    }
}

fn escaped_text(text: &str, limit: usize) -> String {
    const CLIPPED: &str = "\n… (full text in hgl-ai)";
    let mut escaped = String::new();
    for ch in text.chars() {
        let extra = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            _ => "",
        };
        if escaped.len() + ch.len_utf8().max(extra.len()) > limit - CLIPPED.len() {
            escaped.push_str(CLIPPED);
            break;
        }
        if extra.is_empty() {
            escaped.push(ch);
        } else {
            escaped.push_str(extra);
        }
    }
    escaped
}

#[cfg(test)]
mod tests;

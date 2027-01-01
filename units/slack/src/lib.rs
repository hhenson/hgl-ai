pub mod digest;
pub mod interaction;
pub mod model;
pub mod program;
pub mod retry;
mod rules;
pub mod schema;
pub mod service;
pub mod settings;
pub mod way;
pub mod web;

use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::future::Future;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::{DateTime, Utc};
use futures::stream::FuturesUnordered;
use futures::{SinkExt as _, StreamExt as _};
use hgl_ai_kit::hub::{Doc, Revisions};
use hgl_ai_kit::service::Quiesce;
use hgl_ai_kit::{Answer, Draft, Hub, HubError, Reply, Revision, State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};
use tokio_websockets::Message as WsMessage;

use crate::model::{
    Message as ThreadMessage, OPERATOR, OWNER, Thread, ThreadKind, ThreadState, check_id,
};
use crate::retry::{Backoff, RetryAfter};
use crate::rules::duration;
use crate::service::HealthState;
use crate::settings::{OwnerTimeZone, Slack};
use crate::web::{ApiError, Bot, Marker, Web};

pub const THREAD_PREFIX: &str = "doc.owner.thread.";
pub const RULES_DOC: &str = "doc.rules.rules";
pub const STARTUP_DOC: &str = "doc.slack.startup";

pub(crate) const HEALTHY: Duration = Duration::from_secs(60);
pub(crate) const DELIVERY_TIMEOUT: Duration = Duration::from_secs(45);
const RETRY_AFTER: i64 = 30;
const CLOCK_SKEW: i64 = 5 * 60;
pub(crate) const SLACK_TEXT_LIMIT: usize = 40_000;

/// Validate a consumed document against its contract schema and wire type.
pub fn read_document(contract: &str, value: &Value) -> std::result::Result<(), String> {
    if !schema::accepts(contract, value) {
        return Err(format!("not {contract}"));
    }
    match contract {
        "doc.owner.thread.v1" => serde_json::from_value::<Thread>(value.clone())
            .map(|_| ())
            .map_err(|e| format!("unreadable thread: {e}")),
        "doc.notifier.report.v1" => serde_json::from_value::<digest::Digest>(value.clone())
            .map(|_| ())
            .map_err(|e| format!("unreadable report: {e}")),
        "doc.rules.v2" => Ok(()),
        _ => Err(format!("unknown contract {contract}")),
    }
}

#[derive(Deserialize)]
pub(crate) struct Envelope {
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

pub(crate) struct ReplyMsg {
    pub channel: String,
    pub parent: String,
    pub ts: String,
    pub text: String,
}

pub(crate) fn owner_reply(
    env: &Envelope,
    cfg: &Slack,
    bot: &Bot,
    text_limit: usize,
) -> Option<ReplyMsg> {
    let msg = owner_message(env, cfg, bot)?;
    if msg.kind != "message" || msg.channel_type.as_deref() != Some("group") {
        return None;
    }
    let parent = msg.thread_ts?;
    let root = slack_timestamp(&parent)?;
    let ts = msg.ts?;
    let at = slack_timestamp(&ts)?;
    let text = msg.text?;
    (at > root && valid_text(&text, text_limit)).then_some(ReplyMsg {
        channel: msg.channel?,
        parent,
        ts,
        text,
    })
}

pub(crate) struct Topic {
    pub channel: String,
    pub ts: String,
    pub title: String,
    pub body: String,
    pub seat: Option<String>,
}

pub(crate) fn owner_topic(
    envelope: &Envelope,
    cfg: &Slack,
    bot: &Bot,
    text_limit: usize,
) -> Option<Topic> {
    let msg = owner_message(envelope, cfg, bot).filter(|msg| {
        msg.kind == "app_mention"
            && msg.thread_ts.is_none()
            && msg
                .channel_type
                .as_deref()
                .is_none_or(|kind| kind == "group")
    })?;
    let ts = msg.ts?;
    let _at = slack_timestamp(&ts)?;
    let mention = format!("<@{}>", bot.user_id);
    let text = msg
        .text
        .as_deref()
        .and_then(|text| text.trim().strip_prefix(&mention))
        .map(str::trim)
        .filter(|text| valid_text(text, text_limit))?;
    let (title, body) = text.split_once('\n').unwrap_or((text, text));
    if title.trim().is_empty() || title.trim().len() > 200 || body.trim().is_empty() {
        return None;
    }
    let channel = msg.channel?;
    let seat = if cfg.design_channel.as_ref() == Some(&channel) {
        Some("architect".to_owned())
    } else {
        None
    };
    Some(Topic {
        channel,
        ts,
        title: title.trim().into(),
        body: body.trim().into(),
        seat,
    })
}

fn valid_text(text: &str, text_limit: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= text_limit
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

pub(crate) fn slack_timestamp(s: &str) -> Option<DateTime<Utc>> {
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

pub(crate) fn timestamp_key(ts: &str) -> String {
    ts.replace('.', "_")
}

pub fn secret(dir: &Path, name: &str, prefix: &str) -> Result<String> {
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

// The API layer sanitizes its errors before they reach this point. Keep the
// original error for Retry-After while recording the same chain that is logged.
pub(crate) async fn startup_failure(
    hub: &dyn Hub,
    health: &HealthState,
    retries: &mut Backoff,
    error: &anyhow::Error,
    cap: Option<std::num::NonZeroU32>,
) -> Duration {
    let delay = retries.delay(Some(error), cap);
    let message = format!("{error:#}");
    tracing::warn!(?delay, "Slack adapter startup: {message}");
    health.set_startup_error(Some(message.clone()));
    let _ = record_startup(hub, Some(message)).await;
    delay
}

pub(crate) async fn record_startup(hub: &dyn Hub, error: Option<String>) -> bool {
    let value = Value::String(error.unwrap_or_else(|| "ok".into()));
    for _ in 0..4 {
        let rev = match hub.doc_get(STARTUP_DOC).await {
            Ok(Some(doc)) => doc.revision,
            Ok(None) => Revision(0),
            Err(error) => {
                tracing::warn!("could not write Slack startup status to the hub: {error}");
                return false;
            }
        };
        let write = if rev == Revision(0) {
            hub.doc_create(STARTUP_DOC, value.clone()).await
        } else {
            hub.doc_update(STARTUP_DOC, value.clone(), rev).await
        };
        match write {
            Ok(_) => return true,
            Err(HubError::Conflict { .. }) => continue,
            Err(error) => {
                tracing::warn!("could not write Slack startup status to the hub: {error}");
                return false;
            }
        }
    }
    tracing::warn!("could not write Slack startup status to the hub: repeated conflict");
    false
}

// A refused or temporarily unavailable status write must not stall the adapter.
pub(crate) async fn clear_startup(hub: &dyn Hub) {
    let mut retry = Backoff::default();
    while !record_startup(hub, None).await {
        sleep(retry.delay(None, None)).await;
    }
}

fn retry_delay(
    retries: &mut Backoff,
    error: Option<anyhow::Error>,
    operation: &str,
    cap: Option<std::num::NonZeroU32>,
) -> Duration {
    let delay = retries.delay(error.as_ref(), cap);
    if let Some(error) = error {
        tracing::warn!(?delay, "{operation}: {error}");
    }
    delay
}

pub(crate) async fn pause(
    web: &Web,
    retries: &mut Backoff,
    error: Option<anyhow::Error>,
    operation: &str,
) {
    let cap = web.operating().await.reconnect_cap;
    sleep(retry_delay(retries, error, operation, cap)).await;
}

pub(crate) enum ActionOutcome {
    Saved(Option<Value>),
    Refused,
}

pub struct Adapter {
    pub(crate) hub: Arc<dyn Hub>,
    pub(crate) cfg: Slack,
    pub(crate) console_origin: String,
    pub(crate) timezone: OwnerTimeZone,
    pub(crate) bot: Bot,
    pub(crate) web: Web,
    pub(crate) health: Arc<HealthState>,
    pub(crate) quiesce: Arc<Quiesce>,
}

pub(crate) struct Post<'a> {
    pub channel: &'a str,
    pub parent: Option<&'a str>,
    pub text: &'a str,
    pub blocks: &'a [Value],
    /// Posted without blocks when Slack permanently refuses the blocks.
    pub fallback: &'a str,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub event: String,
    pub started: i64,
    pub attempted: i64,
    pub ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    // Older receipts were all for the configured Q&A channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct NativeOrigin {
    channel: String,
    parent: String,
}

impl Delivery {
    fn pending(event: &str, now: i64) -> Self {
        Self {
            event: event.into(),
            started: now,
            attempted: now,
            ts: None,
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

    fn wait_for_recovery(&self, now: i64, retry_after: i64) -> Result<()> {
        let seconds = (self.attempted + retry_after - now).clamp(0, retry_after);
        if seconds > 0 {
            return Err(RetryAfter(Duration::from_secs(seconds as u64)).into());
        }
        Ok(())
    }
}

impl Adapter {
    pub async fn new(
        hub: Arc<dyn Hub>,
        cfg: Slack,
        web: Web,
        health: Arc<HealthState>,
    ) -> Result<Self> {
        cfg.validate().map_err(anyhow::Error::msg)?;
        let web = web.with_rules(hub.clone(), health.clone());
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
        let console_origin = cfg.console_origin();
        let timezone = cfg.timezone;
        Ok(Self {
            hub,
            cfg,
            console_origin,
            timezone,
            bot,
            web,
            health,
            quiesce: Arc::default(),
        })
    }

    pub(crate) fn record_refused(&self, doc: &str, refused: bool) {
        self.health.set_refused(doc, refused);
    }

    pub(crate) fn owner_user(&self) -> String {
        format!("slack:{}:{}", self.cfg.team, self.cfg.user)
    }

    pub(crate) fn key(&self, kind: &str, id: &str) -> String {
        format!(
            "doc.slack.{}.{}.{kind}.{id}",
            self.cfg.team, self.cfg.channel
        )
    }

    fn root_key(&self, id: &str) -> String {
        self.key("question", id)
    }

    fn origin_key(&self, id: &str) -> String {
        self.key("origin", id)
    }

    fn thread_key(&self, channel: &str, ts: &str) -> String {
        format!(
            "doc.slack.{}.{channel}.thread.{}",
            self.cfg.team,
            timestamp_key(ts)
        )
    }

    pub(crate) async fn doc_get<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<(T, Revision)>> {
        let Some(doc) = self.hub.doc_get(key).await? else {
            return Ok(None);
        };
        if doc.is_deleted() || doc.value.is_null() {
            return Ok(None);
        }
        let value = serde_json::from_value(doc.value)?;
        Ok(Some((value, doc.revision)))
    }

    async fn doc_put<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        revision: Revision,
    ) -> std::result::Result<Revision, HubError> {
        let encoded = serde_json::to_value(value).expect("serializable record");
        if revision == Revision(0) {
            self.hub.doc_create(key, encoded).await
        } else {
            self.hub.doc_update(key, encoded, revision).await
        }
    }

    pub(crate) async fn thread_for(&self, channel: &str, parent: &str) -> Result<Option<String>> {
        let key = self.thread_key(channel, parent);
        if let Some((id, _)) = self.doc_get::<String>(&key).await? {
            return Ok(Some(id));
        }
        // A reply can arrive after Slack accepted a post but before we saved its ts.
        let Some(post) = self.web.message_at(channel, None, parent).await? else {
            return Ok(None);
        };
        let Some(marker) = post.marker(&self.bot) else {
            return Ok(None);
        };
        if check_id(&marker.question).is_err() {
            return Ok(None);
        }
        let delivery = self
            .doc_get::<Delivery>(&self.root_key(&marker.question))
            .await?;
        Ok(delivery
            .filter(|(record, _)| {
                record.owner_channel(&self.cfg) == Some(channel)
                    && record.event == marker.event
                    && record.ts.as_deref().is_none_or(|ts| ts == parent)
            })
            .map(|_| marker.question))
    }

    async fn resolve_seat(&self, role: &str) -> String {
        if let Ok(Some(doc)) = self.hub.doc_get(RULES_DOC).await
            && schema::accepts("doc.rules.v2", &doc.value)
            && let Some(rows) = doc.value["seat"].as_array()
            && let Some(name) = rows
                .iter()
                .find(|row| row["role"].as_str() == Some(role))
                .and_then(|row| row["name"].as_str())
        {
            return name.to_owned();
        }
        role.to_owned()
    }

    pub(crate) async fn ingest_event(&self, envelope: &Envelope) -> Result<()> {
        let text_limit = self.web.operating().await.text_limit();
        let Some(reply) = owner_reply(envelope, &self.cfg, &self.bot, text_limit) else {
            return self.ingest_start(envelope, text_limit).await;
        };
        let Some(id) = self.thread_for(&reply.channel, &reply.parent).await? else {
            return Ok(());
        };
        let body = json!({
            "type": "owner_message",
            "id": id,
            "user": self.owner_user(),
            "handle": self.cfg.handle,
            "body": reply.text,
        });
        let _ = self
            .publish_action(&reply.channel, &timestamp_key(&reply.ts), body)
            .await?;
        Ok(())
    }

    async fn ingest_start(&self, envelope: &Envelope, text_limit: usize) -> Result<()> {
        let Some(Topic {
            channel,
            ts,
            title,
            body,
            seat,
        }) = owner_topic(envelope, &self.cfg, &self.bot, text_limit)
        else {
            return Ok(());
        };
        let seat = match seat {
            Some(role) => Some(self.resolve_seat(&role).await),
            None => None,
        };
        let mut payload = json!({
            "type": "start",
            "user": self.owner_user(),
            "handle": self.cfg.handle,
            "title": title,
            "body": body,
        });
        if let Some(seat) = seat {
            payload["seat"] = json!(seat);
        }
        let key = format!("start_{}", timestamp_key(&ts));
        if let ActionOutcome::Saved(Some(val)) =
            self.publish_action(&channel, &key, payload).await?
            && let Some(id) = val["id"].as_str()
            && check_id(id).is_ok()
        {
            self.save_origin(id, &channel, &ts).await?;
            self.map_thread(&channel, id, &ts).await?;
        }
        Ok(())
    }

    // Owner preserves the start request ID in the opening message, including
    // when the request was accepted before the conversation was written.
    fn origin_from_start(&self, thread: &Thread) -> Option<NativeOrigin> {
        if thread.kind != ThreadKind::Conversation || thread.older != 0 {
            return None;
        }
        let opening = thread.messages.first()?;
        if opening.sender != OWNER || !opening.from_slack() {
            return None;
        }
        let prefix = format!("slack-{}-", self.cfg.team);
        let (channel, key) = opening
            .id
            .as_deref()?
            .strip_prefix(&prefix)?
            .split_once("-start_")?;
        let parent = key.replace('_', ".");
        if !self.cfg.owner_channel(channel) || slack_timestamp(&parent).is_none() {
            return None;
        }
        Some(NativeOrigin {
            channel: channel.into(),
            parent,
        })
    }

    async fn save_origin(&self, id: &str, channel: &str, parent: &str) -> Result<()> {
        let key = self.origin_key(id);
        let origin = NativeOrigin {
            channel: channel.to_owned(),
            parent: parent.to_owned(),
        };
        match self.doc_put(&key, &origin, Revision(0)).await {
            Ok(_) => Ok(()),
            Err(HubError::Conflict { .. }) => {
                let stored = self.doc_get::<NativeOrigin>(&key).await?;
                ensure!(
                    stored.is_some_and(|(o, _)| o.channel == channel && o.parent == parent),
                    "conflicting Slack native origin"
                );
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) async fn publish_action(
        &self,
        channel: &str,
        key: &str,
        body: Value,
    ) -> Result<ActionOutcome> {
        if !schema::accepts("req.owner.answer.v2", &body) {
            tracing::warn!("refusing outgoing req.owner.answer: not req.owner.answer.v2");
            return Ok(ActionOutcome::Refused);
        }
        let req_id = format!("slack-{}-{channel}-{key}", self.cfg.team);
        let draft = Draft::new("req.owner.answer", body).v(2).id(req_id);
        let rules = self.web.operating().await;
        let wait = duration(rules.answer_seconds, self.cfg.answer_timeout());
        let until = self.hub.clock().now() + chrono::Duration::seconds(wait.as_secs() as i64);
        match self.hub.request(draft, until).await? {
            Answer::Reply(reply) => {
                let (_, parsed) =
                    Reply::of(&reply.body).context("unit owner returned an unreadable reply")?;
                match parsed.state {
                    State::Done | State::Accepted => Ok(ActionOutcome::Saved(parsed.value)),
                    State::Refused => {
                        let why = parsed.with_reason().reason.unwrap_or_default();
                        tracing::warn!("unit owner refused req.owner.answer: {why}");
                        Ok(ActionOutcome::Refused)
                    }
                }
            }
            Answer::NoAnswer { id } => {
                anyhow::bail!("unit owner did not answer request {id}")
            }
        }
    }

    pub(crate) async fn socket_loop(&self) {
        self.socket_loop_with_sleep(sleep).await;
    }

    pub(crate) async fn socket_loop_with_sleep<F, Fut>(&self, mut wait: F)
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (connected, ready) = tokio::sync::oneshot::channel();
        let status = async {
            if ready.await.is_ok() {
                clear_startup(self.hub.as_ref()).await;
            }
        };
        let sessions = async {
            let mut connected = Some(connected);
            let mut retries = Backoff::default();
            loop {
                let started = Instant::now();
                let result = self.socket_session(&mut connected).await;
                let rules = self.web.operating().await;
                if started.elapsed() >= duration(rules.healthy, HEALTHY) {
                    retries = Backoff::default();
                }
                self.health
                    .set_startup_error(Some("reconnecting to Slack".into()));
                let delay = match result {
                    Err(error) if connected.is_some() => {
                        startup_failure(
                            self.hub.as_ref(),
                            &self.health,
                            &mut retries,
                            &error,
                            rules.reconnect_cap,
                        )
                        .await
                    }
                    result => retry_delay(
                        &mut retries,
                        result.err(),
                        "Slack Socket Mode",
                        rules.reconnect_cap,
                    ),
                };
                wait(delay).await;
            }
        };
        tokio::join!(sessions, status);
    }

    pub(crate) async fn socket_session(
        &self,
        connected: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<()> {
        let mut socket = self.web.socket().await?;
        self.health.set_startup_error(None);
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
            let _unit = self.quiesce.unit().await;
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
                .send(WsMessage::text(ack.to_string()))
                .await
                .map_err(|_| anyhow!("Slack Socket Mode acknowledgement failed"))?;
        }
        Ok(())
    }

    pub(crate) async fn threads_loop(&self) {
        self.drive_deliveries(
            "doc.owner.thread.>",
            THREAD_PREFIX,
            || self.hub.doc_watch_all(THREAD_PREFIX),
            async |doc| self.deliver_thread(&doc.name, &doc.value).await,
        )
        .await;
    }

    async fn drive_deliveries<Open, Watch, Deliver>(
        &self,
        filter: &str,
        watched: &str,
        open: Open,
        deliver: Deliver,
    ) where
        Open: Fn() -> Watch,
        Watch: Future<Output = hgl_ai_kit::hub::Result<Revisions>>,
        Deliver: AsyncFn(&Doc) -> Result<()>,
    {
        // Stop reading when full. Keep every received revision in order for its
        // document, including successive reports on the singleton status subject.
        const BACKLOG: usize = 32;
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        let (epoch, mut resets) = tokio::sync::watch::channel(0_u64);
        let watch = async {
            let mut retries = Backoff::default();
            let mut bucket = None;
            let mut last = 0;
            let reset_error = format!("the watch of {watched} ended: its bucket was made again");
            loop {
                let started = Instant::now();
                let result: hgl_ai_kit::hub::Result<()> = async {
                    let state = self.hub.stream_state(filter).await?;
                    if bucket.is_some_and(|created| state.created != created || state.last < last) {
                        epoch.send_modify(|epoch| *epoch += 1);
                        last = 0;
                    }
                    bucket = Some(state.created);
                    let mut revisions = open().await?;
                    let opened = self.hub.stream_state(filter).await?;
                    if opened.created != state.created || opened.last < state.last {
                        return Err(HubError::Invalid(reset_error.clone()));
                    }
                    while let Some(revision) = revisions.next().await {
                        let doc = revision?;
                        last = last.max(doc.revision.0);
                        // A full queue stops the pull stream from checking its bucket.
                        // Keep checking while waiting for a slot, and signal a reset
                        // through the watch channel even if no delivery can finish.
                        let slot = loop {
                            tokio::select! {
                                biased;
                                slot = send.reserve() => break slot,
                                () = sleep(Duration::from_secs(1)) => {
                                    match self.hub.stream_state(filter).await {
                                        Ok(current) if current.created != opened.created || current.last < last => {
                                            return Err(HubError::Invalid(reset_error.clone()));
                                        }
                                        Ok(_) => {}
                                        Err(error) => tracing::warn!("checking the stalled Slack watch: {error}"),
                                    }
                                }
                            }
                        };
                        let Ok(slot) = slot else {
                            break;
                        };
                        slot.send((*epoch.borrow(), doc));
                    }
                    Ok(())
                }
                .await;
                if matches!(&result, Err(HubError::Invalid(message)) if message == &reset_error) {
                    epoch.send_modify(|epoch| *epoch += 1);
                    bucket = None;
                    last = 0;
                }
                let rules = self.web.operating().await;
                if started.elapsed() >= duration(rules.healthy, HEALTHY) {
                    retries = Backoff::default();
                }
                pause(
                    &self.web,
                    &mut retries,
                    result.err().map(Into::into),
                    "Slack document watch",
                )
                .await;
            }
        };
        let work = async {
            let mut generation = 0;
            let mut active = FuturesUnordered::new();
            let mut pending: HashMap<String, VecDeque<Doc>> = HashMap::new();
            let mut retained = 0;
            let mut seen = 0;
            loop {
                tokio::select! {
                    biased;
                    Ok(()) = resets.changed() => {
                        generation = *resets.borrow_and_update();
                        pending.values_mut().for_each(VecDeque::clear);
                        retained = active.len();
                        seen = 0;
                    }
                    Some(name) = active.next() => {
                        retained -= 1;
                        if let Some(doc) = pending.get_mut(&name).and_then(VecDeque::pop_front) {
                            active.push(self.retry_delivery(doc, &deliver, epoch.subscribe(), generation));
                        } else {
                            pending.remove(&name);
                        }
                    }
                    Some((received_generation, doc)) = receive.recv(), if retained < BACKLOG => {
                        if received_generation != generation {
                            continue;
                        }
                        if doc.is_deleted() || doc.value.is_null() || doc.revision.0 <= seen {
                            continue;
                        }
                        // Both hub watches emit revisions in bucket sequence order.
                        seen = doc.revision.0;
                        retained += 1;
                        match pending.entry(doc.name.clone()) {
                            Entry::Occupied(mut entry) => {
                                entry.get_mut().push_back(doc);
                            }
                            Entry::Vacant(entry) => {
                                entry.insert(VecDeque::new());
                                active.push(self.retry_delivery(doc, &deliver, epoch.subscribe(), generation));
                            }
                        }
                    }
                    else => break,
                }
            }
        };
        tokio::join!(watch, work);
    }

    async fn retry_delivery(
        &self,
        doc: Doc,
        deliver: &impl AsyncFn(&Doc) -> Result<()>,
        mut epoch: tokio::sync::watch::Receiver<u64>,
        generation: u64,
    ) -> String {
        let mut retries = Backoff::default();
        loop {
            if *epoch.borrow_and_update() != generation {
                break;
            }
            let started = Instant::now();
            let rules = tokio::select! {
                biased;
                _ = epoch.changed() => break,
                rules = self.web.operating() => rules,
            };
            let result = {
                let _unit = self.quiesce.unit().await;
                // Finish any attempt already in progress before switching buckets.
                if *epoch.borrow_and_update() != generation {
                    break;
                }
                tokio::time::timeout_at(
                    started + duration(rules.delivery_timeout, DELIVERY_TIMEOUT),
                    deliver(&doc),
                )
                .await
                .context("Slack delivery timed out")
                .and_then(|result| result)
            };
            match result {
                Ok(()) => break,
                Err(error) if ApiError::permanent(&error) => {
                    tracing::error!(
                        document = doc.name,
                        "Slack delivery refused permanently: {error}"
                    );
                    break;
                }
                Err(error) => tokio::select! {
                    () = pause(&self.web, &mut retries, Some(error), &doc.name) => {}
                    _ = epoch.changed() => break,
                },
            }
        }
        doc.name
    }

    pub(crate) async fn deliver_thread(&self, doc_name: &str, value: &Value) -> Result<()> {
        if !schema::accepts("doc.owner.thread.v1", value) {
            tracing::warn!(
                document = doc_name,
                "unreadable thread: not doc.owner.thread.v1"
            );
            self.record_refused(doc_name, true);
            return Ok(());
        }
        self.record_refused(doc_name, false);
        let Ok(thread) = serde_json::from_value::<Thread>(value.clone()) else {
            return Ok(());
        };
        if check_id(&thread.id).is_err() || thread.day.is_some() {
            return Ok(());
        }
        let root_key = self.root_key(&thread.id);
        let link = if self.console_origin.is_empty() {
            String::new()
        } else {
            format!("{}/t/{}", self.console_origin, thread.id)
        };
        let origin = self
            .doc_get::<NativeOrigin>(&self.origin_key(&thread.id))
            .await?
            .map(|(origin, _)| origin)
            .or_else(|| self.origin_from_start(&thread));
        let (channel, parent) = match origin {
            Some(origin)
                if self.cfg.owner_channel(&origin.channel)
                    && slack_timestamp(&origin.parent).is_some() =>
            {
                self.save_origin(&thread.id, &origin.channel, &origin.parent)
                    .await?;
                self.map_thread(&origin.channel, &thread.id, &origin.parent)
                    .await?;
                (origin.channel, Some(origin.parent))
            }
            _ => (self.cfg.channel.clone(), None),
        };

        // 1. Ensure the root post (or native Slack control reply) exists.
        let root_event = format!("root-{}", thread.id);
        let root_marker = Marker {
            event: root_event,
            question: thread.id.clone(),
            state_event: None,
        };
        let text = root_text(&thread, parent.is_none());
        let fallback = with_link(&text, &link);
        let mut blocks = interaction::root_blocks(&thread, &text);
        if !link.is_empty() {
            blocks.push(interaction::console_link(&link));
        }
        let ts = self
            .post_once(
                &root_key,
                root_marker,
                Post {
                    channel: &channel,
                    parent: parent.as_deref(),
                    text: &text,
                    blocks: &blocks,
                    fallback: &fallback,
                },
            )
            .await?;
        self.map_thread(&channel, &thread.id, &ts).await?;
        let thread_parent = parent.as_deref().unwrap_or(&ts);
        self.map_thread(&channel, &thread.id, thread_parent).await?;
        self.store_link(&channel, &thread.id, thread_parent).await?;

        // 2. Deliver any non-Slack follow-up messages in order.
        let Some((root, _)) = self.doc_get::<Delivery>(&root_key).await? else {
            return Ok(());
        };
        let Some(out_channel) = root.owner_channel(&self.cfg) else {
            return Ok(());
        };
        let out_parent = root
            .thread_ts()
            .context("the Slack thread is still pending")?;
        for (idx, msg) in thread.messages.iter().enumerate() {
            let abs_idx = thread.older + idx as u64;
            if thread.kind == ThreadKind::Conversation && abs_idx == 0 {
                continue;
            }
            if msg.from_slack() || msg.body.trim().is_empty() || is_terminal_summary(&thread, msg) {
                continue;
            }
            let msg_id = match &msg.id {
                Some(id) => format!("msg-{}-{id}", thread.id),
                None => format!("msg-{}-{abs_idx}", thread.id),
            };
            let who = msg.handle.as_deref().unwrap_or(&msg.sender);
            let source = msg.source();
            let text = format!("{who} · {source}\n{}", msg.body);
            let fallback = with_link(&text, &link);
            let mut blocks = interaction::text_blocks(&text);
            if !link.is_empty() {
                blocks.push(interaction::console_link(&link));
            }
            let marker = Marker {
                event: msg_id.clone(),
                question: thread.id.clone(),
                state_event: None,
            };
            let key = self.key("out", &msg_id);
            self.post_once(
                &key,
                marker,
                Post {
                    channel: out_channel,
                    parent: Some(out_parent),
                    text: &text,
                    blocks: &blocks,
                    fallback: &fallback,
                },
            )
            .await?;
        }

        // 3. If the thread reached a terminal state, update the root message.
        if thread.state != ThreadState::Open {
            self.edit_state(&thread, &link).await?;
        }
        Ok(())
    }

    async fn store_link(&self, channel: &str, id: &str, ts: &str) -> Result<()> {
        if self.cfg.permalink_origins.is_empty() {
            return Ok(());
        }
        let key = self.cfg.link_key(id);
        if self.doc_get::<String>(&key).await?.is_none() {
            let link = self.web.permalink(channel, ts).await?;
            match self.doc_put(&key, &link, Revision(0)).await {
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    async fn edit_state(&self, thread: &Thread, link: &str) -> Result<()> {
        let event_id = format!("state-{}-{}", thread.id, thread.state);
        let key = self.key("state", &thread.id);
        let prior = self.doc_get::<Delivery>(&key).await?;
        if prior
            .as_ref()
            .is_some_and(|(edit, _)| edit.ts.is_some() || edit.event != event_id)
        {
            return Ok(());
        }
        let Some((root, _)) = self.doc_get::<Delivery>(&self.root_key(&thread.id)).await? else {
            return Ok(());
        };
        let Some(channel) = root.owner_channel(&self.cfg) else {
            return Ok(());
        };
        let ts = root
            .ts
            .as_deref()
            .context("the Slack thread is still pending")?;
        let now = self.hub.clock().now().timestamp();
        let rules = self.web.operating().await;
        let retry_after = rules
            .retry_after
            .map_or(RETRY_AFTER, |secs| i64::from(secs.get()));
        let (mut edit, revision) = if let Some((edit, revision)) = prior {
            edit.wait_for_recovery(now, retry_after)?;
            let posted = self
                .web
                .message_at(channel, root.parent.as_deref(), ts)
                .await?;
            if posted
                .and_then(|post| post.marker(&self.bot))
                .is_some_and(|marker| {
                    marker.event == root.event
                        && marker.state_event.as_deref() == Some(event_id.as_str())
                })
            {
                self.record_post(&key, revision, edit, ts.into()).await?;
                return Ok(());
            }
            (edit, revision)
        } else {
            (Delivery::pending(&event_id, now), Revision(0))
        };
        edit.attempted = now;
        let claim = self.doc_put(&key, &edit, revision).await?;
        let marker = Marker {
            event: root.event.clone(),
            question: thread.id.clone(),
            state_event: Some(event_id),
        };
        let source = terminal_source(thread);
        let text = terminal_text(
            thread,
            root.parent.is_none(),
            source,
            rules.timezone.unwrap_or(self.timezone),
        );
        let text_limit = rules.text_limit().min(4_000);
        let fallback = escaped_text(&with_link(&text, link), text_limit);
        let mut blocks = interaction::text_blocks(&text);
        if !link.is_empty() {
            blocks.push(interaction::console_link(link));
        }
        let text = escaped_text(&text, text_limit);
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
        match self.doc_put(&key, &id, Revision(0)).await {
            Ok(_) => Ok(()),
            Err(HubError::Conflict { .. }) => {
                let route = self.doc_get::<String>(&key).await?;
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
    /// it once and post the text-only fallback so delivery is not blocked.
    async fn post_with_fallback(
        &self,
        channel: &str,
        parent: Option<&str>,
        marker: &Marker,
        text: &str,
        blocks: &[Value],
        fallback: &str,
    ) -> Result<String> {
        let text_limit = self.web.operating().await.text_limit();
        let result = self
            .web
            .post(
                channel,
                parent,
                marker.clone(),
                &escaped_text(text, text_limit),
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
                        &escaped_text(fallback, text_limit),
                        &[],
                    )
                    .await
            }
            result => result,
        }
    }

    pub(crate) async fn post_once(
        &self,
        key: &str,
        marker: Marker,
        post: Post<'_>,
    ) -> Result<String> {
        let now = self.hub.clock().now().timestamp();
        let (mut delivery, revision) = match self.doc_get::<Delivery>(key).await? {
            Some((delivery, revision)) => {
                if let Some(ts) = delivery.ts {
                    return Ok(ts);
                }
                ensure!(
                    delivery.event == marker.event,
                    "the original Slack post is still pending"
                );
                let rules = self.web.operating().await;
                let retry_after = rules
                    .retry_after
                    .map_or(RETRY_AFTER, |secs| i64::from(secs.get()));
                delivery.wait_for_recovery(now, retry_after)?;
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
            None => (Delivery::pending(&marker.event, now), Revision(0)),
        };
        delivery.attempted = now;
        delivery.channel = Some(post.channel.into());
        delivery.parent = post.parent.map(str::to_string);
        let claim = self.doc_put(key, &delivery, revision).await?;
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
        revision: Revision,
        mut delivery: Delivery,
        ts: String,
    ) -> Result<String> {
        delivery.ts = Some(ts.clone());
        self.doc_put(key, &delivery, revision).await?;
        Ok(ts)
    }
}

fn with_link(text: &str, link: &str) -> String {
    if link.is_empty() {
        text.to_owned()
    } else {
        format!("{text}\n\n{link}")
    }
}

fn is_terminal_summary(thread: &Thread, msg: &ThreadMessage) -> bool {
    match thread.state {
        ThreadState::Answered => {
            msg.sender == OWNER
                && msg.body.starts_with("Answer: ")
                && thread.answer.as_ref().is_some_and(|a| a.at == msg.at)
        }
        ThreadState::Closed => {
            (msg.sender == OWNER && msg.body == "closed")
                || (msg.sender == OPERATOR && msg.body.starts_with("closed by the operator"))
        }
        ThreadState::Withdrawn => {
            msg.sender == thread.seat
                && (msg.body == "withdrawn" || msg.body.starts_with("withdrawn: "))
        }
        ThreadState::Open => false,
    }
}

fn terminal_source(thread: &Thread) -> &'static str {
    match thread.state {
        ThreadState::Answered => {
            if let Some(answer) = &thread.answer {
                if answer.user.starts_with("slack:") {
                    return "Slack";
                }
                if answer.relayed {
                    return "Operator";
                }
            }
            thread
                .messages
                .iter()
                .rev()
                .find(|m| is_terminal_summary(thread, m))
                .map_or("Console", ThreadMessage::source)
        }
        ThreadState::Closed => thread
            .messages
            .iter()
            .rev()
            .find(|m| is_terminal_summary(thread, m))
            .map_or("Console", ThreadMessage::source),
        ThreadState::Withdrawn => "hgl-ai",
        ThreadState::Open => "hgl-ai",
    }
}

pub(crate) fn root_text(thread: &Thread, include_opening_message: bool) -> String {
    let mut text = thread.id.clone();
    if let Some(priority) = thread.priority {
        text.push_str(&format!(" · {priority}"));
    }
    text.push_str(&format!(" · {}", thread.title));
    if let Some(issue) = &thread.issue {
        text.push_str(&format!(" ({issue})"));
    }
    if thread.kind == ThreadKind::Conversation {
        if let Some(message) = (thread.older == 0)
            .then(|| thread.messages.first())
            .flatten()
        {
            let who = message
                .handle
                .as_deref()
                .or(message.user.as_deref())
                .unwrap_or(&message.sender);
            text.push_str(&format!("\n\n{who} · {}", message.source()));
            if include_opening_message {
                text.push_str(&format!("\n{}", message.body));
            }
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

pub(crate) fn terminal_text(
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
    let detail = detail.as_deref().or_else(|| {
        thread
            .messages
            .iter()
            .rev()
            .find(|m| is_terminal_summary(thread, m))
            .or_else(|| thread.messages.last())
            .map(|m| m.body.as_str())
    });
    let mut text = root_text(thread, include_opening_message);
    if let Some(detail) = detail.filter(|detail| !detail.eq_ignore_ascii_case(state)) {
        text = format!("{detail}\n\n{text}");
    }
    format!("{state} · {source}\n\n{text}")
}

pub(crate) fn escaped_text(text: &str, limit: usize) -> String {
    const CLIPPED: &str = "\n… (full text in hgl-ai)";
    let suffix = if limit >= CLIPPED.len() { CLIPPED } else { "" };
    let mut escaped = String::new();
    let mut prefix = 0;
    for ch in text.chars() {
        let extra = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            _ => "",
        };
        if escaped.len() + ch.len_utf8().max(extra.len()) > limit {
            escaped.truncate(prefix);
            escaped.push_str(suffix);
            if escaped.is_empty() && limit > 0 {
                escaped.push('.');
            }
            break;
        }
        if extra.is_empty() {
            escaped.push(ch);
        } else {
            escaped.push_str(extra);
        }
        if escaped.len() <= limit - suffix.len() {
            prefix = escaped.len();
        }
    }
    escaped
}

#[cfg(test)]
mod tests;

include!("../../../ci/v3-unit.rs");

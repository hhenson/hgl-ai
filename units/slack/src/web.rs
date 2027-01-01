//! Slack Web API and Socket Mode client. Moved from v2's `crates/slack/src/web.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::Hub;
use reqwest::{Client, RequestBuilder, StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep_until};
use tokio_websockets::{ClientBuilder, Limits, MaybeTlsStream, WebSocketStream};
use url::{Host, Url};

use crate::retry::RetryAfter;
use crate::rules::{Operating, Reader, duration};
use crate::service::HealthState;
use crate::settings::valid_permalink;
use crate::slack_timestamp;

const TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_TYPE: &str = "hgl_ai_question_event";

#[derive(Clone)]
pub struct Web {
    client: Client,
    rules: Option<Arc<LiveRules>>,
    base: String,
    /// Trusted workspace permalink origins from `[slack] permalink_origins`.
    origins: Vec<String>,
    app: String,
    bot: String,
    limited: Arc<Mutex<HashMap<&'static str, Instant>>>,
    next_post: Arc<tokio::sync::Mutex<Instant>>,
}

struct LiveRules {
    hub: Arc<dyn Hub>,
    health: Arc<HealthState>,
    reader: Reader,
}

#[derive(Clone, Deserialize)]
pub struct Bot {
    pub team_id: String,
    pub user_id: String,
    pub bot_id: String,
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    event_type: String,
    event_payload: Marker,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Marker {
    pub event: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_event: Option<String>,
}

#[derive(Deserialize)]
pub struct Posted {
    pub ts: String,
    user: Option<String>,
    bot_id: Option<String>,
    metadata: Option<serde_json::Value>,
}

impl Posted {
    pub fn marker(&self, bot: &Bot) -> Option<Marker> {
        if (self.user.as_deref() != Some(&bot.user_id)
            && self.bot_id.as_deref() != Some(&bot.bot_id))
            || slack_timestamp(&self.ts).is_none()
        {
            return None;
        }
        let metadata: Metadata = serde_json::from_value(self.metadata.clone()?).ok()?;
        (metadata.event_type == METADATA_TYPE).then_some(metadata.event_payload)
    }
}

#[derive(Deserialize)]
struct History {
    messages: Vec<Posted>,
    #[serde(default)]
    has_more: bool,
    response_metadata: Option<Page>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    next_cursor: String,
}

/// A Slack Web API refusal, classified by whether sending the same request
/// again can succeed. The feed loop logs a permanent refusal once and
/// moves on instead of retrying it forever.
#[derive(Debug)]
pub struct ApiError {
    method: &'static str,
    code: String,
    permanent: bool,
}

impl ApiError {
    fn new(method: &'static str, code: impl Into<String>, permanent: bool) -> Self {
        Self {
            method,
            code: code.into(),
            permanent,
        }
    }

    fn transient(method: &'static str, code: &str) -> Self {
        Self::new(method, code, false)
    }

    /// True when the error is a refusal an unchanged retry would repeat.
    pub fn permanent(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<Self>()
            .is_some_and(|error| error.permanent)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.method, self.code)
    }
}

impl std::error::Error for ApiError {}

/// Slack error codes that reject the same request however often it is retried.
fn permanent_code(code: &str) -> bool {
    const PERMANENT: &[&str] = &[
        "access_denied",
        "account_inactive",
        "cant_delete_message",
        "cant_update_message",
        "channel_is_archived",
        "channel_not_found",
        "edit_window_closed",
        "ekm_access_denied",
        "file_deleted",
        "file_not_found",
        "invalid_arg_name",
        "invalid_arguments",
        "invalid_array_arg",
        "invalid_auth",
        "invalid_blocks",
        "invalid_blocks_format",
        "invalid_charset",
        "invalid_form_data",
        "invalid_json",
        "invalid_name",
        "invalid_post_type",
        "invalid_payload",
        "invalid_permissions",
        "invalid_special_channel",
        "invalid_token",
        "invalid_types",
        "is_archived",
        "message_not_found",
        "missing_scope",
        "msg_too_long",
        "no_permission",
        "no_text",
        "not_allowed_token_type",
        "not_authed",
        "not_in_channel",
        "not_visible",
        "restricted_action",
        "team_access_not_granted",
        "thread_not_found",
        "token_expired",
        "token_revoked",
        "too_many_attachments",
        "too_many_blocks",
        "user_not_found",
        "user_not_visible",
    ];
    PERMANENT.contains(&code)
}

/// HTTP statuses that reject the request itself. 408 and 429 stay retryable.
fn permanent_status(status: StatusCode) -> bool {
    status.is_client_error()
        && status != StatusCode::REQUEST_TIMEOUT
        && status != StatusCode::TOO_MANY_REQUESTS
}

impl Web {
    pub fn new(base: String, origins: Vec<String>, app: String, bot: String) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            rules: None,
            base,
            origins,
            app,
            bot,
            limited: Arc::default(),
            next_post: Arc::new(tokio::sync::Mutex::new(Instant::now())),
        })
    }

    pub(crate) fn with_rules(mut self, hub: Arc<dyn Hub>, health: Arc<HealthState>) -> Self {
        self.rules.get_or_insert_with(|| {
            Arc::new(LiveRules {
                hub,
                health,
                reader: Reader::default(),
            })
        });
        self
    }

    pub(crate) async fn operating(&self) -> Operating {
        match &self.rules {
            Some(rules) => {
                rules
                    .reader
                    .read(rules.hub.as_ref(), Some(&rules.health))
                    .await
            }
            None => Operating::default(),
        }
    }

    async fn request_timeout(&self) -> Duration {
        duration(self.operating().await.web_timeout, TIMEOUT)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        request: RequestBuilder,
    ) -> Result<T> {
        let now = Instant::now();
        if let Some(until) = self.limited.lock().unwrap().get(method).copied()
            && until > now
        {
            return Err(RetryAfter(until - now).into());
        }
        // URLs from Slack and errors from the HTTP client can contain credentials.
        let response = request
            .timeout(self.request_timeout().await)
            .send()
            .await
            .map_err(|_| ApiError::transient(method, "request failed"))?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            // Slack sends delta seconds. Keep the method unavailable to both loops.
            let now = Instant::now();
            let until = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .and_then(|seconds| now.checked_add(Duration::from_secs(seconds)))
                .unwrap_or(now + Duration::from_secs(30));
            let mut limits = self.limited.lock().unwrap();
            let until = limits
                .entry(method)
                .and_modify(|old| *old = (*old).max(until))
                .or_insert(until);
            return Err(RetryAfter(until.saturating_duration_since(now)).into());
        }
        if !response.status().is_success() {
            let status = response.status();
            return Err(
                ApiError::new(method, format!("HTTP {status}"), permanent_status(status)).into(),
            );
        }
        let private_history = if method == "auth.test" {
            let scopes = response
                .headers()
                .get("x-oauth-scopes")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            let scopes: Vec<_> = scopes.split(',').map(str::trim).collect();
            scopes.contains(&"groups:history")
                && !["channels:history", "im:history", "mpim:history"]
                    .iter()
                    .any(|scope| scopes.contains(scope))
        } else {
            true
        };
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|_| ApiError::transient(method, "unreadable response"))?;
        if body.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let code = body
                .get("error")
                .and_then(|v| v.as_str())
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
                })
                .unwrap_or("unknown_error");
            return Err(ApiError::new(method, code, permanent_code(code)).into());
        }
        ensure!(
            private_history,
            "the Slack bot token must be scoped to private channel history"
        );
        serde_json::from_value(body)
            .map_err(|_| ApiError::transient(method, "incomplete response").into())
    }

    pub async fn identify(&self) -> Result<Bot> {
        let method = "auth.test";
        let bot: Bot = self
            .call(
                method,
                self.client
                    .post(format!("{}/{method}", self.base))
                    .bearer_auth(&self.bot),
            )
            .await?;
        ensure!(
            !bot.user_id.is_empty() && !bot.bot_id.is_empty(),
            "Slack bot identity is missing"
        );
        Ok(bot)
    }

    /// With the history scopes checked at sign-in, a successful read establishes
    /// that the bot belongs to the configured private channel.
    pub async fn verify_channel(&self, channel: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp().to_string();
        self.history(channel, None, &now, None, "")
            .await
            .context("checking access to the private Slack channel")?;
        Ok(())
    }

    pub async fn socket(&self) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        #[derive(Deserialize)]
        struct Open {
            url: String,
        }
        let method = "apps.connections.open";
        let open: Open = self
            .call(
                method,
                self.client
                    .post(format!("{}/{method}", self.base))
                    .bearer_auth(&self.app),
            )
            .await?;
        let local_base = Url::parse(&self.base).is_ok_and(|url| {
            url.scheme() == "http" && matches!(url.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
        });
        let secure = open.url.starts_with("wss://")
            || (local_base
                && Url::parse(&open.url).is_ok_and(|url| {
                    url.scheme() == "ws"
                        && matches!(url.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
                }));
        ensure!(secure, "Slack returned an insecure Socket Mode URL");
        let builder = ClientBuilder::new()
            .uri(&open.url)
            .map_err(|_| anyhow::anyhow!("Slack returned an invalid Socket Mode URL"))?
            .limits(Limits::default().max_payload_len(Some(1 << 20)));
        let (socket, _) = tokio::time::timeout(self.request_timeout().await, builder.connect())
            .await
            .context("Slack Socket Mode connection timed out")?
            .map_err(|_| anyhow::anyhow!("could not connect to Slack Socket Mode"))?;
        Ok(socket)
    }

    pub async fn post(
        &self,
        channel: &str,
        parent: Option<&str>,
        marker: Marker,
        text: &str,
        blocks: &[Value],
    ) -> Result<String> {
        {
            // The configured channel is shared by live traffic and the initial replay.
            let mut next = self.next_post.lock().await;
            sleep_until(*next).await;
            *next = Instant::now() + Duration::from_secs(1);
        }
        #[derive(Serialize)]
        struct Post<'a> {
            channel: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            thread_ts: Option<&'a str>,
            client_msg_id: String,
            text: &'a str,
            #[serde(skip_serializing_if = "<[Value]>::is_empty")]
            blocks: &'a [Value],
            mrkdwn: bool,
            parse: &'a str,
            unfurl_links: bool,
            unfurl_media: bool,
            metadata: Metadata,
        }
        #[derive(Deserialize)]
        struct Sent {
            channel: String,
            ts: String,
        }
        let hash = hex::encode(Sha256::digest(marker.event.as_bytes()));
        let client_msg_id = format!(
            "{}-{}-4{}-8{}-{}",
            &hash[..8],
            &hash[8..12],
            &hash[13..16],
            &hash[17..20],
            &hash[20..32]
        );
        let request = Post {
            channel,
            thread_ts: parent,
            client_msg_id,
            text,
            blocks,
            mrkdwn: false,
            parse: "none",
            unfurl_links: false,
            unfurl_media: false,
            metadata: Metadata {
                event_type: METADATA_TYPE.into(),
                event_payload: marker,
            },
        };
        let method = "chat.postMessage";
        let sent: Sent = self
            .call(
                method,
                self.client
                    .post(format!("{}/{method}", self.base))
                    .bearer_auth(&self.bot)
                    .json(&request),
            )
            .await?;
        ensure!(
            sent.channel == channel && slack_timestamp(&sent.ts).is_some(),
            "{method}: unexpected channel or message timestamp"
        );
        Ok(sent.ts)
    }

    pub async fn permalink(&self, channel: &str, ts: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Link {
            permalink: String,
        }
        let method = "chat.getPermalink";
        let link: Link = self
            .call(
                method,
                self.client
                    .get(format!("{}/{method}", self.base))
                    .bearer_auth(&self.bot)
                    .query(&[("channel", channel), ("message_ts", ts)]),
            )
            .await?;
        ensure!(
            valid_permalink(&link.permalink, &self.origins),
            "Slack returned an invalid permalink"
        );
        Ok(link.permalink)
    }

    pub async fn update(
        &self,
        channel: &str,
        ts: &str,
        marker: Marker,
        text: &str,
        blocks: &[Value],
    ) -> Result<()> {
        let method = "chat.update";
        let mut request = json!({
            "channel": channel, "ts": ts, "text": text, "mrkdwn": false, "parse": "none",
            "metadata": Metadata { event_type: METADATA_TYPE.into(), event_payload: marker }
        });
        if !blocks.is_empty() {
            request["blocks"] = json!(blocks);
        }
        self.call::<Value>(
            method,
            self.client
                .post(format!("{}/{method}", self.base))
                .bearer_auth(&self.bot)
                .json(&request),
        )
        .await?;
        Ok(())
    }

    pub async fn open_modal(&self, trigger: &str, view: Value) -> Result<()> {
        let method = "views.open";
        self.call::<Value>(
            method,
            self.client
                .post(format!("{}/{method}", self.base))
                .bearer_auth(&self.bot)
                .timeout(Duration::from_secs(2))
                .json(&json!({ "trigger_id": trigger, "view": view })),
        )
        .await?;
        Ok(())
    }

    /// Match a prior attempt by metadata from the authenticated bot in the same channel
    /// or thread. On an incomplete history read, leave the attempt pending.
    pub async fn find(
        &self,
        channel: &str,
        parent: Option<&str>,
        oldest: &str,
        event: &str,
        bot: &Bot,
    ) -> Result<Option<String>> {
        let mut cursor = String::new();
        loop {
            let page = self.history(channel, parent, oldest, None, &cursor).await?;
            for message in page.messages {
                if message.marker(bot).is_some_and(|m| m.event == event) {
                    return Ok(Some(message.ts));
                }
            }
            let next = page
                .response_metadata
                .map_or(String::new(), |p| p.next_cursor);
            if next.is_empty() {
                ensure!(!page.has_more, "Slack returned incomplete message history");
                return Ok(None);
            }
            ensure!(cursor != next, "Slack repeated a message history cursor");
            cursor = next;
        }
    }

    /// Look up a root by its exact timestamp if its reverse mapping is still being written.
    pub async fn message_at(
        &self,
        channel: &str,
        parent: Option<&str>,
        ts: &str,
    ) -> Result<Option<Posted>> {
        let page = self.history(channel, parent, ts, Some(ts), "").await?;
        Ok(page.messages.into_iter().find(|message| message.ts == ts))
    }

    async fn history(
        &self,
        channel: &str,
        parent: Option<&str>,
        oldest: &str,
        latest: Option<&str>,
        cursor: &str,
    ) -> Result<History> {
        let method = if parent.is_some() {
            "conversations.replies"
        } else {
            "conversations.history"
        };
        let mut request = self
            .client
            .get(format!("{}/{method}", self.base))
            .bearer_auth(&self.bot)
            .query(&[
                ("channel", channel),
                ("oldest", oldest),
                ("include_all_metadata", "true"),
            ]);
        if let Some(ts) = parent {
            request = request.query(&[("ts", ts)]);
        }
        if let Some(latest) = latest {
            request = request.query(&[("latest", latest), ("inclusive", "true")]);
        }
        if !cursor.is_empty() {
            request = request.query(&[("cursor", cursor)]);
        }
        self.call(method, request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_refusals_are_not_retried_and_transient_ones_are() {
        for code in [
            "invalid_blocks",
            "invalid_blocks_format",
            "msg_too_long",
            "channel_not_found",
            "not_in_channel",
            "missing_scope",
            "invalid_auth",
        ] {
            assert!(permanent_code(code), "{code}");
        }
        for code in [
            "internal_error",
            "service_unavailable",
            "ratelimited",
            "request_timeout",
            "unknown_error",
        ] {
            assert!(!permanent_code(code), "{code}");
        }
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
        ] {
            assert!(permanent_status(status), "{status}");
        }
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(!permanent_status(status), "{status}");
        }
    }
}

//! Loopback ingress for signed Forgejo deliveries.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use tokio::net::TcpListener;
use url::{Host, Url};

use super::ForgejoForge;
use crate::forge::{ResolvedRepo, RoleCredential, private_text};
use crate::{Result, invalid, io_err};

mod normalize;
mod review;
mod sync;
use normalize::Delivery;

pub const ROLE: &str = "forge-adaptor";
const SIGNATURE: &str = "x-forgejo-signature";
const EVENT: &str = "x-forgejo-event";
const EVENT_TYPE: &str = "x-forgejo-event-type";
const MAX_BODY: usize = 4 * 1024 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

struct Ingress {
    path: String,
    key: Hmac<Sha256>,
    main_branch: String,
    subscriptions: Vec<String>,
    review_bot: String,
    repos: BTreeMap<String, ForgejoForge<'static>>,
    bus: Bus,
    stats: Arc<Stats>,
}

#[derive(Default)]
pub struct Stats {
    rejected: AtomicU64,
}

impl Stats {
    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    fn reject(&self, status: StatusCode) -> StatusCode {
        let rejected = self.rejected.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::warn!(
            status = status.as_u16(),
            rejected,
            "Forgejo delivery rejected"
        );
        status
    }
}

pub struct Receiver {
    listener: TcpListener,
    ingress: Arc<Ingress>,
}

impl Receiver {
    /// Bind to a named webhook's HTTP URL and admit active Forgejo
    /// repositories provisioned for that hook.
    pub async fn bind(cfg: &Config, hook: &str, bus: Bus) -> Result<Self> {
        if bus.credential_role() != Some(ROLE) {
            return Err(invalid(
                "Forgejo adaptor requires a hub NKey with role forge-adaptor",
            ));
        }
        let forge = cfg
            .forge
            .as_ref()
            .ok_or_else(|| invalid("no [forge] inventory"))?;
        let webhook = forge
            .webhooks
            .get(hook)
            .ok_or_else(|| invalid("no such configured forge webhook"))?;
        if !webhook
            .events
            .iter()
            .any(|event| Delivery::supports_subscription(event))
        {
            return Err(invalid(
                "the selected Forgejo webhook has no supported subscriptions",
            ));
        }
        let (addr, path) = endpoint(&webhook.url)?;
        let key = signing_key(Path::new(&webhook.secret_file))?;
        let mut repos = BTreeMap::new();
        for repo in &cfg.github.repos {
            let provisioned = forge
                .repositories
                .get(repo)
                .is_some_and(|inventory| inventory.webhooks.iter().any(|name| name == hook));
            if !provisioned {
                continue;
            }
            let resolved = cfg.resolve_forge_repo(repo)?;
            if resolved.provider.is_github() {
                continue;
            }
            let token_file = cfg.profile_token_file(&resolved).ok_or_else(|| {
                invalid(
                    "a Forgejo webhook repository needs a read token in [github.profile_tokens]",
                )
            })?;
            let credential = RoleCredential {
                token_file: Some(token_file.into()),
                ..RoleCredential::default()
            };
            let resolved = ResolvedRepo::from_config(resolved);
            if repos
                .insert(
                    resolved.full_name().to_ascii_lowercase(),
                    ForgejoForge::from_resolved(resolved, credential)?,
                )
                .is_some()
            {
                return Err(invalid(
                    "the selected Forgejo webhook has ambiguous repository names",
                ));
            }
        }
        if repos.is_empty() {
            return Err(invalid(
                "no active Forgejo repositories reference the selected webhook",
            ));
        }
        let main_branch = cfg
            .forge_install
            .as_ref()
            .map_or("main", |install| install.main_branch.as_str())
            .to_owned();
        let listener = TcpListener::bind(addr)
            .await
            .map_err(io_err("could not bind the Forgejo adaptor"))?;
        Ok(Self {
            listener,
            ingress: Arc::new(Ingress {
                path,
                key,
                main_branch,
                subscriptions: webhook.events.clone(),
                review_bot: cfg.github.review_bot.clone(),
                repos,
                bus,
                stats: Arc::default(),
            }),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.ingress.stats.clone()
    }

    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let router = Router::new().fallback(receive).with_state(self.ingress);
        axum::serve(self.listener, router)
            .with_graceful_shutdown(shutdown)
            .await
    }
}

fn endpoint(value: &str) -> Result<(SocketAddr, String)> {
    let invalid_url = || {
        invalid(
            "the Forgejo webhook URL must be HTTP with a loopback IP and no userinfo, query or fragment",
        )
    };
    let url = Url::parse(value).map_err(|_| invalid_url())?;
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        _ => return Err(invalid_url()),
    };
    if !ip.is_loopback()
        || url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_url());
    }
    let port = url.port_or_known_default().expect("HTTP port");
    Ok((SocketAddr::new(ip, port), url.path().to_owned()))
}

fn signing_key(path: &Path) -> Result<Hmac<Sha256>> {
    let unreadable = || invalid("could not read a private Forgejo webhook secret");
    let text = private_text::read(path).ok_or_else(unreadable)?;
    let secret = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if secret.trim().is_empty() || secret.chars().any(char::is_control) {
        return Err(unreadable());
    }
    Ok(Hmac::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length"))
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).into_iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

async fn signed_body(
    key: &Hmac<Sha256>,
    headers: &HeaderMap,
    body: Body,
) -> std::result::Result<axum::body::Bytes, StatusCode> {
    let mut signature = [0; 32];
    let supplied = single_header(headers, SIGNATURE).ok_or(StatusCode::UNAUTHORIZED)?;
    hex::decode_to_slice(supplied.as_bytes(), &mut signature)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let bytes = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let mut mac = key.clone();
    mac.update(&bytes);
    mac.verify_slice(&signature)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    Ok(bytes)
}

async fn receive(State(ingress): State<Arc<Ingress>>, request: Request) -> StatusCode {
    if request.uri().path() != ingress.path {
        return StatusCode::NOT_FOUND;
    }
    if request.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED;
    }
    match delivery(&ingress, request).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(status) => ingress.stats.reject(status),
    }
}

async fn delivery(ingress: &Ingress, request: Request) -> std::result::Result<(), StatusCode> {
    let (parts, body) = request.into_parts();
    let bytes = signed_body(&ingress.key, &parts.headers, body).await?;
    let event = single_header(&parts.headers, EVENT)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if !Delivery::supports_header(event) {
        return Ok(());
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let Some(delivery) = Delivery::route(event, &payload) else {
        return Ok(());
    };
    let event_type = parts
        .headers
        .contains_key(EVENT_TYPE)
        .then(|| {
            single_header(&parts.headers, EVENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .ok_or(StatusCode::BAD_REQUEST)
        })
        .transpose()?;
    if !delivery.in_scope(event_type, &ingress.subscriptions) {
        return Ok(());
    }
    let full_name = payload["repository"]["full_name"]
        .as_str()
        .ok_or(StatusCode::BAD_REQUEST)?;
    let Some(repo) = ingress.repos.get(&full_name.to_ascii_lowercase()) else {
        return Ok(());
    };
    for event in delivery
        .normalize(
            repo,
            &ingress.main_branch,
            &ingress.review_bot,
            &payload,
            hgl_ai_proto::utc_now_stamp(),
        )
        .await?
    {
        ingress
            .bus
            .publish_hub_event(&event)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

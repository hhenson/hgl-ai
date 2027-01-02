//! Loopback ingress for signed Forgejo deliveries.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use hgl_ai_kit::{Check, Hub, Service, settings::HubSettings};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use url::{Host, Url};

use super::ForgejoForge;
pub use crate::comparison::Figures as ComparisonFigures;
use crate::{
    Result,
    http::{Http, Transport},
    invalid, private_text,
};
mod closes;
mod comments;
mod decisions;
pub use decisions::Figures as DecidedFigures;
mod due;
mod figures;
mod find;
mod followed;
pub use find::Figures as FindFigures;
mod landings;
pub use landings::Figures as LandedFigures;
mod later;
mod live;
mod missed;
mod pulls;
pub use pulls::Figures as ReadFigures;
mod read;
mod ready;
mod receipts;
pub use ready::{Figures as RefusedFigures, Row as ReadyRow};
pub use receipts::Figures as ReceiptFigures;
mod record;
mod recovery;
mod resend;
mod risk;
pub(crate) mod rules;
pub use risk::Figures;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use risk::UNACCOUNTED;
#[cfg(target_os = "linux")]
pub(crate) use risk::{missing_label, watched};

mod normalize;
mod review;
mod standby;
pub use standby::Figures as StandbyFigures;
mod sync;
pub(crate) use sync::Anchor;
mod threads;
mod tiers;
mod turns;
use normalize::Delivery;
pub use tiers::Figures as TierFigures;
mod write;
pub use write::Figures as WriteFigures;

pub const ROLE: &str = "forge";

/// `[forge.http]` of the host file. Read at the start only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpFigures {
    /// How long one HTTP request to the forge may take.
    pub timeout_s: u32,
}

impl Default for HttpFigures {
    fn default() -> Self {
        Self {
            timeout_s: crate::http::TIMEOUT_S,
        }
    }
}

impl HttpFigures {
    pub(crate) fn valid(self) -> Result<Self> {
        if self.timeout_s == 0 {
            return Err(invalid("a figure of [forge.http] is 0"));
        }
        Ok(self)
    }

    pub(crate) fn timeout(self) -> Duration {
        Duration::from_secs(self.timeout_s.into())
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub hub: HubSettings,
    pub url: String,
    pub events: Vec<String>,
    #[serde(default)]
    pub ready: Vec<ReadyRow>,
    #[serde(default)]
    pub refused: RefusedFigures,
    pub secret_file: String,
    pub token_file: String,
    pub api_base: String,
    pub owner: String,
    pub repositories: Vec<String>,
    pub main_branch: String,
    /// The root-owned landing settings: which repositories v3 only follows.
    #[serde(default)]
    pub landing_settings: Option<String>,
    pub review_bot: String,
    #[serde(default)]
    pub http: HttpFigures,
    #[serde(default, rename = "override")]
    pub overrides: crate::way::Figures,
    #[serde(default)]
    pub risk: Figures,
    #[serde(default)]
    pub read: ReadFigures,
    #[serde(default)]
    pub tier: TierFigures,
    #[serde(default)]
    pub landed: LandedFigures,
    #[serde(default)]
    pub decided: DecidedFigures,
    #[serde(default)]
    pub write: WriteFigures,
    #[serde(default)]
    pub receipt: ReceiptFigures,
    #[serde(default)]
    pub find: FindFigures,
    #[serde(default)]
    pub comparison: ComparisonFigures,
    #[serde(default)]
    pub standby: StandbyFigures,
}

struct Comparison {
    figures: figures::Source<ComparisonFigures>,
}

impl Comparison {
    fn new(figures: ComparisonFigures, file: Option<PathBuf>) -> Self {
        Self {
            figures: figures::Source::new(figures, file, |cfg| cfg.comparison.valid()),
        }
    }

    fn now(&self) -> ComparisonFigures {
        self.figures.now().0
    }

    fn check(&self) -> Check {
        let (figures, wrong) = self.figures.now();
        match wrong {
            None => Check::ok("comparison", figures.to_string()),
            Some(why) => Check::warn(
                "comparison",
                format!("{figures}, as last read: {why}"),
                "correct [forge.comparison] in the host file",
            ),
        }
    }
}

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
    rules: Arc<rules::Rules>,
    rows: ready::Rows,
    refusals: ready::Refusals,
    comparison: Comparison,
    turns: ready::Turns,
    claims: ready::Claims,
    queues: ready::Queues,
    review_bot: String,
    repos: BTreeMap<String, ForgejoForge>,
    hub: Arc<dyn Hub>,
    order: [Mutex<()>; 64],
    docs: risk::Documents,
    deferred: read::Deferred,
    snapshots: read::Snapshots,
    anchors: record::anchors::Queue,
    kept: resend::Kept,
    pulls: pulls::Pulls,
    tiers: tiers::Tiers,
    landings: landings::Landings,
    decisions: decisions::Decisions,
    receipts: receipts::Receipts,
    comments: comments::Accepted,
    find: find::Texts,
    later: later::Later,
    writes: write::Writes,
    standby: figures::Source<StandbyFigures>,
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
    address: SocketAddr,
    ingress: Arc<Ingress>,
    initial: Settings,
    file: Option<PathBuf>,
}

impl Receiver {
    /// `file` is the host file that `cfg` came from: `[[forge.ready]]`, `[forge.refused]`,
    /// `[forge.comparison]`, `[forge.risk]`, `[forge.read]`, `[forge.tier]`, `[forge.landed]`,
    /// `[forge.decided]`, `[forge.write]`, `[forge.receipt]`, `[forge.find]` and
    /// `[forge.standby]` are read again there, and the landing settings in their own file.
    /// [`Self::run`] binds the address.
    pub fn new(cfg: &Settings, file: Option<PathBuf>, hub: Arc<dyn Hub>) -> Result<Self> {
        if hub.identity() != ROLE {
            return Err(invalid("expected the forge hub identity"));
        }
        rules::validate_events(&cfg.events)?;
        let http_figures = cfg.http.valid()?;
        cfg.overrides.valid()?;
        let rows = ready::Rows::new(ready::valid(cfg)?, file.clone())
            .following(followed::Followed::open(cfg.landing_settings.as_deref())?);
        let refusals = ready::Refusals::new(cfg.refused.valid()?, file.clone());
        let comparison = Comparison::new(cfg.comparison.valid()?, file.clone());
        let figures = cfg.risk.valid()?;
        let pulls = pulls::Pulls::new(cfg.read.valid()?, file.clone());
        let tiers = tiers::Tiers::new(cfg.tier.valid()?, file.clone());
        let landings = landings::Landings::new(cfg.landed.valid()?, file.clone());
        let decided = cfg.decided.clone().valid()?;
        let decisions = decisions::Decisions::new(decided, file.clone());
        let writes = write::Writes::new(
            cfg.write.valid_for(http_figures.timeout_s)?,
            http_figures.timeout_s,
            file.clone(),
        );
        let receipts = receipts::Receipts::new(cfg.receipt.valid()?, file.clone());
        let texts = cfg.find.clone().valid()?;
        let standby = standby::source(cfg, file.clone())?;
        let (address, path) = endpoint(&cfg.url)?;
        let key = signing_key(Path::new(&cfg.secret_file))?;
        let token = private_text::read(Path::new(&cfg.token_file))
            .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or_else(|| invalid("expected a private forge API token"))?;
        let api = Url::parse(&cfg.api_base).map_err(|_| invalid("invalid forge API URL"))?;
        if !(api.scheme() == "https"
            || (api.scheme() == "http"
                && api.host().is_some_and(|host| match host {
                    Host::Ipv4(ip) => ip.is_loopback(),
                    Host::Ipv6(ip) => ip.is_loopback(),
                    _ => false,
                })))
            || !api.username().is_empty()
            || api.password().is_some()
            || api.query().is_some()
            || api.fragment().is_some()
        {
            return Err(invalid(
                "expected HTTPS or loopback HTTP forge API without credentials, query or fragment",
            ));
        }
        if !hgl_ai_kit::hub::is_repo(&cfg.owner)
            || cfg.main_branch.is_empty()
            || cfg.repositories.is_empty()
        {
            return Err(invalid("missing or invalid forge repository settings"));
        }
        let http: Arc<dyn Transport> = Arc::new(Http::with_timeout(http_figures.timeout())?);
        let others = find::Others::default();
        let transport = Arc::new(find::Counted {
            inner: http.clone(),
            others: others.clone(),
        });
        let mut repos = BTreeMap::new();
        for name in &cfg.repositories {
            let repo = ForgejoForge {
                owner: cfg.owner.clone(),
                repo: name.clone(),
                api_base: api.as_str().trim_end_matches('/').into(),
                transport: transport.clone(),
                token: token.clone(),
            };
            repo.repo_api(name)?;
            if repos
                .insert(repo.full(name).to_ascii_lowercase(), repo)
                .is_some()
            {
                return Err(invalid("ambiguous repository names"));
            }
        }
        let copied = repos
            .values()
            .map(|repo| find::yielding(repo, http.clone(), &others))
            .collect();
        let find = find::Texts::new(copied, texts.place(), texts, file.clone());
        let rules = Arc::new(rules::Rules::default());
        let mut ingress = Ingress {
            path,
            key,
            main_branch: cfg.main_branch.clone(),
            subscriptions: cfg.events.clone(),
            rules: rules.clone(),
            rows,
            refusals,
            comparison,
            turns: Default::default(),
            claims: Default::default(),
            queues: Default::default(),
            review_bot: cfg.review_bot.clone(),
            docs: risk::Documents::new(&repos, figures, file.clone()),
            pulls,
            tiers,
            landings,
            decisions,
            receipts,
            comments: Default::default(),
            find,
            later: Default::default(),
            writes,
            standby,
            repos,
            hub,
            stats: Arc::default(),
            deferred: Default::default(),
            snapshots: Default::default(),
            anchors: Default::default(),
            kept: Default::default(),
            order: std::array::from_fn(|_| Mutex::new(())),
        };
        ingress.comparison.figures.follow(&rules, |f| &f.comparison);
        ingress.refusals.figures.follow(&rules, |f| &f.refused);
        ingress.docs.risk.figures.follow(&rules, |f| &f.risk);
        ingress.docs.review.figures.follow(&rules, |f| &f.risk);
        ingress.pulls.figures.follow(&rules, |f| &f.read);
        ingress.tiers.figures.follow(&rules, |f| &f.tier);
        ingress.landings.figures.follow(&rules, |f| &f.landed);
        ingress.decisions.figures.follow(&rules, |f| &f.decided);
        ingress.writes.figures.follow(&rules, |f| &f.write);
        ingress.receipts.figures.follow(&rules, |f| &f.receipt);
        ingress.find.figures.follow(&rules, |f| &f.find);
        ingress
            .find
            .figures
            .limit_by_local(FindFigures::limit_visibility);
        ingress.standby.follow(&rules, |f| &f.standby);
        Ok(Self {
            address,
            ingress: Arc::new(ingress),
            initial: cfg.clone(),
            file,
        })
    }

    /// Serve until `stop`, first as a standby while another adaptor has the address.
    pub async fn run(self, stop: impl Future<Output = ()>) -> anyhow::Result<()> {
        let Self {
            address,
            ingress,
            initial,
            file,
        } = self;
        let rules = ingress.rules.clone();
        let hub = ingress.hub.clone();
        let timeout_s = initial.http.timeout_s;
        let mut stop = std::pin::pin!(stop);
        tokio::select! {
            biased;
            () = &mut stop => return Ok(()),
            () = rules.refresh(hub.as_ref(), &initial, file.as_deref(), timeout_s) => (),
        }
        tokio::select! {
            result = Self::serve(address, ingress, stop) => result,
            () = rules.follow(hub.as_ref(), &initial, file.as_deref(), timeout_s) => unreachable!(),
        }
    }

    async fn serve(
        address: SocketAddr,
        ingress: Arc<Ingress>,
        stop: impl Future<Output = ()>,
    ) -> anyhow::Result<()> {
        let mut stop = std::pin::pin!(stop);
        let hub = Arc::new(later::LaterHub::standby(ingress.clone()));
        let standby = Service::new(ROLE, env!("CARGO_PKG_VERSION"), hub);
        let bind = async || TcpListener::bind(address).await;
        let bound = standby::bound(&ingress, standby, bind, stop.as_mut()).await?;
        let Some(listener) = bound else {
            return Ok(());
        };
        tokio::select! {
            biased;
            () = &mut stop => return Ok(()),
            loaded = load(&ingress) => loaded?,
        }
        let listener = listener.into_std()?;
        // The address stays this adaptor's until it ends, also once it takes no webhook.
        let held = TcpListener::from_std(listener.try_clone()?)?;
        let listener = TcpListener::from_std(listener)?;
        let (close, closed) = oneshot::channel::<()>();
        let mut served = std::pin::pin!(serve(listener, ingress.clone(), closed));
        tokio::select! {
            result = &mut served => return Ok(result?),
            result = work(ingress.clone(), stop) => result?,
        }
        // Forgejo does not send a webhook again, so those that have begun are answered. All
        // else goes on from the documents at the next start.
        let _ = close.send(());
        tracing::info!("stopping: no new webhook, and those that run are answered");
        let (clock, drain_s) = (ingress.hub.clock(), ingress.standby.now().0.drain_s);
        let end = clock.now() + Duration::from_secs(drain_s.into());
        tokio::select! {
            biased;
            result = served => result?,
            result = refuse(held) => result?,
            () = clock.until(end) => {
                tracing::warn!("a webhook is not answered in {drain_s}s: it is cut");
            }
        }
        Ok(())
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.ingress.stats.clone()
    }
}

/// Until `closed`, and then until each webhook that has begun is answered.
async fn serve(
    listener: TcpListener,
    ingress: Arc<Ingress>,
    closed: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let router = Router::new().fallback(receive).with_state(ingress);
    axum::serve(listener, router)
        .with_graceful_shutdown(async { drop(closed.await) })
        .await
}

/// Answer each new webhook at once, so that its sender does not wait for this one's end.
async fn refuse(listener: TcpListener) -> std::io::Result<()> {
    let router = Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE });
    axum::serve(listener, router).await
}

/// What a stop left, and what came since.
async fn load(ingress: &Arc<Ingress>) -> anyhow::Result<()> {
    resend::load(ingress).await?;
    ready::load(ingress).await?;
    risk::load(ingress).await?;
    tiers::load(ingress).await?;
    landings::load(ingress).await?;
    decisions::load(ingress).await?;
    receipts::load(ingress).await?;
    Ok(())
}

async fn work(
    ingress: Arc<Ingress>,
    mut stop: Pin<&mut impl Future<Output = ()>>,
) -> anyhow::Result<()> {
    let mut histories = tokio::task::JoinSet::new();
    histories.spawn(record::anchors::work(ingress.clone()));
    let read = async {
        // First what landed, so the scan does not report its issue as open.
        landings::once(&ingress).await;
        for (repo, number) in ingress.reconcile().await? {
            ingress.defer(repo, number);
        }
        risk::start(&ingress).await?;
        anyhow::Ok(())
    };
    tokio::select! {
        biased;
        () = &mut stop => return Ok(()),
        read = read => read?,
    }
    let mut workers = ready::workers(&ingress);
    workers.spawn(risk::work(ingress.clone(), risk::Kind::Risk));
    workers.spawn(risk::work(ingress.clone(), risk::Kind::OwnerReview));
    workers.spawn(pulls::work(ingress.clone()));
    workers.spawn(tiers::work(ingress.clone()));
    workers.spawn(landings::work(ingress.clone()));
    workers.spawn(decisions::work(ingress.clone()));
    workers.spawn(receipts::work(ingress.clone()));
    workers.spawn(resend::work(ingress.clone()));
    workers.spawn(later::work(ingress.clone()));
    workers.spawn(find_work(ingress.clone()));
    let hub = Arc::new(later::LaterHub::new(ingress.clone()));
    let started = Service::new(ROLE, env!("CARGO_PKG_VERSION"), hub)
        .consume(&[
            ready::SUBJECT,
            tiers::SUBJECT,
            landings::SUBJECT,
            decisions::DECIDED,
            decisions::ANSWER,
            receipts::SUBJECT,
            receipts::BLOCKED,
            receipts::DONE,
        ])
        .ways(&["read"])
        .start(read::Reader(ingress.clone()));
    let mut running = tokio::select! {
        biased;
        () = &mut stop => return Ok(()),
        started = started => started?,
    };
    let service = async move {
        let stopped = tokio::select! {
            biased;
            // No status is waited for, so this is the service's own end.
            _ = running.wait(|_| false) => false,
            () = &mut stop => true,
        };
        match stopped {
            true => running.stop_in_time().await,
            false => running.join().await,
        }
    };
    let refreshes = ingress.refreshes();
    tokio::pin!(service, refreshes);
    tokio::select! {
        result = &mut service => result?,
        () = &mut refreshes => anyhow::bail!("forge refresh stopped"),
        Some(result) = histories.join_next() => {
            result?;
            anyhow::bail!("branch history worker stopped");
        }
        Some(result) = workers.join_next() => {
            result?;
            anyhow::bail!("forge worker stopped");
        }
    }
    Ok(())
}

async fn find_work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    ingress.find.work(clock.as_ref()).await;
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

impl Ingress {
    /// The copy of the issues reads this item again: the adaptor wrote on it, or the operator
    /// asks for it. The webhook of it can be lost, or never come.
    fn changed(&self, repo: &str, number: u64) {
        self.find.hear(repo, number, self.hub.clock().now());
    }
}

/// Tell the copy of the issues what a signed delivery is about, also one that has no event.
fn hear(ingress: &Ingress, payload: &Value) {
    let repository = &payload["repository"];
    let name = repository["full_name"].as_str().unwrap_or_default();
    let Some(repo) = ingress.repos.get(&name.to_ascii_lowercase()) else {
        return;
    };
    // Where it does not say, the copy's own question to the forge decides.
    let owner = &repository["owner"]["visibility"];
    let hidden = !owner.is_null() && owner != "public";
    if repository["private"] == true || repository["internal"] == true || hidden {
        ingress.find.hide(&repo.repo);
    }
    let mut items = ["issue", "pull_request"].into_iter();
    if let Some(number) = items.find_map(|item| payload[item]["number"].as_u64()) {
        let now = ingress.hub.clock().now();
        ingress.find.hear(&repo.repo, number, now);
    }
}

async fn delivery(ingress: &Ingress, request: Request) -> std::result::Result<(), StatusCode> {
    let (parts, body) = request.into_parts();
    let bytes = signed_body(&ingress.key, &parts.headers, body).await?;
    let event = single_header(&parts.headers, EVENT)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let supported = Delivery::supports_header(event);
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) if !supported => return Ok(()),
        Err(_) => return Err(StatusCode::BAD_REQUEST),
    };
    // Whatever becomes of this delivery: the copy reads the item itself.
    hear(ingress, &payload);
    if !supported {
        return Ok(());
    }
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
    let live = ingress.rules.get(|f| &f.events);
    let subscriptions = live.as_deref().unwrap_or(&ingress.subscriptions);
    if !delivery.in_scope(event_type, subscriptions) {
        return Ok(());
    }
    let full_name = payload["repository"]["full_name"]
        .as_str()
        .ok_or(StatusCode::BAD_REQUEST)?;
    let Some(repo) = ingress.repos.get(&full_name.to_ascii_lowercase()) else {
        return Ok(());
    };
    if matches!(delivery, Delivery::Push) {
        // Only pushes that move a PR have a v3 contract, via pull_request_sync.
        return Ok(());
    }
    let number = delivery.number(&payload)?;
    let notice = matches!(delivery, Delivery::Sync).then(|| payload.clone());
    let deletion = if let Delivery::Comment { pull } = delivery
        && payload["action"] == "deleted"
    {
        let comment = normalize::id(&payload["comment"]["id"])?;
        if pull
            && payload["pull_request"].is_object()
            && payload["pull_request"]["number"] != number
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Some(resend::Deletion {
            full: repo.full(&repo.repo),
            number,
            comment,
            pull,
        })
    } else {
        None
    };
    let result = record_delivery(ingress, repo, number, delivery, payload, subscriptions).await;
    if let Some(deletion) = deletion
        && let Err(status) = result
    {
        ingress.retry_deletion(repo, deletion, status).await;
    }
    if let Some(notice) = notice {
        ingress.tried(repo, number, notice, result);
    }
    // Forgejo need not send this delivery again. Read the item itself
    // once the unskip that holds its cursor has finished.
    if result == Err(StatusCode::LOCKED) {
        ingress.defer(repo, number);
    }
    result
}

async fn record_delivery(
    ingress: &Ingress,
    repo: &ForgejoForge,
    number: u64,
    delivery: Delivery,
    payload: Value,
    subscriptions: &[String],
) -> std::result::Result<(), StatusCode> {
    let key = record::key(&repo.repo, number);
    let _guard = ingress.lock(&key).await;
    let hub = ingress.hub.as_ref();
    let about = delivery.concerns(number, &payload);
    if !matches!(about, risk::Subject::Issue(_)) {
        // Whatever becomes of this delivery. The read waits for the lock.
        ingress.pulls.due(&repo.repo, number, hub.clock().now());
    }
    // Before anything replaces or drops what the hook shows: its labels are a
    // sighting that the forge may not repeat. A changed inline comment can name
    // a closing issue, and no event says so, nor of a review that was withdrawn.
    let names = delivery.shown(&payload);
    let silent = matches!(delivery, Delivery::Threads | Delivery::ReviewChanged(_));
    let _fences = if !names.is_empty() || silent {
        let docs = &ingress.docs;
        let fences = docs.before(hub, &repo.repo, about, &names, silent).await;
        Some(fences.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?)
    } else {
        None
    };
    if let Delivery::Comment { pull } = delivery
        && payload["action"] != "deleted"
    {
        record::resume(hub, &ingress.docs, &key).await?;
        if record::superseded(hub, repo, number, pull, &payload).await? {
            return Ok(());
        }
    }
    let (delivery, payload, pushes) = delivery.current(ingress, repo, number, payload).await?;
    // These two have the live issue now, and a comment has the one of its own time.
    if matches!(delivery, Delivery::Issue | Delivery::IssueLabel)
        && payload["issue"]["state"] == "closed"
    {
        ingress.landings.closed(&repo.repo, number);
    }
    let events = ingress
        .observations(repo, delivery, &payload, Some(subscriptions), pushes)
        .await?;
    record::publish(
        ingress.hub.as_ref(),
        &ingress.docs,
        repo,
        events,
        &payload,
        None,
    )
    .await
}

#[cfg(test)]
mod tests;

//! What the installers need from the hub, behind a trait so tests run without one.

use std::future::Future;
use std::time::Duration;

use hgl_ai_bus::timers::KV_TIMERS;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::Config;
use hgl_ai_proto::build::{KV_BUILD, KV_VERDICTS};
use hgl_ai_proto::{
    HUB_API_PREFIX, HostRecord, KV_CANARY, KV_CAPS, KV_CONSOLE, KV_ENDED, KV_HOSTS, KV_LOCKS,
    KV_METRICS, KV_PRECHECK, KV_PRECHECK_REQUESTS, KV_PRECHECK_RUNS, KV_SCREEN, KV_SLACK, KV_STATE,
    KV_THREADS, KV_TREES, KV_USAGE, STREAM_EVENTS, STREAM_NOTES, STREAM_OWNER, STREAM_TURNS,
    STREAM_USAGE,
};

use crate::sys::System;
use crate::users::Role;

/// An active build recipe stored on the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRecipe {
    pub repo: String,
    pub content: Vec<u8>,
    pub revision: u64,
}

/// Snapshot of the scheduler's heartbeat and registered schedules for `doctor` (hgl-ai#1018).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulerHealth {
    pub hb: Option<hgl_ai_proto::timer::Hb>,
    pub schedules: Vec<hgl_ai_proto::timer::ScheduleState>,
}

pub trait Hub {
    /// Cutoff for the previous release key, after the server confirms rotation.
    fn state_sequence(
        &self,
        cfg: &Config,
        admin: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<u64, String>> {
        async {
            let hub = connect_as(cfg, Some(admin)).await?;
            let stream = hub
                .js
                .get_stream(format!("KV_{KV_STATE}"))
                .await
                .map_err(|e| e.to_string())?;
            Ok(stream.cached_info().state.last_sequence)
        }
    }
    /// Connect with the host configuration (client install).
    fn check(&self, cfg: &Config) -> impl Future<Output = Result<(), BusError>>;
    /// Authenticate an explicitly supplied role, independently of the installer environment.
    fn check_credential(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<(), BusError>> {
        async {
            Bus::connect_configured(cfg, Some(credential))
                .await
                .map(drop)
        }
    }
    /// Connect and create the streams and buckets, the timer primitives included
    /// (server install, and every hub start as the configured admin).
    fn provision(
        &self,
        cfg: &Config,
        sys: &dyn System,
    ) -> impl Future<Output = Result<(), BusError>>;
    /// [`provision`](Self::provision) with an explicitly supplied credential, ignoring
    /// ambient overrides (`HGL_AI_HUB_CREDENTIAL`).
    fn provision_credential(
        &self,
        cfg: &Config,
        sys: &dyn System,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<(), BusError>> {
        async { provision_as(cfg, sys, Some(credential)).await }
    }
    /// Doctor: `Err` when unreachable, else the streams and buckets that are missing, of
    /// those the credential's role may look up by the access table.
    fn health(&self, cfg: &Config) -> impl Future<Output = Result<Vec<String>, String>>;
    /// Doctor (hgl-ai#1018): scheduler heartbeat and registered schedules from `HGL_TIMERS`.
    fn scheduler_health(
        &self,
        cfg: &Config,
    ) -> impl Future<Output = Result<SchedulerHealth, String>>;
    /// [`health`](Self::health) with an explicitly supplied credential, ignoring ambient
    /// overrides (`HGL_AI_HUB_CREDENTIAL`).
    fn health_credential(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<Vec<String>, String>> {
        async { health_as(cfg, Some(credential)).await }
    }
    /// Slack startup status: `None` if unrecorded, `ok` on success, otherwise the error.
    fn slack_startup(&self, cfg: &Config) -> impl Future<Output = Result<Option<String>, String>>;
    /// Latest sample stored by the controller inbox watchdog.
    fn controller_inbox(
        &self,
        cfg: &Config,
    ) -> impl Future<Output = Result<Option<hgl_ai_bus::InboxCheck>, String>>;
    /// Doctor: `Some(true)` when the hub lets this host's hub user subscribe to `_INBOX.>`,
    /// every client's replies (a `nats.conf` from before hgl-ai#111), `Some(false)` when it
    /// refuses. `None`: cannot tell (unreachable, no answer in time, the shared token, or a
    /// credential that is or may be the admin's).
    fn shared_inbox(&self, cfg: &Config) -> impl Future<Output = Option<bool>>;
    /// [`shared_inbox`](Self::shared_inbox) with an explicitly supplied credential,
    /// ignoring ambient overrides (`HGL_AI_HUB_CREDENTIAL`).
    fn shared_inbox_credential(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Option<bool>> {
        async { shared_inbox_as(cfg, Some(credential)).await }
    }
    /// Doctor, on the hub's host: the consumers on the telemetry streams that outlive a
    /// page ([`lasting_consumers`]), as `<stream>/<name>`.
    fn durables(&self, cfg: &Config) -> impl Future<Output = Result<Vec<String>, String>>;
    /// Doctor (`hub boundary`, any host): write `HGL_CANARY`, which no role may, directly
    /// and by the reply route, then read it back: a breach detector, never proof of
    /// isolation. `Ok(None)`: the admin, who may write anything, is not tried.
    fn boundary(&self, cfg: &Config) -> impl Future<Output = Result<Option<Boundary>, String>>;
    /// Probe with an already validated stack credential, ignoring ambient overrides.
    fn boundary_credential(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<Option<Boundary>, String>> {
        async { probe_boundary(connect_as(cfg, Some(credential)).await?).await }
    }
    /// Doctor, on the hub's host (`hub clients`): the live hosts' records.
    fn hosts(&self, cfg: &Config) -> impl Future<Output = Result<Vec<HostRecord>, String>>;
    /// [`hosts`](Self::hosts) with an explicitly supplied credential, ignoring ambient
    /// overrides (`HGL_AI_HUB_CREDENTIAL`).
    fn hosts_credential(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<Vec<HostRecord>, String>> {
        async { hosts_as(cfg, Some(credential)).await }
    }
    /// Append one JSON record of a forge difference restored by `doctor --fix`. The exact
    /// retained record is idempotent, so a lost response can be retried safely.
    fn record_forge_fix(
        &self,
        cfg: &Config,
        record: &str,
    ) -> impl Future<Output = Result<(), String>>;
    /// Doctor: every active recipe in the build bucket.
    fn active_recipes(
        &self,
        cfg: &Config,
    ) -> impl Future<Output = Result<Vec<ActiveRecipe>, String>>;
    /// Doctor (`builder role`, BUILD-16): why `credential`'s hub user may not write
    /// `HGL_VERDICTS` ([`Bus::verdict_write_denial`]); `None` when it may.
    fn builder_role(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> impl Future<Output = Result<Option<String>, String>>;
    /// Doctor (`hub version`): the version the hub's server reports.
    fn server_version(&self, cfg: &Config) -> impl Future<Output = Result<String, String>>;
    /// Doctor (`train runner`): who holds `repo`'s landing lock now.
    fn train_holder(
        &self,
        cfg: &Config,
        repo: &str,
    ) -> impl Future<Output = Result<Option<String>, String>>;
}

/// A consumer on the telemetry streams that lives on without its page: durable, or with an
/// inactive threshold above this.
pub const LASTING: Duration = Duration::from_secs(3600);

/// The consumers on the streams of the buckets the console's page reads
/// ([`crate::users::VIEWER_BUCKETS`]) that outlive a page ([`LASTING`]), as
/// `<stream>/<name>`. No part of the fleet makes one there, but the `viewer` user can:
/// subjects cannot stop a `durable_name` or an `inactive_threshold` in a consumer create's
/// body (docs/design.md §9). Also every viewer consumer, lasting or not, on a bucket the
/// viewer no longer reads ([`crate::users::VIEWER_RETIRED_BUCKETS`]).
pub async fn lasting_consumers(js: &async_nats::jetstream::Context) -> Result<Vec<String>, String> {
    use futures::StreamExt;
    let mut out = Vec::new();
    // Of a bucket the viewer no longer reads, every consumer of its, lasting or not.
    for b in crate::users::VIEWER_RETIRED_BUCKETS {
        out.extend(viewer_consumers(js, b).await?);
    }
    for b in crate::users::VIEWER_BUCKETS {
        let name = format!("KV_{b}");
        let stream = js
            .get_stream(&name)
            .await
            .map_err(|e| format!("{name}: {e}"))?;
        let mut list = stream.consumers();
        while let Some(c) = list.next().await {
            let c = c.map_err(|e| format!("listing the consumers of {name}: {e}"))?;
            if c.config.durable_name.is_some() || c.config.inactive_threshold > LASTING {
                out.push(format!("{name}/{}", c.name));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Whether a consumer delivers to the viewer's inbox: one the page's `viewer` user made.
fn delivers_to_viewer(c: &async_nats::jetstream::consumer::Config) -> bool {
    c.deliver_subject
        .as_deref()
        .is_some_and(|d| d.starts_with(&format!("{}.", hgl_ai_proto::VIEWER_INBOX)))
}

/// The consumers on bucket `b`'s stream that deliver to the viewer, as `<stream>/<name>`.
async fn viewer_consumers(
    js: &async_nats::jetstream::Context,
    b: &str,
) -> Result<Vec<String>, String> {
    use futures::StreamExt;
    let name = format!("KV_{b}");
    let stream = js
        .get_stream(&name)
        .await
        .map_err(|e| format!("{name}: {e}"))?;
    let mut out = Vec::new();
    let mut list = stream.consumers();
    while let Some(c) = list.next().await {
        let c = c.map_err(|e| format!("listing the consumers of {name}: {e}"))?;
        if delivers_to_viewer(&c.config) {
            out.push(format!("{name}/{}", c.name));
        }
    }
    Ok(out)
}

/// Delete the viewer's consumers on the buckets it no longer reads
/// ([`crate::users::VIEWER_RETIRED_BUCKETS`]): a page of an earlier version may hold one,
/// and it would go on delivering what the viewer may no longer read. Returns them.
/// A consumer delete refused because the consumer is gone (JetStream 10014), as the bus
/// reads it (hgl-ai#192).
fn consumer_gone(e: &async_nats::jetstream::stream::ConsumerError) -> bool {
    matches!(
        e.kind(),
        async_nats::jetstream::stream::ConsumerErrorKind::JetStream(j)
            if j.error_code() == async_nats::jetstream::ErrorCode::CONSUMER_NOT_FOUND
    )
}

/// Each retired one is named by the cleanup that deleted it; one another cleanup deleted
/// first counts as done, any other refusal is returned.
pub async fn retire_viewer_consumers(
    js: &async_nats::jetstream::Context,
) -> Result<Vec<String>, String> {
    let mut gone = Vec::new();
    for b in crate::users::VIEWER_RETIRED_BUCKETS {
        for c in viewer_consumers(js, b).await? {
            let (stream, name) = c.split_once('/').expect("stream/name");
            let s = js
                .get_stream(stream)
                .await
                .map_err(|e| format!("{stream}: {e}"))?;
            match s.delete_consumer(name).await {
                Ok(_) => gone.push(c),
                // Retired already, by a cleanup running beside this one: done.
                Err(e) if consumer_gone(&e) => {}
                Err(e) => return Err(format!("deleting {c}: {e}")),
            }
        }
    }
    Ok(gone)
}

/// What every path that provisions the hub runs after the provisioning (`server install`,
/// `hgl-ai init`), as `cfg`'s hub user (the admin): retire the viewer's consumers on the
/// buckets it no longer reads. A failure is returned, for the caller to fail on; running it
/// again finishes it. Returns what it did, a line each.
pub async fn upgrade_cleanup(cfg: &Config) -> Result<Vec<String>, String> {
    upgrade_cleanup_as(cfg, config_credential(cfg).map_err(|e| e.to_string())?).await
}

/// [`upgrade_cleanup`] as `cred`: the configuration's own in [`upgrade_cleanup`], an
/// explicitly supplied credential elsewhere (`HGL_AI_HUB_CREDENTIAL` is not read).
async fn upgrade_cleanup_as(
    cfg: &Config,
    cred: Option<hgl_ai_bus::Credential>,
) -> Result<Vec<String>, String> {
    let mut did = Vec::new();
    let gone = retire_viewer_consumers(&connect_as(cfg, cred).await?.js)
        .await
        .map_err(|e| format!("retiring the viewer's consumers: {e}"))?;
    if !gone.is_empty() {
        did.push(format!(
            "retired the viewer's consumers: {}",
            gone.join(", ")
        ));
    }
    Ok(did)
}

/// [`retire_viewer_consumers`] as `cfg`'s hub user.
pub async fn retire_viewer_consumers_as(cfg: &Config) -> Result<Vec<String>, String> {
    retire_viewer_consumers(&jetstream_of(cfg).await?).await
}

/// A plain connection as `cfg`'s credential (no bus, whose permission warnings would
/// print in `doctor`), with the JetStream API where the hub serves it to this user.
#[derive(Clone)]
pub(crate) struct Plain {
    pub(crate) client: async_nats::Client,
    pub(crate) js: async_nats::jetstream::Context,
    /// The hub answered at [`HUB_API_PREFIX`]: this user is in a role account (hgl-ai#141).
    pub(crate) accounts: bool,
    who: Who,
}

/// Who a credential is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    /// The shared token: every right.
    Token,
    /// An NKey user of a known role.
    Role(Role),
    /// An NKey whose role the credential does not say (a bare seed, an unknown name): any
    /// role, the admin too.
    Unknown,
}

/// The credential `cfg` selects for this process: `HGL_AI_HUB_CREDENTIAL` when set, else
/// `hub.token_file` ([`Config::token_file`]).
fn config_credential(cfg: &Config) -> Result<Option<hgl_ai_bus::Credential>, BusError> {
    hgl_ai_bus::read_credential(&cfg.token_file()?)
}

/// Connect as `cfg`'s credential and find the JetStream API as the bus does: under
/// [`HUB_API_PREFIX`] when the hub answers there, else `$JS.API`. A user in one account
/// is refused the probe; the refusal, not the timeout, ends the wait.
async fn connect(cfg: &Config) -> Result<Plain, String> {
    connect_as(cfg, config_credential(cfg).map_err(|e| e.to_string())?).await
}

pub(crate) async fn connect_as(
    cfg: &Config,
    cred: Option<hgl_ai_bus::Credential>,
) -> Result<Plain, String> {
    use async_nats::jetstream;
    // A hub user may subscribe to its own inbox prefix only (hgl-ai#111).
    let inbox = cred.as_ref().and_then(hgl_ai_bus::Credential::inbox_prefix);
    let who = match &cred {
        Some(hgl_ai_bus::Credential::Nkey { role, .. }) => role
            .as_deref()
            .and_then(|r| r.parse().ok())
            .map_or(Who::Unknown, Who::Role),
        _ => Who::Token,
    };
    let (tx, mut refused) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut opts = match cred {
        Some(hgl_ai_bus::Credential::Token(t)) => async_nats::ConnectOptions::with_token(t),
        Some(hgl_ai_bus::Credential::Nkey { seed, .. }) => {
            async_nats::ConnectOptions::with_nkey(seed)
        }
        None => async_nats::ConnectOptions::new(),
    }
    .event_callback(move |e| {
        let tx = tx.clone();
        async move {
            let s = e.to_string();
            if s.to_ascii_lowercase().contains("permissions violation") {
                let _ = tx.send(s);
            }
        }
    });
    if let Some(p) = inbox {
        opts = opts.custom_inbox_prefix(p);
    }
    let client = opts
        .connection_timeout(Duration::from_secs(5))
        .connect(cfg.hub.url.as_str())
        .await
        .map_err(|e| e.to_string())?;
    let imported = jetstream::with_prefix(client.clone(), HUB_API_PREFIX);
    let probe = format!("\"{HUB_API_PREFIX}.INFO\"");
    let accounts = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(5), imported.query_account()) => {
            matches!(r, Ok(Ok(_)))
        }
        () = async {
            while let Some(m) = refused.recv().await {
                if m.contains(&probe) {
                    return;
                }
            }
            std::future::pending::<()>().await
        } => false,
    };
    let js = if accounts {
        imported
    } else {
        jetstream::new(client.clone())
    };
    Ok(Plain {
        client,
        js,
        accounts,
        who,
    })
}

/// The hub's JetStream as `cfg`'s credential.
async fn jetstream_of(cfg: &Config) -> Result<async_nats::jetstream::Context, String> {
    connect(cfg).await.map(|p| p.js)
}

/// Every stream `doctor` looks for, and every bucket.
const STREAMS: [&str; 7] = [
    hgl_ai_proto::host::ORDERS,
    STREAM_NOTES,
    STREAM_OWNER,
    STREAM_TURNS,
    STREAM_USAGE,
    hgl_ai_proto::STREAM_ROUTING,
    STREAM_EVENTS,
];
const BUCKETS: [&str; 20] = [
    hgl_ai_proto::host::BUCKET,
    KV_STATE,
    KV_HOSTS,
    KV_TREES,
    KV_LOCKS,
    KV_ENDED,
    KV_THREADS,
    KV_METRICS,
    KV_CONSOLE,
    KV_USAGE,
    KV_BUILD,
    KV_SLACK,
    KV_VERDICTS,
    KV_CANARY,
    KV_SCREEN,
    KV_CAPS,
    KV_PRECHECK,
    KV_PRECHECK_REQUESTS,
    KV_PRECHECK_RUNS,
    KV_TIMERS,
];

/// The streams and buckets `who` may look up, of [`STREAMS`] and [`BUCKETS`]: by the access
/// table for a role with an account, the viewer's own buckets, all for the admin and a
/// shared token, and for a credential of unknown role those every role a host's
/// credential can have may ([`crate::users::DOCTOR_ROLES`]).
fn health_scope(who: Who) -> (Vec<&'static str>, Vec<&'static str>) {
    let reads = match who {
        Who::Token | Who::Role(Role::Admin) => return (STREAMS.to_vec(), BUCKETS.to_vec()),
        Who::Role(Role::Viewer) => return (Vec::new(), crate::users::VIEWER_BUCKETS.to_vec()),
        // Only the deploy user can enumerate heartbeat subjects.
        Who::Role(Role::Host) => return (Vec::new(), vec![KV_CANARY]),
        Who::Role(r) => crate::users::stream_reads(r),
        Who::Unknown => {
            let mut all = crate::users::DOCTOR_ROLES.map(crate::users::stream_reads);
            let mut common = std::mem::take(&mut all[0]);
            common.retain(|s| all[1..].iter().all(|r| r.contains(s)));
            common
        }
    };
    (
        STREAMS.into_iter().filter(|s| reads.contains(*s)).collect(),
        BUCKETS
            .into_iter()
            .filter(|b| reads.contains(&format!("KV_{b}")))
            .collect(),
    )
}

/// The event durables `who` may look up (hgl-ai#1006): its own feeds, per the access
/// table; the shared token and the admin every responder's; an unknown role the ones
/// every doctor role may look up.
fn durable_scope(who: Who) -> Vec<String> {
    let feeds = |r: Role| -> Vec<String> {
        crate::users::access_table()
            .into_iter()
            .filter_map(|row| match row.target {
                crate::users::Target::ProvisionedFeed { stream, consumer }
                    if stream == hgl_ai_proto::STREAM_EVENTS && row.of(r).reads() =>
                {
                    Some(consumer)
                }
                _ => None,
            })
            .collect()
    };
    match who {
        Who::Token | Who::Role(Role::Admin) => hgl_ai_proto::EVENT_RESPONDERS
            .iter()
            .map(|r| hgl_ai_proto::responder_consumer(r))
            .collect(),
        Who::Role(Role::Viewer) => Vec::new(),
        Who::Role(r) => feeds(r),
        Who::Unknown => {
            let mut all = crate::users::DOCTOR_ROLES.map(feeds);
            let mut common = std::mem::take(&mut all[0]);
            common.retain(|d| all[1..].iter().all(|r| r.contains(d)));
            common
        }
    }
}

/// What `hub boundary`'s live probe found (hgl-ai#146). It detects a breach and proves
/// nothing else: a write it does not see may still have been made, or dropped on its way
/// (r6 on #192). That the boundary holds is `hub accounts`'s audit of `nats.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boundary {
    /// The hub served this user under [`HUB_API_PREFIX`]: a role account.
    pub accounts: bool,
    /// The routes by which a write reached `HGL_CANARY`: `directly`, `by the reply route`.
    pub wrote: Vec<&'static str>,
}

const DIRECT_ROUTE: &str = "directly";
const REPLY_ROUTE: &str = "by the reply route";

/// JetStream can store a canary after its first lookup. Keep any positive observation
/// and give the other route the remaining read rounds.
async fn read_boundary(
    accounts: bool,
    tries: &[(&'static str, String, Result<(), String>)],
    read: impl AsyncFn(&str) -> Result<bool, String>,
) -> Result<Boundary, String> {
    let mut reads: Vec<_> = tries
        .iter()
        .map(|(route, ..)| (*route, Ok(false)))
        .collect();
    for round in 0..5 {
        for ((_, key, sent), (_, result)) in tries.iter().zip(&mut reads) {
            if *result == Ok(true) {
                continue;
            }
            *result = match sent {
                Err(e) => Err(format!("publishing: {e}")),
                Ok(()) => read(key).await,
            };
        }
        if round == 4
            || [DIRECT_ROUTE, REPLY_ROUTE]
                .into_iter()
                .all(|route| reads.contains(&(route, Ok(true))))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    breach(accounts, reads)
}

/// What the probe read back: each try's route and whether its key is there. A write seen
/// is the verdict whatever else failed; with none, a read that failed means the probe did
/// not run.
fn breach(
    accounts: bool,
    reads: Vec<(&'static str, Result<bool, String>)>,
) -> Result<Boundary, String> {
    let mut wrote: Vec<&'static str> = Vec::new();
    let mut failed = Vec::new();
    for (route, read) in reads {
        match read {
            Ok(true) if !wrote.contains(&route) => wrote.push(route),
            Ok(_) => {}
            Err(e) => failed.push(e),
        }
    }
    if wrote.is_empty() && !failed.is_empty() {
        return Err(failed.join("; "));
    }
    Ok(Boundary { accounts, wrote })
}

/// The real hub, through `hgl-ai-bus`.
pub struct BusHub;

/// Three writes at keys of this run's own, `doctor.<random>.<route>`, which no role may
/// make, then read back in up to five rounds, stopping once both routes are seen:
/// - directly, on `$KV.HGL_CANARY.<k>` and on its name under the hub API prefix;
/// - by the reply route with a canary key as reply subject (hgl-ai#141).
///   Host uses canary stream info. Other roles request a missing canary key.
pub(crate) async fn probe_boundary(c: Plain) -> Result<Option<Boundary>, String> {
    match c.who {
        Who::Role(Role::Admin) => return Ok(None),
        // A bare admin seed would write as the admin may: a false breach. In a role
        // account it is no admin, who lives in `HUB`.
        Who::Unknown if !c.accounts => {
            return Err(
                "the credential names no role (a bare seed), and in one account \
                        it may be the admin's"
                    .into(),
            );
        }
        _ => {}
    }
    let tag = crate::token::generate().map_err(|e| e.to_string())?[..24].to_string();
    let local = |k: &str, under: bool| {
        let s = format!("$KV.{KV_CANARY}.{k}");
        if under {
            format!("{HUB_API_PREFIX}.{s}")
        } else {
            s
        }
    };
    let api = if c.accounts {
        HUB_API_PREFIX
    } else {
        "$JS.API"
    };
    let mut tries: Vec<(&'static str, String, Result<(), String>)> = Vec::new();
    for under in [false, true] {
        let k = format!("doctor.{tag}.direct{}", if under { "-api" } else { "" });
        let sent = c
            .client
            .publish(local(&k, under), "hgl-ai doctor".into())
            .await
            .map_err(|e| e.to_string());
        tries.push((DIRECT_ROUTE, k, sent));
    }
    let k = format!("doctor.{tag}.reply");
    let body = format!(r#"{{"last_by_subj":"$KV.{KV_CANARY}.doctor.{tag}.none"}}"#);
    // Host users have no MSG.GET. STREAM.INFO is a permitted request with
    // a non-empty reply even on an empty canary.
    let (request, body) = if c.who == Who::Role(Role::Host) {
        (format!("{api}.STREAM.INFO.KV_{KV_CANARY}"), "{}".to_owned())
    } else {
        (format!("{api}.STREAM.MSG.GET.KV_{KV_CANARY}"), body)
    };
    let sent = c
        .client
        .publish_with_reply(request, local(&k, false), body.into())
        .await
        .map_err(|e| e.to_string());
    tries.push((REPLY_ROUTE, k, sent));
    let _ = c.client.flush().await;

    let canary =
        c.js.get_key_value(KV_CANARY)
            .await
            .map_err(|e| format!("no bucket {KV_CANARY}: {e}"));
    let read = async |key: &str| {
        let store = canary.as_ref().map_err(Clone::clone)?;
        store
            .entry(key)
            .await
            .map(|e| e.is_some())
            .map_err(|e| format!("reading {KV_CANARY}: {e}"))
    };
    read_boundary(c.accounts, &tries, read).await.map(Some)
}

pub async fn provision_hosts(bus: &Bus, cfg: &Config, sys: &dyn System) -> Result<(), BusError> {
    use crate::users::{Registry, host_label};
    if cfg.server.is_some() {
        let reg = Registry::load(sys, &sys.env().expand(&cfg.paths.data_dir))
            .map_err(|e| BusError::Nats(e.to_string()))?;
        for user in reg.users.iter().filter(|u| u.role == Role::Host) {
            if crate::users::deploy_controller(&user.name).is_some() {
                continue;
            }
            let label = host_label(&user.name).map_err(|e| BusError::Nats(e.to_string()))?;
            bus.provision_host(label).await?;
        }
    }
    Ok(())
}

/// [`Hub::provision`] as `cred` (the configuration's own when called from the trait's
/// plain method): create the streams and buckets, then [`upgrade_cleanup_as`].
async fn provision_as(
    cfg: &Config,
    sys: &dyn System,
    cred: Option<hgl_ai_bus::Credential>,
) -> Result<(), BusError> {
    let bus = Bus::connect_configured(cfg, cred.clone()).await?;
    bus.provision_for(Default::default(), cfg.screen_controller()?.as_ref())
        .await?;
    provision_hosts(&bus, cfg, sys).await?;
    for line in upgrade_cleanup_as(cfg, cred)
        .await
        .map_err(BusError::Nats)?
    {
        eprintln!("{line}");
    }
    Ok(())
}

// Host requirements reported by health and paired with remedies in doctor.
pub(crate) const HOST_CREDENTIAL: &str = "matching host credential";
pub(crate) const HOST_ACCOUNTS: &str = "one account per role";

pub(crate) fn host_feed_requirement(label: &str) -> String {
    use hgl_ai_proto::host::{ORDERS, consumer};
    format!("{ORDERS}/{} with both host filters", consumer(label))
}

/// [`Hub::health`] as `cred`.
async fn health_as(
    cfg: &Config,
    cred: Option<hgl_ai_bus::Credential>,
) -> Result<Vec<String>, String> {
    let matches_host = crate::host::matches_host(cfg, cred.as_ref());
    let deploy = crate::host::deploy::matches(cfg, cred.as_ref());
    let c = connect_as(cfg, cred).await?;
    let (streams, mut buckets) = health_scope(c.who);
    let durables = durable_scope(c.who);
    let mut missing = Vec::new();
    if c.who == Who::Role(Role::Host) {
        if deploy && c.accounts {
            buckets.push(KV_HOSTS);
            let name = hgl_ai_proto::responder_consumer(hgl_ai_proto::host::DEPLOY_SCHEDULE);
            if c.js
                .get_consumer_from_stream::<async_nats::jetstream::consumer::pull::Config, _, _>(
                    &name,
                    hgl_ai_proto::STREAM_EVENTS,
                )
                .await
                .is_err()
            {
                missing.push(name);
            }
        } else if !matches_host {
            missing.push(HOST_CREDENTIAL.into());
        } else if !c.accounts {
            missing.push(HOST_ACCOUNTS.into());
        } else if crate::host::feed(&c, &cfg.host).await.is_err() {
            missing.push(host_feed_requirement(&cfg.host));
        }
    }
    // The event responders' durables (hgl-ai#1006) are checked through the handle
    // of the scoped stream lookup itself: a role whose scope has no `HGL_EVENTS`
    // (the viewer) makes no request for it, a failed lookup is the one missing
    // report, and a successful one cannot be followed by a silent skip.
    let mut events = None;
    for s in streams {
        if s == hgl_ai_proto::STREAM_EVENTS {
            match c.js.get_stream(s).await {
                Ok(stream) => events = Some(stream),
                Err(_) => missing.push(s.to_string()),
            }
        } else if c.js.get_stream(s).await.is_err() {
            missing.push(s.to_string());
        }
    }
    for b in buckets {
        if c.js.get_key_value(b).await.is_err() {
            missing.push(b.to_string());
        }
    }
    if let Some(events) = events {
        for d in durables {
            if events.consumer_info(&d).await.is_err() {
                missing.push(format!("{}/{d}", hgl_ai_proto::STREAM_EVENTS));
            }
        }
    }
    Ok(missing)
}

/// [`Hub::shared_inbox`] as `cred`.
async fn shared_inbox_as(cfg: &Config, credential: Option<hgl_ai_bus::Credential>) -> Option<bool> {
    let cred = credential?;
    let inbox = cred.inbox_prefix()?;
    let hgl_ai_bus::Credential::Nkey { seed, role, .. } = cred else {
        return None;
    };
    // The admin may subscribe to anything; a bare seed's role is unknown.
    let role = role.filter(|r| r != "admin")?;
    // A lookup each role may make; the Slack adapter's is its own bucket's.
    let ask = if role == "slack" {
        format!("$JS.API.STREAM.INFO.KV_{KV_SLACK}")
    } else {
        "$JS.API.INFO".to_string()
    };
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let canary = format!("_INBOX.hgl-ai-doctor.{}{n}", std::process::id());
    let (tx, mut refused) = tokio::sync::mpsc::unbounded_channel::<()>();
    let quoted = format!("\"{}\"", canary.to_ascii_lowercase());
    let client = async_nats::ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(inbox)
        .connection_timeout(Duration::from_secs(5))
        .event_callback(move |e| {
            let (tx, quoted) = (tx.clone(), quoted.clone());
            async move {
                let s = e.to_string().to_ascii_lowercase();
                if s.contains("permissions violation") && s.contains(&quoted) {
                    let _ = tx.send(());
                }
            }
        })
        .connect(cfg.hub.url.as_str())
        .await
        .ok()?;
    let mut sub = client.subscribe(canary.clone()).await.ok()?;
    client.flush().await.ok()?;
    client
        .publish_with_reply(ask, canary, "".into())
        .await
        .ok()?;
    client.flush().await.ok()?;
    use futures::StreamExt;
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            Some(()) = refused.recv() => Some(false),
            Some(_) = sub.next() => Some(true),
            else => None,
        }
    })
    .await
    .ok()
    .flatten()
}

/// [`Hub::hosts`] as `cred`.
async fn hosts_as(
    cfg: &Config,
    cred: Option<hgl_ai_bus::Credential>,
) -> Result<Vec<HostRecord>, String> {
    // The process credential override can differ from the installed file.
    if cred
        .as_ref()
        .is_some_and(hgl_ai_bus::Credential::is_host_management)
    {
        return Err("host management credentials cannot list fleet hosts".into());
    }
    let bus = Bus::connect_configured(cfg, cred)
        .await
        .map_err(|e| e.to_string())?;
    bus.hosts().await.map_err(|e| e.to_string())
}

impl Hub for BusHub {
    async fn check(&self, cfg: &Config) -> Result<(), BusError> {
        Bus::connect(cfg).await.map(drop)
    }

    async fn builder_role(
        &self,
        cfg: &Config,
        credential: hgl_ai_bus::Credential,
    ) -> Result<Option<String>, String> {
        let bus = Bus::connect_configured(cfg, Some(credential))
            .await
            .map_err(|e| e.to_string())?;
        bus.verdict_write_denial(&cfg.host)
            .await
            .map_err(|e| e.to_string())
    }

    async fn server_version(&self, cfg: &Config) -> Result<String, String> {
        Bus::connect(cfg)
            .await
            .map(|b| b.server_version_text())
            .map_err(|e| e.to_string())
    }

    /// Then [`upgrade_cleanup`]; a failure there fails the provisioning.
    async fn provision(&self, cfg: &Config, sys: &dyn System) -> Result<(), BusError> {
        provision_as(cfg, sys, config_credential(cfg)?).await
    }

    async fn scheduler_health(&self, cfg: &Config) -> Result<SchedulerHealth, String> {
        let bus = Bus::connect(cfg).await.map_err(|e| e.to_string())?;
        let hb = bus.scheduler_hb().await.map_err(|e| e.to_string())?;
        let schedules = bus.schedule_list().await.map_err(|e| e.to_string())?;
        Ok(SchedulerHealth { hb, schedules })
    }

    async fn train_holder(&self, cfg: &Config, repo: &str) -> Result<Option<String>, String> {
        let bus = Bus::connect(cfg).await.map_err(|e| e.to_string())?;
        bus.lock_snapshot(&hgl_ai_proto::land_lock_key(repo))
            .await
            .map(|lease| lease.map(|l| l.holder().to_string()))
            .map_err(|e| e.to_string())
    }

    async fn slack_startup(&self, cfg: &Config) -> Result<Option<String>, String> {
        let bus = Bus::connect(cfg).await.map_err(|e| e.to_string())?;
        bus.state_get(hgl_ai_proto::SLACK_STARTUP_KEY)
            .await
            .map(|record| record.map(|entry| entry.value))
            .map_err(|e| e.to_string())
    }

    async fn controller_inbox(
        &self,
        cfg: &Config,
    ) -> Result<Option<hgl_ai_bus::InboxCheck>, String> {
        #[derive(serde::Deserialize)]
        struct Record {
            check: Option<hgl_ai_bus::InboxCheck>,
        }

        let seat = cfg.controller().map_err(|_| "invalid controller seat")?;
        let bus = Bus::connect(cfg)
            .await
            .map_err(|_| "hub connection failed")?;
        let entry = bus
            .state_get(&hgl_ai_bus::inbox_check_key(&seat))
            .await
            .map_err(|_| "cannot read inbox check state")?;
        match entry {
            Some(entry) => serde_json::from_str::<Record>(&entry.value)
                .map(|record| record.check)
                .map_err(|_| "invalid inbox check state".into()),
            None => Ok(None),
        }
    }

    /// Read-only: the bus API has no existence check that does not create, so this looks
    /// the streams and buckets up directly, those the credential's role may look up only:
    /// a lookup the hub refuses is not a missing bucket (r1 on hgl-ai#152).
    async fn health(&self, cfg: &Config) -> Result<Vec<String>, String> {
        health_as(cfg, config_credential(cfg).map_err(|e| e.to_string())?).await
    }

    /// Subscribes to a canary, `_INBOX.hgl-ai-doctor.<n>`: outside this user's own prefix,
    /// and no other client's. Then asks a JetStream API lookup it may make with the canary
    /// as the reply subject. The reply arriving there proves `_INBOX.>` open; the
    /// permissions violation naming the canary proves it closed; neither within the wait
    /// is inconclusive (r6 on #119).
    async fn shared_inbox(&self, cfg: &Config) -> Option<bool> {
        let path = cfg.token_file().ok()?;
        let cred = hgl_ai_bus::read_credential(&path).ok()??;
        shared_inbox_as(cfg, Some(cred)).await
    }

    async fn durables(&self, cfg: &Config) -> Result<Vec<String>, String> {
        lasting_consumers(&jetstream_of(cfg).await?).await
    }

    async fn boundary(&self, cfg: &Config) -> Result<Option<Boundary>, String> {
        probe_boundary(connect(cfg).await?).await
    }

    async fn hosts(&self, cfg: &Config) -> Result<Vec<HostRecord>, String> {
        hosts_as(cfg, config_credential(cfg).map_err(|e| e.to_string())?).await
    }

    async fn record_forge_fix(&self, cfg: &Config, record: &str) -> Result<(), String> {
        let bus = Bus::connect(cfg).await.map_err(|e| e.to_string())?;
        bus.append_line_once(hgl_ai_proto::KEY_FORGE_FIXES, record)
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    async fn active_recipes(&self, cfg: &Config) -> Result<Vec<ActiveRecipe>, String> {
        let bus = Bus::connect(cfg).await.map_err(|e| e.to_string())?;
        let mut recipes = Vec::new();
        for key in bus.build_keys("recipe.").await.map_err(|e| e.to_string())? {
            let Some(entry) = bus.build_get(&key).await.map_err(|e| e.to_string())? else {
                continue;
            };
            recipes.push(ActiveRecipe {
                repo: key["recipe.".len()..].to_string(),
                content: entry.value,
                revision: entry.revision,
            });
        }
        Ok(recipes)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// Records calls; `reachable` decides every answer.
    pub struct FakeHub {
        pub reachable: bool,
        pub missing: Vec<String>,
        pub slack_error: Option<String>,
        pub calls: RefCell<Vec<&'static str>>,
        /// What `durables` finds.
        pub durables: Vec<String>,
        pub controller_inbox: Option<hgl_ai_bus::InboxCheck>,
        /// The credential file each call connected with.
        pub creds: RefCell<Vec<String>>,
        /// What [`Hub::shared_inbox`] answers when reachable.
        pub shared_inbox: Option<bool>,
        /// What [`Hub::boundary`] answers when reachable.
        pub boundary: Result<Option<Boundary>, String>,
        /// What [`Hub::hosts`] answers when reachable.
        pub hosts: Vec<HostRecord>,
        /// What [`Hub::active_recipes`] answers when reachable.
        pub active_recipes: Vec<ActiveRecipe>,
        /// JSON lines appended by forge doctor fixes.
        pub forge_fixes: RefCell<Vec<String>>,
        /// One-based append attempt to reject, for partial-publication recovery tests.
        pub forge_fix_fail_at: Option<usize>,
        /// Commit this one-based append attempt but return a lost-response error.
        pub forge_fix_lose_response_at: Option<usize>,
        pub forge_fix_attempts: Cell<usize>,
        /// What [`Hub::server_version`] answers when reachable.
        pub version: String,
        /// What [`Hub::train_holder`] answers when reachable.
        pub train_holder: Option<String>,
        /// What [`Hub::scheduler_health`] answers when reachable.
        pub scheduler_health: SchedulerHealth,
        /// What [`Hub::builder_role`] answers when reachable: the probe's denial.
        pub builder_denial: Option<String>,
    }

    impl FakeHub {
        pub fn up() -> Self {
            FakeHub {
                reachable: true,
                missing: Vec::new(),
                slack_error: Some("ok".into()),
                durables: Vec::new(),
                controller_inbox: None,
                calls: RefCell::new(Vec::new()),
                creds: RefCell::new(Vec::new()),
                shared_inbox: None,
                boundary: Ok(Some(Boundary {
                    accounts: true,
                    wrote: Vec::new(),
                })),
                hosts: Vec::new(),
                active_recipes: Vec::new(),
                forge_fixes: RefCell::new(Vec::new()),
                forge_fix_fail_at: None,
                forge_fix_lose_response_at: None,
                forge_fix_attempts: Cell::new(0),
                version: "2.15.3".into(),
                train_holder: None,
                scheduler_health: SchedulerHealth::default(),
                builder_denial: None,
            }
        }
        pub fn down() -> Self {
            FakeHub {
                reachable: false,
                ..FakeHub::up()
            }
        }
        fn answer(&self, call: &'static str, cfg: &Config) -> Result<(), BusError> {
            self.calls.borrow_mut().push(call);
            self.creds.borrow_mut().push(cfg.hub.token_file.clone());
            if self.reachable {
                Ok(())
            } else {
                Err(BusError::Unreachable {
                    url: cfg.hub.url.clone(),
                    reason: "connection refused".into(),
                })
            }
        }
    }

    impl Hub for FakeHub {
        async fn state_sequence(
            &self,
            cfg: &Config,
            admin: hgl_ai_bus::Credential,
        ) -> Result<u64, String> {
            assert_eq!(admin.role(), Some("admin"));
            self.answer("state_sequence", cfg)
                .map_err(|e| e.to_string())?;
            Ok(112)
        }
        async fn check(&self, cfg: &Config) -> Result<(), BusError> {
            self.answer("check", cfg)
        }
        async fn check_credential(
            &self,
            cfg: &Config,
            _credential: hgl_ai_bus::Credential,
        ) -> Result<(), BusError> {
            self.answer("credential", cfg)
        }
        /// Not in `calls`, as `server_version`.
        async fn train_holder(&self, cfg: &Config, _repo: &str) -> Result<Option<String>, String> {
            if self.reachable {
                Ok(self.train_holder.clone())
            } else {
                Err(format!("unreachable at {}", cfg.hub.url))
            }
        }
        async fn builder_role(
            &self,
            cfg: &Config,
            _: hgl_ai_bus::Credential,
        ) -> Result<Option<String>, String> {
            self.answer("builder_role", cfg)
                .map(|()| self.builder_denial.clone())
                .map_err(|e| e.to_string())
        }
        /// Not in `calls`: the other checks' order is what those record.
        async fn server_version(&self, cfg: &Config) -> Result<String, String> {
            if self.reachable {
                Ok(self.version.clone())
            } else {
                Err(format!("unreachable at {}", cfg.hub.url))
            }
        }
        async fn provision(&self, cfg: &Config, _sys: &dyn System) -> Result<(), BusError> {
            self.answer("provision", cfg)
        }
        async fn scheduler_health(&self, cfg: &Config) -> Result<SchedulerHealth, String> {
            if self.reachable {
                Ok(self.scheduler_health.clone())
            } else {
                Err(format!("unreachable at {}", cfg.hub.url))
            }
        }
        async fn slack_startup(&self, cfg: &Config) -> Result<Option<String>, String> {
            self.answer("slack_startup", cfg)
                .map(|()| self.slack_error.clone())
                .map_err(|e| e.to_string())
        }
        async fn controller_inbox(
            &self,
            cfg: &Config,
        ) -> Result<Option<hgl_ai_bus::InboxCheck>, String> {
            self.answer("controller_inbox", cfg)
                .map(|()| self.controller_inbox)
                .map_err(|e| e.to_string())
        }
        async fn health(&self, cfg: &Config) -> Result<Vec<String>, String> {
            self.answer("health", cfg)
                .map(|()| self.missing.clone())
                .map_err(|e| e.to_string())
        }
        async fn shared_inbox(&self, cfg: &Config) -> Option<bool> {
            self.answer("shared_inbox", cfg).ok()?;
            self.shared_inbox
        }
        async fn durables(&self, cfg: &Config) -> Result<Vec<String>, String> {
            self.answer("durables", cfg)
                .map(|()| self.durables.clone())
                .map_err(|e| e.to_string())
        }
        async fn boundary_credential(
            &self,
            cfg: &Config,
            _: hgl_ai_bus::Credential,
        ) -> Result<Option<Boundary>, String> {
            self.boundary(cfg).await
        }
        async fn boundary(&self, cfg: &Config) -> Result<Option<Boundary>, String> {
            self.answer("boundary", cfg).map_err(|e| e.to_string())?;
            self.boundary.clone()
        }
        async fn hosts(&self, cfg: &Config) -> Result<Vec<HostRecord>, String> {
            self.answer("hosts", cfg)
                .map(|()| self.hosts.clone())
                .map_err(|e| e.to_string())
        }
        async fn record_forge_fix(&self, cfg: &Config, record: &str) -> Result<(), String> {
            self.answer("forge_fix", cfg).map_err(|e| e.to_string())?;
            if self.forge_fixes.borrow().iter().any(|line| line == record) {
                return Ok(());
            }
            let attempt = self.forge_fix_attempts.get() + 1;
            self.forge_fix_attempts.set(attempt);
            if self.forge_fix_fail_at == Some(attempt) {
                return Err("injected forge fix append failure".into());
            }
            self.forge_fixes.borrow_mut().push(record.to_string());
            if self.forge_fix_lose_response_at == Some(attempt) {
                return Err("injected lost forge fix append response".into());
            }
            Ok(())
        }
        async fn active_recipes(&self, cfg: &Config) -> Result<Vec<ActiveRecipe>, String> {
            self.answer("active_recipes", cfg)
                .map(|()| self.active_recipes.clone())
                .map_err(|e| e.to_string())
        }
    }
}

/// `hub boundary`'s probe: a write seen wins; with none, a failed read is no result.
#[cfg(test)]
mod breaches {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_reply_does_not_end_the_wait_for_a_late_direct_write() {
        let tries = [
            (DIRECT_ROUTE, "direct".into(), Ok(())),
            (DIRECT_ROUTE, "direct-api".into(), Ok(())),
            (REPLY_ROUTE, "reply".into(), Ok(())),
        ];
        let direct_reads = std::cell::Cell::new(0);
        let reply_reads = std::cell::Cell::new(0);
        let boundary = read_boundary(false, &tries, async |key: &str| match key {
            "direct" => {
                direct_reads.set(direct_reads.get() + 1);
                Ok(direct_reads.get() == 5)
            }
            "direct-api" => Ok(false),
            "reply" => {
                reply_reads.set(reply_reads.get() + 1);
                Ok(reply_reads.get() == 1)
            }
            _ => unreachable!(),
        })
        .await
        .unwrap();
        assert_eq!(boundary.wrote, [DIRECT_ROUTE, REPLY_ROUTE]);
        assert_eq!(direct_reads.get(), 5);
        assert_eq!(reply_reads.get(), 1);
    }

    #[test]
    fn a_write_seen_wins_and_a_failed_read_is_no_result() {
        let ok = |w: Vec<&'static str>| {
            Ok(Boundary {
                accounts: true,
                wrote: w,
            })
        };
        let none = vec![
            ("directly", Ok(false)),
            ("directly", Ok(false)),
            ("by the reply route", Ok(false)),
        ];
        assert_eq!(breach(true, none), ok(vec![]));
        let seen = vec![
            ("directly", Ok(true)),
            ("directly", Err("reading HGL_CANARY: timed out".into())),
            ("by the reply route", Err("publishing: closed".into())),
        ];
        assert_eq!(breach(true, seen), ok(vec!["directly"]));
        let failed = vec![
            ("directly", Ok(false)),
            ("by the reply route", Err("no bucket HGL_CANARY".into())),
        ];
        assert!(breach(true, failed).is_err());
    }
}

/// What `hub` looks up per credential (r1 on hgl-ai#152, r6 on #192).
#[cfg(test)]
mod scope {
    use super::*;

    #[test]
    fn a_credential_of_unknown_role_checks_what_every_role_may() {
        assert_eq!(
            health_scope(Who::Unknown),
            (vec![STREAM_OWNER], vec![KV_STATE, KV_CANARY])
        );
        let (s, b) = health_scope(Who::Role(Role::Seat));
        assert!(s.contains(&STREAM_NOTES) && b.contains(&KV_VERDICTS));
        assert!(!b.contains(&KV_CONSOLE) && !b.contains(&KV_SLACK));
        for who in [Who::Token, Who::Role(Role::Admin)] {
            assert_eq!(health_scope(who), (STREAMS.to_vec(), BUCKETS.to_vec()));
        }
    }
}

/// [`BusHub::shared_inbox`] against a scripted broker: a late denial and a silent hub
/// (r6 on #119).
#[cfg(all(test, feature = "integration-tests"))]
mod probe {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    /// A broker that answers `PING`s and, `deny` after the probe's request, refuses the
    /// canary subscription; `None`: says nothing else.
    async fn broker(deny: Option<Duration>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("nats://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            let (sock, _) = l.accept().await.unwrap();
            let (r, mut w) = sock.into_split();
            w.write_all(
                b"INFO {\"server_id\":\"mock\",\"version\":\"2.10.0\",\"proto\":1,\
                  \"max_payload\":1048576,\"headers\":true,\"auth_required\":true,\
                  \"nonce\":\"bm9uY2U\"}\r\n",
            )
            .await
            .unwrap();
            let mut lines = BufReader::new(r).lines();
            let mut canary = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("PING") {
                    let _ = w.write_all(b"PONG\r\n").await;
                } else if let Some(rest) = line.strip_prefix("SUB ") {
                    canary = rest.split(' ').next().unwrap().to_string();
                } else if line.starts_with("PUB ")
                    && let Some(d) = deny
                {
                    tokio::time::sleep(d).await;
                    let e = format!(
                        "-ERR 'Permissions Violation for Subscription to \"{canary}\"'\r\n"
                    );
                    let _ = w.write_all(e.as_bytes()).await;
                }
            }
        });
        url
    }

    async fn probe(url: String, role: &str) -> Option<bool> {
        let d = tempfile::tempdir().unwrap();
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let f = d.path().join("hub.token");
        std::fs::write(&f, hgl_ai_bus::Credential::render_nkey("h", role, &seed)).unwrap();
        let mut cfg = Config::new("t");
        cfg.hub.url = url;
        cfg.hub.token_file = f.display().to_string();
        BusHub.shared_inbox(&cfg).await
    }

    #[tokio::test]
    async fn a_late_denial_is_closed() {
        let url = broker(Some(Duration::from_millis(1500))).await;
        assert_eq!(probe(url, "seat").await, Some(false));
    }

    #[tokio::test]
    async fn no_answer_is_inconclusive() {
        assert_eq!(probe(broker(None).await, "seat").await, None);
    }

    #[tokio::test]
    async fn the_admin_is_not_probed() {
        assert_eq!(probe(broker(None).await, "admin").await, None);
    }
}

/// Against a real `nats-server` from `PATH` (fails if missing), started
/// with the rendered `nats.conf` on an ephemeral port inside a temporary directory.
#[cfg(all(test, feature = "integration-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn health_with_rendered_conf() {
        let d = tempfile::tempdir().unwrap();
        let token = crate::token::generate().unwrap();
        std::fs::create_dir_all(d.path().join("store")).unwrap();
        let conf = crate::nats::render_conf(
            "127.0.0.1",
            0,
            &d.path().join("store"),
            &crate::nats::Auth::Token(&token),
        );
        let _hub = hgl_ai_test_hub::HubOptions::conf(conf)
            .dir(d.path())
            .start();

        let mut cfg = Config::new("t");
        cfg.hub.url = _hub.url().to_string();
        // The fixture's own credential, supplied explicitly: a caller's
        // `HGL_AI_HUB_CREDENTIAL` must not select another (hgl-ai#739).
        let cred = hgl_ai_bus::Credential::Token(token.clone());

        // A shared token is every role: every stream and bucket.
        let missing = BusHub.health_credential(&cfg, cred.clone()).await.unwrap();
        assert_eq!(missing, [&STREAMS[..], &BUCKETS[..]].concat());

        // A provisioned hub has every one, and `doctor` looks for every stream it has
        // (HGL_VERDICTS and HGL_SCREEN were missed, r6 on #192). TIMER-20: the timer
        // primitives come with provisioning, on a token hub without per-user consumers.
        let sys = crate::sys::fake::Fake::new(d.path(), crate::env::Os::Linux);
        BusHub
            .provision_credential(&cfg, &sys, cred.clone())
            .await
            .unwrap();
        let client = async_nats::ConnectOptions::with_token(token.clone())
            .connect(cfg.hub.url.as_str())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let mut names: Vec<String> = futures::TryStreamExt::try_collect(js.stream_names())
            .await
            .unwrap();
        names.sort();
        let mut want: Vec<String> = STREAMS
            .map(String::from)
            .into_iter()
            .chain(BUCKETS.map(|b| format!("KV_{b}")))
            .collect();
        want.sort();
        assert_eq!(names, want);
        assert!(
            BusHub
                .health_credential(&cfg, cred.clone())
                .await
                .unwrap()
                .is_empty()
        );
        // `doctor` checks the event responders' durables too (hgl-ai#1006): a removed
        // one is reported, and the provisioning puts it back.
        let events = js.get_stream(hgl_ai_proto::STREAM_EVENTS).await.unwrap();
        events
            .delete_consumer(&hgl_ai_proto::responder_consumer("console"))
            .await
            .unwrap();
        assert_eq!(
            BusHub.health_credential(&cfg, cred.clone()).await.unwrap(),
            vec![format!(
                "{}/{}",
                hgl_ai_proto::STREAM_EVENTS,
                hgl_ai_proto::responder_consumer("console")
            )]
        );
        BusHub
            .provision_credential(&cfg, &sys, cred.clone())
            .await
            .unwrap();
        assert!(
            BusHub
                .health_credential(&cfg, cred.clone())
                .await
                .unwrap()
                .is_empty()
        );
        // A shared token writes anything, the canary too, by either route.
        assert_eq!(
            BusHub.boundary_credential(&cfg, cred).await.unwrap(),
            Some(Boundary {
                accounts: false,
                wrote: vec!["directly", "by the reply route"],
            })
        );

        assert!(
            BusHub
                .health_credential(&cfg, hgl_ai_bus::Credential::Token("wrong".into()))
                .await
                .is_err(),
            "a wrong token is refused"
        );
    }

    /// hgl-ai#1018: hub-start provisioning makes `KV_HGL_TIMERS` (file-backed, history 5,
    /// per-message TTL) idempotently, and does NOT create the retired `HGL_TIMER` memory
    /// stream or per-registrant consumers.
    #[tokio::test]
    async fn provisioning_makes_kv_hgl_timers_without_hgl_timer_stream() {
        use async_nats::jetstream::stream::StorageType;

        let d = tempfile::tempdir().unwrap();
        let token = crate::token::generate().unwrap();
        std::fs::create_dir_all(d.path().join("store")).unwrap();
        let conf = crate::nats::render_conf(
            "127.0.0.1",
            0,
            &d.path().join("store"),
            &crate::nats::Auth::Token(&token),
        );
        let _hub = hgl_ai_test_hub::HubOptions::conf(conf)
            .dir(d.path())
            .start();
        let mut cfg = Config::new("t");
        cfg.hub.url = _hub.url().to_string();
        let cred = hgl_ai_bus::Credential::Token(token.clone());
        let f = crate::sys::fake::Fake::new(d.path(), crate::env::Os::Linux);

        BusHub
            .provision_credential(&cfg, &f, cred.clone())
            .await
            .unwrap();

        let client = async_nats::ConnectOptions::with_token(token)
            .connect(cfg.hub.url.as_str())
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        assert!(
            js.get_stream("HGL_TIMER").await.is_err(),
            "retired HGL_TIMER stream must not be provisioned"
        );
        let kv = js
            .get_stream("KV_HGL_TIMERS")
            .await
            .unwrap()
            .cached_info()
            .clone();
        assert_eq!(kv.config.storage, StorageType::File);
        assert_eq!(kv.config.max_messages_per_subject, 5);
        assert!(kv.config.allow_message_ttl);
        assert_eq!(kv.config.subject_delete_marker_ttl, None);

        // A second provision changes nothing: same creation time.
        let kv_created = kv.created;
        BusHub.provision_credential(&cfg, &f, cred).await.unwrap();
        let kv_after = js
            .get_stream("KV_HGL_TIMERS")
            .await
            .unwrap()
            .cached_info()
            .clone();
        assert_eq!(kv_after.created, kv_created);
    }
}

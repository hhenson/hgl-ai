use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use async_nats::jetstream::{
    self,
    stream::{Config, DiscardPolicy, RetentionPolicy, StorageType},
};
use hgl_ai_kit::{
    Hub, HubError, Place, UtcClock,
    hub::{
        cred::Credential,
        is_host,
        nats::{self, NatsHub, REPLIES, REQUESTS},
    },
    testing::layout::{DUPLICATE_WINDOW, Layout, MAX_AGE, MAX_PAYLOAD},
};
use sha2::{Digest, Sha256};

use crate::Profile;

pub fn contracts() -> Result<Layout> {
    let files: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/contracts.rs"));
    let inputs = files
        .iter()
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .collect::<Vec<_>>();
    Layout::from_files(&inputs).map_err(anyhow::Error::msg)
}

// Installed processes for the first Linux deployment (#2675). Only the kit
// assigns identities and grants. A second deploy key serves the local agent.
pub const APPLICATIONS: &[&str] = &[
    "rules",
    "state",
    "usage",
    "forge",
    "coordinator",
    "lander",
    "builder",
    "tester",
    "bridge",
    "deploy",
    "deploy-agent",
    "notifier",
    "console",
];

/// Services whose key sends no request, whatever the contracts let them ask. The
/// console has no sign-in yet (hgl-ai#3825): who reaches its page speaks for no one.
const ASK_NOTHING: &[&str] = &["console"];

/// Identities with a key and no service here. Forgejo runs the receiver as a
/// Git hook, under its own login, so its key goes there (`install landing`).
pub const KEYS_ONLY: &[&str] = &["receiver"];

pub fn principals(layout: &Layout, hosts: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = vec![("operator".into(), layout.operator.clone())];
    // Contracts from before such an identity give it no key.
    let keys_only = KEYS_ONLY
        .iter()
        .filter(|name| layout.units.iter().any(|u| u.unit == **name));
    for &role in APPLICATIONS.iter().chain(keys_only) {
        let account = if role == "deploy-agent" {
            "deploy"
        } else {
            role
        };
        let unit = layout
            .units
            .iter()
            .find(|u| u.unit == account)
            .context("missing service contract")?;
        let id = unit.identity.as_ref().context("service has no identity")?;
        if unit.per_host {
            ensure!(
                role == "bridge" || crate::requests::WORKERS.contains(&role),
                "unexpected host scope"
            );
            for host in hosts {
                ensure!(is_host(host), "invalid host");
                let identity = format!("{id}.{host}");
                ensure!(
                    layout.account_of(&identity).as_deref() == Some(account),
                    "unexpected account"
                );
                out.push((identity.clone(), identity));
            }
        } else {
            ensure!(
                role != "bridge" && layout.account_of(id).as_deref() == Some(account),
                "unexpected account"
            );
            out.push((role.into(), id.clone()));
        }
    }
    Ok(out)
}

pub struct Keys {
    pub admin: Credential,
    pub users: Vec<Credential>,
}

impl Keys {
    // v2 render_conf_ws without a console, with a private monitor and server-wide limits.
    pub fn render(&self, layout: &Layout, profile: &Profile, root: &Path) -> Result<String> {
        let accounts = self.accounts(layout)?;
        let body = self.body(profile, root, &accounts);
        Ok(format!("server_name: {}\n{body}", generation(&body)))
    }
    pub fn accounts(&self, layout: &Layout) -> Result<String> {
        let users = self
            .users
            .iter()
            .map(|c| (c.identity.clone(), c.public_key()))
            .collect::<Vec<_>>();
        let admin = self.admin.public_key();
        let distinct = users
            .iter()
            .map(|(_, key)| key)
            .chain([&admin])
            .collect::<BTreeSet<_>>();
        ensure!(distinct.len() == users.len() + 1, "repeated public key");
        let render = |layout: &Layout| {
            layout
                .render_accounts(std::slice::from_ref(&admin), &users)
                .map_err(anyhow::Error::msg)
        };
        // Only the line of the key differs. What the hub exports to the account stays
        // as in the contracts, so such a key too joins a running hub by a reload.
        let mut less = layout.clone();
        for request in &mut less.requests {
            let asks = |s: &String| !ASK_NOTHING.contains(&s.as_str());
            request.senders.retain(asks);
        }
        let less = render(&less)?;
        let narrow = |line: &str| {
            let (_, id) = line.split_once(MARK)?;
            let own = |l: &&str| l.split_once(MARK).is_some_and(|(_, of)| of == id);
            let line = ASK_NOTHING.contains(&id).then(|| less.lines().find(own));
            line.flatten().map(str::to_owned)
        };
        let full = render(layout)?;
        Ok(full
            .lines()
            .map(|line| narrow(line).unwrap_or_else(|| line.into()) + "\n")
            .collect())
    }
    pub fn audit(&self, layout: &Layout, conf: &str) -> Result<()> {
        let accounts = self.accounts(layout)?;
        ensure!(
            conf.ends_with(&accounts) && !conf.contains("authorization"),
            "hub grants differ from contracts"
        );
        Ok(())
    }
    fn body(&self, profile: &Profile, root: &Path, accounts: &str) -> String {
        format!(
            r#"host: "{listen}"
port: {client}
max_payload: {MAX_PAYLOAD}
pid_file: "{root}/nats.pid"
http: "{monitor}"
jetstream {{
  store_dir: "{root}/store"
  max_memory_store: {memory}
  max_file_store: {file}
}}
{accounts}"#,
            listen = profile.listen,
            client = profile.client,
            monitor = profile.monitor_addr(),
            root = root.display(),
            memory = profile.memory_bytes(),
            file = profile.file_bytes()
        )
    }

    pub async fn admin(&self, url: &str) -> Result<(String, jetstream::Context)> {
        let seed = self
            .admin
            .keypair()
            .seed()
            .map_err(|_| anyhow!("admin credential"))?;
        let client = async_nats::ConnectOptions::new()
            .nkey(seed)
            .max_reconnects(0)
            .connect(url)
            .await
            .map_err(|e| match e.kind() {
                async_nats::ConnectErrorKind::AuthorizationViolation => {
                    anyhow!("admin authentication failed")
                }
                _ => anyhow::Error::new(HubError::Unreachable {
                    url: "hub".into(),
                    reason: "connection failed".into(),
                }),
            })?;
        let name = client.server_info().server_name;
        let js = jetstream::new(client);
        js.query_account().await.context("JetStream admin access")?;
        Ok((name, js))
    }

    pub async fn access(&self, url: &str, layout: &Layout) -> Result<()> {
        for c in &self.users {
            let hub = NatsHub::connect_with(url, c, Arc::new(UtcClock))
                .await
                .context("identity attestation failed")?;
            check_access(&hub, layout).await?;
        }
        report!(
            "authorized access confirmed for {} credentials",
            self.users.len()
        );
        Ok(())
    }

    /// Waits until the running hub knows each key. A reload has no answer.
    pub async fn known(&self, url: &str, seconds: u32) -> Result<()> {
        let limit = std::time::Duration::from_secs(seconds.into());
        let end = tokio::time::Instant::now() + limit;
        for c in &self.users {
            while let Err(e) = NatsHub::connect_with(url, c, Arc::new(UtcClock)).await {
                ensure!(
                    tokio::time::Instant::now() < end,
                    "the hub did not take the key of {} by a reload in {seconds} s \
                     (reload_seconds): {e}. It runs on as before. Its log says why, \
                     .local/state/hgl-v3/logs/nats.log",
                    c.identity
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        Ok(())
    }
}

pub(crate) async fn check_access(hub: &dyn Hub, layout: &Layout) -> Result<()> {
    let identity = hub.identity();
    if identity == layout.operator {
        // A metadata probe outside all operator grants must be denied.
        // Transport failure establishes neither permission nor denial.
        match hub
            .settled(identity, "verify", &Place::new(REQUESTS, 1))
            .await
        {
            Err(HubError::Denied { .. }) => report!("denied access confirmed"),
            Err(e) => return Err(e).context("checking operator denial"),
            Ok(_) => anyhow::bail!("operator denial missing"),
        }
    } else {
        let unit = layout.account_of(identity).context("missing account")?;
        hub.doc_get(&format!("doc.{unit}.install-check"))
            .await
            .context("own bucket read failed")?;
    }
    Ok(())
}

// A crash between replacing the file and restarting leaves the old name on
// the authenticated connection. On retry we still know to restart.
fn generation(body: &str) -> String {
    format!("hgl-v3-{:x}", Sha256::digest(body))
}

/// The name of the server that runs `conf`. It is the generation of the body, or
/// that of an earlier one to which keys were added (`joined`).
pub fn checked_name(conf: &str) -> Result<String> {
    let (header, body) = conf.split_once('\n').context("unknown config")?;
    let own = generation(body);
    let name = header
        .strip_prefix("server_name: ")
        .and_then(|names| match names.split_once(MARK) {
            Some((name, of)) => (of == own && is_generation(name)).then_some(name),
            None => (names == own).then_some(names),
        })
        .context("unmanaged or edited config")?;
    Ok(name.into())
}

fn is_generation(name: &str) -> bool {
    name.strip_prefix("hgl-v3-").is_some_and(|sha| {
        sha.len() == 64 && sha.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Before the identity at the end of a key's line.
const MARK: &str = "  # ";

/// `conf` for a server that runs `old`, where it is `old` with the keys of new
/// identities and nothing else. A server takes those by a reload, but no reload
/// changes its name. So the name stays, with the generation of the new body
/// beside it. `old` itself if nothing changed.
pub fn joined(old: &str, conf: &str) -> Result<Option<String>> {
    let name = checked_name(old)?;
    let body = |conf: &'_ str| conf.split_once('\n').map(|(_, body)| body.to_owned());
    let (was, body) = body(old).zip(body(conf)).context("unknown config")?;
    if was == body {
        return Ok(Some(old.into()));
    }
    let identity = |line: &str| line.split_once(MARK).map(|(_, id)| id.to_owned());
    let known: BTreeSet<_> = was.lines().filter_map(identity).collect();
    let rest = body
        .lines()
        .filter(|line| identity(line).is_none_or(|id| known.contains(&id)));
    Ok(rest
        .eq(was.lines())
        .then(|| format!("server_name: {name}{MARK}{}\n{body}", generation(&body))))
}

/// The seconds that a hub may keep a reply. The most is what the kit's layout gives it,
/// and what it knew a request for before this was a setting.
pub const REPLY_AGES: std::ops::RangeInclusive<u32> = 600..=DUPLICATE_WINDOW.as_secs() as u32;

/// How long `REPLY` keeps a reply. `REQ` knows a request asked again for the same time: one
/// whose reply is gone is then a new request, and its unit answers what it did.
#[derive(Clone, Copy)]
pub enum ReplyAge {
    /// Leave it as it is.
    Keep,
    Set(Duration),
    /// Refuse any other.
    Is(Duration),
}

fn reply_age_ok(age: Duration) -> bool {
    age.subsec_nanos() == 0
        && u32::try_from(age.as_secs()).is_ok_and(|age| REPLY_AGES.contains(&age))
}

/// The hub takes both changes while it runs. `REQ` must never know a request for longer
/// than its reply is kept, also between the two writes.
async fn set_reply_age(js: &jetstream::Context, age: Duration) -> Result<()> {
    let mut reply = js.get_stream(REPLIES).await?.cached_info().config.clone();
    let mut req = js.get_stream(REQUESTS).await?.cached_info().config.clone();
    let shorter = age < reply.max_age;
    let same = reply.max_age == age && reply.duplicate_window == age;
    (reply.max_age, reply.duplicate_window) = (age, age);
    let mut changes = vec![(reply, same)];
    let same = req.duplicate_window == age;
    req.duplicate_window = age;
    changes.insert(if shorter { 0 } else { 1 }, (req, same));
    for (config, same) in changes {
        if !same {
            js.update_stream(&config)
                .await
                .with_context(|| format!("cannot set reply_age_seconds on {}", config.name))?;
        }
    }
    Ok(())
}

fn stream_limits(cfg: &Config) -> bool {
    cfg.storage == StorageType::File
        && cfg.max_messages == -1
        && cfg.max_bytes == -1
        && cfg.max_message_size == (nats::MAX_MESSAGE_BYTES + (64 << 10)) as i32
        && cfg.discard == DiscardPolicy::Old
        && !cfg.no_ack
        && !cfg.sealed
}

/// What `provision` may do about a stream or bucket that is not there.
pub enum Missing<'a> {
    /// The first installation makes all of them.
    Create,
    Refuse,
    /// The named units are new in the contracts. An apply makes their buckets.
    Allow(&'a BTreeSet<String>),
    /// Make the buckets of these units alone.
    Add(&'a BTreeSet<String>),
}

fn absent(e: &jetstream::context::GetStreamError) -> bool {
    use jetstream::context::GetStreamErrorKind as K;
    matches!(e.kind(), K::JetStream(e) if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND)
}

/// The bucket of a unit as `Layout::apply` makes it. That call also brings
/// every other stream to the layout, which an established hub must not get.
async fn add_bucket(js: &jetstream::Context, unit: &str) -> Result<()> {
    js.create_key_value(jetstream::kv::Config {
        bucket: nats::bucket(unit),
        history: nats::HISTORY,
        max_value_size: nats::MAX_DOC_BYTES as i32,
        storage: StorageType::File,
        ..Default::default()
    })
    .await
    .with_context(|| format!("cannot make the bucket of {unit}"))?;
    report!("made the empty bucket of the new identity {unit}");
    Ok(())
}

async fn check_bucket(js: &jetstream::Context, unit: &str) -> Result<()> {
    let kv = js.get_key_value(nats::bucket(unit)).await?;
    let cfg = &kv.stream.cached_info().config;
    ensure!(
        cfg.storage == StorageType::File
            && cfg.subjects == [format!("$KV.{}.>", nats::bucket(unit))]
            && cfg.retention == RetentionPolicy::Limits
            && cfg.max_age.is_zero()
            && cfg.max_bytes == -1
            && cfg.max_messages == -1
            && cfg.allow_direct
            && cfg.allow_rollup
            && cfg.deny_delete
            && !cfg.deny_purge
            && cfg.discard == DiscardPolicy::New
            && !cfg.sealed
            && !cfg.no_ack
            && cfg.max_messages_per_subject == nats::HISTORY
            && cfg.max_message_size == nats::MAX_DOC_BYTES as i32,
        "bucket drift"
    );
    Ok(())
}

pub async fn provision(
    js: &jetstream::Context,
    layout: &Layout,
    missing: Missing<'_>,
    age: ReplyAge,
) -> Result<Duration> {
    if matches!(missing, Missing::Create) {
        let mut made = 0;
        layout
            .apply(js, |_| made += 1)
            .await
            .map_err(anyhow::Error::msg)?;
        report!("layout applied, {made} created");
    }
    if let ReplyAge::Set(age) = age {
        set_reply_age(js, age).await?;
    }
    for row in &layout.streams {
        let stream = js.get_stream(&row.name).await?;
        let cfg = &stream.cached_info().config;
        ensure!(
            stream_limits(cfg)
                && cfg.retention == RetentionPolicy::Limits
                && cfg.max_messages_per_subject == -1
                && cfg.allow_direct
                && cfg.subjects == row.subjects
                && cfg.duplicate_window == DUPLICATE_WINDOW
                && cfg.max_age == MAX_AGE,
            "common stream drift"
        );
    }
    let req = js.get_stream(REQUESTS).await?;
    let cfg = &req.cached_info().config;
    ensure!(
        stream_limits(cfg)
            && cfg.max_messages_per_subject == -1
            && cfg.retention == RetentionPolicy::WorkQueue
            && cfg.max_age.is_zero()
            && reply_age_ok(cfg.duplicate_window)
            && cfg.subjects == ["req.>", "_req.>"],
        "request stream drift"
    );
    let known = cfg.duplicate_window;
    let reply = js.get_stream(REPLIES).await?;
    let cfg = &reply.cached_info().config;
    ensure!(
        stream_limits(cfg)
            && cfg.retention == RetentionPolicy::Limits
            && cfg.max_messages_per_subject == 1
            && reply_age_ok(cfg.max_age)
            && cfg.duplicate_window == cfg.max_age
            && cfg.subjects == [format!("{}.>", nats::REPLY_PREFIX)],
        "reply stream drift"
    );
    let kept = cfg.max_age;
    if let ReplyAge::Set(age) | ReplyAge::Is(age) = age {
        ensure!(
            kept == age && known == age,
            "the hub keeps a reply {} s and knows a request {} s, the profile says {} s (reply_age_seconds): run install apply",
            kept.as_secs(),
            known.as_secs(),
            age.as_secs()
        );
    }
    let mut to_make = vec![];
    for u in layout.units.iter().filter(|u| u.identity.is_some()) {
        if let Missing::Allow(new) | Missing::Add(new) = &missing
            && new.contains(&u.unit)
            && let Err(e) = js.get_stream(format!("KV_{}", nats::bucket(&u.unit))).await
        {
            if !absent(&e) {
                return Err(e.into());
            }
            to_make.push(&u.unit);
            continue;
        }
        check_bucket(js, &u.unit).await?;
    }
    // Only once everything older is there and as it should be.
    if matches!(missing, Missing::Add(_)) {
        for unit in to_make {
            add_bucket(js, unit).await?;
            check_bucket(js, unit).await?;
        }
    }
    report!("stream and bucket layout verified");
    Ok(kept)
}

pub fn endpoint(text: &str) -> Result<String> {
    let config = crate::conf::parse(text).map_err(|_| anyhow!("invalid NATS configuration"))?;
    ensure!(
        config.repeated_keys().is_empty(),
        "ambiguous NATS configuration"
    );
    let value = |k| {
        config
            .get(k)
            .and_then(crate::conf::Value::as_str)
            .context("missing endpoint")
    };
    let accounts = config.get("accounts").context("missing accounts")?;
    ensure!(
        accounts
            .get("HUB")
            .and_then(|a| a.get("users"))
            .is_some_and(|u| u.items().len() == 1),
        "unexpected administrators"
    );
    Ok(local_url(value("host")?, value("port")?.parse()?))
}
fn unspecified(addr: &str) -> bool {
    addr.is_empty()
        || addr
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified())
}

fn url_host(addr: &str) -> String {
    let a = addr.trim_start_matches('[').trim_end_matches(']');
    if a.contains(':') {
        format!("[{a}]")
    } else {
        a.to_string()
    }
}

/// The address a client on this host dials.
pub fn connect_host(listen: &str) -> String {
    if unspecified(listen) {
        if listen.contains(':') {
            std::net::Ipv6Addr::LOCALHOST.to_string()
        } else {
            std::net::Ipv4Addr::LOCALHOST.to_string()
        }
    } else {
        listen.trim_start_matches('[').trim_end_matches(']').into()
    }
}

/// `nats://<host>:<port>` for clients on this host.
pub fn local_url(listen: &str, port: u16) -> String {
    format!("nats://{}:{port}", url_host(&connect_host(listen)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urls() {
        assert_eq!(local_url("192.0.2.10", 4222), "nats://192.0.2.10:4222");
        assert_eq!(local_url("0.0.0.0", 4222), "nats://127.0.0.1:4222");
        assert_eq!(local_url("2001:db8::1", 4222), "nats://[2001:db8::1]:4222");
        assert_eq!(connect_host("::"), "::1");
    }
}

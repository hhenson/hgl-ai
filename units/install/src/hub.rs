use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use async_nats::jetstream::{
    self,
    stream::{Config, DiscardPolicy, RetentionPolicy, StorageType},
};
use hgl_ai_kit::{
    Hub, HubError, Place, UtcClock,
    hub::{
        covers,
        cred::Credential,
        is_host,
        nats::{self, NatsHub, REPLIES, REQUESTS},
    },
    testing::layout::{DUPLICATE_WINDOW, Layout, MAX_AGE, MAX_PAYLOAD, local_subject},
};
use sha2::{Digest, Sha256};

use crate::{
    Profile,
    change::{self, Change},
    refusal::{Found, Root, look},
};

pub fn contracts() -> Result<Layout> {
    let files: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/contracts.rs"));
    let inputs = files
        .iter()
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .collect::<Vec<_>>();
    Layout::from_files(&inputs).map_err(anyhow::Error::msg)
}

/// The contracts with the builder and the tester at one identity, or at one for each
/// host. The tests that turn on it state which, and hold for the tree's rows either way.
#[cfg(all(test, feature = "integration"))]
pub fn workers(per_host: bool) -> Result<Layout> {
    let mut layout = contracts()?;
    for u in &mut layout.units {
        if crate::requests::WORKERS.contains(&u.unit.as_str()) {
            u.per_host = per_host;
        }
    }
    Ok(layout)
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
    SCHEDULER,
    "watcher",
    "owner",
];

/// One generator for the fleet, wherever the operator stages it.
pub const SCHEDULER: &str = "scheduler";

/// Services with a login of their own, under which no agent runs, and which alone holds
/// their key (`install console`, hgl-ai#3931). Root keeps the public half. While the hub's
/// login still holds a whole key, an agent might too, so that key sends no request, whatever
/// the contracts let it ask.
pub const APART: &[&str] = &["console", "release"];

/// Those of [`APART`] that never have a key in the hub's login, so no agent ever could have
/// held one, and that the hub knows only once root keeps their public half: the release holds
/// what publishes to GitHub (`install release`, hgl-ai#4347). Stage puts their command alone
/// into that login (hgl-ai#4444).
pub const NEVER_HERE: &[&str] = &["release"];

/// What root keeps of a key that is with a login of its own: the public half, and whose hub
/// it is for. A host can have further v3 homes, and those have nothing to do with it.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Kept {
    /// The login of that hub, and its home.
    pub account: String,
    pub home: std::path::PathBuf,
    pub key: String,
}

/// Its file, in root's directory.
pub fn kept_file(principal: &str) -> String {
    format!("{principal}-key.toml")
}

/// What the file says. Whoever reads it checks first that only root could write it.
pub fn kept(text: &str) -> Result<Kept> {
    toml::from_str(text).map_err(|e| anyhow!("not a kept key: {}", e.message()))
}

/// The text of the file `name` that `install {principal}` keeps in root's directory, if it is
/// there: from no file that another could have written.
fn from_root(root: &Root, principal: &str, name: &str) -> Result<Option<String>> {
    let dir = &root.kept;
    let file = dir.join(name);
    let state = match file.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot look at {}", file.display())),
    };
    let above = look(dir)?;
    let above = Found::new(&above).folder().owner(root.uid).closed().wrong();
    let above = above.map(|wrong| format!("its folder: {wrong}"));
    let own = Found::new(&state).file().owner(root.uid).closed();
    let wrong: Vec<_> = own.one_link().wrong().into_iter().chain(above).collect();
    if !wrong.is_empty() {
        anyhow::bail!(
            "{} must be a plain file that only root can change ({}). As root: install \
             {principal} FILE again",
            file.display(),
            wrong.join(", and ")
        );
    }
    let text = std::fs::read_to_string(&file);
    Ok(Some(text.with_context(|| {
        format!("cannot read {}", file.display())
    })?))
}

/// Root's file with the login of `principal`. It is there before the handover, and so before
/// the service that names the login too.
pub fn login_file(principal: &str) -> String {
    format!("{principal}-login")
}

/// The login that root has set apart for `principal`.
pub fn login_apart(root: &Root, principal: &str) -> Result<Option<String>> {
    let text = from_root(root, principal, &login_file(principal))?;
    Ok(text.map(|text| text.trim_end().to_owned()))
}

/// The public key of `principal` for the hub of this home, if the key itself is with a login
/// of its own: as root keeps it, and from no file that the hub's login, and so an agent,
/// could write. An earlier key that an interrupted handover left here is then nobody's: the
/// hub is told this one.
pub fn apart(root: &Root, home: &Path, principal: &str) -> Result<Option<String>> {
    if !APART.contains(&principal) {
        return Ok(None);
    }
    let file = kept_file(principal);
    let Some(text) = from_root(root, principal, &file)? else {
        return Ok(None);
    };
    let kept = kept(&text).with_context(|| format!("cannot read {file}"))?;
    if kept.home != home {
        return Ok(None);
    }
    Ok(Some(public_key(&kept.key)?))
}

/// The identities of `NEVER_HERE` that this home's hub is to know, each with its public key.
pub fn never_here(layout: &Layout, root: &Root, home: &Path) -> Result<Vec<(String, String)>> {
    let mut out = vec![];
    for name in NEVER_HERE {
        if let Some(key) = apart(root, home, name)? {
            let unit = layout.units.iter().find(|u| u.unit == *name);
            let id = unit.and_then(|u| u.identity.clone());
            out.push((id.context("missing service contract")?, key));
        }
    }
    Ok(out)
}

/// A user's public key, and no seed.
pub fn public_key(text: &str) -> Result<String> {
    let key = text.trim();
    ensure!(
        key.starts_with('U') && nkeys::KeyPair::from_public_key(key).is_ok(),
        "not the public key of a hub user"
    );
    Ok(key.into())
}

/// Identities with a key and no service here. Forgejo runs the receiver as a
/// Git hook, under its own login, so its key goes there (`install landing`).
pub const KEYS_ONLY: &[&str] = &["receiver"];

/// The longest host name of a builder or a tester. `summary.v1` caps `host` there, so the
/// lander takes no result of a longer one (contracts/README.md, "Identities").
const WORKER_HOST_MAX: usize = 24;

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
                ensure!(
                    role == "bridge" || host.len() <= WORKER_HOST_MAX,
                    "host name {host} has {} characters. The host of a {role} has at most \
                     {WORKER_HOST_MAX}, since the lander takes no result with a longer one",
                    host.len()
                );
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

/// The deploy unit, its one identity, and the principal of its agent on the hub's host.
pub const DEPLOY: &str = "deploy";
pub const AGENT: &str = "deploy-agent";

/// The principal of the deploy agent on another host. Its key is its own, under the one
/// identity of deploy, so it can be revoked alone (hgl-ai#2777).
pub fn agent_on(host: &str) -> String {
    format!("{AGENT}.{host}")
}

/// The principals of the deploy agents on these other hosts, in one order for every caller.
/// A host has one only where the profile names it, not because it has a bridge.
pub fn remote_agents(layout: &Layout, hosts: &[String]) -> Result<Vec<(String, String)>> {
    let deploy = layout.units.iter().find(|u| u.unit == DEPLOY);
    let deploy = deploy.context("missing service contract")?;
    ensure!(
        !deploy.per_host && deploy.identity.as_deref() == Some(DEPLOY),
        "unexpected host scope"
    );
    let hosts: BTreeSet<_> = hosts.iter().collect();
    let named = hosts.into_iter().map(|host| {
        ensure!(is_host(host), "invalid host");
        Ok((agent_on(host), DEPLOY.to_owned()))
    });
    named.collect()
}

pub struct Keys {
    pub admin: Credential,
    pub users: Vec<Credential>,
    /// Identities whose key another login holds (`APART`), with its public half.
    pub apart: Vec<(String, String)>,
}

impl Keys {
    /// Every registered host has a bridge key, including hosts without a bridge process.
    pub fn host_registration(&self, host: &str) -> Option<String> {
        let id = format!("bridge.{host}");
        self.users
            .iter()
            .find(|key| key.identity == id)
            .map(Credential::public_key)
    }

    // v2 render_conf_ws without a console, with a private monitor and server-wide limits.
    pub fn render(&self, layout: &Layout, profile: &Profile, root: &Path) -> Result<String> {
        let accounts = self.accounts(layout)?;
        let body = self.body(profile, root, &accounts);
        Ok(format!("server_name: {}\n{body}", generation(&body)))
    }
    /// The accounts, with request sending disabled for keys of [`APART`] still held here.
    pub fn accounts(&self, layout: &Layout) -> Result<String> {
        let users = self
            .users
            .iter()
            .map(|c| (c.identity.clone(), c.public_key()))
            .chain(self.apart.iter().cloned())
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
            request.senders.retain(|s| !APART.contains(&s.as_str()));
        }
        let less = render(&less)?;
        let narrow = |line: &str| {
            let (_, id) = line.split_once(MARK)?;
            let own = |l: &&str| l.split_once(MARK).is_some_and(|(_, of)| of == id);
            let held = APART.contains(&id) && self.users.iter().any(|c| c.identity == id);
            let line = held.then(|| less.lines().find(own));
            line.flatten().map(str::to_owned)
        };
        let full = render(layout)?;
        let full: String = full
            .lines()
            .map(|line| narrow(line).unwrap_or_else(|| line.into()) + "\n")
            .collect();
        Ok(single_imports(&full))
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
  limits {{ default_max_consumers: {consumers} }}
}}
{accounts}"#,
            listen = profile.listen,
            client = profile.client,
            monitor = profile.monitor_addr(),
            root = root.display(),
            memory = profile.memory_bytes(),
            file = profile.file_bytes(),
            consumers = profile.stream_consumers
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

    /// Waits until the running hub has read its file and knows each key. A reload has no
    /// answer. `read` says whether it is done, which no key that is elsewhere can show. It is
    /// asked, as each key is tried, every `check_ms`.
    pub async fn known(
        &self,
        url: &str,
        seconds: u32,
        check_ms: u32,
        read: impl Fn() -> Result<bool>,
    ) -> Result<()> {
        let limit = std::time::Duration::from_secs(seconds.into());
        let end = tokio::time::Instant::now() + limit;
        let between = std::time::Duration::from_millis(check_ms.into());
        while !read()? {
            ensure!(
                tokio::time::Instant::now() < end,
                "the hub did not read its configuration again in {seconds} s (reload_seconds). \
                 It runs on as before. Its log says why, .local/state/hgl-v3/logs/nats.log"
            );
            tokio::time::sleep(between).await;
        }
        for c in &self.users {
            while let Err(e) = NatsHub::connect_with(url, c, Arc::new(UtcClock)).await {
                ensure!(
                    tokio::time::Instant::now() < end,
                    "the hub did not take the key of {} by a reload in {seconds} s \
                     (reload_seconds): {e}. It runs on as before. Its log says why, \
                     .local/state/hgl-v3/logs/nats.log",
                    c.identity
                );
                tokio::time::sleep(between).await;
            }
        }
        Ok(())
    }
}

/// The credential in `text`, which the file `path` holds. `what` names it where it is refused,
/// with the path and the cause.
pub fn credential(text: &str, what: &str, path: &Path) -> Result<Credential> {
    Credential::parse(text).map_err(|e| {
        // The cause quotes a bad `user` line. A seed can stand there by mistake, so it stays out.
        let quotes = e.contains('"');
        let e = if quotes {
            "its `user` is no hub identity"
        } else {
            &e
        };
        anyhow!("{what} {}: {e}", path.display())
    })
}

/// The hub must know this key no more. A hub that cannot be asked proves nothing.
pub async fn refused(url: &str, key: &Credential) -> Result<()> {
    let seed = key.keypair().seed();
    let seed = seed.map_err(|_| anyhow!("invalid credential"))?;
    let options = async_nats::ConnectOptions::new()
        .nkey(seed)
        .max_reconnects(0);
    match options.connect(url).await {
        Err(e) if e.kind() == async_nats::ConnectErrorKind::AuthorizationViolation => Ok(()),
        Err(_) => Err(HubError::Unreachable {
            url: "hub".into(),
            reason: "connection failed".into(),
        }
        .into()),
        Ok(_) => anyhow::bail!("the hub still accepts the key of {}", key.identity),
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
/// another one with that of the body beside it ([`next`]).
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

/// Each key of `conf`, after whose it is.
pub fn keys(conf: &str) -> BTreeSet<(&str, &str)> {
    let found = conf.lines().filter_map(|line| {
        let (head, id) = line.split_once(MARK)?;
        let (_, key) = head.split_once("nkey: \"")?;
        Some((id, key.split_once('"')?.0))
    });
    found.collect()
}

/// Whether an import of `wide` does all that one of `narrow` does. Both have to go by their own
/// names, or both by names under the API's prefix: `$JS.>` has every subject of `$JS.API.>` at
/// the hub, and none of the names that a unit calls those by.
pub fn carries(wide: &str, narrow: &str) -> bool {
    let renamed = |subject: &str| local_subject(subject) != subject;
    covers(wide, narrow) && renamed(wide) == renamed(narrow)
}

/// `accounts` without each import that is within another of the same account: both would carry
/// a message to the hub. The hub exports a subject and lets a key publish it all the same.
fn single_imports(accounts: &str) -> String {
    let quoted = |line: &str, before: &str| -> Option<String> {
        let (_, rest) = line.split_once(before)?;
        Some(rest.split_once('"')?.0.to_owned())
    };
    let exports = accounts
        .lines()
        .filter(|l| l.contains("response_type: stream"));
    let streams: BTreeSet<_> = exports.filter_map(|l| quoted(l, "{ service: \"")).collect();
    let import = |line: &str| quoted(line, "{ service: { account: HUB, subject: \"");
    let lines: Vec<_> = accounts.lines().map(|l| (l, import(l))).collect();
    let mut out = String::new();
    // The imports of one account stand together.
    for block in lines.chunk_by(|a, b| a.1.is_some() == b.1.is_some()) {
        for (line, subject) in block {
            let within = subject.as_ref().is_some_and(|s| {
                let mut others = block.iter().filter_map(|(_, o)| o.as_ref());
                others
                    .any(|o| o != s && carries(o, s) && streams.contains(o) == streams.contains(s))
            });
            if !within {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// The configuration that follows the one in force.
pub struct Next {
    pub conf: String,
    pub change: Change,
}

/// `conf` after `old`. A running server takes what only adds to `old` by a reload, but no
/// reload changes its name. So the name stays, with the generation of the new body beside
/// it. Any other change gets a name that no server from before can have: `earlier` are those
/// that may run now, and one that has taken more by a reload still has the name of what it
/// was started with. A reload also takes rights away. Only `takes` does that, for a caller that
/// knows that no version in use needs them. The keys of `ended` go by a reload too: each is
/// one of several of its identity, so no other principal loses anything with it.
pub fn next(
    old: &str,
    conf: &str,
    earlier: &[&str],
    takes: bool,
    ended: &[String],
) -> Result<Next> {
    let name = checked_name(old)?;
    let body = |conf: &'_ str| conf.split_once('\n').map(|(_, body)| body.to_owned());
    let (was, body) = body(old).zip(body(conf)).context("unknown config")?;
    if was == body {
        let (conf, change) = (old.into(), Change::default());
        return Ok(Next { conf, change });
    }
    let change = change::ending(old, conf, ended).unwrap_or_else(|e| Change {
        settings: vec![format!("the file in force cannot be compared: {e}")],
        ..Default::default()
    });
    let own = generation(&body);
    let by_reload = takes && change.settings.is_empty() && !change.ends;
    let name = if by_reload || change.only_adds() {
        name
    } else if own == name || earlier.contains(&&*own) {
        generation(&format!("{old}{body}"))
    } else {
        own.clone()
    };
    let beside = if name == own {
        String::new()
    } else {
        format!("{MARK}{own}")
    };
    let conf = format!("server_name: {name}{beside}\n{body}");
    Ok(Next { conf, change })
}

/// The generation of what `conf` says, whatever the server that runs it is called.
pub fn text_generation(conf: &str) -> Result<String> {
    let (_, body) = conf.split_once('\n').context("unknown config")?;
    Ok(generation(body))
}

/// The seconds that a hub may keep a reply. The most is what the kit's layout gives it,
/// and what it knew a request for before this was a setting.
pub const REPLY_AGES: std::ops::RangeInclusive<u32> = 600..=DUPLICATE_WINDOW.as_secs() as u32;

/// What a new hub gets.
pub const REPLY_AGE: Duration = Duration::from_secs(7200);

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

/// What `provision` may do about a stream or bucket that is not there, or an
/// un-upgraded `REPLY` stream.
pub enum Missing<'a> {
    /// The first installation makes all of them.
    Create,
    Refuse,
    /// The named units are new in the contracts, and `REPLY` may still lack direct
    /// reads before apply. An apply makes their buckets and enables direct reads.
    Allow(&'a BTreeSet<String>),
    /// Make the buckets of these units alone, and enable direct reads on `REPLY`.
    Add(&'a BTreeSet<String>),
}

fn absent(e: &jetstream::context::GetStreamError) -> bool {
    use jetstream::context::GetStreamErrorKind as K;
    matches!(e.kind(), K::JetStream(e) if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND)
}

/// The bucket of a unit as `Layout::apply` makes it. That call also brings
/// every other stream to the layout, which an established hub must not get.
async fn add_bucket(js: &jetstream::Context, unit: &str) -> Result<()> {
    let lock = nats::maintenance::BucketMaintenance::acquire(js, unit).await?;
    js.create_key_value(jetstream::kv::Config {
        bucket: nats::bucket(unit),
        history: nats::HISTORY,
        max_value_size: nats::MAX_DOC_BYTES as i32,
        storage: StorageType::File,
        ..Default::default()
    })
    .await
    .with_context(|| format!("cannot make the bucket of {unit}"))?;
    lock.finish().await?;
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
        let mut streams = layout.clone();
        streams.units.clear();
        streams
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
    let mut reply_cfg = reply.cached_info().config.clone();
    ensure!(
        stream_limits(&reply_cfg)
            && reply_cfg.retention == RetentionPolicy::Limits
            && reply_cfg.max_messages_per_subject == 1
            && reply_age_ok(reply_cfg.max_age)
            && reply_cfg.duplicate_window == reply_cfg.max_age
            && reply_cfg.subjects == [format!("{}.>", nats::REPLY_PREFIX)],
        "reply stream drift"
    );
    let kept = reply_cfg.max_age;
    if let ReplyAge::Set(age) | ReplyAge::Is(age) = age {
        ensure!(
            kept == age && known == age,
            "the hub keeps a reply {} s and knows a request {} s, the profile says {} s (reply_age_seconds): run install apply",
            kept.as_secs(),
            known.as_secs(),
            age.as_secs()
        );
    }
    if matches!(missing, Missing::Allow(_)) && !reply_cfg.allow_direct {
        report!("direct reads on REPLY are disabled now, apply enables them without a restart");
    }
    let mut to_make = vec![];
    for u in layout.units.iter().filter(|u| u.identity.is_some()) {
        let may_create = match &missing {
            Missing::Create => true,
            Missing::Allow(new) | Missing::Add(new) => new.contains(&u.unit),
            Missing::Refuse => false,
        };
        if may_create && let Err(e) = js.get_stream(format!("KV_{}", nats::bucket(&u.unit))).await {
            if !absent(&e) {
                return Err(e.into());
            }
            to_make.push(&u.unit);
            continue;
        }
        check_bucket(js, &u.unit).await?;
    }
    // Only once everything older is there and as it should be.
    if matches!(missing, Missing::Add(_)) && !reply_cfg.allow_direct {
        reply_cfg.allow_direct = true;
        reply_cfg = js
            .update_stream(&reply_cfg)
            .await
            .context("cannot enable allow_direct on REPLY")?
            .config;
        report!("enabled direct reads on REPLY");
    }
    if !matches!(missing, Missing::Allow(_)) {
        ensure!(
            reply_cfg.allow_direct,
            "direct reads on REPLY are disabled: run install apply"
        );
    }
    if matches!(missing, Missing::Create | Missing::Add(_)) {
        for unit in to_make {
            add_bucket(js, unit).await?;
            check_bucket(js, unit).await?;
        }
    }
    if !matches!(missing, Missing::Allow(_)) {
        report!("direct reads on REPLY enabled");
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
    fn a_refused_credential_says_why_and_never_shows_a_seed() {
        use crate::refusal::tests::why;
        let seed = Credential::generate("admin")
            .unwrap()
            .keypair()
            .seed()
            .unwrap();
        for (text, cause) in [
            (
                format!("seed = {seed}\n"),
                "a hub credential without a `user` line",
            ),
            (format!("{seed}\n"), "a line that is not `key = value`"),
            (
                format!("user = {seed}\nseed = {seed}\n"),
                "its `user` is no hub identity",
            ),
            (
                format!("user = admin\nseed = {seed}x\n"),
                "the seed of admin is not an NKey seed",
            ),
        ] {
            let said = why(credential(&text, "invalid admin key", Path::new("/keys/a")));
            assert!(!said.contains(&seed));
            assert!(
                said.starts_with("invalid admin key /keys/a: ") && said.contains(cause),
                "{cause}"
            );
        }
    }

    #[test]
    fn what_root_keeps_is_read_only_from_the_root_that_is_given() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, home, uid) = place();
        let mut root = crate::root_of(&home);
        std::fs::create_dir(&root.kept).unwrap();
        chmod(&root.kept, 0o755);
        assert_eq!(login_apart(&root, "console").unwrap(), None);
        let path = root.kept.join(login_file("console"));
        file(&path, "page\n", 0o644);
        assert_eq!(login_apart(&root, "console").unwrap().unwrap(), "page");
        let said = |root: &Root, wrong: &str| {
            assert_eq!(
                why(login_apart(root, "console")),
                format!(
                    "{} must be a plain file that only root can change ({wrong}). As root: \
                     install console FILE again",
                    path.display()
                )
            );
        };
        chmod(&path, 0o664);
        said(&root, "its mode 0664 lets others write it");
        chmod(&path, 0o644);
        chmod(&root.kept, 0o777);
        said(&root, "its folder: its mode 0777 lets others write it");
        // Both at once.
        chmod(&path, 0o664);
        said(
            &root,
            "its mode 0664 lets others write it, and its folder: its mode 0777 lets others \
             write it",
        );
        chmod(&path, 0o644);
        chmod(&root.kept, 0o755);
        root.uid = uid + 1;
        let other = format!("UID {uid} owns it, not {}", uid + 1);
        said(&root, &format!("{other}, and its folder: {other}"));
    }

    #[test]
    fn urls() {
        assert_eq!(local_url("192.0.2.10", 4222), "nats://192.0.2.10:4222");
        assert_eq!(local_url("0.0.0.0", 4222), "nats://127.0.0.1:4222");
        assert_eq!(local_url("2001:db8::1", 4222), "nats://[2001:db8::1]:4222");
        assert_eq!(connect_host("::"), "::1");
    }

    /// hgl-ai#4716: the lander takes no result of a worker whose host has a longer name.
    #[test]
    fn a_worker_gets_no_identity_on_a_host_with_a_name_over_24_characters() {
        let (fits, long) = ("a".repeat(24), "a".repeat(25));
        for worker in crate::requests::WORKERS {
            let mut layout = contracts().unwrap();
            for u in &mut layout.units {
                if crate::requests::WORKERS.contains(&u.unit.as_str()) {
                    u.per_host = u.unit == worker;
                }
            }
            let made = principals(&layout, &["one".into(), fits.clone()]).unwrap();
            assert!(made.iter().any(|(_, id)| *id == format!("{worker}.{fits}")));
            let why = principals(&layout, &["one".into(), long.clone()])
                .unwrap_err()
                .to_string();
            for part in [&long, "25 characters", worker, "at most 24", "lander"] {
                assert!(why.contains(part), "{part}: {why}");
            }
        }
        // A bridge states its host in no such result.
        let mut layout = contracts().unwrap();
        for u in &mut layout.units {
            u.per_host = u.unit == "bridge";
        }
        let made = principals(&layout, std::slice::from_ref(&long)).unwrap();
        assert!(made.iter().any(|(_, id)| *id == format!("bridge.{long}")));
    }

    /// hgl-ai#2777: a bridge brings no agent, and an agent no identity.
    #[test]
    fn a_remote_agent_is_selected_and_has_the_one_identity_of_deploy() {
        let layout = contracts().unwrap();
        let hosts = ["one", "two", "three"].map(String::from);
        let made = principals(&layout, &hosts).unwrap();
        assert!(made.iter().all(|(p, _)| !p.starts_with("deploy-agent.")));
        let agents = remote_agents(&layout, &["two".into(), "three".into()]).unwrap();
        let wanted =
            ["deploy-agent.three", "deploy-agent.two"].map(|p| (p.into(), "deploy".into()));
        assert_eq!(agents, wanted);
        assert!(remote_agents(&layout, &["../two".into()]).is_err());
    }

    /// hgl-ai#3931: only the console key held under its own login may ask.
    #[test]
    fn the_console_asks_only_once_it_is_let_and_only_with_a_key_of_its_own_login() {
        let layout = contracts().unwrap();
        let (admin, key) = (
            Credential::generate("admin").unwrap(),
            Credential::generate("console").unwrap(),
        );
        let (public, id) = (key.public_key(), key.identity.clone());
        let ours = Keys {
            admin,
            users: vec![key],
            apart: vec![],
        };
        let theirs = Keys {
            admin: ours.admin.clone(),
            users: vec![],
            apart: vec![(id, public)],
        };
        let local = ours.accounts(&layout).unwrap();
        let separate = theirs.accounts(&layout).unwrap();
        let contract = layout
            .render_accounts(&[ours.admin.public_key()], &theirs.apart)
            .unwrap();
        let console_line = |conf: &str| {
            conf.lines()
                .find(|line| line.ends_with("  # console"))
                .unwrap()
                .to_owned()
        };
        assert!(console_line(&contract).contains("req.owner.answer"));
        assert_eq!(console_line(&separate), console_line(&contract));
        let local_user = crate::conf::parse(&format!("user: {}", console_line(&local))).unwrap();
        let publish = local_user
            .get("user")
            .and_then(|user| user.get("permissions"))
            .and_then(|permissions| permissions.get("publish"))
            .and_then(|publish| publish.get("allow"))
            .unwrap()
            .items();
        for request in layout
            .requests
            .iter()
            .filter(|request| request.senders.iter().any(|sender| sender == "console"))
        {
            assert!(
                !publish.iter().any(|allow| {
                    let allow = allow.as_str().unwrap();
                    covers(allow, &request.name) || covers(&request.name, allow)
                }),
                "hub-held console key can send {}",
                request.name
            );
        }
        assert_eq!(
            local.replace(&console_line(&local), &console_line(&separate)),
            separate
        );
    }
}

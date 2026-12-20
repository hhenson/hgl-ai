use std::{collections::BTreeSet, path::Path, sync::Arc};

use anyhow::{Context, Result, anyhow, ensure};
use async_nats::jetstream::{
    self,
    stream::{RetentionPolicy, StorageType},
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

pub fn identities(layout: &Layout, hosts: &[String]) -> Result<BTreeSet<String>> {
    ensure!(
        !hosts.is_empty() && hosts.iter().all(|h| is_host(h)),
        "invalid host list"
    );
    let mut ids = BTreeSet::from([layout.operator.clone()]);
    for unit in &layout.units {
        if let Some(id) = &unit.identity {
            if unit.per_host {
                for host in hosts {
                    ensure!(ids.insert(format!("{id}.{host}")), "duplicate identity");
                }
            } else {
                ensure!(ids.insert(id.clone()), "duplicate identity");
            }
        }
    }
    ensure!(!ids.contains("admin"), "admin identity reserved");
    Ok(ids)
}

pub struct Keys {
    pub admin: Credential,
    pub users: Vec<Credential>,
}

impl Keys {
    // v2 render_conf_ws, with a private monitor and explicit server-wide limits.
    pub fn render(&self, layout: &Layout, profile: &Profile, root: &Path) -> Result<String> {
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
        let accounts = layout
            .render_accounts(&[admin], &users)
            .map_err(anyhow::Error::msg)?;
        let body = format!(
            r#"host: "{listen}"
port: {client}
max_payload: {MAX_PAYLOAD}
pid_file: "{root}/nats.pid"
http: "127.0.0.1:{monitor}"
jetstream {{
  store_dir: "{root}/store"
  max_memory_store: {memory}
  max_file_store: {file}
}}
websocket {{
  host: "127.0.0.1"
  port: {local}
  no_tls: true
  same_origin: true
}}
{accounts}"#,
            listen = profile.listen,
            client = profile.client,
            local = profile.local,
            monitor = profile.monitor,
            root = root.display(),
            memory = profile.memory_bytes(),
            file = profile.file_bytes()
        );
        Ok(format!("server_name: {}\n{body}", generation(&body)))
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
            .map_err(|_| anyhow!("admin authentication failed"))?;
        let name = client.server_info().server_name;
        let js = jetstream::new(client);
        js.query_account().await.context("JetStream admin access")?;
        Ok((name, js))
    }

    pub async fn access(&self, url: &str, layout: &Layout) -> Result<()> {
        for c in &self.users {
            let hub = NatsHub::connect_with(url, c, Arc::new(UtcClock))
                .await
                .map_err(|_| anyhow!("identity attestation failed"))?;
            if c.identity == layout.operator {
                // Read metadata for a consumer outside every operator grant. Even
                // an unintended success cannot append an event or change a key.
                let denied = hub
                    .settled(&c.identity, "verify", &Place::new(REQUESTS, 1))
                    .await;
                ensure!(
                    matches!(denied, Err(HubError::Denied { .. })),
                    "operator denial missing"
                );
                println!("denied access confirmed");
            } else {
                let unit = layout.account_of(&c.identity).context("missing account")?;
                hub.doc_get(&format!("doc.{unit}.install-check"))
                    .await
                    .map_err(|_| anyhow!("own bucket read failed"))?;
            }
        }
        println!(
            "authorized access confirmed for {} identities",
            self.users.len()
        );
        Ok(())
    }
}

// A crash between replacing the file and restarting leaves the old name on
// the authenticated connection. On retry we still know to restart.
fn generation(body: &str) -> String {
    format!("hgl-v3-{:x}", Sha256::digest(body))
}

pub fn checked_name(conf: &str) -> Result<String> {
    let (header, body) = conf.split_once('\n').context("unknown config")?;
    let name = generation(body);
    ensure!(
        header == format!("server_name: {name}"),
        "unmanaged or edited config"
    );
    Ok(name)
}

pub async fn provision(js: &jetstream::Context, layout: &Layout, apply: bool) -> Result<()> {
    if apply {
        let mut made = 0;
        layout
            .apply(js, |_| made += 1)
            .await
            .map_err(anyhow::Error::msg)?;
        println!("layout applied, {made} created");
    }
    for row in &layout.streams {
        let stream = js.get_stream(&row.name).await?;
        let cfg = &stream.cached_info().config;
        ensure!(
            cfg.storage == StorageType::File
                && cfg.allow_direct
                && cfg.subjects == row.subjects
                && cfg.max_age == MAX_AGE
                && cfg.duplicate_window == DUPLICATE_WINDOW,
            "common stream drift"
        );
    }
    let req = js.get_stream(REQUESTS).await?;
    let cfg = &req.cached_info().config;
    ensure!(
        cfg.storage == StorageType::File
            && cfg.retention == RetentionPolicy::WorkQueue
            && cfg.max_age.is_zero()
            && cfg.subjects == ["req.>", "_req.>"],
        "request stream drift"
    );
    let reply = js.get_stream(REPLIES).await?;
    let cfg = &reply.cached_info().config;
    ensure!(
        cfg.storage == StorageType::File
            && cfg.max_messages_per_subject == 1
            && cfg.max_age == DUPLICATE_WINDOW
            && cfg.subjects == [format!("{}.>", nats::REPLY_PREFIX)],
        "reply stream drift"
    );
    for u in layout.units.iter().filter(|u| u.identity.is_some()) {
        let kv = js.get_key_value(nats::bucket(&u.unit)).await?;
        let cfg = &kv.stream.cached_info().config;
        ensure!(
            cfg.storage == StorageType::File
                && cfg.max_messages_per_subject == nats::HISTORY
                && cfg.max_message_size == nats::MAX_DOC_BYTES as i32,
            "bucket drift"
        );
    }
    println!("stream and bucket layout verified");
    Ok(())
}

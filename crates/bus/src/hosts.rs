mod deploy_wire;
use super::*;
use hgl_ai_proto::capacity::{tree_id, turn_id};
use std::collections::BTreeMap;

/// Stored alongside the registration so a republish cannot make a surviving
/// handoff look like a delivery from the replacement notes stream.
#[derive(Serialize)]
struct Registered<'a, T> {
    #[serde(flatten)]
    record: &'a T,
    #[serde(flatten)]
    origins: Origins,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct Origins {
    #[serde(default)]
    notes_streams: BTreeMap<String, i128>,
}

impl Origins {
    fn read(entry: &kv::Entry) -> Self {
        serde_json::from_slice(&entry.value).unwrap_or_default()
    }

    fn register(&self, ids: Vec<(String, Option<i128>)>, start: i128) -> Self {
        Self {
            notes_streams: ids
                .into_iter()
                .map(|(id, delivery)| {
                    let stream = delivery
                        .or_else(|| self.notes_streams.get(&id).copied())
                        .unwrap_or(start);
                    (id, stream)
                })
                .collect(),
        }
    }

    fn lookup(entry: &kv::Entry, id: &str, start: i128) -> i128 {
        Self::read(entry)
            .notes_streams
            .get(id)
            .copied()
            .unwrap_or_else(|| {
                if entry.created.unix_timestamp_nanos() < start {
                    0
                } else {
                    start
                }
            })
    }
}

pub(super) fn tree_origin(entry: &kv::Entry, tree: &TreeRecord, start: i128) -> i128 {
    tree.notes_stream
        .unwrap_or_else(|| Origins::lookup(entry, &tree_id(tree), start))
}

const BRIDGE_SEEN_PREFIX: &str = "bridge-seen.";

pub(crate) fn bridge_seen_key(host: &str) -> String {
    format!("{BRIDGE_SEEN_PREFIX}{host}")
}

/// One exact `HGL_TREES` record and the KV revision observed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub record: TreeRecord,
    pub revision: u64,
    origins: Origins,
}

impl Bus {
    /// Remember the latest successful heartbeat for display after live presence expires.
    /// A delayed write from the outgoing slot cannot move this time backward.
    pub async fn remember_bridge_seen(&self, host: &str, stamp: &str) -> Result<()> {
        Seat::new(host)?;
        if hgl_ai_proto::parse_stamp(stamp).is_none() {
            return Err(BusError::Nats("invalid bridge heartbeat time".into()));
        }
        let key = bridge_seen_key(host);
        for _ in 0..APPEND_ATTEMPTS {
            let (seen, revision) = self.state_last(&key).await?;
            if seen.as_ref().is_some_and(|entry| {
                hgl_ai_proto::parse_stamp(&entry.value).is_some() && entry.value.as_str() >= stamp
            }) {
                return Ok(());
            }
            match self.state_replace(&key, stamp, revision).await {
                Ok(_) => return Ok(()),
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Last sightings for bridge status. Routing continues to use only `hosts()`.
    pub async fn bridge_sightings(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let mut sightings = std::collections::BTreeMap::new();
        let store = self.store(&self.state, KV_STATE).await?;
        let filter = format!("{BRIDGE_SEEN_PREFIX}*");
        for key in kv_read::filtered_keys(self, store, &filter, |_| true).await? {
            let host = &key[BRIDGE_SEEN_PREFIX.len()..];
            if Seat::new(host).is_ok()
                && let Some(entry) = self.state_get(&key).await?
                && hgl_ai_proto::parse_stamp(&entry.value).is_some()
            {
                sightings.insert(host.to_owned(), entry.value);
            }
        }
        Ok(sightings)
    }

    /// Write this bridge's heartbeat; it expires [`HOSTS_TTL`] after the last write.
    pub async fn host_put(&self, rec: &HostRecord) -> Result<()> {
        if rec.policy.main_node && (rec.policy.can_sleep || !rec.power.awake()) {
            return Err(BusError::Nats(
                "main node cannot declare sleep capability or park work".into(),
            ));
        }
        let key = rec.key();
        let ids: Vec<_> = rec
            .seats
            .iter()
            .filter_map(|s| {
                s.turn
                    .as_ref()
                    .filter(|t| !t.review && t.task.is_some())
                    .map(|t| (turn_id(&key, &s.seat, t), t.notes_stream))
            })
            .collect();
        if ids.is_empty() {
            return self.put_heartbeat(&key, rec).await;
        }
        check_kv_key(&key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let previous = live_entry(store, &key)
            .await?
            .as_ref()
            .map(Origins::read)
            .unwrap_or_default();
        let origins = previous.register(ids, self.notes_created().await?);
        self.put_heartbeat(
            &key,
            &Registered {
                record: rec,
                origins,
            },
        )
        .await
    }

    /// Remove a host record before it expires (a bridge shutting down).
    pub async fn host_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting host record {key}"), e))
    }

    /// Remove the heartbeat observed by a peer only while it is still that write.
    pub async fn host_del_if_unchanged(&self, observed: &HostRecord) -> Result<()> {
        let key = observed.key();
        check_kv_key(&key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let Some(entry) = live_entry(store, &key).await? else {
            return Ok(());
        };
        if serde_json::from_slice::<HostRecord>(&entry.value)
            .ok()
            .as_ref()
            != Some(observed)
        {
            return Ok(());
        }
        match store
            .purge_expect_revision(&key, Some(entry.revision))
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => Ok(()),
            Err(e) => Err(nats("retiring a stale bridge heartbeat", e)),
        }
    }

    /// Every live host record, ordered by host label (builder records are apart:
    /// [`Bus::builders`]).
    pub async fn hosts(&self) -> Result<Vec<HostRecord>> {
        Ok(self
            .observed_hosts(chrono::Utc::now().timestamp())
            .await?
            .into_iter()
            .map(|(h, _)| h)
            .collect())
    }

    /// Pair each host with its source observation. A standalone main node
    /// monitor has no heartbeat in either source.
    pub async fn observed_hosts(
        &self,
        now: i64,
    ) -> Result<Vec<(HostRecord, Option<power::PowerObservation>)>> {
        self.read_hosts(now, false).await
    }

    /// Read presence for a dispatch decision, failing if a bridge record is unreadable.
    pub async fn dispatch_hosts(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<HostRecord>> {
        Ok(self
            .read_hosts(now.timestamp(), true)
            .await?
            .into_iter()
            .map(|(h, _)| h)
            .collect())
    }

    async fn read_hosts(
        &self,
        now: i64,
        strict: bool,
    ) -> Result<Vec<(HostRecord, Option<power::PowerObservation>)>> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let is_host = |key: &str| !build::is_builder_key(key);
        let mut hosts: Vec<(HostRecord, _)> = if strict {
            list_json_strict_where(self, store, is_host)
                .await?
                .into_iter()
                .map(|h| (h, None))
                .collect()
        } else {
            list_json_where(self, store, is_host, |h, revision| {
                (h, Some(power::PowerObservation::Hosts { revision }))
            })
            .await?
        };
        for entry in Box::pin(self.power_entries()).await? {
            if entry.presence.released {
                continue;
            }
            if let power::ServiceRecord::Bridge(h) = entry.advertised(now) {
                hosts.push((*h, Some(entry.observation(now))));
            }
        }
        for node in Box::pin(self.main_nodes()).await? {
            if node.last_seen().is_none() {
                continue;
            }
            let monitor = node.record();
            if hosts.iter().any(|(h, _)| h.host == node.host) {
                for (h, _) in hosts.iter_mut().filter(|(h, _)| h.host == node.host) {
                    h.policy.main_node = true;
                    h.policy.portable |= monitor.policy.portable;
                }
            } else {
                hosts.push((monitor, None));
            }
        }
        hosts.sort_by(|(a, _), (b, _)| a.host.cmp(&b.host));
        Ok(hosts)
    }

    /// The live host whose bridge serves `seat`, if any. A seat is served by a
    /// bridge or interactively, never both (PROTO-6).
    pub async fn bridge_host(&self, seat: &Seat) -> Result<Option<String>> {
        Ok(self
            .hosts()
            .await?
            .into_iter()
            .filter(|h| {
                h.power
                    .grace_until()
                    .is_none_or(|end| chrono::Utc::now().timestamp() < end)
            })
            .find(|h| h.seats.iter().any(|s| &s.seat == seat))
            .map(|h| h.host))
    }

    async fn tree_value(&self, key: &str) -> Result<Option<kv::Entry>> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        live_entry(store, key).await
    }

    /// The current notes generation, in nanoseconds since the epoch.
    pub async fn notes_created(&self) -> Result<i128> {
        self.notes_tail()
            .await?
            .0
            .parse()
            .map_err(|_| BusError::Nats("invalid notes stream identity".into()))
    }

    pub async fn tree_stream(&self, key: &str, id: &str, start: i128) -> Result<Option<i128>> {
        Ok(self
            .tree_value(key)
            .await?
            .map(|e| Origins::lookup(&e, id, start)))
    }

    pub async fn turn_stream(&self, key: &str, id: &str, start: i128) -> Result<Option<i128>> {
        check_kv_key(key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        Ok(live_entry(store, key)
            .await?
            .map(|e| Origins::lookup(&e, id, start)))
    }

    /// A turn can replace malformed local data from its task file. A failed
    /// read must still defer the turn to preserve a registry-only completion.
    pub async fn tree_for_republish(&self, key: &str) -> Result<Option<TreeRecord>> {
        let Some(entry) = self.tree_value(key).await? else {
            return Ok(None);
        };
        match serde_json::from_slice(&entry.value) {
            Ok(record) => Ok(Some(record)),
            Err(e) => {
                tracing::warn!(key, "skipping an unreadable tree before republishing: {e}");
                Ok(None)
            }
        }
    }

    /// Read and decode one exact `HGL_TREES` key, without scanning other records.
    pub async fn tree_entry(&self, key: &str) -> Result<Option<TreeEntry>> {
        let Some(entry) = self.tree_value(key).await? else {
            return Ok(None);
        };
        let record = serde_json::from_slice(&entry.value)
            .map_err(|error| BusError::Nats(format!("{key} is unreadable: {error}")))?;
        let mut origins = Origins::read(&entry);
        let id = tree_id(&record);
        if let std::collections::btree_map::Entry::Vacant(slot) = origins.notes_streams.entry(id) {
            slot.insert(tree_origin(&entry, &record, self.notes_created().await?));
        }
        Ok(Some(TreeEntry {
            record,
            revision: entry.revision,
            origins,
        }))
    }

    /// Write `HGL_TREES/<TreeRecord::key()>` (PROTO-13).
    pub async fn tree_put(&self, rec: &TreeRecord) -> Result<()> {
        self.write_tree(rec, false).await.map(drop)
    }

    /// Register `rec` without losing a fresher record a concurrent writer put under its key
    /// (hgl-ai#51): a compare-and-set of `rec` merged with the record held
    /// ([`TreeRecord::merge_held`]), retried on a lost race. Returns the record now held.
    pub async fn tree_merge(&self, rec: &TreeRecord) -> Result<TreeRecord> {
        self.write_tree(rec, true).await
    }

    async fn write_tree(&self, rec: &TreeRecord, merge: bool) -> Result<TreeRecord> {
        let start = self.notes_created().await?;
        let key = rec.key();
        check_kv_key(&key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        for _ in 0..APPEND_ATTEMPTS {
            let entry = live_entry(store, &key).await?;
            let held = entry
                .as_ref()
                .and_then(|e| serde_json::from_slice::<TreeRecord>(&e.value).ok());
            let mut merged = rec.clone();
            if merge && let Some(h) = &held {
                merged.merge_held(h);
                if &merged == h {
                    return Ok(merged);
                }
            }
            let id = tree_id(&merged);
            // Only the same identity may inherit the previous KV timestamp.
            // A fresh handoff under the same host key starts a new lifetime.
            let previous = entry
                .as_ref()
                .zip(held.as_ref())
                .filter(|(_, h)| tree_id(h) == id)
                .map(|(entry, h)| tree_origin(entry, h, start));
            let origins =
                Origins::default().register(vec![(id, merged.notes_stream.or(previous))], start);
            let value: bytes::Bytes = serde_json::to_vec(&Registered {
                record: &merged,
                origins,
            })
            .map_err(|e| nats(&format!("encoding tree {key}"), e))?
            .into();
            let done = match &entry {
                Some(e) => store
                    .update(&key, value, e.revision)
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::UpdateErrorKind::WrongLastRevision,
                            e.to_string(),
                        )
                    }),
                None => store.create(&key, value).await.map(drop).map_err(|e| {
                    (
                        e.kind() == kv::CreateErrorKind::AlreadyExists,
                        e.to_string(),
                    )
                }),
            };
            match done {
                Ok(()) => return Ok(merged),
                // Another writer advanced the key. Reread its revision and
                // recompute both the merge and the registration origin.
                Err((true, _)) => continue,
                Err((false, e)) => return Err(nats(&format!("writing tree {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Finish the previous host's registration after handover. Only update
    /// the observed generation, never recreate a deleted key.
    pub async fn repair_tree_assignment(&self, observed: &TreeRecord, seq: u64) -> Result<()> {
        let key = observed.key();
        let Some(mut entry) = self.tree_entry(&key).await? else {
            return Ok(());
        };
        let rec = &mut entry.record;
        if rec.key() != key
            || rec.seq != observed.seq
            || rec.created_at != observed.created_at
            || rec.notes_stream != observed.notes_stream
            || (rec.assign_done_stream, rec.assign_done_seq) >= (observed.notes_stream, Some(seq))
        {
            return Ok(());
        }
        rec.assign_done_stream = observed.notes_stream;
        rec.assign_done_seq = Some(seq);
        let value = serde_json::to_vec(&Registered {
            record: rec,
            origins: entry.origins,
        })
        .map_err(|e| nats("encoding assignment repair", e))?;
        self.store(&self.trees, KV_TREES)
            .await?
            .update(&key, value.into(), entry.revision)
            .await
            .map(drop)
            .map_err(|e| nats(&format!("repairing assignment in {key}"), e))
    }

    /// Deregister a tree by its key ([`TreeRecord::key`]). Deleting a missing key succeeds.
    pub async fn tree_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting tree {key}"), e))
    }

    /// Deregister `key` only while it remains at the exact revision observed. Any
    /// replacement, even one with the same generation fields, is a conflict and is kept.
    pub async fn tree_del_at(&self, key: &str, revision: u64) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        match store.purge_expect_revision(key, Some(revision)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                Err(BusError::Conflict {
                    key: key.into(),
                    expected: revision,
                })
            }
            Err(e) => Err(nats(&format!("deleting tree {key}"), e)),
        }
    }

    /// Deregister `rec`'s tree only while the record held under its key is that tree's (the
    /// same `created_at` and `seq`): a tree made anew at the key since keeps its record
    /// (hgl-ai#538). A compare-and-delete, retried when a merge of the same tree raced it.
    /// Deleting a missing key succeeds.
    pub async fn tree_del_of(&self, rec: &TreeRecord) -> Result<()> {
        let key = rec.key();
        check_kv_key(&key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        for attempt in 0..APPEND_ATTEMPTS {
            let Some(entry) = live_entry(store, &key).await? else {
                return Ok(());
            };
            let held = serde_json::from_slice::<TreeRecord>(&entry.value).ok();
            if held.is_none_or(|h| (&h.created_at, h.seq) != (&rec.created_at, rec.seq)) {
                return Ok(());
            }
            match store
                .purge_expect_revision(&key, Some(entry.revision))
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    tokio::time::sleep(backoff(attempt)).await
                }
                Err(e) => return Err(nats(&format!("deleting tree {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Every registered tree, ordered by key.
    pub async fn trees(&self) -> Result<Vec<TreeRecord>> {
        let store = self.store(&self.trees, KV_TREES).await?;
        list_json(self, store).await
    }

    /// Every registered tree. An unreadable record makes the whole read fail.
    pub async fn trees_strict(&self) -> Result<Vec<TreeRecord>> {
        let store = self.store(&self.trees, KV_TREES).await?;
        list_json_strict(self, store).await
    }
}

/// `HGL_TREES` access (PROTO-13); implemented for the hub connection.
pub trait Registry: Send + Sync {
    fn tree_put(&self, rec: &TreeRecord) -> impl Future<Output = crate::Result<()>> + Send;
    /// Put `rec` merged with the record held, never losing a fresher one (hgl-ai#51).
    fn tree_merge(
        &self,
        rec: &TreeRecord,
    ) -> impl Future<Output = crate::Result<TreeRecord>> + Send;
    fn tree_del(&self, key: &str) -> impl Future<Output = crate::Result<()>> + Send;
    /// Delete `rec`'s record only while the one held is that tree's (hgl-ai#538).
    fn tree_del_of(&self, rec: &TreeRecord) -> impl Future<Output = crate::Result<()>> + Send;
    fn trees(&self) -> impl Future<Output = crate::Result<Vec<TreeRecord>>> + Send;
}

impl Registry for crate::Bus {
    async fn tree_put(&self, rec: &TreeRecord) -> crate::Result<()> {
        crate::Bus::tree_put(self, rec).await
    }
    async fn tree_merge(&self, rec: &TreeRecord) -> crate::Result<TreeRecord> {
        crate::Bus::tree_merge(self, rec).await
    }
    async fn tree_del(&self, key: &str) -> crate::Result<()> {
        crate::Bus::tree_del(self, key).await
    }
    async fn tree_del_of(&self, rec: &TreeRecord) -> crate::Result<()> {
        crate::Bus::tree_del_of(self, rec).await
    }
    async fn trees(&self) -> crate::Result<Vec<TreeRecord>> {
        crate::Bus::trees(self).await
    }
}

const HEARTBEAT_SIGNATURE: &str = "Hgl-Heartbeat-Signature";

fn heartbeat_bytes(key: &str, issued: i64, payload: &[u8]) -> Vec<u8> {
    [
        b"hgl-ai heartbeat v1\0".as_slice(),
        key.as_bytes(),
        b"\0",
        &issued.to_be_bytes(),
        payload,
    ]
    .concat()
}

// The bucket has other writers. Neither its last-write timestamp nor the
// record's label authenticates the writer. Bind the exact key and the time
// of signing so an old record copied back after a switch is insufficient.
fn authentic(
    message: &jetstream::message::StreamMessage,
    key: &str,
    public: &str,
    since_us: i64,
    now: i64,
) -> bool {
    signed_at(message, key, public, now).is_some_and(|issued| issued >= since_us)
}

fn signed_at(
    message: &jetstream::message::StreamMessage,
    key: &str,
    public: &str,
    now: i64,
) -> Option<i64> {
    let (stamp, signature) = message
        .headers
        .get(HEARTBEAT_SIGNATURE)?
        .as_str()
        .split_once('.')?;
    let issued = stamp.parse::<i64>().ok()?;
    if issued > now
        || now.abs_diff(issued) >= HOSTS_TTL.as_micros() as u64
        || signature.len() != 128
    {
        return None;
    }
    let (Ok(signer), Ok(sig)) = (
        nkeys::KeyPair::from_public_key(public),
        hex::decode(signature),
    ) else {
        return None;
    };
    signer
        .verify(&heartbeat_bytes(key, issued, &message.payload), &sig)
        .ok()
        .map(|_| issued)
}

#[derive(Clone, Copy)]
pub enum DeployCheck<'a> {
    /// Require local standby evidence for the signed builder and bridge PIDs.
    Baseline(&'a dyn Fn(u32, u32) -> bool),
    /// A serving successor can verify while its predecessor drains.
    Verify,
}

// One pinned builder process serves the native lane and its container and
// proxy lanes. Each reports its own outgoing jobs, including a lane whose
// last signed heartbeat predates the change of the serving slot.
async fn sibling_draining(
    kv: &screen::ScopedKv<'_>,
    local: &str,
    public: &str,
    pid: Option<u32>,
) -> Result<bool> {
    use hgl_ai_proto::build::{BuilderRecord, builder_key};
    for label in kv.keys("builder.").await? {
        if label == local || label.contains('.') {
            continue;
        }
        let key = builder_key(&label);
        let Some(msg) = kv.get(&key).await?.filter(screen::is_put) else {
            continue;
        };
        if signed_at(&msg, &key, public, chrono::Utc::now().timestamp_micros()).is_none() {
            continue;
        }
        let lane: BuilderRecord =
            serde_json::from_slice(&msg.payload).map_err(|e| nats("sibling heartbeat", e))?;
        if lane.label != label
            || lane.pid != pid
            || lane.outgoing.is_some()
            || lane.takeover_pending
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn healthy_lander(
    msg: &jetstream::message::StreamMessage,
    sha: &str,
    since_us: i64,
    now_us: i64,
) -> bool {
    #[derive(serde::Deserialize)]
    struct Heartbeat {
        running_commit: String,
        last_round: chrono::DateTime<chrono::Utc>,
        errors: Vec<String>,
    }
    // HGL_STATE does not expire. Both the broker publication and the
    // lander's own round must still be current, including after rollback.
    let current = |at: i64| at >= since_us && at <= now_us && now_us.abs_diff(at) <= 120_000_000;
    screen::is_put(msg)
        && i64::try_from(msg.time.unix_timestamp_nanos() / 1000).is_ok_and(current)
        && serde_json::from_slice::<Heartbeat>(&msg.payload).is_ok_and(|beat| {
            beat.running_commit == sha
                && beat.errors.is_empty()
                && current(beat.last_round.timestamp_micros())
        })
}

impl Bus {
    /// The shared seat credential is never a bridge readiness authority.
    pub fn with_bridge_signer(mut self, seed: &str) -> Result<Self> {
        let key = nkeys::KeyPair::from_seed(seed)
            .ok()
            .filter(|k| {
                self.note_signer.is_some() && k.key_pair_type() == nkeys::KeyPairType::Service
            })
            .ok_or_else(|| {
                BusError::Nats(
                    "expected a private bridge service NKey on an NKey connection".into(),
                )
            })?;
        self.bridge_signer = Some(Box::new(key));
        Ok(self)
    }

    /// Preserve the ordinary KV payload and the legacy shared-token path.
    /// Only the deployer requires the signed header from an NKey publisher.
    pub(super) async fn put_heartbeat<T: Serialize>(&self, key: &str, rec: &T) -> Result<()> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let signer = if key.starts_with("bridge.") {
            &self.bridge_signer
        } else {
            &self.note_signer
        };
        let Some(signer) = signer else {
            return put_json(store, key, rec).await;
        };
        check_kv_key(key)?;
        let payload = serde_json::to_vec(rec).map_err(|e| nats("encoding heartbeat", e))?;
        let issued = chrono::Utc::now().timestamp_micros();
        let sig = signer
            .sign(&heartbeat_bytes(key, issued, &payload))
            .map_err(|_| BusError::Nats("cannot sign heartbeat".into()))?;
        let publish = Publish::build()
            .header(
                HEARTBEAT_SIGNATURE,
                format!("{issued}.{}", hex::encode(sig)),
            )
            .payload(payload.into());
        self.js
            .send_publish(self.kv_subject(KV_HOSTS, key), publish)
            .await
            .map_err(|e| nats("writing heartbeat", e))?
            .await
            .map_err(|e| nats("confirming heartbeat", e))?;
        Ok(())
    }

    /// The deployer has one management key and no bucket-wide read grant.
    pub async fn deploy_record(&self) -> Result<(Option<hgl_ai_proto::host::DeployRecord>, u64)> {
        use hgl_ai_proto::host::{BUCKET, DEPLOY_KEY};
        let kv = self.scoped_kv(BUCKET, DEPLOY_KEY).await?;
        match kv.get(DEPLOY_KEY).await? {
            Some(m) if screen::is_put(&m) => {
                let value =
                    deploy_wire::decode(&m.payload).ok_or_else(|| BusError::Undecodable {
                        key: DEPLOY_KEY.into(),
                    })?;
                Ok((Some(value), m.sequence))
            }
            Some(m) => Ok((None, m.sequence)),
            None => Ok((None, 0)),
        }
    }

    pub async fn deploy_replace(
        &self,
        value: &hgl_ai_proto::host::DeployRecord,
        revision: u64,
    ) -> Result<u64> {
        use hgl_ai_proto::host::{BUCKET, DEPLOY_KEY};
        let bytes = deploy_wire::encode(value)?;
        check_value_size(DEPLOY_KEY, bytes.len())?;
        self.scoped_kv(BUCKET, DEPLOY_KEY)
            .await?
            .update(DEPLOY_KEY, Publish::build().payload(bytes.into()), revision)
            .await
    }

    /// Read live heartbeats directly. Only verification allows outgoing work.
    /// Do not consult projected power, gate or routing state here.
    pub async fn deploy_daemons(
        &self,
        host: &str,
        sha: &str,
        since_us: i64,
        services: &hgl_ai_config::HubDeploy,
        check: DeployCheck<'_>,
    ) -> Result<bool> {
        use hgl_ai_proto::{
            LANDER_HEARTBEAT,
            build::{BuilderRecord, builder_key},
        };
        Seat::new(host)?;
        let fresh = |m: &jetstream::message::StreamMessage| {
            screen::is_put(m) && m.time.unix_timestamp_nanos() / 1000 >= i128::from(since_us)
        };
        let key = builder_key(host);
        let kv = self.scoped_kv(KV_HOSTS, &key).await?;
        let Some(msg) = kv.get(&key).await?.filter(&fresh) else {
            return Ok(false);
        };
        if !services.valid_pins()
            || !authentic(
                &msg,
                &key,
                &services.builder_key,
                since_us,
                chrono::Utc::now().timestamp_micros(),
            )
        {
            return Ok(false);
        }
        let rec: BuilderRecord =
            serde_json::from_slice(&msg.payload).map_err(|e| nats("builder heartbeat", e))?;
        if rec.label != host
            || rec.running_commit.as_deref() != Some(sha)
            || !rec.reachable
            || rec.state != "active"
            || (matches!(check, DeployCheck::Baseline(_))
                && (rec.outgoing.is_some()
                    || rec.takeover_pending
                    || sibling_draining(&kv, host, &services.builder_key, rec.pid).await?))
        {
            return Ok(false);
        }
        let prefix = format!("$KV.{KV_HOSTS}.");
        let stream = self.scoped_kv(KV_HOSTS, &key).await?.stream().await?;
        let mut subjects = stream
            .info_with_subjects(format!("{prefix}bridge.{host}.>"))
            .await
            .map_err(|e| nats("listing bridges", e))?;
        let mut serving = None;
        while let Some(entry) = subjects.next().await {
            let (subject, _) = entry.map_err(|e| nats("listing bridges", e))?;
            let Some(key) = subject.strip_prefix(&prefix) else {
                continue;
            };
            let Some(msg) = self
                .scoped_kv(KV_HOSTS, key)
                .await?
                .get(key)
                .await?
                .filter(screen::is_put)
            else {
                continue;
            };
            // A still-live outgoing slot may predate the last switch.
            let now = chrono::Utc::now().timestamp_micros();
            let Some(issued) = signed_at(&msg, key, &services.bridge_key, now) else {
                continue;
            };
            let rec: HostRecord =
                serde_json::from_slice(&msg.payload).map_err(|e| nats("bridge heartbeat", e))?;
            if rec.host != host || rec.key() != key || rec.bridge.is_none() {
                continue;
            }
            if matches!(check, DeployCheck::Baseline(_)) && serving.is_some() {
                return Ok(false);
            }
            let bridge = rec.bridge.expect("checked bridge record");
            if !bridge.upgrading
                && bridge.draining_since.is_none()
                && bridge.running_commit.as_deref() == Some(sha)
                && fresh(&msg)
                && issued >= since_us
            {
                serving = Some(bridge.pid);
            } else if matches!(check, DeployCheck::Baseline(_)) {
                return Ok(false);
            }
        }
        let Some(bridge) = serving else {
            return Ok(false);
        };
        if services.lander {
            let Some(msg) = kv.with_bucket(KV_STATE).get(LANDER_HEARTBEAT).await? else {
                return Ok(false);
            };
            if !healthy_lander(&msg, sha, since_us, chrono::Utc::now().timestamp_micros()) {
                return Ok(false);
            }
        }
        Ok(match check {
            DeployCheck::Verify => true,
            DeployCheck::Baseline(free) => rec
                .pid
                .is_some_and(|pid| pid != 0 && bridge != 0 && free(pid, bridge)),
        })
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;

    #[test]
    fn lander_requires_a_recent_successful_round_and_publication_after_the_switch() {
        let now = 200_000_000;
        let since = 70_000_000;
        let check = |published: i64, round: i64, errors: &[&str]| {
            let beat = serde_json::json!({
                "running_commit": "cut",
                "errors": errors,
                "last_round": chrono::DateTime::from_timestamp_micros(round).unwrap(),
            });
            let message = jetstream::message::StreamMessage {
                headers: async_nats::HeaderMap::new(),
                subject: hgl_ai_proto::LANDER_HEARTBEAT.into(),
                sequence: 1,
                payload: beat.to_string().into(),
                time: time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(published) * 1000)
                    .unwrap(),
            };
            assert!(!healthy_lander(&message, "other", since, now));
            assert!(!healthy_lander(&message, "cut", now + 1, now));
            healthy_lander(&message, "cut", since, now)
        };
        assert!(check(now, now, &[]));
        assert!(check(now - 120_000_000, now - 120_000_000, &[]));
        assert!(!check(now, now, &["hub"]));
        for bad in [now - 120_000_001, now + 1] {
            assert!(!check(bad, now, &[]));
            assert!(!check(now, bad, &[]));
        }
    }

    #[test]
    fn heartbeat_proof_binds_the_slot_the_bytes_and_the_switch() {
        let key = "builder.lab";
        let user = nkeys::KeyPair::new_user();
        let public = user.public_key();
        let issued = 500;
        let bytes = b"active";
        let signature = user.sign(&heartbeat_bytes(key, issued, bytes)).unwrap();
        let mut message = jetstream::message::StreamMessage {
            headers: async_nats::HeaderMap::new(),
            subject: key.into(),
            sequence: 1,
            payload: bytes::Bytes::from_static(bytes),
            time: time::OffsetDateTime::UNIX_EPOCH,
        };
        message.headers.insert(
            HEARTBEAT_SIGNATURE,
            format!("{issued}.{}", hex::encode(signature)),
        );
        assert!(authentic(&message, key, &public, 490, 510));
        assert!(!authentic(&message, "builder.other", &public, 490, 510));
        let bridge = "bridge.lab.instance";
        let pin = nkeys::KeyPair::new_service().public_key();
        let seat_sig = user.sign(&heartbeat_bytes(bridge, issued, bytes)).unwrap();
        let mut shared = message.clone();
        shared.headers.insert(
            HEARTBEAT_SIGNATURE,
            format!("{issued}.{}", hex::encode(seat_sig)),
        );
        assert!(authentic(&shared, bridge, &public, 490, 510));
        assert!(!authentic(&shared, bridge, &pin, 490, 510));
        assert!(!authentic(&message, key, &public, 501, 510));
        assert!(!authentic(&message, key, &public, 490, 499));
        assert!(!authentic(&message, key, &public, 490, 200_000_000));
        message.payload = "changed".into();
        assert!(!authentic(&message, key, &public, 490, 510));
    }
}

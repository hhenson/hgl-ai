//! Revision-checked moves for an offline client's registry entries.

use super::*;

struct TreeMove {
    source: kv::Entry,
    target: String,
    value: serde_json::Value,
    destination: Destination,
}

enum Destination {
    Create,
    Copied,
    Repair(u64),
}

pub struct TreeRelabel<'a> {
    store: &'a kv::Store,
    moves: Vec<TreeMove>,
}

pub struct HostRelabel<'a> {
    bus: &'a Bus,
    store: &'a kv::Store,
    entries: Vec<kv::Entry>,
    bridge_seen: Option<(String, u64)>,
    main_client_label: Option<String>,
}

impl Bus {
    /// Inspect both labels before writing. A retry of a saved migration may
    /// find some entries already copied or moved.
    pub async fn plan_tree_relabel(
        &self,
        old: &str,
        new: &str,
        resuming: bool,
    ) -> Result<TreeRelabel<'_>> {
        Seat::new(old)?;
        Seat::new(new)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        let source = kv_read::filtered_keys(self, store, &format!("{old}.>"), |_| true).await?;
        let target = kv_read::filtered_keys(self, store, &format!("{new}.>"), |_| true).await?;
        if !resuming && !target.is_empty() {
            return Err(BusError::Nats(format!(
                "host label {new} already has tree records"
            )));
        }
        let mut moves = Vec::new();
        for key in source {
            let Some(entry) = live_entry(store, &key).await? else {
                continue;
            };
            let mut from: TreeRecord = serde_json::from_slice(&entry.value)
                .map_err(|_| nats("reading tree", format!("{key} is unreadable")))?;
            if from.host != old || from.key() != key {
                return Err(nats(
                    "reading tree",
                    format!("{key} does not match its record"),
                ));
            }
            let mut value: serde_json::Value =
                serde_json::from_slice(&entry.value).map_err(|e| nats("reading tree", e))?;
            value["host"] = new.into();
            let target = format!("{new}{}", &key[old.len()..]);
            let old_id = hgl_ai_proto::capacity::tree_id(&from);
            from.host = new.into();
            let old_copy = value.clone();
            if let Some(origins) = value
                .get_mut("notes_streams")
                .and_then(|v| v.as_object_mut())
                && let Some(stream) = origins.remove(&old_id)
            {
                let new_id = hgl_ai_proto::capacity::tree_id(&from);
                if origins
                    .insert(new_id, stream.clone())
                    .is_some_and(|s| s != stream)
                {
                    return Err(nats(
                        "moving tree",
                        format!("{key} has conflicting stream origins"),
                    ));
                }
            }
            let destination = match live_entry(store, &target).await? {
                None => Destination::Create,
                Some(e) if resuming && same_value(&e, &value) => Destination::Copied,
                // A previous version copied the host but left the old map key.
                Some(e) if resuming && same_value(&e, &old_copy) => Destination::Repair(e.revision),
                Some(e) => {
                    return Err(BusError::Conflict {
                        key: target,
                        expected: e.revision,
                    });
                }
            };
            moves.push(TreeMove {
                source: entry,
                target,
                value,
                destination,
            });
        }
        Ok(TreeRelabel { store, moves })
    }

    /// Plan retirement of the old advertisements and main-node client reporters.
    pub async fn plan_host_relabel(
        &self,
        old: &str,
        builder_labels: &[String],
        bridge: bool,
    ) -> Result<HostRelabel<'_>> {
        Seat::new(old)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let mut names: Vec<_> = builder_labels
            .iter()
            .map(|l| hgl_ai_proto::build::builder_key(l))
            .collect();
        if bridge {
            names.push(old.into());
            names.extend(
                kv_read::filtered_keys(self, store, &format!("bridge.{old}.>"), |_| true).await?,
            );
        }
        let mut entries = Vec::new();
        for key in names {
            if let Some(e) = live_entry(store, &key).await? {
                entries.push(e);
            }
        }
        let main_client_label = self
            .main_has_client_reporters(old)
            .await?
            .then(|| old.to_owned());
        let bridge_seen = if bridge {
            let key = crate::hosts::bridge_seen_key(old);
            self.state_get(&key)
                .await?
                .map(|entry| (key, entry.revision))
        } else {
            None
        };
        Ok(HostRelabel {
            bus: self,
            store,
            entries,
            bridge_seen,
            main_client_label,
        })
    }
}

fn same_value(entry: &kv::Entry, value: &serde_json::Value) -> bool {
    serde_json::from_slice::<serde_json::Value>(&entry.value)
        .as_ref()
        .ok()
        == Some(value)
}

impl TreeRelabel<'_> {
    pub fn keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.moves
            .iter()
            .map(|m| (m.source.key.as_str(), m.target.as_str()))
    }

    pub async fn apply(self) -> Result<()> {
        // Create all destinations before retiring any source. Retrying after a
        // lost acknowledgement accepts only copies with the same contents.
        for m in &self.moves {
            let bytes = serde_json::to_vec(&m.value).map_err(|e| nats("encoding tree", e))?;
            match m.destination {
                Destination::Copied => continue,
                Destination::Create => self
                    .store
                    .create(&m.target, bytes.into())
                    .await
                    .map_err(|e| nats(&format!("creating tree {}", m.target), e))?,
                Destination::Repair(revision) => self
                    .store
                    .update(&m.target, bytes.into(), revision)
                    .await
                    .map_err(|e| nats(&format!("repairing tree {}", m.target), e))?,
            };
        }
        for m in self.moves {
            if !live_entry(self.store, &m.target)
                .await?
                .is_some_and(|e| same_value(&e, &m.value))
            {
                return Err(nats("moving tree", format!("{} changed", m.target)));
            }
            purge(self.store, &m.source).await?;
        }
        Ok(())
    }
}

impl HostRelabel<'_> {
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.key.as_str())
    }

    pub fn retires_main_node_clients(&self) -> bool {
        self.main_client_label.is_some()
    }

    pub fn bridge_sighting_key(&self) -> Option<&str> {
        self.bridge_seen.as_ref().map(|(key, _)| key.as_str())
    }

    pub async fn apply(self) -> Result<()> {
        for e in self.entries {
            purge(self.store, &e).await?;
        }
        if let Some(host) = self.main_client_label {
            self.bus.main_retire_clients(&host).await?;
        }
        if let Some((key, rev)) = self.bridge_seen {
            self.bus.state_update(&key, "", rev).await?;
        }
        Ok(())
    }
}

async fn purge(store: &kv::Store, entry: &kv::Entry) -> Result<()> {
    store
        .purge_expect_revision(&entry.key, Some(entry.revision))
        .await
        .map_err(|e| {
            if e.kind() == kv::UpdateErrorKind::WrongLastRevision {
                BusError::Conflict {
                    key: entry.key.clone(),
                    expected: entry.revision,
                }
            } else {
                nats(&format!("retiring {}", entry.key), e)
            }
        })
}

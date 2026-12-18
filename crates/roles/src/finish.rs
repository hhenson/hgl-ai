//! Task state and family checks performed for delivery completion and retry.

use std::collections::HashSet;

use hgl_ai_bridge::turn::Target;
use hgl_ai_bridge::{Bridge, BridgeError, BusApi};
use hgl_ai_proto::{Family, Role, Seat, TaskKey};

use crate::Service;

impl Service {
    /// Record on disk and in `HGL_TREES` that the `assign` at `seq` completed cleanly so a
    /// redelivery after a lost ack or restart starts no second turn (hgl-ai#467).
    pub(crate) async fn finish_assign<B: BusApi>(
        &self,
        host: &Bridge<B>,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> hgl_ai_bridge::Result<()> {
        // A successor cannot see the local file during a registry outage.
        // Record the clean sequence independently before touching the tree.
        let seq = delivery.seq;
        let shared = host.bus().assign_done_put(seat, task, delivery).await;
        let tree_error = |e| BridgeError::Tree(Box::new(e));
        let dir = self
            .trees
            .layout()
            .task_dir(seat, task, false)
            .map_err(tree_error)?;
        let key = hgl_ai_proto::tree_key(self.trees.host(), seat, task, false);
        // The seat loop owns keepalives and handover. Defer on either
        // lock, including a report itself waiting for the CLI's file lock.
        let busy = || BridgeError::Invalid(format!("registry lock busy for {key}"));
        let _reg = host.try_registry_lock(&key).ok_or_else(busy)?;
        let _shared = hgl_ai_bridge::lock::FileLock::try_registry(self.trees.layout().root(), &key)
            .map_err(|e| BridgeError::Tree(Box::new(e)))?
            .ok_or_else(busy)?;
        // The CLI may have removed this generation before our retry.
        if !dir
            .try_exists()
            .map_err(|e| BridgeError::Tree(Box::new(e)))?
        {
            return shared.map_err(Into::into);
        }
        let mut f = hgl_ai_tree::read_task(&dir).map_err(tree_error)?;
        if f.seat != *seat || f.task() != *task || f.review {
            return Err(BridgeError::Invalid("assignment tree changed".into()));
        }
        let stream = (delivery.stream_created > 0).then_some(delivery.stream_created);
        if f.notes_stream != stream || (f.seq.is_some_and(|s| s > seq) && f.assign_seq != Some(seq))
        {
            return shared.map_err(Into::into);
        }
        // Either marker can survive a restart. Try the registry even on a disk
        // failure, and publish again when only the local write succeeded (#1613).
        let local = if (f.assign_done_stream, f.assign_done_seq) < (stream, Some(seq)) {
            f.assign_done_stream = stream;
            f.assign_done_seq = Some(seq);
            hgl_ai_tree::write_task(&dir, &f)
        } else {
            Ok(())
        };
        let size_dir = dir.clone();
        let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&size_dir))
            .await
            .unwrap_or(0);
        let rec = self.trees.record(&dir, &f, size);
        host.bus().tree_put(&rec).await?;
        // A tree can disappear before the coordinator observes it. Only
        // shared evidence survives that removal and an inbox settlement.
        shared?;
        local.map_err(tree_error)
    }

    /// Why moving the turn of `target` from family `cur` to `to` would break ROLE-11, if it
    /// would. A review keeps the family the controller gave it (it was chosen to differ from
    /// the author's). An implementor's task must leave a live reviewer family that is none of
    /// its authors'. Unknown (the hub unreadable, no reviewer live): allowed.
    pub(crate) async fn family_conflict<B: BusApi>(
        &self,
        bus: &B,
        seat: &Seat,
        target: &Target,
        cur: Option<Family>,
        to: Family,
    ) -> Option<String> {
        let Target::Tree { task, review } = target else {
            return None;
        };
        if *review {
            if Some(to) == cur {
                return None;
            }
            return Some(format!(
                "a review keeps its family ({}), which differs from the author's",
                cur.map(|f| f.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ));
        }
        let mut authors: HashSet<Family> = HashSet::new();
        if let Some(dir) = self.trees.existing(seat, task, false)
            && let Ok(f) = hgl_ai_tree::read_task(&dir)
        {
            authors.extend(f.families);
        }
        if Some(to) == cur && authors.contains(&to) {
            return None;
        }
        authors.insert(to);
        let reviewers: HashSet<Family> = match bus.hosts().await {
            Ok(hosts) => hosts
                .iter()
                .flat_map(|h| h.seats.iter())
                .filter(|s| s.role == Role::Reviewer)
                .map(|s| s.family)
                .collect(),
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    "reading the hosts for ROLE-11: {e}; not checked"
                );
                return None;
            }
        };
        if reviewers.is_empty() || reviewers.iter().any(|f| !authors.contains(f)) {
            return None;
        }
        let mut names: Vec<String> = reviewers.iter().map(|f| f.to_string()).collect();
        names.sort();
        Some(format!(
            "every live reviewer family ({}) would then be among the task's authors",
            names.join(", ")
        ))
    }
}

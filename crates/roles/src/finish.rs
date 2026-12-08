//! Task state and family checks performed for delivery completion and retry.

use std::collections::HashSet;

use hgl_ai_bridge::turn::Target;
use hgl_ai_bridge::{Bridge, BusApi};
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
        seq: u64,
    ) {
        let Ok(dir) = self.trees.layout().task_dir(seat, task, false) else {
            return;
        };
        let key = hgl_ai_proto::tree_key(self.trees.host(), seat, task, false);
        let _reg = host.registry_lock(&key).await;
        let Ok(mut f) = hgl_ai_tree::read_task(&dir) else {
            return;
        };
        if f.assign_done_seq.is_some_and(|done| done >= seq) {
            return;
        }
        f.assign_done_seq = Some(seq);
        if let Err(e) = hgl_ai_tree::write_task(&dir, &f) {
            tracing::warn!(target: "hgl_ai_bridge", %seat, %task, seq, "recording completed assign: {e}");
            return;
        }
        let size_dir = dir.clone();
        let size = tokio::task::spawn_blocking(move || hgl_ai_tree::dir_size(&size_dir))
            .await
            .unwrap_or(0);
        let rec = self.trees.record(&dir, &f, size);
        if let Err(e) = host.bus().tree_put(&rec).await {
            tracing::warn!(target: "hgl_ai_bridge", %seat, %task, seq, "registering completed assign: {e}");
        }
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

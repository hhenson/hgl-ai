//! Worktree accounting, reclamation and the bridge heartbeat's disk watcher hook.

use std::fmt::Write as _;
use std::sync::Arc;

use hgl_ai_bridge::{Bridge, BusApi, disk::GB};
use hgl_ai_proto::Kind;
use hgl_ai_tree::IsClosed;
use hgl_ai_tree::stale::{self, human_age, human_bytes};
use hgl_ai_watchers::host_disk::HostDisk;
use tokio::sync::watch;

use crate::Service;

impl Service {
    pub(crate) fn watch_disk<B: BusApi>(
        &self,
        bridge: &Arc<Bridge<B>>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let cfg = bridge.config();
        let host = HostDisk {
            free_gb: bridge.free_gb(),
            min_free_gb: cfg.limits.min_free_gb,
            target_budget_gb: cfg.limits.target_budget_gb,
            alert_every: bridge.options().disk_alert_every,
            work_root: self.trees.layout().root().to_path_buf(),
            build_dir: crate::reclaim::BUILD_DIR,
            journal: cfg.data_dir().map(|d| d.join("bridge/disk-alert.json")),
            host: cfg.host.clone(),
            sender: bridge.host_seat(),
            controller: cfg.controller(),
        };
        let bridge = Arc::clone(bridge);
        self.disk_alert.observe(
            host,
            move |note| async move { bridge.bus().send(&note).await },
        )
    }

    /// Measure the trees, refresh their records, and post the stale ones and disk use.
    pub(crate) async fn report_host<B: BusApi>(
        &self,
        host: &Bridge<B>,
        stopped: Option<watch::Receiver<bool>>,
    ) {
        // The bridge and its seats share a registry even when the builder has its own.
        // The startup report can run before the seat workers are registered.
        let seats: Vec<_> = host.config().seats.iter().map(|s| s.name.clone()).collect();
        let builds = crate::cleanup::stop_local_runs(host, &seats).await;
        if let Err(error) = &builds {
            tracing::warn!(%error, "checking seat builds");
        }
        let hold_read = host.bus().state_get("hold").await;
        let hold = hold_read.as_ref().ok().cloned().flatten();
        let trees = self.trees.clone();
        let closed: Arc<dyn IsClosed + Send + Sync> = if hold.is_some() {
            Arc::new(stale::Unknown)
        } else {
            self.deps.closed.clone()
        };
        let after = host.config().stale_after();
        let job = tokio::task::spawn_blocking(move || {
            let list = trees.list()?;
            let records: Vec<_> = list.iter().map(|t| t.record.clone()).collect();
            let is_closed = |repo: &str, issue, pr| {
                crate::cleanup::issue_closed(closed.as_ref(), stopped.as_ref(), repo, issue, pr)
            };
            let stale = stale::stale(&records, chrono::Utc::now(), after, &is_closed);
            let used = hgl_ai_tree::dir_size(trees.layout().root());
            Ok::<_, hgl_ai_tree::TreeError>((list, stale, used))
        });
        let (list, stale, used) = match job.await {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => return tracing::warn!("listing trees: {e}"),
            Err(e) => return tracing::warn!("listing trees: {e}"),
        };
        // A merge, not a put: a turn may have registered a fresher record since the
        // listing (hgl-ai#51). Only while the listed tree is still there, checked and
        // written under its registry lock: a removal since the listing has deregistered
        // it, or does after this write (hgl-ai#58).
        for t in list.iter().filter(|t| t.file.is_some()) {
            let key = t.record.key();
            let _reg = host.registry_lock(&key).await;
            let _file_lock =
                match hgl_ai_bridge::lock::FileLock::registry(self.trees.layout().root(), &key)
                    .await
                {
                    Ok(held) => held,
                    Err(e) => {
                        tracing::warn!(%key, "locking registry: {e}");
                        continue;
                    }
                };
            if !still_there(t) {
                tracing::info!(key = %t.record.key(), "removed since the listing; not registered");
                continue;
            }
            let Ok(f) = hgl_ai_tree::read_task(&t.dir) else {
                continue;
            };
            let current = self.trees.record(&t.dir, &f, t.record.size_bytes);
            if let Err(e) = host.bus().tree_merge(&current).await {
                tracing::warn!(key = %t.record.key(), "registering: {e}");
            }
        }
        let label = &host.config().host;
        let mut body = format!(
            "[bridge] {label}: work_root uses {}, {} GB free (min {}); {} trees.\n",
            human_bytes(used),
            host.free_gb().map_or("?".into(), |f| f.to_string()),
            host.config().limits.min_free_gb,
            list.len()
        );
        if stale.is_empty() {
            body.push_str("Stale: none.\n");
        } else {
            let _ = writeln!(
                body,
                "Stale (older than {} or closed{}):",
                host.config().limits.stale_after,
                if hold.is_some() {
                    "; closed-ness not checked during the hold"
                } else {
                    ""
                }
            );
            for s in &stale {
                let _ = writeln!(
                    body,
                    "- {} age {} size {} {} {}",
                    s.record.key(),
                    s.age.map(human_age).unwrap_or_else(|| "?".into()),
                    human_bytes(s.record.size_bytes),
                    s.reason(),
                    s.record.path
                );
            }
        }
        // The reclaim pass of build output (PROTO-27): each listed task directory, judged
        // under its own turn lock.
        let mode = host.config().limits.reclaim;
        if mode != hgl_ai_config::Reclaim::Off {
            let layout = self.trees.layout().clone();
            let budget = host.config().limits.target_budget_gb.saturating_mul(GB);
            let trees: Vec<_> = list
                .iter()
                .map(|t| (t.dir.clone(), t.file.clone()))
                .collect();
            let pass = tokio::task::spawn_blocking(move || {
                crate::reclaim::reclaim(&layout, &trees, budget, mode, std::time::SystemTime::now())
            })
            .await;
            match pass {
                Ok(r) => {
                    let _ = writeln!(
                        body,
                        "Reclaim of build output over {} GB ({}):",
                        host.config().limits.target_budget_gb,
                        if r.dry_run { "dry run" } else { "on" }
                    );
                    body.push_str(&r.render());
                }
                Err(e) => tracing::warn!("the reclaim pass: {e}"),
            }
        }
        if hold.is_some() {
            body.push_str("Clean removal: not run during the hold.\n");
        } else if hold_read.is_err() {
            // Removal needs a known answer: no hold.
            body.push_str("Clean removal: not run; the hold could not be read.\n");
        } else if let Err(error) = builds {
            let _ = writeln!(body, "Clean removal deferred: {error}");
        } else {
            self.remove_clean(host, &list, &mut body).await;
        }
        host.tell(&host.host_seat(), Kind::Note, None, body).await;
    }
}

/// Whether the listed tree is still the one on disk: its `task.json` is there and names
/// the same tree (`seq`, `created_at`), not one made anew at its path since.
fn still_there(t: &hgl_ai_tree::LocalTree) -> bool {
    let Some(listed) = &t.file else { return false };
    hgl_ai_tree::read_task(&t.dir)
        .is_ok_and(|f| (f.seq, &f.created_at) == (listed.seq, &listed.created_at))
}

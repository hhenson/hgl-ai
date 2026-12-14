//! Remove the exact displaced generation after power failover.

use hgl_ai_bridge::lock::FileLock;
use hgl_ai_bridge::{Bridge, BusApi, lock};
use hgl_ai_bus::{BusError, power::DisplacedTree};
use hgl_ai_proto::Seat;

use crate::Service;

impl Service {
    pub(crate) async fn salvage<B: BusApi>(
        &self,
        host: &Bridge<B>,
        seat: &Seat,
        tree: &DisplacedTree,
    ) -> hgl_ai_bus::Result<()> {
        let name = hgl_ai_proto::tree_key(&host.config().host, seat, &tree.task, tree.review);
        let _registry = host.registry_lock(&name).await;
        let _file = FileLock::registry(self.trees.layout().root(), &name)
            .await
            .map_err(|_| BusError::Nats("cannot lock sleep salvage registry".into()))?;
        let layout = self.trees.layout();
        let dir = layout
            .task_dir(seat, &tree.task, tree.review)
            .map_err(|e| BusError::Nats(e.to_string()))?;
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(BusError::Nats(e.to_string())),
        }
        let dir = layout
            .confine_existing(&dir)
            .map_err(|e| BusError::Nats(e.to_string()))?;
        let matches_generation = || -> hgl_ai_bus::Result<bool> {
            let file = hgl_ai_tree::read_task_or_removing(&dir)
                .map_err(|e| BusError::Nats(e.to_string()))?;
            Ok((file.seq, &file.created_at, file.handoff_seq)
                == (tree.seq, &tree.created_at, tree.handoff_seq))
        };
        let path = dir.join(lock::TURN_LOCK);
        let mut guard = FileLock::turn_patiently(&path)
            .await
            .map_err(|e| BusError::Nats(format!("checking displaced turn: {e}")))?;
        if guard.is_none() {
            // A replacement generation can have a live turn of its own.
            if !matches_generation()? {
                return Ok(());
            }
            if !lock::reap_lock_holders(&path, host.options().kill_grace).await {
                return Err(BusError::Nats("displaced turn still holds its tree".into()));
            }
            guard = crate::cleanup::removal_lock(&dir)
                .await
                .map_err(BusError::Nats)?;
        }
        let Some(guard) = guard else {
            return Ok(());
        };
        if !matches_generation()? {
            return Ok(());
        }
        crate::cleanup::stop_tree_runs(host, seat, &dir)
            .await
            .map_err(BusError::Nats)?;
        let trees = self.trees.clone();
        let generation = tree.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let tree = generation;
            trees.remove_generation(
                &tree.seat,
                &tree.task,
                tree.review,
                Some((&tree.created_at, tree.seq, tree.handoff_seq)),
            )
        })
        .await
        .map_err(|_| BusError::Nats("sleep salvage interrupted".into()))?
        .map_err(|_| BusError::Nats("sleep salvage failed".into()))?;
        Ok(())
    }
}

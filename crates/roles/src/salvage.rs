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
        let trees = self.trees.clone();
        let generation = tree.clone();
        let mut guard = None;
        if let Some(dir) = trees.existing(seat, &tree.task, tree.review)
            && let Ok(file) = hgl_ai_tree::read_task(&dir)
            && (file.seq, &file.created_at, file.handoff_seq)
                == (tree.seq, &tree.created_at, tree.handoff_seq)
        {
            let path = dir.join(lock::TURN_LOCK);
            if path.exists()
                && FileLock::turn_patiently(&path)
                    .await
                    .map_err(|_| BusError::Nats("checking displaced turn".into()))?
                    .is_none()
                && !lock::reap_lock_holders(&path, host.options().kill_grace).await
            {
                return Err(BusError::Nats("displaced turn still holds its tree".into()));
            }
            guard = crate::cleanup::removal_lock(&dir)
                .await
                .map_err(BusError::Nats)?;
            crate::cleanup::stop_tree_runs(host, seat, &dir)
                .await
                .map_err(BusError::Nats)?;
        }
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

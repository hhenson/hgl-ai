//! Remove the exact displaced generation after power failover.

use hgl_ai_bridge::lock::FileLock;
use hgl_ai_bridge::{Bridge, BusApi};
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
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(BusError::Nats(
                    "displaced tree path is not a directory".into(),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(BusError::Nats(e.to_string())),
        }
        // Preserve the requested spelling so the lock can reject a linked seat.
        layout
            .confine_existing(&dir)
            .map_err(|e| BusError::Nats(e.to_string()))?;
        let removed_without_record = || {
            // Wide review cleanup can leave other entries once the checkout is gone.
            if tree.review && tree.task.issue & hgl_ai_proto::WIDE_REVIEW_BIT != 0 {
                return std::fs::symlink_metadata(dir.join("src"))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            }
            // Removal can stop between unlinking the last marker and rmdir.
            // Leave the directory alone and settle only a proven empty tree.
            std::fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none())
        };
        let matches_generation = || -> hgl_ai_bus::Result<bool> {
            let file = match hgl_ai_tree::read_task_or_removing(&dir) {
                Ok(file) => file,
                Err(hgl_ai_tree::TreeError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound
                        && removed_without_record() =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(BusError::Nats(e.to_string())),
            };
            Ok((file.seq, &file.created_at, file.handoff_seq)
                == (tree.seq, &tree.created_at, tree.handoff_seq))
        };
        // Before opening the lock, rule out a newer generation with its own live turn.
        if !matches_generation()? {
            return Ok(());
        }
        let guard = crate::cleanup::removal_lock(layout.root(), &dir, host.options().kill_grace)
            .await
            .map_err(|e| BusError::Nats(format!("checking displaced turn: {e}")))?;
        if !matches_generation()? {
            return Ok(());
        }
        crate::cleanup::stop_tree_runs(host, seat, &dir)
            .await
            .map_err(BusError::Nats)?;
        let trees = self.trees.clone();
        let generation = tree.clone();
        let seat = seat.clone();
        tokio::task::spawn_blocking(move || {
            let tree = generation;
            guard
                .clear()
                .map_err(|e| BusError::Nats(format!("clearing displaced turn: {e}")))?;
            trees
                .remove_generation(
                    &seat,
                    &tree.task,
                    tree.review,
                    Some((&tree.created_at, tree.seq, tree.handoff_seq)),
                )
                .map_err(|_| BusError::Nats("sleep salvage failed".into()))?;
            Ok::<_, BusError>(())
        })
        .await
        .map_err(|_| BusError::Nats("sleep salvage interrupted".into()))?
    }
}

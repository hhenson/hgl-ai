//! Worktree-backed implementation of the bridge's role interface.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use hgl_ai_bridge::role_service::RoleService;
use hgl_ai_bridge::turn::{Job, Plan, Target, TurnOut};
use hgl_ai_bridge::{Bridge, BusApi};
use hgl_ai_bus::power::DisplacedTree;
use hgl_ai_config::SeatConfig;
use hgl_ai_proto::task_tree::{Create, Removed, TaskFile};
use hgl_ai_proto::{Family, Note, NotePriority, Role, Seat, TaskKey};
use hgl_ai_tree::{IsClosed, Trees};
use hgl_ai_watchers::host_disk::DiskWatcher;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::{IssueTitle, turn};

pub struct Deps {
    pub closed: Arc<dyn IsClosed + Send + Sync>,
    pub pr: Arc<dyn hgl_ai_tree::clean::GitHubPulls + Send + Sync>,
    pub title: Arc<dyn IssueTitle + Send + Sync>,
    pub pulls: Arc<dyn crate::TaskPulls>,
    pub ready: Arc<dyn crate::ReadyLookup>,
}

pub struct Service {
    #[cfg(test)]
    pub(crate) turns: Option<(
        tokio::sync::mpsc::UnboundedSender<crate::tests::ScriptedTurn>,
        crate::fake::FakeBus,
    )>,
    #[cfg(test)]
    pub(crate) launcher: Option<crate::tests::Launcher>,
    pub(crate) trees: Arc<Trees>,
    pub(crate) deps: Deps,
    pub(crate) disk_alert: DiskWatcher,
    review_importer: Option<Arc<dyn crate::ReviewImporter>>,
    publishers: Option<crate::NotePublishers>,
    land_check: Option<Arc<dyn crate::LandCheck>>,
}

impl Service {
    pub fn new(trees: Trees, deps: Deps) -> Arc<Self> {
        Self::with_publishers(trees, deps, None, None, None)
    }

    pub fn with_publishers(
        trees: Trees,
        deps: Deps,
        review_importer: Option<Arc<dyn crate::ReviewImporter>>,
        publishers: Option<crate::NotePublishers>,
        land_check: Option<Arc<dyn crate::LandCheck>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(test)]
            turns: None,
            #[cfg(test)]
            launcher: None,
            trees: Arc::new(trees),
            deps,
            review_importer,
            publishers,
            land_check,
            disk_alert: DiskWatcher::default(),
        })
    }
}

impl<B: BusApi> RoleService<B> for Service {
    fn work_root(&self) -> &Path {
        self.trees.layout().root()
    }

    fn task_dir(&self, seat: &Seat, task: &TaskKey, review: bool) -> Option<PathBuf> {
        self.trees.layout().task_dir(seat, task, review).ok()
    }

    fn existing(&self, seat: &Seat, task: &TaskKey, review: bool) -> Option<PathBuf> {
        self.trees.existing(seat, task, review)
    }

    fn audit_tasks(&self, seat: &Seat) -> hgl_ai_bridge::Result<Vec<TaskKey>> {
        let dir = self
            .trees
            .layout()
            .seat_dir(seat)
            .map_err(|e| hgl_ai_bridge::BridgeError::Tree(Box::new(e)))?;
        let io = |e| hgl_ai_bridge::BridgeError::Tree(Box::new(e));
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(e)),
        };
        let mut tasks = Vec::new();
        for entry in entries {
            let name = entry.map_err(io)?.file_name();
            if let Some((task, true)) = name
                .to_str()
                .and_then(hgl_ai_tree::layout::parse_task_dir_name)
                && task.issue & hgl_ai_proto::WIDE_REVIEW_BIT != 0
            {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }

    fn task_file(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
    ) -> hgl_ai_bridge::Result<Option<TaskFile>> {
        let tree_error = |e| hgl_ai_bridge::BridgeError::Tree(Box::new(e));
        let dir = self
            .trees
            .layout()
            .task_dir(seat, task, review)
            .map_err(tree_error)?;
        match hgl_ai_tree::read_task(&dir) {
            Ok(file) => Ok(Some(file)),
            Err(hgl_ai_tree::TreeError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(e) => Err(tree_error(e)),
        }
    }

    fn read_task(&self, dir: &Path) -> Option<TaskFile> {
        hgl_ai_tree::read_task(dir).ok()
    }

    fn read_removal(&self, dir: &Path) -> Option<TaskFile> {
        hgl_ai_tree::read_task_or_removing(dir).ok()
    }

    fn removal_remainder(&self, dir: &Path) -> bool {
        // A broken link or unreadable entry is not evidence of deletion.
        dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            && ["src", hgl_ai_tree::TASK_FILE, hgl_ai_tree::REMOVING_FILE]
                .iter()
                .all(|name| {
                    dir.join(name)
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                })
    }

    fn task_dir_name(&self, task: &TaskKey, review: bool) -> String {
        hgl_ai_tree::layout::task_dir_name(task, review)
    }

    fn checkout_matches<'a>(
        &'a self,
        dir: &'a Path,
        file: &'a TaskFile,
    ) -> BoxFuture<'a, Result<bool, ()>> {
        async move {
            // The preserved removal record identifies a tree whose checkout is gone.
            if !dir.join("src").exists() && dir.join(hgl_ai_tree::REMOVING_FILE).is_file() {
                return Ok(true);
            }
            let (trees, dir, file) = (self.trees.clone(), dir.to_path_buf(), file.clone());
            tokio::task::spawn_blocking(move || trees.checkout_matches(&dir, &file))
                .await
                .map_err(|_| ())?
                .map_err(|_| ())
        }
        .boxed()
    }

    fn remove<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: Seat,
        task: TaskKey,
        review: bool,
    ) -> BoxFuture<'a, Result<Option<Removed>, String>> {
        async move {
            let dir = self
                .trees
                .layout()
                .task_dir(&seat, &task, review)
                .map_err(|e| e.to_string())?;
            // An end can name a tree this seat never had. Without a tree the
            // dispatch checks have identified no stray for this name.
            if !dir.try_exists().map_err(|e| e.to_string())? {
                return Ok(None);
            }
            let guard = crate::cleanup::removal_lock(
                self.trees.layout().root(),
                &dir,
                host.options().kill_grace,
            )
            .await?;
            crate::cleanup::stop_tree_runs(host, &seat, &dir).await?;
            let trees = self.trees.clone();
            tokio::task::spawn_blocking(move || {
                guard.clear().map_err(|e| e.to_string())?;
                trees
                    .remove(&seat, &task, review)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| format!("removal panicked: {e}"))?
        }
        .boxed()
    }

    fn salvage_generation<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: &'a Seat,
        record: &'a DisplacedTree,
    ) -> BoxFuture<'a, hgl_ai_bus::Result<()>> {
        self.salvage(host, seat, record).boxed()
    }

    fn reserves_work_slot(&self, seat: &SeatConfig) -> bool {
        seat.role == Role::Implementor
    }

    fn plan(&self, seat: &SeatConfig, note: &Note) -> Plan {
        Service::plan(self, seat, note)
    }

    fn choose_create(
        &self,
        creates: Vec<(hgl_ai_bus::DeliveryStamp, Option<Create>)>,
    ) -> Option<(hgl_ai_bus::DeliveryStamp, Create)> {
        turn::choose_create(creates)
    }

    fn turn<'a>(&'a self, host: &'a Bridge<B>, job: Job) -> BoxFuture<'a, TurnOut> {
        async move {
            #[cfg(test)]
            if let Some((turns, bus)) = &self.turns {
                let binding_idx = job.binding_idx;
                let seat = job.seat.name().clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                turns.send((job, tx)).unwrap();
                let outcome = rx.await.unwrap();
                bus.record_shutdown(&seat, crate::fake::ShutdownEvent::TurnExited);
                return TurnOut {
                    outcome,
                    binding_idx,
                    audit_tree: None,
                };
            }
            turn::Execution {
                #[cfg(test)]
                launcher: self.launcher.as_ref(),
                host,
                cfg: host.config(),
                opts: host.options(),
                bus: host.bus(),
                trees: &self.trees,
                deps: &self.deps,
                review_importer: self.review_importer.as_deref(),
                publishers: self.publishers,
                land_check: self.land_check.clone(),
            }
            .turn(job)
            .await
        }
        .boxed()
    }

    fn mark_assign_done<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: &'a Seat,
        task: &'a TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> BoxFuture<'a, hgl_ai_bridge::Result<()>> {
        self.finish_assign(host, seat, task, delivery).boxed()
    }

    fn role9_block<'a>(
        &'a self,
        bus: &'a B,
        seat: &'a Seat,
        target: &'a Target,
        current: Option<Family>,
        next: Family,
    ) -> BoxFuture<'a, Option<String>> {
        self.family_conflict(bus, seat, target, current, next)
            .boxed()
    }

    fn defer_rule<'a>(
        &'a self,
        host: &'a Bridge<B>,
        delivery: &'a B::Delivery,
    ) -> BoxFuture<'a, Option<&'a str>> {
        crate::screen::delivery::defer_rule(host, delivery).boxed()
    }

    fn priority_senders<'a>(&'a self, host: &'a Bridge<B>) -> BoxFuture<'a, HashSet<Seat>> {
        async move {
            host.bus()
                .hosts()
                .await
                .unwrap_or_default()
                .into_iter()
                .flat_map(|h| h.seats)
                .filter(|s| s.role == Role::Triage)
                .map(|s| s.seat)
                .chain(
                    host.config()
                        .seats
                        .iter()
                        .filter(|s| s.role == Role::Triage)
                        .map(|s| s.name.clone()),
                )
                .collect()
        }
        .boxed()
    }

    fn accepts_high_priority(
        &self,
        note: &Note,
        controller: &Seat,
        senders: &HashSet<Seat>,
        recipient: &Seat,
    ) -> bool {
        note.priority == NotePriority::High
            && note.may_prioritize(
                controller,
                note.sender.as_str() == "triage" || senders.contains(&note.sender),
                recipient,
            )
    }

    fn disk_watch(&self, host: &Arc<Bridge<B>>) -> Option<JoinHandle<()>> {
        self.watch_disk(host)
    }

    fn report<'a>(
        &'a self,
        host: &'a Bridge<B>,
        stopped: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'a, ()> {
        self.report_host(host, stopped).boxed()
    }
}

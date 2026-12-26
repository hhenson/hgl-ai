//! Role and worktree operations supplied by the host's role implementation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use hgl_ai_bus::power::DisplacedTree;
use hgl_ai_config::SeatConfig;
use hgl_ai_proto::task_tree::{Create, Removed, TaskFile};
use hgl_ai_proto::{Family, Note, Seat, TaskKey};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::turn::{Job, Plan, Target, TurnOut};
use crate::{Bridge, BusApi};

pub trait RoleService<B: BusApi>: Send + Sync + 'static {
    fn work_root(&self) -> &Path;
    fn task_dir(&self, seat: &Seat, task: &TaskKey, review: bool) -> Option<PathBuf>;
    fn existing(&self, seat: &Seat, task: &TaskKey, review: bool) -> Option<PathBuf>;
    /// Local cumulative review keys to check for completion on seat startup.
    fn audit_tasks(&self, seat: &Seat) -> crate::Result<Vec<TaskKey>>;
    /// Only a missing task file counts as absent during completion replay.
    fn task_file(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
    ) -> crate::Result<Option<TaskFile>>;
    fn read_task(&self, dir: &Path) -> Option<TaskFile>;
    fn read_removal(&self, dir: &Path) -> Option<TaskFile>;
    /// True only for a directory left after checkout and marker deletion.
    fn removal_remainder(&self, dir: &Path) -> bool;
    fn task_dir_name(&self, task: &TaskKey, review: bool) -> String;
    fn checkout_matches<'a>(
        &'a self,
        dir: &'a Path,
        file: &'a TaskFile,
    ) -> BoxFuture<'a, Result<bool, ()>>;
    fn remove<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: Seat,
        task: TaskKey,
        review: bool,
    ) -> BoxFuture<'a, Result<Option<Removed>, String>>;
    fn salvage_generation<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: &'a Seat,
        record: &'a DisplacedTree,
    ) -> BoxFuture<'a, hgl_ai_bus::Result<()>>;

    fn reserves_work_slot(&self, seat: &SeatConfig) -> bool;
    fn plan(&self, seat: &SeatConfig, note: &Note) -> Plan;
    fn choose_create(
        &self,
        creates: Vec<(hgl_ai_bus::DeliveryStamp, Option<Create>)>,
    ) -> Option<(hgl_ai_bus::DeliveryStamp, Create)>;
    fn turn<'a>(&'a self, host: &'a Bridge<B>, job: Job) -> BoxFuture<'a, TurnOut>;
    fn mark_assign_done<'a>(
        &'a self,
        host: &'a Bridge<B>,
        seat: &'a Seat,
        task: &'a TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> BoxFuture<'a, crate::Result<()>>;
    fn role9_block<'a>(
        &'a self,
        bus: &'a B,
        seat: &'a Seat,
        target: &'a Target,
        current: Option<Family>,
        next: Family,
    ) -> BoxFuture<'a, Option<String>>;
    fn defer_rule<'a>(
        &'a self,
        host: &'a Bridge<B>,
        delivery: &'a B::Delivery,
    ) -> BoxFuture<'a, Option<&'a str>>;

    fn priority_senders<'a>(&'a self, host: &'a Bridge<B>) -> BoxFuture<'a, HashSet<Seat>>;
    fn accepts_high_priority(
        &self,
        note: &Note,
        controller: &Seat,
        senders: &HashSet<Seat>,
        recipient: &Seat,
    ) -> bool;

    fn disk_watch(&self, host: &Arc<Bridge<B>>) -> Option<JoinHandle<()>>;
    fn report<'a>(
        &'a self,
        host: &'a Bridge<B>,
        stopped: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'a, ()>;
}

//! Publish seats' usage observations through the bridge bus.

use std::sync::Arc;
use std::time::Duration;

use hgl_ai_bus::BusError;
use hgl_ai_config::{Config, SeatConfig};
use hgl_ai_proto::{QuotaRefusal, Runtime, UsageRecord};
use hgl_ai_seats::usage::{
    RefusalTasks, UsageCollector, UsagePublisher, UsageQueues, UsageWorkers,
};
use hgl_ai_usage::Sources;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::{Bridge, BusApi};

impl<B: BusApi> UsagePublisher for Bridge<B> {
    type Error = BusError;

    fn config(&self) -> &Config {
        &self.cfg
    }

    fn usage_sources(&self) -> &Sources {
        &self.opts.usage_sources
    }

    fn usage_cadence(&self) -> (Duration, Duration) {
        (self.opts.usage_every, self.opts.usage_min_every)
    }

    async fn usage_put(&self, record: UsageRecord) -> Result<(), Self::Error> {
        self.bus.usage_put(record).await
    }

    async fn quota_refusal(&self, event: &QuotaRefusal, id: &str) -> Result<(), Self::Error> {
        self.bus.quota_refusal(event, id).await
    }
}

impl<B: BusApi> Bridge<B> {
    pub(crate) fn start_usage(
        self: &Arc<Self>,
        runtimes: impl IntoIterator<Item = Runtime>,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) -> (Arc<UsageQueues>, RefusalTasks) {
        UsageCollector::new(self.clone()).start_usage(runtimes, collectors, shutdown)
    }

    pub(crate) fn ensure_seat_usage<'a>(
        self: &Arc<Self>,
        workers: &mut UsageWorkers,
        seats: impl Iterator<Item = &'a SeatConfig> + Clone,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) {
        UsageCollector::new(self.clone()).ensure_seat_usage(workers, seats, collectors, shutdown);
    }
}

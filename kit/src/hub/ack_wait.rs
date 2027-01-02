//! The ack wait of the requests that a service reads, `[kit] ack_wait`. Only a service
//! extends each request that its unit works on: a reader that is opened without one has
//! [`ACK_WAIT`]. A reader of events or notes extends its own and has `serial_ack_wait`. Like [`super::returns`] of the task and not of a hub: a unit may give its
//! service a hub of its own around the kit's.

use std::future::Future;
use std::time::Duration;

use super::nats::ACK_WAIT;

tokio::task_local! {
    static OF_SERVICE: Duration;
}

/// Run `open`, which opens the requests of a service, with its wait.
pub(crate) async fn of<T>(wait: Duration, open: impl Future<Output = T>) -> T {
    OF_SERVICE.scope(wait, open).await
}

/// The wait of a reader of requests that is opened here.
pub(super) fn here() -> Duration {
    OF_SERVICE.try_with(|wait| *wait).unwrap_or(ACK_WAIT)
}

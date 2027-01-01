//! The ack wait of the readers that a service opens, `[kit] ack_wait`. Only a service
//! extends each delivery that its unit works on: a reader that is opened without one has
//! [`ACK_WAIT`]. Like [`super::returns`] of the task and not of a hub: a unit may give its
//! service a hub of its own around the kit's.

use std::future::Future;
use std::time::Duration;

use super::nats::ACK_WAIT;

tokio::task_local! {
    static OF_SERVICE: Duration;
}

/// Run `open`, which opens readers of a service, with its wait.
pub(crate) async fn of<T>(wait: Duration, open: impl Future<Output = T>) -> T {
    OF_SERVICE.scope(wait, open).await
}

/// The wait of a reader that is opened here.
pub(super) fn here() -> Duration {
    OF_SERVICE.try_with(|wait| *wait).unwrap_or(ACK_WAIT)
}

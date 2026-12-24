//! A message that a former process of the unit was given and neither settled nor gave back,
//! as where it was killed, also one that the hub gave to its last pull after its end. The
//! unit's consumer gives nothing until the hub's wait for it is over, so the service's
//! health says so (hgl-ai#4869). Like [`super::returns`] of the task
//! and not of a hub: a unit may give its service a hub of its own around the kit's.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::clock::Time;
use crate::hub::Result;

tokio::task_local! {
    static OF_OPEN: Former;
}

/// What a former process may hold of one consumer, as the hub has it now.
pub(super) enum Held {
    /// Nothing, and nothing can come to it any more.
    Over,
    /// Nothing that a pull is known to wait for.
    NotNow,
    /// The consumer gives nothing before this.
    Until(Time),
}

/// One consumer that a former process had a delivery or a pull of as the service opened it.
#[async_trait]
pub(super) trait Hold: Send + Sync {
    async fn now(&self) -> Result<Held>;
}

/// Those that are not known to be over.
#[derive(Clone, Default)]
pub(crate) struct Former(Arc<Mutex<Vec<Arc<dyn Hold>>>>);

impl Former {
    /// Run `open`, which opens the readers: what they find held is kept here.
    pub(crate) async fn of<T>(&self, open: impl Future<Output = T>) -> T {
        OF_OPEN.scope(self.clone(), open).await
    }

    /// When the last message held comes again. The hub is asked only while a consumer is
    /// left here.
    pub(crate) async fn until(&self) -> Result<Option<Time>> {
        let holds = self.lock().clone();
        let (mut left, mut last) = (Vec::new(), None);
        for hold in holds {
            match hold.now().await? {
                Held::Over => continue,
                Held::NotNow => {}
                Held::Until(until) => last = last.max(Some(until)),
            }
            left.push(hold);
        }
        *self.lock() = left;
        Ok(last)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn Hold>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keep `hold` for the service that opens its readers in this call, if one does.
pub(super) fn found(hold: impl Hold + 'static) {
    let _ = OF_OPEN.try_with(|former| former.lock().push(Arc::new(hold)));
}

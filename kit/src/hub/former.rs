//! A message that a former process of the unit was given and neither settled nor gave back,
//! as where it was killed. The unit's consumer gives nothing until the hub's wait for it is
//! over, so the service's health says so (hgl-ai#4869). Like [`super::returns`] of the task
//! and not of a hub: a unit may give its service a hub of its own around the kit's.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::clock::Time;
use crate::hub::Result;

tokio::task_local! {
    static OF_OPEN: Former;
}

/// One message that was held as the service opened its reader.
#[async_trait]
pub(super) trait Hold: Send + Sync {
    /// When the hub gives it again, as the hub has it now; `None`, it is held no more.
    async fn until(&self) -> Result<Option<Time>>;
}

/// Those that are not known to be over.
#[derive(Clone, Default)]
pub(crate) struct Former(Arc<Mutex<Vec<Arc<dyn Hold>>>>);

impl Former {
    /// Run `open`, which opens the readers: what they find held is kept here.
    pub(crate) async fn of<T>(&self, open: impl Future<Output = T>) -> T {
        OF_OPEN.scope(self.clone(), open).await
    }

    /// When the last of them comes again. The hub is asked only while one is left.
    pub(crate) async fn until(&self) -> Result<Option<Time>> {
        let holds = self.lock().clone();
        let (mut left, mut last) = (Vec::new(), None);
        for hold in holds {
            if let Some(until) = hold.until().await? {
                last = last.max(Some(until));
                left.push(hold);
            }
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

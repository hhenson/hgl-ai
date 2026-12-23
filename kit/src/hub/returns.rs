//! What a reader that stops gives back to the hub: a message that was given to it and that
//! it did not read. It is given back by a task of its own, as a reader stops by being
//! dropped. A service waits for those of its readers before it says that it has stopped,
//! since its process may end then (hgl-ai#4165).

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

tokio::task_local! {
    /// Those of the service that this task runs. Of the task and not of a hub: a unit may
    /// give its service a hub of its own around the kit's.
    static OF_TASK: Returns;
}

/// The returns that are not done.
#[derive(Clone)]
pub(crate) struct Returns(Arc<watch::Sender<usize>>);

/// One of them. Dropped, as also where its runtime ends, it is done.
struct Return(Returns);

impl Returns {
    pub(crate) fn new() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }

    /// Run `work`: what is dropped in its own task meanwhile is counted here.
    pub(crate) async fn of<T>(&self, work: impl Future<Output = T>) -> T {
        OF_TASK.scope(self.clone(), work).await
    }

    /// Wait until each return that has begun is done.
    pub(crate) async fn done(&self) {
        let mut left = self.0.subscribe();
        // The sender is `self`'s.
        drop(left.wait_for(|n| *n == 0).await);
    }

    fn begin(self) -> Return {
        self.0.send_modify(|n| *n += 1);
        Return(self)
    }
}

impl Drop for Return {
    fn drop(&mut self) {
        self.0.0.send_modify(|n| *n -= 1);
    }
}

/// Run `work`, which gives something back, in a task of its own. Without a runtime, as
/// where the process ends, it does not run.
pub(super) fn begin(work: impl Future<Output = ()> + Send + 'static) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let one = OF_TASK.try_with(Returns::clone).ok().map(Returns::begin);
    rt.spawn(async move {
        work.await;
        drop(one);
    });
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    /// Gives back as it is dropped, once it may.
    struct Reader(Option<oneshot::Receiver<()>>);

    impl Drop for Reader {
        fn drop(&mut self) {
            let may = self.0.take().unwrap();
            begin(async move { drop(may.await) });
        }
    }

    #[tokio::test]
    async fn what_is_dropped_in_the_work_is_waited_for() {
        let returns = Returns::new();
        returns.done().await;
        let (go, may) = oneshot::channel();
        returns.of(async { drop(Reader(Some(may))) }).await;
        let mut done = std::pin::pin!(returns.done());
        assert!(futures::poll!(&mut done).is_pending());
        go.send(()).unwrap();
        done.await;
    }

    #[tokio::test]
    async fn what_is_dropped_elsewhere_is_not() {
        let returns = Returns::new();
        let (_go, may) = oneshot::channel();
        drop(Reader(Some(may)));
        returns.done().await;
    }
}

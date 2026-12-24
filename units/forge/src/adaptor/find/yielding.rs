//! The copy's requests give way to the adaptor's others.
use crate::{
    Error, Result,
    http::{Boxed, Reply, Request, Transport},
};
use std::sync::Arc;
use tokio::sync::watch;

/// How many requests of the adaptor's other work are under way.
pub(in crate::adaptor) type Others = Arc<watch::Sender<usize>>;

struct One<'a>(&'a watch::Sender<usize>);

impl<'a> One<'a> {
    fn of(others: &'a Others) -> Self {
        others.send_modify(|n| *n += 1);
        Self(others)
    }
}

impl Drop for One<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// The transport of the other work, counted.
pub(in crate::adaptor) struct Counted {
    pub inner: Arc<dyn Transport>,
    pub others: Others,
}

impl Transport for Counted {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let _one = One::of(&self.others);
            self.inner.send(request).await
        })
    }

    fn send_create<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let _one = One::of(&self.others);
            self.inner.send_create(request).await
        })
    }

    fn send_status<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<u16>> {
        Box::pin(async move {
            let _one = One::of(&self.others);
            self.inner.send_status(request).await
        })
    }
}

/// The copy's transport: it sends while no other request is under way, and only reads.
pub(in crate::adaptor) struct Yielding {
    pub inner: Arc<dyn Transport>,
    pub others: Others,
}

impl Transport for Yielding {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let mut others = self.others.subscribe();
            // The sender is this one's own, so the wait ends only at none.
            let _ = others.wait_for(|n| *n == 0).await;
            self.inner.send(request).await
        })
    }

    fn send_create<'a>(&'a self, _: Request<'a>) -> Boxed<'a, Result<Reply>> {
        let refused = Error::Unsupported("the copy of the issues only reads".into());
        Box::pin(std::future::ready(Err(refused)))
    }
}

use super::*;
use std::collections::VecDeque;
use std::sync::{Mutex, Weak};

/// One coherent head and tail. Readers clone handles under this lock and
/// release it before looking up any node or page.
#[derive(Clone)]
pub(crate) struct Published(Arc<Mutex<Snapshot>>);

impl Published {
    pub(crate) fn read(&self) -> Snapshot {
        self.0.lock().expect("published evidence").clone()
    }
}

#[derive(Default)]
pub(super) struct Readers {
    current: Option<Published>,
    // An older root can still share nodes with every later one. Reclaim
    // retired paths in order, never past the oldest pinned root.
    retired: VecDeque<(Weak<()>, Nodes)>,
}

impl History {
    pub(crate) fn publish(&mut self) -> Published {
        let published = Published(Arc::new(Mutex::new(self.data.clone())));
        self.readers.current = Some(published.clone());
        published
    }

    pub(super) fn replace(&mut self, old: Nodes) {
        let Some(current) = &self.readers.current else {
            return;
        };
        let mut visible = current.0.lock().expect("published evidence");
        if visible.head.root != self.data.head.root || !old.is_empty() {
            self.readers
                .retired
                .push_back((Arc::downgrade(&visible.pin), old));
            self.data.pin = Arc::new(());
        } else {
            self.data.pin = visible.pin.clone();
        }
        *visible = self.data.clone();
    }

    pub(super) async fn retire(&mut self, old: Nodes) {
        if self.readers.current.is_none() {
            self.index.forget(old).await;
        } else {
            self.replace(old);
            self.collect_nodes().await;
        }
    }

    pub(super) async fn collect_nodes(&mut self) {
        while self
            .readers
            .retired
            .front()
            .is_some_and(|(pin, _)| pin.strong_count() == 0)
        {
            let (_, nodes) = self.readers.retired.pop_front().expect("retired");
            self.index.forget(nodes).await;
        }
    }
}

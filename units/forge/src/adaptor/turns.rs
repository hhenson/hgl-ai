//! Items that wait for a worker, each taken once.
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

pub(super) struct Turns<K, V = ()> {
    items: Mutex<BTreeMap<K, Turn<V>>>,
    wake: Notify,
}

pub(super) struct Turn<V> {
    /// A worker has it.
    taken: bool,
    pub value: V,
}

impl<V> Turn<V> {
    pub(super) fn taken(value: V) -> Self {
        Self { taken: true, value }
    }
}

impl<K, V> Default for Turns<K, V> {
    fn default() -> Self {
        Self {
            items: Mutex::default(),
            wake: Notify::new(),
        }
    }
}

impl<K: Ord + Clone, V> Turns<K, V> {
    pub(super) fn items(&self) -> MutexGuard<'_, BTreeMap<K, Turn<V>>> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One that is there already stays as it is, also with its worker.
    pub(super) fn put(&self, key: K, value: V) {
        let turn = Turn {
            taken: false,
            value,
        };
        self.items().entry(key).or_insert(turn);
        self.wake.notify_one();
    }

    pub(super) fn active(&self, key: &K) -> bool {
        self.items().get(key).is_some_and(|turn| turn.taken)
    }

    fn take(&self) -> Option<K> {
        let mut items = self.items();
        let (key, turn) = items.iter_mut().find(|(_, turn)| !turn.taken)?;
        turn.taken = true;
        Some(key.clone())
    }

    pub(super) async fn next(&self) -> K {
        loop {
            if let Some(key) = self.take() {
                return key;
            }
            self.wake.notified().await;
        }
    }
}

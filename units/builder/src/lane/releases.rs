//! The turns at the release of a checkout, one at a time for each key.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError},
};

type One = Arc<Mutex<()>>;

/// Has an entry only for a key that some caller holds or waits for.
#[derive(Default)]
pub(super) struct Releases(Mutex<BTreeMap<String, One>>);

pub(super) struct Turn<'a> {
    of: &'a Releases,
    key: &'a str,
    /// `None` only while it is dropped.
    one: Option<One>,
}

impl Releases {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, One>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn turn<'a>(&'a self, key: &'a str) -> Turn<'a> {
        let one = self.entries().entry(key.to_owned()).or_default().clone();
        Turn {
            of: self,
            key,
            one: Some(one),
        }
    }
}

impl Turn<'_> {
    /// Wait for the turn. `waits` is called first if another caller has it.
    pub(super) fn wait(&self, waits: impl FnOnce()) -> MutexGuard<'_, ()> {
        let one = self.one.as_ref().expect("it is not dropped yet");
        match one.try_lock() {
            Ok(held) => return held,
            Err(TryLockError::Poisoned(held)) => return held.into_inner(),
            Err(TryLockError::WouldBlock) => waits(),
        }
        let _idle = crate::service::suspend_budget();
        one.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        // Each copy is made and dropped under this lock, so the count is exact.
        let mut entries = self.of.entries();
        self.one = None;
        if entries
            .get(self.key)
            .is_some_and(|one| Arc::strong_count(one) == 1)
        {
            entries.remove(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_stays_while_a_caller_holds_or_waits_for_it() {
        let releases = Releases::default();
        let keys = || releases.entries().keys().cloned().collect::<Vec<_>>();
        let (tell, told) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            let releases = &releases;
            let first = releases.turn("host-a=demo=31");
            let held = first.wait(|| panic!("nobody else has it"));
            s.spawn(move || {
                let second = releases.turn("host-a=demo=31");
                let _held = second.wait(|| tell.send("waits").unwrap());
                tell.send("has it").unwrap();
                gone.recv().unwrap();
            });
            assert_eq!(told.recv().unwrap(), "waits");
            drop(held);
            drop(first);
            assert_eq!(told.recv().unwrap(), "has it");
            assert_eq!(keys(), ["host-a=demo=31"]);
            go.send(()).unwrap();
        });
        assert!(keys().is_empty());
        drop(releases.turn("host-a=demo=32"));
        assert!(keys().is_empty());
    }
}

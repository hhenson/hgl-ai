//! The sign-ins on the hub, as `doc.console.session.<sha256 of the id>`, so that a restart
//! keeps them. v2's `restore` and `persist_loop` (`crates/console/src/service.rs`), less
//! what the notifier has now.

use std::{collections::HashMap, fmt::Display, sync::Arc, time::Duration};

use hgl_ai_kit::{Hub, HubError};
use tokio::{sync::mpsc, task::JoinSet};

use super::auth::{Auth, Persist, SESSIONS, Session};

/// Take the sessions that the hub has, once. From then on every change goes there.
pub async fn restore(
    auth: &Auth,
    hub: &dyn Hub,
) -> Result<mpsc::UnboundedReceiver<Persist>, HubError> {
    let mut stored = Vec::new();
    for name in hub.doc_keys(SESSIONS).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        match serde_json::from_value::<Session>(doc.value) {
            Ok(session) => stored.push((name, session)),
            Err(e) => tracing::warn!("{name} is not a session: {e}"),
        }
    }
    tracing::info!("{} sessions kept on the hub", stored.len());
    let (tx, rx) = mpsc::unbounded_channel();
    auth.attach(stored, tx);
    Ok(rx)
}

/// Keep the hub's sessions as `auth` has them. It does not end.
pub async fn run(
    auth: Arc<Auth>,
    hub: Arc<dyn Hub>,
    restored: Result<mpsc::UnboundedReceiver<Persist>, HubError>,
) {
    let mut restored = restored;
    let changes = loop {
        match restored {
            Ok(changes) => break changes,
            Err(e) => tracing::warn!("reading the kept sessions: {e}"),
        }
        tokio::time::sleep(auth.retry()).await;
        restored = restore(&auth, hub.as_ref()).await;
    };
    let auth_write = auth.clone();
    let write = move |p| {
        let auth = auth_write.clone();
        let hub = hub.clone();
        async move { write(auth.as_ref(), hub.as_ref(), p).await }
    };
    let retry = auth.clone();
    persist_loop(changes, key, write, move || retry.retry()).await;
}

fn key(p: &Persist) -> String {
    match p {
        Persist::Put(k, _) | Persist::Del(k) => k.clone(),
    }
}

pub(super) async fn write(auth: &Auth, hub: &dyn Hub, p: Persist) -> Result<(), HubError> {
    let p = match p {
        Persist::Put(k, s) => match auth.holds(&k, &s) {
            Ok(true) => Persist::Put(k, s),
            Ok(false) => Persist::Del(k),
            Err(e) => return Err(HubError::Invalid(e.to_string())),
        },
        Persist::Del(k) => Persist::Del(k),
    };
    let now = hub.doc_get(&key(&p)).await?;
    match (p, now) {
        (Persist::Put(k, s), now) => {
            let value = serde_json::to_value(&s).map_err(|e| HubError::Invalid(e.to_string()))?;
            let rev = match now {
                Some(doc) if doc.value == value => doc.revision,
                Some(doc) => hub.doc_update(&k, value, doc.revision).await?,
                None => hub.doc_create(&k, value).await?,
            };
            // Re-check after writing: if a concurrent sign-out or bulk cutoff landed while the
            // put was in flight, delete the document we just wrote (retrying on conflict).
            match auth.holds(&k, &s) {
                Ok(true) => {}
                Ok(false) => {
                    let mut current = Some(rev);
                    while let Some(r) = current {
                        current = match hub.doc_delete(&k, r).await {
                            Ok(()) => None,
                            Err(HubError::Conflict { .. }) => {
                                hub.doc_get(&k).await?.map(|doc| doc.revision)
                            }
                            Err(e) => return Err(e),
                        };
                    }
                }
                Err(e) => return Err(HubError::Invalid(e.to_string())),
            }
        }
        (Persist::Del(k), Some(doc)) => hub.doc_delete(&k, doc.revision).await?,
        (Persist::Del(_), None) => {}
    }
    Ok(())
}

// One write per key at a time; newer snapshots supersede failed writes. Independent
// keys can progress while another key is being retried.
async fn persist_loop<T, K, F, Fut, E>(
    mut rx: mpsc::UnboundedReceiver<T>,
    key: K,
    write: F,
    delay: impl Fn() -> Duration + Clone + Send + 'static,
) where
    T: Clone + Send + 'static,
    K: Fn(&T) -> String,
    F: Fn(T) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send,
    E: Display + Send + 'static,
{
    let mut pending = HashMap::<String, Option<T>>::new();
    let mut running = JoinSet::new();
    let mut open = true;
    loop {
        tokio::select! {
            item = rx.recv(), if open => match item {
                Some(item) => {
                    let k = key(&item);
                    if let Some(slot) = pending.get_mut(&k) {
                        *slot = Some(item);
                    } else {
                        pending.insert(k.clone(), None);
                        spawn_persist(&mut running, k, item, write.clone(), delay.clone());
                    }
                }
                None => open = false,
            },
            result = running.join_next(), if !running.is_empty() => {
                let (k, item, ok) = result.expect("worker exists").expect("persistence worker panicked");
                let next = pending.get_mut(&k).expect("active key").take();
                if let Some(next) = next.or_else(|| (!ok).then_some(item)) {
                    spawn_persist(&mut running, k, next, write.clone(), delay.clone());
                } else {
                    pending.remove(&k);
                }
            }
            else => break,
        }
    }
}

fn spawn_persist<T, F, Fut, E>(
    running: &mut JoinSet<(String, T, bool)>,
    key: String,
    item: T,
    write: F,
    delay: impl Fn() -> Duration + Send + 'static,
) where
    T: Clone + Send + 'static,
    F: Fn(T) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send,
    E: Display + Send + 'static,
{
    running.spawn(async move {
        let ok = match write(item.clone()).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("keeping the sessions on the hub: {e}; retrying");
                drop(e);
                tokio::time::sleep(delay()).await;
                false
            }
        };
        (key, item, ok)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: fn() -> Duration = || Duration::from_millis(1);

    #[tokio::test(start_paused = true)]
    async fn persistence_isolates_keys_and_replaces_failed_snapshots() {
        let (tx, rx) = mpsc::unbounded_channel::<(&str, &str)>();
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let worker = tokio::spawn(persist_loop(
            rx,
            |p| p.0.to_owned(),
            move |p| {
                let seen = seen_tx.clone();
                let gate = gate.clone();
                async move {
                    seen.send(p).unwrap();
                    if p.1 == "oversized" {
                        gate.notified().await;
                        Err("too large")
                    } else {
                        Ok(())
                    }
                }
            },
            DELAY,
        ));
        tx.send(("one", "oversized")).unwrap();
        assert_eq!(seen_rx.recv().await.unwrap(), ("one", "oversized"));
        tx.send(("one", "smaller")).unwrap();
        tx.send(("other", "revoked")).unwrap();
        assert_eq!(seen_rx.recv().await.unwrap(), ("other", "revoked"));
        release.notify_one();
        assert_eq!(seen_rx.recv().await.unwrap(), ("one", "smaller"));
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn persistence_retries_a_transient_failure() {
        let (tx, rx) = mpsc::unbounded_channel::<&str>();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let worker = tokio::spawn(persist_loop(
            rx,
            |p| (*p).to_owned(),
            move |_| {
                let count = count.clone();
                async move {
                    if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Err("unavailable")
                    } else {
                        Ok(())
                    }
                }
            },
            DELAY,
        ));
        tx.send("session").unwrap();
        drop(tx);
        worker.await.unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}

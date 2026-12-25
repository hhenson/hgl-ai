//! A forge that accepts a request and does not answer it.
use super::*;
use crate::http::{Boxed, Request as Call, Transport};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

pub(in super::super::super) struct Stall {
    inner: Arc<dyn Transport>,
    /// The part of the URL that names the request to hold.
    path: &'static str,
    /// Whether it is a POST, by either way of the transport.
    post: bool,
    pub on: AtomicBool,
    pub reached: Notify,
    pub release: Notify,
}

impl Stall {
    pub fn over(ingress: &mut Arc<Ingress>, path: &'static str, post: bool) -> Arc<Self> {
        let repos = &mut Arc::get_mut(ingress).unwrap().repos;
        let repo = repos.values_mut().next().unwrap();
        let stall = Arc::new(Self {
            inner: repo.transport.clone(),
            path,
            post,
            on: AtomicBool::new(false),
            reached: Notify::new(),
            release: Notify::new(),
        });
        repo.transport = stall.clone();
        stall
    }

    async fn hold(&self, request: &Call<'_>) {
        let named = (request.method == Method::Post) == self.post;
        if named && self.on.load(Ordering::SeqCst) && request.url.contains(self.path) {
            self.reached.notify_one();
            self.release.notified().await;
        }
    }
}

impl Transport for Stall {
    fn send<'a>(&'a self, request: Call<'a>) -> Boxed<'a, crate::Result<Reply>> {
        Box::pin(async move {
            self.hold(&request).await;
            self.inner.send(request).await
        })
    }

    fn send_create<'a>(&'a self, request: Call<'a>) -> Boxed<'a, crate::Result<Reply>> {
        Box::pin(async move {
            self.hold(&request).await;
            self.inner.send_create(request).await
        })
    }
}

async fn hold(hub: &Arc<dyn Hub>, id: &str) -> Value {
    let key = format!("doc.forge.stuck.{id}");
    hub.doc_get(&key).await.unwrap().unwrap().value["hold"].clone()
}

pub(super) fn bound(bus: &MemoryHub) -> usize {
    bus.stored()
        .into_iter()
        .filter(|m| m.subject == "evt.forge.pr" && m.decode().unwrap().body["whole"] == true)
        .count()
}

/// The kit defers each Ready while the forge is down. Nothing advances the
/// clock, so no retry here comes from a backoff.
pub(super) async fn deferred(bus: &MemoryHub, ingress: &Arc<Ingress>, ids: &[&str]) -> Running {
    let mut running = serve(ingress).await;
    for id in ids {
        send(bus, id).await;
    }
    let status = running
        .wait(|s| s.handled.len() == ids.len() || s.stuck.is_some())
        .await;
    assert!(status.stuck.is_none(), "{status:?}");
    running
}

#[tokio::test(start_paused = true)]
async fn skip_ends_a_retry_that_waits_on_the_forge() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let mut ingress = start(&bus, &state);
    let stall = Stall::over(&mut ingress, "/commits?", false);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked", "behind"]).await;
    state.lock().unwrap().unavailable = false;
    stall.on.store(true, Ordering::SeqCst);
    let workers = ready::workers(&ingress);
    stall.reached.notified().await;
    assert_eq!(hold(&hub, "blocked").await, "stuck");
    let skip = ask(&bus, "skip").await;
    assert_eq!(skip["state"], "done", "{skip}");
    assert_eq!(hold(&hub, "blocked").await, "termed");
    // The next Ready starts at once, while the forge still hangs.
    stall.reached.notified().await;
    assert_eq!(hold(&hub, "behind").await, "stuck");
    assert_eq!(state.lock().unwrap().posts, 0);
    assert_eq!(bound(&bus), 0);

    // The forge answers. Only the Ready that was not skipped is bound,
    // and the skipped one can still be given again.
    let cursor = format!("doc.forge.retry.{}", crate::fact::digest(&("demo", 12)));
    let advanced = bus.gate(&format!("wrote:{cursor}"));
    stall.on.store(false, Ordering::SeqCst);
    stall.release.notify_one();
    advanced.reached().await;
    advanced.open();
    assert_eq!(hold(&hub, "behind").await, "past");
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (1, 1));
    assert_eq!(ask(&bus, "unskip").await["state"], "done");
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (1, 2));
    running.stop().await.unwrap();
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn a_retry_that_a_skip_overtakes_starts_no_write() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let mut ingress = start(&bus, &state);
    let stall = Stall::over(&mut ingress, "/commits?", false);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    state.lock().unwrap().unavailable = false;
    stall.on.store(true, Ordering::SeqCst);
    let key = "doc.forge.stuck.blocked";
    let workers = ready::workers(&ingress);
    stall.reached.notified().await;
    // The kit has set it aside and not yet terminated it.
    let mut doc = hub.doc_get(key).await.unwrap().unwrap();
    doc.value["hold"] = json!("aside");
    let at = hub
        .doc_update(key, doc.value.clone(), doc.revision)
        .await
        .unwrap();
    let refused = bus.gate(&format!("wrote:{key}"));
    stall.release.notify_one();
    refused.reached().await;
    refused.open();
    assert_eq!(hub.doc_get(key).await.unwrap().unwrap().revision, at);
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (0, 0));
    assert!(hub.doc_keys("doc.forge.binding.").await.unwrap().is_empty());
    running.stop().await.unwrap();
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn a_skip_waits_for_the_outcome_of_a_create() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let mut ingress = start(&bus, &state);
    let stall = Stall::over(&mut ingress, "/pulls", true);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    state.lock().unwrap().unavailable = false;
    stall.on.store(true, Ordering::SeqCst);
    let workers = ready::workers(&ingress);
    stall.reached.notified().await;
    assert_eq!(hold(&hub, "blocked").await, "trying");
    let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    held.next().await;
    stall.release.notify_one();
    // Skippable again for the reads that follow the create.
    let mut holds = Vec::new();
    while holds.last() != Some(&json!("past")) {
        holds.push(held.next().await.unwrap().unwrap().value["hold"].clone());
    }
    assert_eq!(holds, ["stuck", "trying", "past"]);
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (1, 1));
    assert_eq!(ask(&bus, "skip").await["state"], "refused");
    running.stop().await.unwrap();
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn a_skip_waits_for_the_event_of_a_refusal() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    {
        let mut f = state.lock().unwrap();
        f.unavailable = false;
        f.issue["labels"] = json!([]);
    }
    let saving = bus.gate("create:doc.forge.refused.blocked");
    let workers = ready::workers(&ingress);
    saving.reached().await;
    // A skip here would let an unskip publish the Ready before its refusal.
    assert_eq!(hold(&hub, "blocked").await, "trying");
    let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    held.next().await;
    saving.open();
    assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "past");
    assert_eq!(super::super::refused::events(&bus).len(), 1);
    assert_eq!(ask(&bus, "skip").await["state"], "refused");
    running.stop().await.unwrap();
    drop(workers);
}

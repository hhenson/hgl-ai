//! Only the read phase can be cancelled at expiry. After a binding may
//! have committed, resolve the write and finish the saved submission.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::hub::Seat;
use std::collections::{BTreeMap, VecDeque};

const RUN: &str = "doc.tester.request.";
const AGAIN: &str = "doc.tester.again.";
pub(super) const MAX_READS: usize = 16;

// The binding key and its precondition must be discoverable even if the
// writer dies before an in-flight create (or renewal update) lands.
fn binding_keys(names: Vec<String>, host: &str) -> BTreeMap<String, Vec<Revision>> {
    let mut keys = BTreeMap::<_, Vec<_>>::new();
    for name in names {
        if let Some((binding, suffix)) = name.rsplit_once(".intent.") {
            if let Some((revision, owner)) = suffix.split_once('.')
                && owner == host
                && let Ok(rev) = revision.parse()
            {
                keys.entry(binding.to_owned())
                    .or_default()
                    .push(Revision(rev));
            }
        } else {
            keys.entry(name).or_default();
        }
    }
    keys
}

struct Intent {
    expected: Revision,
    index: Option<Revision>,
    created: hgl_ai_kit::Time,
}

// Read each name at most once per window. A read that got a permit
// only after another finished may have had very little time to answer.
#[derive(Default)]
struct ReadWindow {
    waiting: VecDeque<String>,
    active: VecDeque<(String, bool)>,
    finished: VecDeque<String>,
}

impl ReadWindow {
    fn begin(&mut self, pending: &BTreeMap<String, Intent>) -> usize {
        // Give interrupted late starts a full turn. Reads held from the
        // outset move behind the unstarted keys, even if none completed.
        while let Some((name, late)) = self.active.pop_back() {
            if late {
                self.waiting.push_front(name);
            } else {
                self.waiting.push_back(name);
            }
        }
        self.waiting.append(&mut self.finished);
        let mut added: BTreeSet<_> = pending.keys().collect();
        self.waiting.retain(|name| added.remove(name));
        self.waiting.extend(added.into_iter().cloned());
        self.waiting.len()
    }

    fn start(&mut self) -> Option<String> {
        let name = self.waiting.pop_front()?;
        self.active
            .push_back((name.clone(), !self.finished.is_empty()));
        Some(name)
    }

    fn finish(&mut self, name: String) {
        self.active.retain(|(key, _)| *key != name);
        self.finished.push_back(name);
    }
}

// The reader can pass a binding before the scan even gets a read permit
// for it. Keep the highest observed revision until discovery hands it off.
struct Discovery {
    checking: BTreeMap<String, Revision>,
    pending: BTreeMap<String, Intent>,
}

impl Discovery {
    fn observe(&mut self, doc: Doc) -> Option<(Doc, Intent)> {
        if doc.is_deleted() {
            return None;
        }
        if let Some(early) = self.checking.get_mut(&doc.name) {
            *early = (*early).max(doc.revision);
            return None;
        }
        if doc.revision <= self.pending.get(&doc.name)?.expected {
            return None;
        }
        let intent = self.pending.remove(&doc.name)?;
        Some((doc, intent))
    }

    fn report(&self, prefix: &str, now: hgl_ai_kit::Time) {
        let count = self.pending.len();
        if let Some(oldest) = self.pending.values().map(|i| i.created).min() {
            let oldest_s = (now - oldest).num_seconds().max(0);
            tracing::warn!(%prefix,count,oldest_s,"unresolved request intents");
        } else {
            tracing::debug!(%prefix,count,"no unresolved request intents");
        }
    }
}

async fn retire(h: &dyn Hub, name: &str, rev: Revision) {
    match h.doc_delete(name, rev).await {
        Ok(()) | Err(HubError::Conflict { .. }) => {}
        Err(e) => tracing::warn!(%name,%e,"could not retire request intent"),
    }
}

/// The deadline passed before this delivery had saved the request.
#[derive(Debug, thiserror::Error)]
#[error("late: request expired")]
struct Late;

pub(super) async fn before_deadline<T>(
    h: &dyn Hub,
    m: &Message,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some(end) = m.env.until else {
        return read.await;
    };
    let clock = h.clock();
    tokio::select! {
        biased;
        _ = clock.until(end) => Err(Late.into()),
        result = read => {
            if clock.now() >= end {
                return Err(Late.into());
            }
            result
        }
    }
}

/// A worker reads the logs of its own task's runs alone (hgl-ai#4334). `run` is the record
/// that it names: one that reuses another task's work is still its own.
fn check_reader(m: &Message, run: &Value) -> Result<()> {
    let Some(Seat::Worker { repo, issue, .. }) = m.env.from_seat() else {
        return Ok(());
    };
    ensure!(
        !crate::asker::from_bridge(&m.env.sender)
            || task(run) == Some(json!({"repo":repo,"issue":issue})),
        "no run of your task {repo}#{issue}: a worker reads the logs of its own task alone, \
         and a reused result under the ID of the run of its own task"
    );
    Ok(())
}

impl Worker {
    pub(super) async fn request(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.kind == "req.tester.cancel" {
            return self.cancel_work(h, m).await;
        }
        if m.env.kind == "req.tester.log" {
            return before_deadline(
                h,
                m,
                retry_unreachable(h, &m.env.id, || self.log_reply(h, m)),
            )
            .await;
        }
        let run = match self.bind_request(h, m).await {
            // The kit gives a request taken in time again, however late.
            // Its saved submission keeps its answer. No new one is made.
            Err(e) if e.is::<Late>() => saved_submission(h, m).await?.ok_or(e)?,
            Err(e) if m.env.kind == "req.tester.again" => {
                // The source can change after the retry was accepted.
                let saved = retry_unreachable(h, &m.env.id, || async {
                    Ok(h.doc_get(&binding_name(m)).await?)
                })
                .await?;
                let saved = saved.filter(|doc| doc.value["expired"] != true).ok_or(e)?;
                submission_of(m, saved.value)?
            }
            run => run?,
        };
        self.submit_bound(h, run).await
    }

    async fn bind_request(&self, h: &dyn Hub, m: &Message) -> Result<Value> {
        let plan = before_deadline(
            h,
            m,
            retry_unreachable(h, &m.env.id, || self.plan_request(h, m)),
        )
        .await?;
        let (id, _) = Self::check_submission(&plan)?;
        bind(h, m, id, &plan).await
    }

    async fn log_reply(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let d = get(h, field(&m.body, "id")?).await?;
        check_reader(m, &d.value)?;
        let leader = get(h, work(&d.value)).await?.value;
        ensure!(
            self.owns(&leader),
            "the log is on tester {}",
            leader["host"].as_str().unwrap_or("unknown")
        );
        let gone = || Reply::value(json!({"gone":"with-task","task":task(&leader)}));
        if leader["gone"] == true {
            return Ok(gone());
        }
        let id = field(&leader, "id")?;
        match self.lane.log(&leader, &m.body) {
            Ok(bytes) => Ok(Reply::value(json!({"data":STANDARD.encode(bytes)}))),
            Err(e) => {
                // Closure removes the output first, one file after another, and marks the run
                // after. Its tombstone is older than both. What the files that are left show
                // to be a wrong request is still told. A task can be open again: then only the runs that
                // the closure found are gone with it.
                if let Some(t) = task(&leader)
                    && (e.is::<crate::log::Gone>() || !self.lane.has_output(id)?)
                    && (leader["closed"] == true || closing::is_closed(h, &t).await?)
                {
                    return Ok(gone());
                }
                Err(e)
            }
        }
    }

    async fn plan_request(&self, h: &dyn Hub, m: &Message) -> Result<Value> {
        let run = match m.env.kind.as_str() {
            "req.tester.run" => plan::request(h, &self.lane, m).await?,
            "req.tester.again" => {
                let old = get(h, field(&m.body, "id")?).await?.value;
                self.check_repeat(h, &old).await?;
                let leader = get(h, work(&old)).await?;
                ensure!(
                    !pending(&old) && (!judged(&old) || leader.value["replaced"].is_object()),
                    "run is still in force{}",
                    past(&old)
                );
                if let Some(why) = self.ready_taken(h, &old).await? {
                    bail!(why);
                }
                let mut r = plan::repeat(h, &self.lane.cfg.host, &next_id(m, "again"), &old);
                if m.env.sender == "coordinator" {
                    if let Some(reason) = cancel::reason(h, &old).await? {
                        bail!(reason);
                    }
                    ensure!(!plan::resume::failed(&old), "a test step failed");
                    r["automatic_retry"] = true.into();
                    if let Some(left) = plan::resume::remaining(&old) {
                        r["retry_steps"] = json!(left);
                    } else if plan::resume::unscheduled(&old) {
                        r["retry_steps"] = old["retry_steps"].clone();
                    }
                }
                r["retry_of"] = old["id"].clone();
                r["retry_request"] = m.env.id.clone().into();
                self.date_ready(h, &mut r).await?;
                r
            }
            _ => bail!("unknown request"),
        };
        self.check_here(h, m, &run)?;
        // A refused collision must not leave work for startup to resurrect.
        let id = field(&run, "id")?;
        ensure!(
            !self.intake.lock().await.reserved.contains(id),
            "replacement id reserved"
        );
        Ok(run)
    }

    async fn submit_bound(&self, h: &dyn Hub, run: Value) -> Result<Reply> {
        let id = field(&run, "id")?;
        retry_unreachable(h, id, || self.submit(h, run.clone())).await
    }

    // Startup does not wait for the kit to give an unfinished request again.
    // Each binding gets one attempt here. A missing reply must not hold
    // up dispatch or prevent the kit service from starting.
    pub(super) async fn restore_requests(&self, h: &Bus, known: Arc<BTreeSet<String>>) {
        let discover = async |prefix: &str| {
            if let Err(e) = self.restore_prefix(h, prefix, &known).await {
                tracing::warn!(%prefix, %e, "request list needs recovery");
                self.retry(
                    h.clone(),
                    prefix.into(),
                    Recovery::BindingList(known.clone()),
                );
            }
        };
        tokio::join!(discover(RUN), discover(AGAIN));
    }

    pub(super) async fn restore_prefix(
        &self,
        h: &Bus,
        prefix: &str,
        known: &Arc<BTreeSet<String>>,
    ) -> Result<()> {
        let mut stop = self.stop.subscribe();
        let names = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(()),
            result = h.doc_keys(prefix) => match result {
                Ok(names) => names,
                // These prefixes are fixed. JetStream consumer exhaustion
                // surfaces as Invalid here, before any binding is decoded.
                // Retry the listing without parsing transport error text.
                Err(e @ HubError::Invalid(_)) => return Err(e.into()),
                Err(e) => return binding_error(prefix, e.into()),
            },
        };
        // Bound outstanding hub calls independently of test execution
        // slots. One slow binding cannot monopolize the scan.
        let keys = binding_keys(names, &self.lane.cfg.host);
        let checking = keys
            .iter()
            .filter(|(_, revisions)| !revisions.is_empty())
            .map(|(name, _)| (name.clone(), Revision(0)))
            .collect();
        let discovery = Arc::new(Mutex::new(Discovery {
            checking,
            pending: BTreeMap::new(),
        }));
        let found = &discovery;
        let start_reader = &std::sync::Once::new();
        let (done, finished) = tokio::sync::watch::channel(false);
        let finished = &finished;
        futures::stream::iter(keys)
            .take_until(async {
                let _ = stop.wait_for(|s| *s).await;
            })
            .for_each_concurrent(MAX_READS, |(name, mut revisions)| async move {
                revisions.sort_unstable();
                let expected = revisions.last().copied();
                let waiting = match self
                    .restore_binding(h.as_ref(), &name, known, expected)
                    .await
                {
                    Ok(done) => done.is_none(),
                    Err(e) => {
                        tracing::warn!(%name, %e, "request binding needs recovery");
                        if expected.is_none() {
                            self.retry(h.clone(), name, Recovery::Binding(known.clone(), None));
                            return;
                        }
                        true
                    }
                };
                if !waiting && expected.is_some() {
                    found.lock().unwrap().checking.remove(&name);
                }
                for rev in revisions.into_iter().rev() {
                    let index = format!("{name}.intent.{rev}.{}", self.lane.cfg.host);
                    let mut stop = self.stop.subscribe();
                    let info = tokio::select! {
                        biased;
                        _ = stop.wait_for(|s| *s) => return,
                        doc = self.binding_read(h.as_ref(),&index) => doc,
                    };
                    // Even a missing index cannot disprove a delayed commit.
                    if waiting && Some(rev) == expected {
                        let info = info.ok().flatten();
                        let created = info.as_ref().map_or_else(|| h.clock().now(), |d| d.created);
                        let index_rev = info.map(|d| d.revision);
                        let early = {
                            let mut scan = found.lock().unwrap();
                            let seen = scan.checking.remove(&name).is_some_and(|seen| seen > rev);
                            if !seen {
                                scan.pending.insert(
                                    name.clone(),
                                    Intent {
                                        expected: rev,
                                        index: index_rev,
                                        created,
                                    },
                                );
                            }
                            seen
                        };
                        if early {
                            // No further event is owed. Retry the committed binding
                            // independently until a read crosses its precondition.
                            self.retry(
                                h.clone(),
                                name.clone(),
                                Recovery::Binding(known.clone(), Some(rev)),
                            );
                            if let Some(at) = index_rev {
                                retire(h.as_ref(), &index, at).await;
                            }
                        } else {
                            start_reader.call_once(|| {
                                self.start_intents(h, prefix, found.clone(), finished.clone())
                            });
                        }
                    } else if let Ok(Some(d)) = info {
                        // A later renewal itself requires a newer expiry marker.
                        retire(h.as_ref(), &index, d.revision).await;
                    }
                }
            })
            .await;
        discovery.lock().unwrap().report(prefix, h.clock().now());
        done.send_replace(true);
        Ok(())
    }

    async fn binding_read(&self, h: &dyn Hub, name: &str) -> Result<Option<Doc>> {
        let _permit = self.binding_reads.acquire().await?;
        Ok(h.doc_get(name).await?)
    }

    fn start_intents(
        &self,
        h: &Bus,
        prefix: &str,
        scan: Arc<Mutex<Discovery>>,
        finished: tokio::sync::watch::Receiver<bool>,
    ) {
        let worker = self.clone();
        let h = h.clone();
        let start = h.clock().now();
        let prefix = prefix.to_owned();
        self.retries.lock().unwrap().spawn(async move {
            // A held create or retirement must not hold the reader. Drain
            // every accepted write on shutdown, with bounded backpressure.
            let (tx, mut rx) = tokio::sync::mpsc::channel(MAX_READS);
            let reader = worker.follow_intents(&h, &prefix, scan, finished, start, tx);
            let writes = async {
                let mut active = futures::stream::FuturesUnordered::new();
                loop {
                    tokio::select! {
                        pair = rx.recv(), if active.len() < MAX_READS => {
                            let Some((doc, intent)) = pair else { break };
                            active.push(worker.resolve_intent(&h, doc, intent));
                        }
                        _ = active.next(), if !active.is_empty() => {}
                    }
                }
                while active.next().await.is_some() {}
            };
            tokio::join!(reader, writes);
        });
    }

    // The first batch on each new watch covers both the discovery gap
    // and writes missed while the previous reader was disconnected.
    async fn follow_intents(
        &self,
        h: &Bus,
        prefix: &str,
        scan: Arc<Mutex<Discovery>>,
        mut finished: tokio::sync::watch::Receiver<bool>,
        start: hgl_ai_kit::Time,
        tx: tokio::sync::mpsc::Sender<(Doc, Intent)>,
    ) {
        let mut stop = self.stop.subscribe();
        let clock = h.clock();
        let mut delays = retry_delays();
        let mut delay = delays.next().unwrap();
        let mut next = start + delay;
        let mut window = Mutex::new(ReadWindow::default());
        let mut complete = *finished.borrow_and_update();
        if !complete {
            scan.lock().unwrap().report(prefix, clock.now());
        }
        let observe = |doc| async {
            let ready = scan.lock().unwrap().observe(doc);
            if let Some(pair) = ready {
                let _ = tx.send(pair).await;
            }
        };
        loop {
            if complete && scan.lock().unwrap().pending.is_empty() {
                return;
            }
            let open = tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => return,
                open = h.doc_watch_all(prefix) => open,
            };
            match open {
                Ok(mut watch) => {
                    loop {
                        if complete && scan.lock().unwrap().pending.is_empty() {
                            return;
                        }
                        let event = tokio::select! {
                            biased;
                            _ = stop.wait_for(|s| *s) => return,
                            _ = finished.changed(), if !complete => {
                                complete = true;
                                continue;
                            }
                            event = watch.next() => event,
                        };
                        match event {
                            Some(Ok(doc)) => observe(doc).await,
                            Some(Err(e)) => {
                                tracing::warn!(%prefix,%e,"request watch lost");
                                break;
                            }
                            None => break,
                        }
                    }
                    next = clock.now() + delay;
                }
                Err(e) => tracing::warn!(%prefix,%e,"request watch unavailable"),
            }
            scan.lock().unwrap().report(prefix, clock.now());
            tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => return,
                _ = clock.until(next) => {}
            }
            delay = delays.next().unwrap();
            next = clock.now() + delay;
            // A full consumer pool still allows direct reads. Only read
            // while disconnected, and never let a held read prevent reopen.
            complete = *finished.borrow_and_update();
            let count = window
                .get_mut()
                .unwrap()
                .begin(&scan.lock().unwrap().pending);
            let window = &window;
            let reads = futures::stream::iter(0..count)
                .map(|_| async move {
                    let _permit = self.binding_reads.acquire().await.ok()?;
                    let name = window.lock().unwrap().start()?;
                    let doc = h.doc_get(&name).await.ok().flatten();
                    window.lock().unwrap().finish(name);
                    doc
                })
                .buffer_unordered(MAX_READS);
            tokio::pin!(reads);
            loop {
                let read = tokio::select! {
                    biased;
                    _ = stop.wait_for(|s| *s) => return,
                    _ = clock.until(next) => break,
                    read = reads.next() => read,
                };
                match read {
                    None => break,
                    Some(Some(doc)) => observe(doc).await,
                    Some(None) => {}
                }
            }
        }
    }

    async fn resolve_intent(&self, h: &Bus, doc: Doc, intent: Intent) {
        let name = doc.name.clone();
        let index = format!("{name}.intent.{}.{}", intent.expected, self.lane.cfg.host);
        if let Err(e) = self
            .queue_saved(h.as_ref(), &name, doc, &BTreeSet::new())
            .await
        {
            tracing::warn!(%name,%e,"late binding needs recovery");
            if unreachable(&e) {
                self.retry(
                    h.clone(),
                    name,
                    Recovery::Binding(Arc::default(), Some(intent.expected)),
                );
            }
        }
        if let Some(rev) = intent.index {
            retire(h.as_ref(), &index, rev).await;
        }
    }

    pub(super) async fn restore_binding(
        &self,
        h: &dyn Hub,
        name: &str,
        known: &BTreeSet<String>,
        intent: Option<Revision>,
    ) -> Result<Option<()>> {
        // Share the read limit across both scans and all later attempts.
        let mut stop = self.stop.subscribe();
        let read = self.binding_read(h, name);
        let doc = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(None),
            result = read => match result {
                Ok(doc) => doc,
                Err(e) if intent.is_some() => return Err(e),
                Err(e) => return binding_error(name, e).map(Some),
            },
        };
        let current = doc.as_ref().map_or(Revision(0), |d| d.revision);
        if intent.is_some_and(|expected| current <= expected) {
            return Ok(None);
        }
        // Once a binding lands, let its queue write finish even on stop.
        if let Some(doc) = doc
            && let Err(e) = self.queue_saved(h, name, doc, known).await
        {
            return binding_error(name, e).map(Some);
        }
        Ok(Some(()))
    }

    async fn queue_saved(
        &self,
        h: &dyn Hub,
        name: &str,
        mut doc: Doc,
        known: &BTreeSet<String>,
    ) -> Result<()> {
        let run = doc.value["submission"].take();
        // Another host's run is its own to queue, and an expiry marker holds none.
        if !self.owns(&run) {
            return Ok(());
        }
        let id = field(&run, "id")?;
        if known.contains(id) || self.intake.lock().await.reserved.contains(id) {
            return Ok(());
        }
        ensure!(doc.value["id"] == id, "binding names another run");
        if let Some(request_id) = name.strip_prefix(AGAIN) {
            let ask = &doc.value["ask"];
            ensure!(
                ask["env"]["id"] == request_id && ask["env"]["kind"] == "req.tester.again",
                "request id names another retry"
            );
            check_retry(&run, field(&ask["body"], "id")?, request_id)?;
        }
        // On a later attempt the run may already exist, including after
        // a lost create acknowledgement. Only resume a matching queued run.
        self.queue(h, run, false).await.map(|_| ())
    }
}

// Both discovery and its retry task reschedule only transient failures.
fn binding_error(name: &str, e: anyhow::Error) -> Result<()> {
    if unreachable(&e) {
        return Err(e);
    }
    tracing::warn!(%name, %e, "cannot restore saved submission");
    Ok(())
}

// Only an expiry marker can be replaced. An empty read after a timeout
// cannot prove the write failed. At expiry, race the exact same precondition
// with an inert marker so a refusal rules out any later commit.
async fn save_binding(h: &dyn Hub, m: &Message, name: &str, binding: Value) -> Result<Value> {
    let expired = || m.env.until.is_some_and(|t| h.clock().now() >= t);
    let winner = || async { h.doc_get(name).await?.context("missing request binding") };
    let host = field(&binding["submission"], "host")?;
    let mut expected = None;
    loop {
        // This index carries no executable work. A lost reply here is
        // safe to abandon at expiry. Replays share one key per revision.
        let intent = format!("{name}.intent.{}.{host}", expected.unwrap_or(Revision(0)));
        let index = before_deadline(
            h,
            m,
            retry_unreachable(h, &m.env.id, || async {
                match h.doc_create(&intent, Value::Bool(true)).await {
                    Ok(rev) => Ok(Some(rev)),
                    Err(HubError::Conflict { .. }) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }),
        )
        .await?;
        if expired() {
            return Err(Late.into());
        }
        let write = |value| async move {
            match expected {
                None => h.doc_create(name, value).await,
                Some(rev) => h.doc_update(name, value, rev).await,
            }
        };
        let resolve = || async {
            let late = expired();
            let value = if late {
                json!({"expired":true})
            } else {
                binding.clone()
            };
            match write(value).await {
                Ok(_) if late => Err(Late.into()),
                Ok(_) => Ok(None),
                Err(HubError::Conflict { .. }) => Ok(Some(winner().await?)),
                Err(e) => Err(e.into()),
            }
        };
        let saved = match write(binding.clone()).await {
            Ok(_) => {
                if let Some(rev) = index {
                    retire(h, &intent, rev).await;
                }
                return Ok(binding);
            }
            Err(HubError::Conflict { .. }) => {
                before_deadline(h, m, retry_unreachable(h, &m.env.id, winner)).await?
            }
            Err(HubError::Unreachable { .. }) => {
                let start = h.clock().now();
                match h.doc_get(name).await {
                    Ok(Some(doc)) if Some(doc.revision) != expected => doc,
                    Ok(_) | Err(HubError::Unreachable { .. }) => {
                        let Some(doc) = retry_failed(h, &m.env.id, start, resolve).await? else {
                            if let Some(rev) = index {
                                retire(h, &intent, rev).await;
                            }
                            return Ok(binding);
                        };
                        doc
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        if let Some(rev) = index {
            retire(h, &intent, rev).await;
        }
        if saved.value["expired"] != true {
            return Ok(saved.value);
        }
        expected = Some(saved.revision);
    }
}

fn binding_name(m: &Message) -> String {
    let again = m.env.kind == "req.tester.again";
    format!("{}{}", if again { AGAIN } else { RUN }, m.env.id)
}

// A renewed delivery can change its clock, deadline and inbox. The kit names
// the host in the copy that it passes on, and holds an asker to its own.
fn ask(m: &Message) -> Value {
    json!({"env":unrouted(m.env.fixed()),"body":m.body})
}
fn unrouted(mut env: Value) -> Value {
    if let Some(env) = env.as_object_mut() {
        env.remove("host");
    }
    env
}

// A run already contains its request. Only again needs a separate copy of the ask.
async fn bind(h: &dyn Hub, m: &Message, proposed: &str, plan: &Value) -> Result<Value> {
    let mut binding = json!({"id":proposed,"submission":plan});
    if m.env.kind == "req.tester.again" {
        binding["ask"] = ask(m);
    }
    ensure!(
        serde_json::to_vec(&binding)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
        "binding exceeds hub document limit"
    );
    let first = save_binding(h, m, &binding_name(m), binding).await?;
    submission_of(m, first)
}

/// The submission that a binding holds, if it is for this ask.
fn submission_of(m: &Message, mut first: Value) -> Result<Value> {
    let id = field(&first, "id")?.to_owned();
    let run = first["submission"].take();
    let saved = if first["ask"].is_object() {
        let mut saved = first["ask"].take();
        saved["env"] = unrouted(saved["env"].take());
        saved
    } else {
        let original = &run["asked"]["request"];
        let env: hgl_ai_kit::Envelope = serde_json::from_value(original["env"].clone())?;
        json!({"env":unrouted(env.fixed()), "body":original["body"]})
    };
    if m.env.kind == "req.tester.again" {
        ensure!(saved == ask(m), "request id names another retry");
        check_retry(&run, field(&m.body, "id")?, &m.env.id)?;
    } else {
        // The asker of a run names it.
        ensure!(
            saved == ask(m) && m.body["id"] == id,
            "request id names another run"
        );
    }
    ensure!(run["id"] == id, "binding names another run");
    Ok(run)
}

fn check_retry(run: &Value, source: &str, request_id: &str) -> Result<()> {
    ensure!(
        run["retry_of"] == source && run["retry_request"] == request_id,
        "submission is for another retry"
    );
    Ok(())
}

/// What an earlier delivery of a late request saved. An absent binding or an
/// expiry marker leaves nothing to answer with. The write of an earlier
/// delivery can still be on its way to either of these, so a marker on the
/// same precondition shuts it out before the request is refused. If that write
/// won, it is the answer.
async fn saved_submission(h: &dyn Hub, m: &Message) -> Result<Option<Value>> {
    let name = binding_name(m);
    let settle = || async {
        loop {
            let before = match h.doc_get(&name).await? {
                None => None,
                Some(doc) if doc.value["expired"] == true => Some(doc.revision),
                saved => return Ok(saved),
            };
            let marker = json!({"expired":true});
            let written = match before {
                None => h.doc_create(&name, marker).await,
                Some(rev) => h.doc_update(&name, marker, rev).await,
            };
            match written {
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    };
    let doc = retry_unreachable(h, &m.env.id, settle).await?;
    doc.map(|d| submission_of(m, d.value)).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::{Examples, example, message};
    use hgl_ai_kit::testing::player::Player;

    #[test]
    fn a_retry_binding_holds_the_submission_for_its_own_ask() {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let mut m = message(&example(&p, "req.tester.again.v1", "coordinator.json"));
        let run_id = next_id(&m, "again");
        let binding = json!({
            "id":run_id,
            "ask":ask(&m),
            "submission":{"id":run_id,"retry_of":m.body["id"],"retry_request":m.env.id},
        });
        m.env.until = m
            .env
            .until
            .map(|until| until + chrono::Duration::seconds(60));
        m.env.reply = Some("_INBOX.coordinator.renewed".into());
        assert_eq!(
            submission_of(&m, binding.clone()).unwrap(),
            binding["submission"]
        );
        for (key, other) in [
            ("retry_of", "20261218-172240-4b5c6e"),
            ("retry_request", "another-retry"),
        ] {
            let mut wrong = binding.clone();
            wrong["submission"][key] = other.into();
            assert_eq!(
                submission_of(&m, wrong).unwrap_err().to_string(),
                "submission is for another retry",
                "{key}"
            );
        }
    }
}

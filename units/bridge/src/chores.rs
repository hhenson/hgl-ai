//! What a bridge does for a session's copy on its host: forget it once its
//! binding is over, and clear a worker or a topic after its task's last turn.
use super::*;
use bindings::list;
use std::process::Stdio;
use tokio::process::Command;

pub(super) type Chores = tokio::task::JoinSet<(String, Result<()>)>;

/// One at a time for a seat. After a failure it waits for the next beat.
#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Chore {
    #[default]
    None,
    Runs,
    Failed,
}

impl Chore {
    pub fn rested(&mut self) {
        if *self == Self::Failed {
            *self = Self::None;
        }
    }
}

/// Whether this host clears the seat now: its task is over, nothing of it
/// runs, waits to be stated or is owed, and no send of it is unconfirmed.
/// `lease`: this host holds the lease of the topic's control seat, so it
/// clears a topic whose binding names a host that is away.
pub(super) fn clears(value: &Value, host: &str, lease: bool) -> bool {
    (bindings::host(value) == Some(host) || lease)
        && value.get("turn").is_none()
        && bindings::published(value)
        && bindings::debt(value).is_none()
        && value["events"].as_array().is_none_or(Vec::is_empty)
        && !list(value, "asks")
            .iter()
            .any(|a| a.get("request").is_some())
        && ((value.get("ended").is_some() && value["cleared"] != true)
            || (value["cleared"] == true && value.get("cleared_by").is_none()))
}

impl Bridge {
    pub(super) fn start_chore(&mut self, name: &str) {
        let host = self.opts.host.clone();
        let lease = self.seats.values().any(|s| s.topics.contains_key(name));
        let bound = self.bound.get_mut(name).unwrap();
        // A cleared topic still listed: its removal failed.
        let listed = lease && bound.seen.get("cleared_by").is_some();
        if bound.verifying()
            || bound.chore != Chore::None
            || bound.running.is_some()
            || (!clears(&bound.seen, &host, lease)
                && bindings::releasable(&bound.seen, &host).next().is_none()
                && !listed)
        {
            return;
        }
        // Another bridge of this host may act for the seat. The lock stays until the
        // chore is done.
        match bound.hold(&self.bus, &self.opts) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!("{name} is still to be released or cleared: {error:#}");
                bound.chore = Chore::Failed;
                return;
            }
        }
        bound.chore = Chore::Runs;
        let chore = Task {
            bus: self.bus.clone(),
            host,
            name: name.into(),
            lease,
            doc: bound.doc.clone(),
            rules: self.state.rules.clone(),
            adaptors: self.opts.adaptors.clone(),
            limit: chrono::Duration::seconds(self.state.tuning.usage_limit_s.into()),
        };
        self.chores
            .spawn(async move { (chore.name.clone(), chore.run().await) });
    }

    /// A failure of the chore, or of what follows it, is this seat's alone and
    /// does not end the loop of them all. The chore comes again after a beat.
    pub(super) async fn finish_chore(&mut self, name: &str, done: Result<()>) {
        if name.starts_with(dispatch::CONTROL) {
            if let Err(error) = done {
                tracing::warn!("a session of {name} is still to be forgotten: {error:#}");
                self.state.left_behind.insert(name.into());
            }
            return;
        }
        if let Some(seat) = self.seats.get_mut(name) {
            seat.desk.forgot(name, done);
            return;
        }
        let Some(bound) = self.bound.get_mut(name) else {
            return;
        };
        let after = async {
            bound.look(&self.bus).await?;
            // A topic leaves the list once its clearing is stated and marked.
            if bound.seen.get("cleared_by").is_some() {
                for seat in self.seats.values_mut() {
                    seat.close_topic(&self.bus, name).await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        bound.chore = match done.and(after) {
            Ok(()) => Chore::None,
            Err(error) => {
                tracing::warn!("{name} is still to be released or cleared: {error:#}");
                Chore::Failed
            }
        };
        bound.loosen();
    }
}

#[derive(Debug)]
pub(super) struct NotStarted;

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request command did not start")
    }
}

/// A deadline after spawn leaves the outcome unknown. Keep the caller's
/// reservation through termination and wait, including on a pipe error.
async fn bounded_request<C>(
    clock: &dyn kit::Clock,
    until: Time,
    command: &str,
    child: &mut C,
    read: impl AsyncFnOnce(&mut C) -> Result<Value>,
    stop: impl AsyncFnOnce(&mut C) -> Result<()>,
) -> Result<Value> {
    let result = tokio::select! {
        biased;
        result = read(child) => result,
        () = clock.until(until) => Err(anyhow::anyhow!("{command} took too long")),
    };
    if result.is_err() {
        stop(child).await?;
    }
    result
}

/// Roles gives remote Git its own process group and passes it the
/// claim. Keep both groups in a private session, even across exec.
fn session(program: PathBuf) -> Command {
    let mut command = Command::new(program);
    // SAFETY: setsid is async-signal-safe. No allocation after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

// A process can fork after enumeration and then leave the session.
// Skip an outsider or zombie only if already settled before the last list.
#[cfg(any(test, target_os = "macos"))]
#[derive(Default)]
struct Departures(BTreeMap<u32, (u64, u64)>);

#[cfg(any(test, target_os = "macos"))]
#[derive(Debug, PartialEq)]
enum Scan {
    Signal,
    Skip,
    Retry,
}

#[cfg(any(test, target_os = "macos"))]
impl Departures {
    fn inspect(
        &mut self,
        pid: u32,
        birth: Option<(u64, u64)>,
        member: Option<bool>,
        zombie: bool,
        verifying: bool,
    ) -> Scan {
        if member == Some(true) && !zombie {
            return Scan::Signal;
        }
        let settled = birth.filter(|_| zombie || member == Some(false));
        if verifying {
            if settled.is_none_or(|at| self.0.get(&pid) != Some(&at)) {
                return Scan::Retry;
            }
        } else if let Some(at) = settled {
            self.0.insert(pid, at);
        }
        Scan::Skip
    }
}

// Darwin can lose the leader's task before a descendant closes the pipe.
// The unreaped child still reserves the session number.
#[cfg(target_os = "macos")]
fn orphaned_session(leader: u32) -> std::io::Result<bool> {
    use kit::session::{Process, bsd, pids};
    let mut census = Departures::default();
    for verifying in [false, true] {
        let listed = pids()?;
        if !listed.contains(&leader) {
            return Err(std::io::Error::other("missing unreaped session leader"));
        }
        let mut retry = false;
        for pid in listed {
            if pid <= 1 || pid == leader {
                continue;
            }
            // Take identity before the SID so that a replacement cannot
            // inherit the previous occupant's outside observation.
            let state = bsd(pid);
            let birth = state
                .as_ref()
                .ok()
                .map(|b| (b.pbi_start_tvsec, b.pbi_start_tvusec))
                .filter(|&(sec, usec)| sec > 0 && i64::try_from(sec).is_ok() && usec < 1_000_000);
            let zombie = state.as_ref().is_ok_and(|b| b.pbi_status == libc::SZOMB);
            // SAFETY: getsid takes a process number. The pinned handle
            // below rechecks membership before sending a signal.
            let sid = unsafe { libc::getsid(pid as i32) };
            if sid < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            let membership = (sid >= 0).then_some(sid == leader as i32);
            match census.inspect(pid, birth, membership, zombie, verifying) {
                Scan::Skip => continue,
                Scan::Retry => {
                    retry = true;
                    continue;
                }
                Scan::Signal => {}
            }
            let member = Process::open(pid)?;
            if member.session()? == leader {
                member.signal(libc::SIGKILL)?;
            }
            retry = true;
        }
        if retry {
            return Ok(true);
        }
    }
    Ok(false)
}

fn clean_session(id: u32, budget: std::time::Duration) -> std::io::Result<bool> {
    use kit::session::{Process, Session};
    #[cfg(target_os = "macos")]
    if kit::session::bsd(id)?.pbi_status == libc::SZOMB {
        return orphaned_session(id);
    }
    let session = Session::pin(Process::open(id)?, budget)?;
    session.cleanup(std::time::Duration::ZERO)?;
    Ok(false)
}

async fn cleanup_until(
    clock: &dyn kit::Clock,
    until: Time,
    cleanup: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        biased;
        ()=clock.until(until)=>anyhow::bail!("command cleanup expired, claim unresolved"),
        result=cleanup=>result.context("command cleanup failed, claim unresolved"),
    }
}

async fn retry_scans<F: Future<Output = std::io::Result<bool>> + Send>(
    clock: &dyn kit::Clock,
    mut scan: impl FnMut() -> F + Send,
) -> Result<()> {
    let mut retry = false;
    loop {
        match scan().await {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => tracing::warn!("cannot verify command session: {error}"),
        }
        if retry {
            clock
                .until(clock.now() + Tuning::default().hub_retry())
                .await;
        }
        retry = true;
    }
}

struct Leader {
    child: tokio::process::Child,
    verified: bool,
}

type HeldLeader = Arc<tokio::sync::Mutex<Leader>>;

// Keep the unreaped child and the verification result together even
// when the async deadline expires during a blocking kit cleanup.
async fn scan_session(leader: HeldLeader, budget: std::time::Duration) -> std::io::Result<bool> {
    let mut held = leader.lock_owned().await;
    if held.verified {
        return Ok(false);
    }
    let Some(id) = held.child.id() else {
        return Ok(false);
    };
    tokio::task::spawn_blocking(move || {
        let more = clean_session(id, budget).inspect_err(|_| {
            // Even a failed pin must stop the command. Keep its child
            // handle until a later pass can verify all descendants.
            let _ = held.child.start_kill();
        })?;
        held.verified = !more;
        Ok(more)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Keep the unreaped leader across cleanup deadlines. A follow-check
/// must finish the push's cleanup before it can inspect its claim.
pub(super) struct Sessions {
    leaders: Mutex<BTreeMap<String, HeldLeader>>,
    follows: Mutex<Option<tokio::sync::watch::Sender<()>>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            leaders: Mutex::default(),
            follows: Mutex::new(Some(tokio::sync::watch::Sender::new(()))),
        }
    }
}

impl Sessions {
    // Register before spawn. Shutdown seals registration under the same
    // mutex, including for scans still being cancelled by the seat loop.
    pub(super) fn register(&self) -> Result<tokio::sync::watch::Receiver<()>> {
        self.follows
            .lock()
            .unwrap()
            .as_ref()
            .map(|tx| tx.subscribe())
            .context("bridge stopping")
            .context(NotStarted)
    }

    pub(super) async fn finish(&self) {
        let follows = self.follows.lock().unwrap().take();
        if let Some(follows) = follows {
            follows.send_replace(());
            follows.closed().await;
        }
    }

    async fn retry(
        &self,
        key: &str,
        clock: &dyn kit::Clock,
        limit: chrono::Duration,
    ) -> Result<()> {
        let pending = self.leaders.lock().unwrap().get(key).cloned();
        let Some(leader) = pending else { return Ok(()) };
        let budget = limit.min(tuning::beat());
        cleanup_until(clock, clock.now() + budget, async {
            let wait = budget.to_std()?;
            retry_scans(clock, || scan_session(leader.clone(), wait)).await?;
            leader.lock().await.child.wait().await?;
            Ok(())
        })
        .await?;
        let mut sessions = self.leaders.lock().unwrap();
        if sessions
            .get(key)
            .is_some_and(|old| Arc::ptr_eq(old, &leader))
        {
            sessions.remove(key);
        }
        Ok(())
    }

    async fn terminate(
        &self,
        key: &str,
        slot: &mut Option<tokio::process::Child>,
        clock: &dyn kit::Clock,
        limit: chrono::Duration,
    ) -> Result<()> {
        if slot.as_ref().and_then(|child| child.id()).is_none() {
            return Ok(());
        }
        let held = Arc::new(tokio::sync::Mutex::new(Leader {
            child: slot.take().unwrap(),
            verified: false,
        }));
        self.leaders
            .lock()
            .unwrap()
            .insert(key.to_owned(), held.clone());
        self.retry(key, clock, limit).await?;
        *slot = Arc::into_inner(held).map(|leader| leader.into_inner().child);
        Ok(())
    }
}

// The caller can retire its journal when a PR closes. Only the cleanup
// task can release its share of the admission lock.
pub(super) async fn keep_reserved(
    reservation: (Arc<FileLock>, tokio::sync::watch::Receiver<()>),
    first: tokio::sync::oneshot::Sender<Result<()>>,
    stop: impl Future<Output = Result<()>>,
    retry: impl Future<Output = ()>,
) {
    let result = stop.await;
    let unresolved = result.is_err();
    let _ = first.send(result);
    if unresolved {
        retry.await;
    }
    drop(reservation);
}

/// Run a single JSON request. The file remains alive until the child exits.
pub(super) async fn request_json(
    bus: &Bus,
    limit: chrono::Duration,
    program: PathBuf,
    args: &[&str],
    request: &Value,
    failure: &str,
    tree: Option<Arc<FileLock>>,
) -> Result<Value> {
    let file = tempfile::NamedTempFile::new().context(NotStarted)?;
    serde_json::to_writer(file.as_file(), request).context(NotStarted)?;
    let clock = bus.hub.clock();
    let key = if args == ["forget"] {
        json!(["forget", request["binding"]])
    } else {
        json!(["follow", request["repo"], request["issue"]])
    }
    .to_string();
    let documents = bus.bound.clone();
    documents.sessions.retry(&key, &*clock, limit).await?;
    let until = clock.now() + limit;
    let mut command = session(program);
    nofile::keep(&mut command);
    command
        .args(args)
        .arg("--request")
        .arg(file.path())
        .arg("--json")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let reserved = tree.is_some();
    let reservation = tree
        .map(|lock| documents.sessions.register().map(|active| (lock, active)))
        .transpose()?;
    let failure = failure.to_owned();
    let run = async move {
        let _file = file;
        let failure = failure.as_str();
        let mut child = Some(command.spawn().context(NotStarted)?);
        bounded_request(
            &*clock,
            until,
            failure,
            &mut child,
            async |child| {
                use tokio::io::AsyncReadExt;
                let mut bytes = Vec::new();
                let mut stdout = child
                    .as_mut()
                    .unwrap()
                    .stdout
                    .take()
                    .context("missing request stdout")?;
                stdout.read_to_end(&mut bytes).await?;
                ensure!(child.as_mut().unwrap().wait().await?.success(), "{failure}");
                Ok(serde_json::from_slice(&bytes)?)
            },
            async |child| {
                let Some(reservation) = reservation else {
                    return documents
                        .sessions
                        .terminate(&key, child, &*clock, limit)
                        .await;
                };
                let clock = clock.clone();
                let mut slot = child.take();
                let (first, result) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let sessions = &documents.sessions;
                    let stop = sessions.terminate(&key, &mut slot, &*clock, limit);
                    let retry = async {
                        loop {
                            clock.until(clock.now() + tuning::beat()).await;
                            match sessions.retry(&key, &*clock, limit).await {
                                Ok(()) => break,
                                Err(error) => {
                                    tracing::warn!(
                                        "follow cleanup still pending for {key}: {error:#}"
                                    )
                                }
                            }
                        }
                    };
                    keep_reserved(reservation, first, stop, retry).await;
                });
                result.await?
            },
        )
        .await
    };
    // Dropping the follow watch cancels its caller, never the owner of
    // the running child or its cleanup registration.
    if reserved {
        tokio::spawn(run).await?
    } else {
        run.await
    }
}

/// Have the adaptor of `runtime` forget the session that `request` names.
pub(super) async fn forget(
    bus: &Bus,
    limit: chrono::Duration,
    adaptors: &BTreeMap<String, PathBuf>,
    runtime: &str,
    request: &Value,
) -> Result<()> {
    let program = adaptors
        .get(runtime)
        .cloned()
        .unwrap_or_else(|| format!("seat-{runtime}").into());
    let failure = format!("seat-{runtime} forget failed");
    let result = request_json(bus, limit, program, &["forget"], request, &failure, None).await?;
    bus.check(
        "cmd.seat.forget.v1",
        &json!({"args":["--request","request.json","--json"],"exit":0,
            "request":request,"result":result}),
    )
}

struct Task {
    limit: chrono::Duration,
    bus: Bus,
    host: String,
    name: String,
    lease: bool,
    doc: Document,
    rules: Value,
    adaptors: BTreeMap<String, PathBuf>,
}

impl Task {
    async fn value(&self) -> Result<Value> {
        let mut doc = self.doc.lock().await;
        seat::read(&self.bus, &mut doc).await?;
        Ok(doc.value.clone())
    }

    async fn run(&self) -> Result<()> {
        let value = self.value().await?;
        let mut left = Ok(());
        let over: Vec<_> = bindings::releasable(&value, &self.host).cloned().collect();
        for binding in &over {
            // A copy that cannot be forgotten now stays named in `pending`.
            if let Err(error) = self.release(&value, binding).await {
                left = Err(error);
            }
        }
        let value = self.value().await?;
        if clears(&value, &self.host, self.lease) {
            self.clear().await?;
        }
        left
    }

    async fn release(&self, value: &Value, binding: &Value) -> Result<()> {
        self.forget(value, binding).await?;
        let number = &binding["number"];
        let mut body = bound::seat_event(&self.name, binding, &self.rules, "released")?;
        body["binding"] = json!({"number":number,"host":self.host});
        bound::state_once(&self.bus, "released", &self.name, number, body).await?;
        let mut doc = self.doc.lock().await;
        doc.amend(&self.bus, &|value: &Value| {
            let mut next = value.clone();
            for bound in next["bindings"].as_array_mut().into_iter().flatten() {
                if bound["number"] == *number {
                    bound["released"] = json!(true);
                }
            }
            Ok((next != *value).then_some(next))
        })
        .await?;
        Ok(())
    }

    async fn forget(&self, value: &Value, binding: &Value) -> Result<()> {
        let account = binding["account"].as_str().context("no account")?;
        let ran: Vec<_> = list(value, "turns")
            .iter()
            .filter(|t| t["body"]["binding"] == binding["number"])
            .collect();
        if ran.is_empty() {
            // No turn ran under it, so its account holds no session of the seat.
            return Ok(());
        }
        // The account can leave the rules before its copies are gone.
        let runtime = ran
            .iter()
            .find_map(|t| t["body"]["runtime"].as_str())
            .or_else(|| self.rules["accounts"][account]["runtime"].as_str())
            .with_context(|| format!("the runtime of {account} is not known"))?;
        let request = json!({"account":account,
            "binding":{"seat":value["seat"],"number":binding["number"]}});
        forget(&self.bus, self.limit, &self.adaptors, runtime, &request).await
    }

    async fn clear(&self) -> Result<()> {
        let mut doc = self.doc.lock().await;
        seat::read(&self.bus, &mut doc).await?;
        let record = format!("doc.bridge.handoff.{}", self.name);
        // One that is marked cleared has lost its record. What is there now is
        // the next life's.
        while doc.value["cleared"] != true
            && doc.value.get("ended").is_some()
            && let Some(old) = self.bus.hub.doc_get(&record).await?
        {
            match self.bus.hub.doc_delete(&record, old.revision).await {
                Ok(()) => break,
                Err(kit::HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        doc.amend(&self.bus, &|value: &Value| {
            // A bind can have opened the worker's next life since the look.
            if value["cleared"] == true || value.get("ended").is_none() {
                return Ok(None);
            }
            let mut next = value.clone();
            next["cleared"] = json!(true);
            next.as_object_mut().unwrap().remove("handoff");
            Ok(Some(next))
        })
        .await?;
        state_clearing(&self.bus, &self.name, &mut doc, &self.rules).await
    }
}

/// State the clearing that `doc` shows, and mark it stated. Nothing is left to
/// do where it is marked, or where the worker has a new life since.
pub(super) async fn state_clearing(
    bus: &Bus,
    name: &str,
    doc: &mut Record,
    rules: &Value,
) -> Result<()> {
    if doc.value["cleared"] != true || doc.value.get("cleared_by").is_some() {
        return Ok(());
    }
    // Later writes only mark releases, so this revision is the clearing's
    // unless a bridge stopped before it could say so.
    let at = doc.revision.context("no revision")?;
    let binding = bindings::in_force(&doc.value).context("no binding")?;
    let mut body = bound::seat_event(name, binding, rules, "cleared")?;
    body["pending"] = bindings::unreleased(&doc.value)
        .map(|b| json!({"number":b["number"],"host":b["host"]}))
        .collect();
    // Each life has a clearing of its own. The first one's id names no binding.
    let life = match bindings::life(&doc.value) {
        0 => Value::Null,
        life => json!(life),
    };
    bound::state_once(bus, "cleared", name, &life, body).await?;
    doc.amend(bus, &|value: &Value| {
        if value["cleared"] != true || value.get("cleared_by").is_some() {
            return Ok(None);
        }
        let mut next = value.clone();
        next["cleared_by"] = json!({"revision":at.0});
        Ok(Some(next))
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    crate::integration_items!("src_chores_tests.rs");

    #[test]
    fn verification_requires_evidence_before_skipping_an_outside_session() {
        let mut census = Departures::default();
        let known = Some((1, 2));
        assert_eq!(census.inspect(10, None, None, false, false), Scan::Skip);
        assert_eq!(
            census.inspect(11, known, Some(false), false, false),
            Scan::Skip
        );
        assert_eq!(census.inspect(12, known, None, true, false), Scan::Skip);
        // A child unseen in pass one forked and called setsid after listing.
        assert_eq!(
            census.inspect(13, known, Some(false), false, true),
            Scan::Retry
        );
        assert_eq!(
            census.inspect(11, Some((3, 4)), Some(false), false, true),
            Scan::Retry
        );
        assert_eq!(
            census.inspect(11, known, Some(false), false, true),
            Scan::Skip
        );
        assert_eq!(census.inspect(12, known, None, true, true), Scan::Skip);
        assert_eq!(census.inspect(10, None, None, false, true), Scan::Retry);
        assert_eq!(
            census.inspect(10, known, Some(true), true, true),
            Scan::Retry
        );
        assert_eq!(
            census.inspect(10, known, Some(true), false, true),
            Scan::Signal
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_listing_is_retried_before_releasing_the_claim() {
        let mut tries = 0;
        retry_scans(&kit::ScriptedClock::at_epoch(), || {
            tries += 1;
            std::future::ready(if tries == 1 {
                Err(std::io::Error::other("incomplete listing"))
            } else {
                Ok(false)
            })
        })
        .await
        .unwrap();
        assert_eq!(tries, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_that_cannot_confirm_exit_leaves_the_claim_unresolved() {
        use kit::Clock;
        let clock = kit::ScriptedClock::at_epoch();
        let until = clock.now() + tuning::beat();
        let cleanup = cleanup_until(&clock, until, std::future::pending());
        tokio::pin!(cleanup);
        assert!(futures::poll!(&mut cleanup).is_pending());
        clock.set(until);
        let err = cleanup.await.unwrap_err();
        assert!(err.to_string().contains("unresolved"));
        assert!(!err.is::<NotStarted>());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_request_is_reaped_before_its_reservation_returns() {
        use kit::Clock;
        for command in ["forget", "follow", "follow-check"] {
            let clock = kit::clock::ScriptedClock::at_epoch();
            let until = clock.now() + tuning::beat();
            let mut reaped = false;
            {
                let wait = bounded_request(
                    &clock,
                    until,
                    command,
                    &mut reaped,
                    async |_| std::future::pending().await,
                    async |done| {
                        *done = true;
                        Ok(())
                    },
                );
                tokio::pin!(wait);
                assert!(futures::poll!(&mut wait).is_pending());
                clock.set(until);
                let error = wait.await.unwrap_err();
                assert!(!error.is::<NotStarted>());
                assert!(error.to_string().contains(command));
            }
            assert!(reaped);
        }
    }
}

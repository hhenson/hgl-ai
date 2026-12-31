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

#[cfg(target_os = "linux")]
fn processes() -> std::io::Result<Vec<i32>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        if let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        {
            ids.push(pid);
        }
    }
    Ok(ids)
}

#[cfg(target_os = "macos")]
fn processes() -> std::io::Result<Vec<i32>> {
    // SAFETY: a null buffer asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut ids = vec![0i32; count as usize + 1];
    let bytes =
        i32::try_from(std::mem::size_of_val(ids.as_slice())).map_err(std::io::Error::other)?;
    // SAFETY: ids is writable for bytes bytes. A full listing is inconclusive.
    let count = unsafe { libc::proc_listallpids(ids.as_mut_ptr().cast(), bytes) };
    if count > 0 && (count as usize) < ids.len() {
        ids.truncate(count as usize);
        return Ok(ids);
    }
    Err(std::io::Error::other("incomplete process listing"))
}

// Session signalling mirrors cap::procs until the kit exports it (#7610).
// A number from a listing is only a candidate. Pin the process first,
// then check the session and signal through that same identity.
#[cfg(target_os = "linux")]
fn kill_member(pid: i32, leader: i32) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: pidfd_open returns a new descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: this function owns the new descriptor.
    let handle = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    // SAFETY: getsid takes a pid. A reused pid cannot redirect the pidfd.
    if unsafe { libc::getsid(pid) } == leader {
        // SAFETY: the descriptor stays open and no siginfo is supplied.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                handle.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn kill_member(pid: i32, leader: i32) -> std::io::Result<()> {
    // XNU proc_uniqidentifierinfo and audit_token_t, as in cap::procs.
    const PROC_PIDUNIQIDENTIFIERINFO: i32 = 17;
    #[repr(C)]
    struct Identity {
        uuid: [u8; 16],
        unique: u64,
        parent: u64,
        version: i32,
        parent_version: i32,
        reserved: [u64; 2],
    }
    unsafe extern "C" {
        fn proc_signal_with_audittoken(token: *mut [u32; 8], signal: i32) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<Identity>::zeroed();
    let size = std::mem::size_of::<Identity>() as i32;
    // SAFETY: the buffer matches the requested libproc structure.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDUNIQIDENTIFIERINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: libproc initialized the whole structure. The kernel checks
    // the captured pid version when delivering the signal.
    unsafe {
        if libc::getsid(pid) == leader {
            let mut token = [0u32; 8];
            token[5] = pid as u32;
            token[7] = info.assume_init().version as u32;
            let error = proc_signal_with_audittoken(&mut token, libc::SIGKILL);
            if error != 0 {
                return Err(std::io::Error::from_raw_os_error(error));
            }
        }
    }
    Ok(())
}

/// One finite pass. The blocking task owns the unreaped child throughout,
/// even if its caller times out. No later scan can run after cancellation.
fn signal_session(leader: i32) -> std::io::Result<bool> {
    let mut found = kit::adaptor::proc::alive(leader);
    for pid in processes()? {
        // SAFETY: getsid takes only the process number.
        if pid <= 1
            || pid == leader
            || unsafe { libc::getsid(pid) } != leader
            || !kit::adaptor::proc::alive(pid)
        {
            continue;
        }
        found = true;
        if let Err(error) = kill_member(pid, leader)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            return Err(error);
        }
    }
    Ok(found)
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

type Leader = Arc<tokio::sync::Mutex<tokio::process::Child>>;

// Each scan owns its handle so it can finish even if the deadline
// cancels the caller while the blocking task still pins the leader.
async fn scan_session(leader: Leader) -> std::io::Result<bool> {
    let mut held = leader.lock_owned().await;
    let Some(id) = held.id() else {
        return Ok(false);
    };
    if let Err(error) = held.start_kill()
        && error.raw_os_error() != Some(libc::ESRCH)
    {
        return Err(error);
    }
    tokio::task::spawn_blocking(move || {
        let result = signal_session(id as i32);
        drop(held);
        result
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Keep the unreaped leader across cleanup deadlines. A follow-check
/// must finish the push's cleanup before it can inspect its claim.
#[derive(Default)]
pub(super) struct Sessions(Mutex<BTreeMap<String, Leader>>);

impl Sessions {
    async fn retry(
        &self,
        key: &str,
        clock: &dyn kit::Clock,
        limit: chrono::Duration,
    ) -> Result<()> {
        let pending = self.0.lock().unwrap().get(key).cloned();
        let Some(leader) = pending else { return Ok(()) };
        cleanup_until(clock, clock.now() + limit.min(tuning::beat()), async {
            retry_scans(clock, || scan_session(leader.clone())).await?;
            leader.lock().await.wait().await?;
            Ok(())
        })
        .await?;
        let mut sessions = self.0.lock().unwrap();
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
        let held = Arc::new(tokio::sync::Mutex::new(slot.take().unwrap()));
        self.0.lock().unwrap().insert(key.to_owned(), held.clone());
        self.retry(key, clock, limit).await?;
        *slot = Arc::into_inner(held).map(tokio::sync::Mutex::into_inner);
        Ok(())
    }
}

/// Run a single JSON request. The file remains alive until the child exits.
pub(super) async fn request_json(
    bus: &Bus,
    limit: chrono::Duration,
    program: PathBuf,
    args: &[&str],
    request: &Value,
    failure: &str,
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
    let child = command
        .args(args)
        .arg("--request")
        .arg(file.path())
        .arg("--json")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(NotStarted)?;
    let mut child = Some(child);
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
            documents
                .sessions
                .terminate(&key, child, &*clock, limit)
                .await
        },
    )
    .await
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
    let result = request_json(bus, limit, program, &["forget"], request, &failure).await?;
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

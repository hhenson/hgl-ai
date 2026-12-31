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
    tokio::select! {
        biased;
        result = read(child) => result,
        () = clock.until(until) => {
            stop(child).await?;
            anyhow::bail!("{command} took too long")
        }
    }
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
    let mut count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    loop {
        if count <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut ids = vec![0i32; count as usize + 1];
        let bytes =
            i32::try_from(std::mem::size_of_val(ids.as_slice())).map_err(std::io::Error::other)?;
        // SAFETY: ids is writable for bytes bytes. Retry a full listing.
        count = unsafe { libc::proc_listallpids(ids.as_mut_ptr().cast(), bytes) };
        if count > 0 && (count as usize) < ids.len() {
            ids.truncate(count as usize);
            return Ok(ids);
        }
    }
}

/// Until wait collects the leader its ID cannot be reused. Rescan to
/// catch a helper forked during the previous scan. Never signal a group
/// merely because a past listing associated it with this command.
fn kill_session(leader: i32) -> std::io::Result<()> {
    loop {
        let mut found = false;
        for pid in processes()? {
            // SAFETY: these lookups take only a process ID.
            if pid <= 0 || unsafe { libc::getsid(pid) } != leader || !kit::adaptor::proc::alive(pid)
            {
                continue;
            }
            // SAFETY: only a positive group in the private session is targeted.
            unsafe {
                let group = libc::getpgid(pid);
                if group > 1 && libc::getsid(pid) == leader && libc::getpgid(pid) == group {
                    found = true;
                    if libc::killpg(group, libc::SIGKILL) != 0 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                }
            }
        }
        if !found {
            return Ok(());
        }
        std::thread::yield_now();
    }
}

async fn terminate(child: &mut tokio::process::Child) -> Result<()> {
    if let Some(id) = child.id() {
        // SAFETY: the child leads its own group and has not been reaped.
        if unsafe { libc::killpg(id as i32, libc::SIGKILL) } != 0 {
            child.start_kill()?;
        }
        let cleanup = tokio::task::spawn_blocking(move || kill_session(id as i32)).await;
        child.wait().await?;
        cleanup??;
    }
    Ok(())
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
    let until = clock.now() + limit;
    let mut child = session(program)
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
    bounded_request(
        &*clock,
        until,
        failure,
        &mut child,
        async |child| {
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            let mut stdout = child.stdout.take().context("missing request stdout")?;
            if let Err(error) = stdout.read_to_end(&mut bytes).await {
                terminate(child).await?;
                return Err(error.into());
            }
            ensure!(child.wait().await?.success(), "{failure}");
            Ok(serde_json::from_slice(&bytes)?)
        },
        terminate,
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

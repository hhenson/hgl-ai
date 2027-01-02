//! The free disk room and the trees of this host, `evt.bridge.host` (hgl-ai#3893).
//!
//! It has a task of its own: a listing walks every tree, and a slow one holds up
//! no seat. There is one at a time, and one that fails publishes nothing: an
//! empty list would say that the trees are gone.
use super::*;
use accounts::{Adaptor, Fault, Program, Said, picked, refusal};
use kit::Check;
use std::path::Path;
use tokio::sync::watch;

/// `tree` as `roles` calls it: by the front that install puts on the PATH.
const TREE: (&str, &str) = ("hgl-ai", "tree");
const LIST: [&str; 3] = ["list", "--local", "--json"];

/// What the event's row has of the listing's. The path is this host's own.
const ROW: [&str; 9] = [
    "key",
    "kind",
    "repo",
    "user",
    "seat",
    "task",
    "review",
    "size_bytes",
    "build_bytes",
];

#[async_trait::async_trait]
trait Look: Send + Sync {
    async fn list(&self) -> Result<Said, Fault>;
    /// The bytes that are free on the volume of the work root.
    async fn free(&self, work: &Path) -> Option<u64>;
}

struct Here;

#[async_trait::async_trait]
impl Look for Here {
    async fn list(&self) -> Result<Said, Fault> {
        let (front, group) = TREE;
        Program::new(front.into(), vec![group.into()])
            .ask(&LIST)
            .await
    }

    async fn free(&self, work: &Path) -> Option<u64> {
        let work = work.to_owned();
        // A volume that does not answer holds up this task alone.
        let free = tokio::task::spawn_blocking(move || load::free(&work));
        free.await.ok().flatten()
    }
}

/// Who has a tree, each as `{key, user}`. A reader in a tree of its own is there by the
/// task's key, as tree frees it (hgl-ai#8146). The event leaves these readers out.
pub(super) fn users(rows: &[Value]) -> Vec<Value> {
    let mut found = Vec::new();
    for row in rows {
        let users = std::iter::once(row).chain(bindings::list(row, "reads"));
        let users = users.map(|has| &has["user"]).filter(|u| u.is_object());
        found.extend(users.map(|user| json!({"key":row["key"],"user":user})));
    }
    found
}

#[derive(Default)]
struct State {
    /// When the hub last took an event.
    published: Option<String>,
    wrong: Option<String>,
}

/// For health.
#[derive(Clone, Default)]
struct Shown(Arc<Mutex<State>>);

impl Shown {
    fn set(&self, published: Option<String>, wrong: Option<String>) {
        let mut state = self.0.lock().unwrap();
        if let Some(why) = wrong
            .as_ref()
            .filter(|why| state.wrong.as_ref() != Some(why))
        {
            tracing::warn!("the room and the trees of this host: {why}");
        }
        if published.is_some() {
            state.published = published;
        }
        state.wrong = wrong;
    }

    fn check(&self) -> Check {
        let state = self.0.lock().unwrap();
        let published = state.published.as_deref().unwrap_or("nothing yet");
        match &state.wrong {
            None => Check::ok("host", format!("last published: {published}")),
            Some(why) => Check::warn(
                "host",
                format!("{why}; last published: {published}"),
                "run `hgl-ai tree list --local --json` as the bridge's user, and check \
                 [tree] work_root in the host file",
            ),
        }
    }
}

/// Dropping it stops the listings.
pub(super) struct Room {
    task: tokio::task::JoinHandle<()>,
    shown: Shown,
}

impl Drop for Room {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Room {
    /// `first` is given the [`users`] of the trees in the first listing.
    pub fn start(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        first: oneshot::Sender<Vec<Value>>,
    ) -> Self {
        Self::of(bus, host, file, tuning, Arc::new(Here), first)
    }

    fn of(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        look: Arc<dyn Look>,
        first: oneshot::Sender<Vec<Value>>,
    ) -> Self {
        let shown = Shown::default();
        let reporter = Reporter {
            bus: bus.clone(),
            host: host.into(),
            file,
            look,
            shown: shown.clone(),
            first: Mutex::new(Some(first)),
        };
        let task = tokio::spawn(reporter.run(tuning.follow()));
        Self { task, shown }
    }

    pub fn check(&self) -> Check {
        self.shown.check()
    }
}

/// One event, which keeps its id until the hub has it.
struct Report {
    id: String,
    read: Time,
    body: Value,
}

struct Reporter {
    bus: Bus,
    host: String,
    file: Option<PathBuf>,
    look: Arc<dyn Look>,
    shown: Shown,
    /// Given the users of the trees in the first good listing.
    first: Mutex<Option<oneshot::Sender<Vec<Value>>>>,
}

impl Reporter {
    async fn run(self, mut tuning: watch::Receiver<tuning::Effective>) {
        let clock = self.bus.hub.clock();
        let mut unsent: Option<Report> = None;
        loop {
            let every = tuning.borrow_and_update().0.host_every();
            // One that waited for the hub for longer than that is read anew.
            let kept = unsent.take().filter(|r| clock.now() < r.read + every);
            let report = match kept {
                Some(report) => Ok(report),
                None => self.read(every).await,
            };
            let mut again = true;
            match report {
                Err(why) => self.shown.set(None, Some(why)),
                Ok(report) => match self.publish(&report).await {
                    Ok(()) => again = false,
                    Err(error) if outage::away(&error) => {
                        let why = "the hub has not confirmed the event";
                        self.shown.set(None, Some(why.into()));
                        unsent = Some(report);
                    }
                    // The next listing would most likely be refused too.
                    Err(error) => {
                        self.shown
                            .set(None, Some(format!("not published: {error:#}")));
                        again = false;
                    }
                },
            }
            let ended = clock.now();
            loop {
                let every = tuning.borrow_and_update().0.host_every();
                let wait = if again {
                    every.min(tuning::beat())
                } else {
                    every
                };
                tokio::select! {
                    biased;
                    () = clock.until(ended + wait) => break,
                    changed = tuning.changed() => if changed.is_err() {
                        return;
                    },
                }
            }
        }
    }

    /// Health says so of a listing that takes longer than the time between two.
    async fn read(&self, every: chrono::Duration) -> Result<Report, String> {
        let clock = self.bus.hub.clock();
        let read = clock.now();
        let body = self.look();
        tokio::pin!(body);
        let body = tokio::select! {
            biased;
            body = &mut body => body,
            () = clock.until(read + every) => {
                let since = utc_stamp(read);
                self.shown.set(None, Some(format!("tree list runs since {since}")));
                body.await
            }
        };
        Ok(Report {
            id: new_id(),
            read,
            body: body?,
        })
    }

    async fn look(&self) -> Result<Value, String> {
        let work = self.file.as_deref().map(load::work_root).transpose();
        let work = work.map_err(|error| error.to_string())?.flatten();
        let work = work.ok_or("no [tree] work_root in the host file")?;
        let said = self.look.list().await;
        let said = said.map_err(|fault| fault.of("tree list").why)?;
        if said.exit != 0 {
            return Err(refusal("tree list", &said).why);
        }
        let record = json!({"args":LIST[1..],"exit":0,"result":said.result});
        self.bus
            .check("cmd.tree.list.v1", &record)
            .map_err(|_| "tree list gave an invalid answer")?;
        let rows = bindings::list(&record, "result");
        if rows.iter().any(|row| row["host"] != self.host.as_str()) {
            return Err("tree list is of another host".into());
        }
        // Before the volume is asked, which may not answer.
        if let Some(first) = self.first.lock().unwrap().take() {
            let _ = first.send(users(rows));
        }
        let trees: Vec<Value> = rows.iter().map(|row| picked(row, &ROW)).collect();
        let free = self.look.free(&work).await;
        Ok(
            json!({"host":self.host,"work_root_free_gb":free.unwrap_or(0) / 1_000_000_000,
            "free_measured":free.is_some(),"trees":trees}),
        )
    }

    async fn publish(&self, report: &Report) -> Result<()> {
        let Report { id, body, .. } = report;
        self.bus
            .publish_once("evt.bridge.host", 1, id, body)
            .await?;
        let unmeasured = body["free_measured"] == false;
        let wrong = unmeasured.then(|| "the free room of the work root is not known".to_owned());
        let at = utc_stamp(self.bus.hub.clock().now());
        self.shown.set(Some(at), wrong);
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;

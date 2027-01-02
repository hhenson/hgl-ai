//! The free disk room and the trees of this host, `evt.bridge.host` (hgl-ai#3893).
//!
//! It has a task of its own: the event needs the sizes, for which a listing walks every
//! tree, and a slow one holds up no seat. There is one at a time, and one that fails
//! publishes nothing: an empty list would say that the trees are gone.
//!
//! No decision of the bridge needs a size. Who has a tree decides which turns wait
//! ([`claims`]), so a start asks for that first, without the sizes (hgl-ai#8586).
use super::*;
use accounts::{Adaptor, Fault, Program, Said, picked, refusal};
use kit::Check;
use std::path::Path;
use tokio::sync::watch;

/// `tree` as `roles` calls it: by the front that install puts on the PATH.
const TREE: (&str, &str) = ("hgl-ai", "tree");
const LIST: [&str; 3] = ["list", "--local", "--json"];
/// The same without the walk of every tree, which takes minutes where there are many.
const NO_SIZE: [&str; 4] = ["list", "--local", "--no-size", "--json"];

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
    /// By [`LIST`] or [`NO_SIZE`].
    async fn list(&self, words: &[&str]) -> Result<Said, Fault>;
    /// The bytes that are free on the volume of the work root.
    async fn free(&self, work: &Path) -> Option<u64>;
}

struct Here;

#[async_trait::async_trait]
impl Look for Here {
    async fn list(&self, words: &[&str]) -> Result<Said, Fault> {
        let (front, group) = TREE;
        Program::new(front.into(), vec![group.into()])
            .ask(words)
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
    /// When the listing that measured the sizes of that event began.
    sizes: Option<String>,
    /// What is wrong with the event or the listing for it.
    wrong: Option<String>,
    /// And with the listing that only says who has the trees.
    users: Option<String>,
}

#[cfg(test)]
#[derive(Clone, Default, PartialEq, Eq)]
struct Progress {
    sizes_wait: Option<Time>,
    quick_wait: Option<Time>,
    quick_done: bool,
}

/// For health.
#[derive(Clone)]
struct Shown {
    state: Arc<Mutex<State>>,
    changed: watch::Sender<u64>,
    #[cfg(test)]
    progress: watch::Sender<Progress>,
}

impl Default for Shown {
    fn default() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            state: Default::default(),
            changed,
            #[cfg(test)]
            progress: watch::channel(Progress::default()).0,
        }
    }
}

impl Shown {
    #[cfg(test)]
    fn sizes_wait(&self, until: Option<Time>) {
        self.progress.send_modify(|p| p.sizes_wait = until);
    }

    #[cfg(test)]
    fn quick_wait(&self, until: Option<Time>) {
        self.progress.send_modify(|p| p.quick_wait = until);
    }

    #[cfg(test)]
    fn quick_done(&self) {
        self.progress.send_modify(|p| {
            p.quick_wait = None;
            p.quick_done = true;
        });
    }
    fn wrong(&self, why: impl Into<String>) {
        self.set(None, Some(why.into()));
    }

    /// `published` has the time of an event and that of its sizes.
    fn set(&self, published: Option<(String, String)>, wrong: Option<String>) {
        let mut state = self.state.lock().unwrap();
        if let Some(why) = wrong
            .as_ref()
            .filter(|why| state.wrong.as_ref() != Some(why))
        {
            tracing::warn!("the room and the trees of this host: {why}");
        }
        if let Some((at, sizes)) = published {
            state.published = Some(at);
            state.sizes = Some(sizes);
        }
        state.wrong = wrong;
        drop(state);
        self.changed.send_modify(|n| *n += 1);
    }

    fn users(&self, wrong: Option<String>) {
        let mut state = self.state.lock().unwrap();
        if let Some(why) = wrong
            .as_ref()
            .filter(|why| state.users.as_ref() != Some(why))
        {
            tracing::warn!("who has the trees of this host: {why}");
        }
        state.users = wrong;
        drop(state);
        self.changed.send_modify(|n| *n += 1);
    }

    fn check(&self) -> Check {
        let state = self.state.lock().unwrap();
        let mut published = state.published.clone().unwrap_or("nothing yet".into());
        if let Some(sizes) = &state.sizes {
            published += &format!(", with the sizes of {sizes}");
        }
        let users = state.users.as_ref().map(|why| {
            let why = format!("who has the trees is not known: {why}");
            (why, "hgl-ai tree list --local --no-size --json")
        });
        let sizes = state.wrong.as_ref();
        let sizes = sizes.map(|why| (why.clone(), "hgl-ai tree list --local --json"));
        let (mut wrong, commands): (Vec<_>, Vec<_>) = users.into_iter().chain(sizes).unzip();
        wrong.push(format!("last published: {published}"));
        let detail = wrong.join("; ");
        if commands.is_empty() {
            return Check::ok("host", detail);
        }
        let commands = commands.join("` and `");
        let fix = format!(
            "run `{commands}` as the bridge's user, and check [tree] work_root in the host file"
        );
        Check::warn("host", detail, fix)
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
    /// `first` is given the [`users`] of the trees in the first good listing, with the
    /// sizes or without.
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

    #[cfg(test)]
    fn changes(&self) -> watch::Receiver<u64> {
        self.shown.changed.subscribe()
    }

    #[cfg(test)]
    fn progress(&self) -> watch::Receiver<Progress> {
        self.shown.progress.subscribe()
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
    async fn run(self, tuning: watch::Receiver<tuning::Effective>) {
        // Alone at first: the walk for the sizes slows down every other command.
        self.hand_on(&tuning).await;
        tokio::join!(self.hand_on_later(&tuning), self.report(tuning.clone()));
    }

    /// Ask who has the trees, without the sizes, until a listing has told.
    async fn hand_on_later(&self, tuning: &watch::Receiver<tuning::Effective>) {
        let clock = self.bus.hub.clock();
        while self.waits() {
            let until = clock.now() + tuning::beat();
            #[cfg(test)]
            self.shown.quick_wait(Some(until));
            clock.until(until).await;
            #[cfg(test)]
            self.shown.quick_wait(None);
            // The listing with the sizes can have told it meanwhile, as where tree is from
            // before the option.
            if self.waits() {
                self.hand_on(tuning).await;
            }
        }
        #[cfg(test)]
        self.shown.quick_done();
    }

    async fn hand_on(&self, tuning: &watch::Receiver<tuning::Effective>) {
        let every = tuning.borrow().0.host_every();
        let listed = async {
            self.work_root()?;
            self.list(&NO_SIZE).await
        };
        // The listing with the sizes can tell it meanwhile.
        let wrong = |why| {
            if self.waits() {
                self.shown.users(Some(why));
            }
        };
        match self.timed(every, listed, wrong).await {
            Ok(rows) => self.tell(&rows),
            Err(why) => wrong(why),
        }
    }

    /// Nobody was given the users yet.
    fn waits(&self) -> bool {
        self.first.lock().unwrap().is_some()
    }

    fn tell(&self, rows: &[Value]) {
        if let Some(first) = self.first.lock().unwrap().take() {
            let _ = first.send(users(rows));
            self.shown.users(None);
        }
    }

    async fn report(&self, mut tuning: watch::Receiver<tuning::Effective>) {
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
                Err(why) => self.shown.wrong(why),
                Ok(report) => match self.publish(&report).await {
                    Ok(()) => again = false,
                    Err(error) if outage::away(&error) => {
                        self.shown.wrong("the hub has not confirmed the event");
                        unsent = Some(report);
                    }
                    // The next listing would most likely be refused too.
                    Err(error) => {
                        self.shown.wrong(format!("not published: {error:#}"));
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
                let until = ended + wait;
                #[cfg(test)]
                self.shown.sizes_wait(Some(until));
                tokio::select! {
                    biased;
                    () = clock.until(until) => break,
                    changed = tuning.changed() => if changed.is_err() {
                        return;
                    },
                }
            }
            #[cfg(test)]
            self.shown.sizes_wait(None);
        }
    }

    async fn read(&self, every: chrono::Duration) -> Result<Report, String> {
        let read = self.bus.hub.clock().now();
        let wrong = |why| self.shown.wrong(why);
        let body = self.timed(every, self.look(), wrong).await?;
        Ok(Report {
            id: new_id(),
            read,
            body,
        })
    }

    /// Health says so of a listing that takes longer than the time between two.
    async fn timed<T>(
        &self,
        every: chrono::Duration,
        listing: impl Future<Output = T>,
        wrong: impl Fn(String),
    ) -> T {
        let clock = self.bus.hub.clock();
        let began = clock.now();
        tokio::pin!(listing);
        tokio::select! {
            biased;
            listed = &mut listing => listed,
            () = clock.until(began + every) => {
                wrong(format!("tree list runs since {}", utc_stamp(began)));
                listing.await
            }
        }
    }

    fn work_root(&self) -> Result<PathBuf, String> {
        let work = self.file.as_deref().map(load::work_root).transpose();
        let work = work.map_err(|error| error.to_string())?.flatten();
        work.ok_or_else(|| "no [tree] work_root in the host file".into())
    }

    /// The rows of a good listing.
    async fn list(&self, words: &[&str]) -> Result<Vec<Value>, String> {
        let said = self.look.list(words).await;
        let said = said.map_err(|fault| fault.of("tree list").why)?;
        if said.exit != 0 {
            return Err(refusal("tree list", &said).why);
        }
        let record = json!({"args":words[1..],"exit":0,"result":said.result});
        self.bus
            .check("cmd.tree.list.v1", &record)
            .map_err(|_| "tree list gave an invalid answer")?;
        let rows = bindings::list(&record, "result");
        if rows.iter().any(|row| row["host"] != self.host.as_str()) {
            return Err("tree list is of another host".into());
        }
        Ok(rows.to_vec())
    }

    async fn look(&self) -> Result<Value, String> {
        let work = self.work_root()?;
        let rows = self.list(&LIST).await?;
        // Before the volume is asked, which may not answer.
        self.tell(&rows);
        let trees: Vec<Value> = rows.iter().map(|row| picked(row, &ROW)).collect();
        let free = self.look.free(&work).await;
        Ok(
            json!({"host":self.host,"work_root_free_gb":free.unwrap_or(0) / 1_000_000_000,
            "free_measured":free.is_some(),"trees":trees}),
        )
    }

    async fn publish(&self, report: &Report) -> Result<()> {
        let Report { id, body, read } = report;
        self.bus
            .publish_once("evt.bridge.host", 1, id, body)
            .await?;
        let unmeasured = body["free_measured"] == false;
        let wrong = unmeasured.then(|| "the free room of the work root is not known".to_owned());
        let at = utc_stamp(self.bus.hub.clock().now());
        self.shown.set(Some((at, utc_stamp(*read))), wrong);
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;

//! Programs of landed main for the turns of authors (docs/programs.md, and "Programs of
//! landed main in a turn" in contracts/README.md). One task looks at main, and another one
//! builds, one program at a time. What is built comes from main's branch alone: no event, no
//! request and no build of a change names a commit here.
use super::*;
use crate::lane::programs::{Ask, Built, Maker, Row, Seen, Store, key as program_key};
use hgl_ai_kit::clock::{Time, parse_stamp};
use hgl_ai_kit::hub::Revisions;
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    time::Duration,
};

const RULES: &str = "doc.rules.rules";
const PROGRAMS: &str = "doc.builder.program.";
/// The reader check of `turn_programs`.
const ROWS: usize = 8;
/// How long a build may take where `waits.build_limit` sets no limit. Another builder takes
/// over after it.
const LIMIT: Duration = Duration::from_secs(4 * 3600);
/// The longest pause after failed looks at a repository, in `waits.rules_retry`.
const LONGEST: u32 = 32;
/// The longest reason that the document takes.
const REASON: usize = 200;
const CHANGED: &str = "the document names another program now: read it again";

/// The repository and the name.
type Program = (String, String);

/// By repository its rows, or why they cannot be taken. Then nothing of it is changed.
type Rows = BTreeMap<String, Result<Vec<Row>, String>>;

pub(super) struct Programs {
    maker: Arc<dyn Maker>,
    /// What the looks found to build, in the order found, and each program once. So one whose
    /// main moves with every build waits behind the others.
    due: Mutex<VecDeque<(Program, Due)>>,
    added: tokio::sync::Notify,
    /// The repositories with programs, by the last look.
    repos: Mutex<BTreeSet<String>>,
    /// The repositories to look at now, also where the last look failed.
    asked: Mutex<BTreeSet<String>>,
    look: tokio::sync::Notify,
    /// What is being built now.
    building: Mutex<Option<(Program, Row, String)>>,
    /// Held while a program build holds a claim or runs on a blocking thread, so a handover
    /// waits for it to stop and clear `trying` before releasing `builder.lock`.
    pub(super) working: tokio::sync::Mutex<()>,
    /// One at a time uses the checkout of main.
    main: tokio::sync::Mutex<()>,
    /// Held from a tar's place in the store to its document, and while the store is swept.
    store: tokio::sync::Mutex<()>,
}

#[derive(Clone, Debug, PartialEq)]
struct Due {
    row: Row,
    /// Whether a failure at the same tip is tried again.
    again: bool,
}

/// What the looks have seen so far.
#[derive(Default)]
struct Looks {
    /// The section of the rules that the last one went by.
    section: Value,
    /// When each row was last looked at by the clock, and as what.
    rows: BTreeMap<Program, (Row, Time)>,
    /// By repository how often in a row its look failed, and when the next one is due. One
    /// that is set wrong fails until somebody changes it, and holds up no other.
    late: BTreeMap<String, (u32, Time)>,
    /// The same of the sweep of the store. It can fail after the last row is gone.
    unswept: Option<(u32, Time)>,
}

/// One more failure after `last`, and when the next try is due.
fn later(last: Option<&(u32, Time)>, now: Time, retry: chrono::Duration) -> (u32, Time) {
    let fails = last.map_or(0, |(fails, _)| *fails);
    let pause = retry * LONGEST.min(1 << fails.min(16)) as i32;
    (fails + 1, now + pause)
}

impl Looks {
    /// When the clock asks for the next look.
    fn due(&self) -> Time {
        let rows = self.rows.iter();
        let rows = rows.filter(|((repo, _), _)| !self.late.contains_key(repo));
        rows.map(|(_, (row, at))| *at + hours(row) / 4)
            .chain(self.late.values().chain(&self.unswept).map(|(_, at)| *at))
            .min()
            .unwrap_or(Time::MAX_UTC)
    }

    /// The look at `repo` failed, whose `rows` are those of the rules now.
    fn failed(&mut self, repo: &str, rows: &[Row], now: Time, retry: chrono::Duration) {
        let (fails, at) = later(self.late.get(repo), now, retry);
        let bounds = rows.iter().map(|row| now + hours(row) / 4);
        let at = bounds.fold(at, Time::min);
        self.late.insert(repo.into(), (fails, at));
    }
}

impl Programs {
    pub(super) fn new(maker: Arc<dyn Maker>) -> Self {
        Self {
            maker,
            due: Default::default(),
            added: Default::default(),
            repos: Default::default(),
            asked: Default::default(),
            look: Default::default(),
            building: Default::default(),
            working: Default::default(),
            main: Default::default(),
            store: Default::default(),
        }
    }
}

/// The rows of a valid rules document. Without the section there are none.
fn rows(rules: Option<&Doc>) -> Rows {
    let section = rules.map(|doc| &doc.value["turn_programs"]);
    let repos = section.and_then(Value::as_object).into_iter().flatten();
    repos
        .map(|(repo, rows)| (repo.clone(), rows_of(repo, rows)))
        .collect()
}

fn rows_of(repo: &str, rows: &Value) -> Result<Vec<Row>, String> {
    if !hgl_ai_kit::hub::is_repo(repo) {
        return Err("not a repository".into());
    }
    let rows: Vec<Row> = serde_json::from_value(rows.clone()).map_err(|e| e.to_string())?;
    if rows.len() > ROWS {
        return Err(format!("more than {ROWS} rows"));
    }
    let mut names = BTreeSet::new();
    for row in &rows {
        if !names.insert(&row.name) {
            return Err(format!("{} is there twice", row.name));
        }
        if row.file.rsplit('/').next() != Some(&row.name) {
            return Err(format!("{} is not the last part of its file", row.name));
        }
        if row.max_age_hours == 0 {
            return Err(format!("{} has no age", row.name));
        }
    }
    Ok(rows)
}

fn stamp(v: &Value) -> Option<Time> {
    v.as_str().and_then(parse_stamp)
}

fn hours(row: &Row) -> chrono::Duration {
    chrono::Duration::hours(row.max_age_hours.into())
}

/// Whether `built` (`kept`) has the four build fields of `row`.
fn of_row(built: &Value, row: &Row) -> bool {
    let with = built["with"].as_array().cloned().unwrap_or_default();
    built["unit"] == row.unit
        && built["step"] == row.step
        && built["file"] == row.file
        && with == row.with
}

/// Whether `saved` (`failed.row`) still matches `row`, including its effective age.
fn of_failed_row(saved: &Value, row: &Row) -> bool {
    of_row(saved, row) && saved["max_age_hours"] == row.max_age_hours
}

#[derive(Debug, PartialEq)]
enum Next {
    Rest,
    /// Say that the tip is still this one.
    Renew,
    Build,
}

/// What a builder on `host` does for a row, with the program's document `doc` and main at
/// `tip`. `bytes`: it has those of `kept`. `again`: a failure at the same tip is tried again.
fn next(
    (host, now): (&str, Time),
    row: &Row,
    doc: &Value,
    tip: &str,
    bytes: bool,
    again: bool,
) -> Next {
    let kept = &doc["kept"];
    if kept["main_sha"] == tip && of_row(kept, row) {
        if kept["host"] == host {
            if bytes {
                return Next::Renew;
            }
        } else if stamp(&kept["current_at"]).is_some_and(|at| now < at + hours(row) / 2) {
            return Next::Rest;
        }
    }
    let trying = &doc["trying"];
    // One of this host's own is under way in this process, or a former one left it.
    if trying["host"] != host && stamp(&trying["until"]).is_some_and(|until| now < until) {
        return Next::Rest;
    }
    let failed = &doc["failed"];
    // One without its row is of an older builder.
    let corrected = failed["row"].is_object() && !of_failed_row(&failed["row"], row);
    if failed["main_sha"] == tip && !again && !corrected {
        return Next::Rest;
    }
    Next::Build
}

fn remove(v: &mut Value, field: &str) -> bool {
    v.as_object_mut().is_some_and(|v| v.remove(field).is_some())
}

/// Ends the build whose waiter is gone.
struct End(Cancel, Option<crate::exec::BuildStop>);

impl Drop for End {
    fn drop(&mut self) {
        if let Some(stop) = self.1.take() {
            stop.kill.cancel();
            stop.stop.cancel();
        }
        self.0.cancel();
    }
}

/// Releases `<root>/live/<id>` once the blocking program build exits.
struct LiveHold(Arc<crate::live::Live>, String);

impl Drop for LiveHold {
    fn drop(&mut self) {
        self.0.release(&self.1);
    }
}

/// Clears `Programs::building` when `make_program` leaves its build section.
struct Building<'a>(&'a Programs);

impl Drop for Building<'_> {
    fn drop(&mut self) {
        *self.0.building.lock().unwrap() = None;
    }
}

impl Worker {
    #[cfg(test)]
    pub(super) fn with_programs(mut self, maker: Arc<dyn Maker>) -> Self {
        self.programs = Arc::new(Programs::new(maker));
        self
    }

    /// A landing of `repo` came. Each builder gets its event, and it only says when to look:
    /// the commit that it names goes nowhere.
    pub(super) fn landed_programs(&self, repo: &str) {
        if self.programs.repos.lock().unwrap().contains(repo) {
            self.ask_look(repo);
        }
    }

    fn ask_look(&self, repo: &str) {
        self.programs.asked.lock().unwrap().insert(repo.into());
        self.programs.look.notify_one();
    }

    /// Keep the programs of this builder's platform for ever.
    pub(super) async fn follow_programs(&self, h: &Bus) {
        // No turn runs anywhere else.
        if !matches!(
            self.lane.platform().as_str(),
            "linux-x86_64" | "linux-arm64" | "macos-x86_64" | "macos-arm64"
        ) {
            return std::future::pending().await;
        }
        tokio::select! {
            () = self.look_at_main(h.as_ref()) => {}
            () = self.build_programs(h) => {}
        }
    }

    async fn look_at_main(&self, h: &dyn Hub) {
        let clock = h.clock();
        let waits = &self.lane.cfg.waits;
        let mut looks = Looks::default();
        let mut watch: Option<Revisions> = None;
        loop {
            if watch.is_none() {
                match h.doc_watch(RULES).await {
                    Ok(rules) => watch = Some(rules),
                    Err(error) => {
                        tracing::warn!(%error, "following the programs of turns needs retry");
                    }
                }
            }
            let known = self.look_at_programs(h, &mut looks).await;
            if let Err(error) = &known {
                tracing::warn!(%error, "looking at the programs of turns needs retry");
            }
            // The hub did not answer: until it does, no row can be looked at.
            let retry = known.is_err() || watch.is_none();
            let paused_from = clock.now();
            let due = if retry { Time::MAX_UTC } else { looks.due() };
            loop {
                let rules = async {
                    match &mut watch {
                        Some(rules) => rules.next().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = self.programs.look.notified() => break,
                    () = clock.until(due) => break,
                    () = waits.pause_since(clock.as_ref(), paused_from, |w| w.rules_retry),
                        if retry => break,
                    doc = rules => match doc {
                        // Most changes of the rules are of other sections.
                        Some(Ok(doc)) if doc.value["turn_programs"] == looks.section => {}
                        Some(Ok(_)) => break,
                        _ => {
                            watch = None;
                            break;
                        }
                    },
                }
            }
        }
    }

    /// Look at main of each repository with programs: say that a program is still of the tip,
    /// note what is to be built and remove what no row or no commit of main stands for any
    /// more. An error is the hub's. That of a repository delays only its own next look.
    async fn look_at_programs(&self, h: &dyn Hub, looks: &mut Looks) -> Result<()> {
        let rules = h.doc_get(RULES).await?;
        let section = rules.as_ref().map(|rules| &rules.value["turn_programs"]);
        let section = section.cloned().unwrap_or_default();
        if section != looks.section {
            looks.section = section;
            looks.late.clear();
        }
        let rows = rows(rules.as_ref());
        *self.programs.repos.lock().unwrap() = rows.keys().cloned().collect();
        let platform = self.lane.platform();
        let mut docs: BTreeMap<Program, Doc> = BTreeMap::new();
        for doc in h.doc_list(PROGRAMS, 16).await? {
            let v = &doc.value;
            if v["platform"] == platform
                && let (Some(repo), Some(name)) = (v["repo"].as_str(), v["name"].as_str())
            {
                docs.insert((repo.into(), name.into()), doc);
            }
        }
        let repos: BTreeSet<_> = rows
            .keys()
            .chain(docs.keys().map(|(repo, _)| repo))
            .cloned()
            .collect();
        looks.rows.retain(|(repo, name), _| match rows.get(repo) {
            Some(Ok(rows)) => rows.iter().any(|row| row.name == *name),
            other => other.is_some(),
        });
        looks.late.retain(|repo, _| repos.contains(repo));
        let none = Ok(Vec::new());
        for repo in &repos {
            let now = h.clock().now();
            let asked = self.programs.asked.lock().unwrap().remove(repo);
            if !asked && looks.late.get(repo).is_some_and(|(_, at)| now < *at) {
                continue;
            }
            let rows = match rows.get(repo).unwrap_or(&none) {
                Ok(rows) => rows,
                Err(why) => {
                    tracing::warn!(%repo, %why, "turn_programs cannot be taken");
                    let of_repo = looks.rows.iter_mut().filter(|((of, _), _)| of == repo);
                    of_repo.for_each(|(_, (_, at))| *at = now);
                    looks.late.remove(repo);
                    continue;
                }
            };
            let done = self.look_at_repo(h, repo, rows, &docs, &mut looks.rows);
            match done.await {
                Ok(()) => drop(looks.late.remove(repo)),
                Err(error) => {
                    tracing::warn!(%repo, %error, "cannot look at the programs of landed main");
                    looks.failed(repo, rows, h.clock().now(), self.look_retry()?);
                }
            }
        }
        looks.unswept = match self.sweep_programs(h, &platform).await? {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(%error, "cannot remove all that no program needs");
                let now = h.clock().now();
                Some(later(looks.unswept.as_ref(), now, self.look_retry()?))
            }
        };
        Ok(())
    }

    fn look_retry(&self) -> Result<chrono::Duration> {
        let retry = self.lane.cfg.waits.get().rules_retry;
        Ok(chrono::Duration::from_std(retry)?)
    }

    async fn look_at_repo(
        &self,
        h: &dyn Hub,
        repo: &str,
        rows: &[Row],
        docs: &BTreeMap<Program, Doc>,
        looked: &mut BTreeMap<Program, (Row, Time)>,
    ) -> Result<()> {
        let now = h.clock().now();
        let host = self.lane.cfg.host.clone();
        let of_repo = docs.iter().filter(|((of, _), _)| of == repo);
        for (program, doc) in of_repo.clone() {
            if !rows.iter().any(|row| row.name == program.1) {
                self.forget_program(h, program, doc.clone(), now).await?;
            }
        }
        self.programs
            .due
            .lock()
            .unwrap()
            .retain(|((of, _), due)| of != repo || rows.contains(&due.row));
        if rows.is_empty() {
            return Ok(());
        }
        let commits = of_repo
            .filter_map(|(_, doc)| doc.value["kept"]["main_sha"].as_str().map(str::to_owned))
            .collect();
        let seen = self.see_main(repo, commits, rows.to_vec()).await?;
        for row in rows {
            let program = (repo.to_owned(), row.name.clone());
            // A new or changed row, and then each quarter of its age.
            let again = looked
                .get(&program)
                .is_some_and(|(was, at)| was != row || now >= *at + hours(row) / 4);
            let first = !looked.contains_key(&program);
            let mut doc = docs.get(&program).cloned();
            if let Some(d) = &mut doc
                && let Some(commit) = d.value["kept"]["main_sha"].as_str()
                && !seen.landed.contains_key(commit)
            {
                tracing::warn!(%repo, name = %row.name, "its commit is no longer in main");
                remove(&mut d.value, "kept");
                d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
            }
            if seen
                .elsewhere
                .contains(&(row.unit.clone(), row.step.clone()))
            {
                looked.insert(program, (row.clone(), now));
                continue;
            }
            let value = doc.as_ref().map(|d| d.value.clone()).unwrap_or_default();
            let bytes = self.has_program(repo, &row.name, &value["kept"]).await?;
            let under_way = {
                let building = self.programs.building.lock().unwrap();
                building.as_ref() == Some(&(program.clone(), row.clone(), seen.tip.clone()))
            };
            match next((&host, now), row, &value, &seen.tip, bytes, again) {
                Next::Build if !under_way => {
                    let mut due = self.programs.due.lock().unwrap();
                    let row = row.clone();
                    match due.iter_mut().find(|(of, _)| *of == program) {
                        Some((_, was)) => {
                            let again = again || was.again;
                            *was = Due { row, again };
                        }
                        None => due.push_back((program.clone(), Due { row, again })),
                    }
                    self.programs.added.notify_one();
                }
                Next::Renew => {
                    let mut d = doc.context("a kept program has a document")?;
                    d.value["kept"]["current_at"] = utc_stamp(now).into();
                    match h.doc_update(&d.name, d.value, d.revision).await {
                        // Its build has just ended.
                        Ok(_) | Err(HubError::Conflict { .. }) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                _ => {}
            }
            if again || first {
                looked.insert(program, (row.clone(), now));
            }
        }
        Ok(())
    }

    /// The row of `doc` is gone: so is its program. A build that runs keeps its claim, and
    /// finds no row when it ends.
    async fn forget_program(
        &self,
        h: &dyn Hub,
        program: &Program,
        mut doc: Doc,
        now: Time,
    ) -> Result<()> {
        // The look's rules can be older than `doc`, which another builder may have written for
        // a row added since. These are newer, and a later write fails the revision below.
        let rules = h.doc_get(RULES).await?;
        let gone = match rows(rules.as_ref()).remove(&program.0) {
            Some(Ok(rows)) => !rows.iter().any(|row| row.name == program.1),
            Some(Err(_)) => false,
            None => true,
        };
        if !gone {
            // The watch of the rules asks for the next look.
            return Ok(());
        }
        let v = &mut doc.value;
        let changed = remove(v, "kept") | remove(v, "failed");
        let trying = &v["trying"];
        let runs = if trying["host"] == self.lane.cfg.host {
            let building = self.programs.building.lock().unwrap();
            building.as_ref().is_some_and(|(of, ..)| of == program)
        } else {
            stamp(&trying["until"]).is_some_and(|until| now < until)
        };
        if !runs {
            return Ok(h.doc_delete(&doc.name, doc.revision).await?);
        }
        if changed {
            h.doc_update(&doc.name, doc.value, doc.revision).await?;
        }
        Ok(())
    }

    /// Fetch main of `repo` and look at it.
    async fn see_main(&self, repo: &str, commits: Vec<String>, rows: Vec<Row>) -> Result<Seen> {
        let _one = self.programs.main.lock().await;
        let (maker, repo) = (self.programs.maker.clone(), repo.to_owned());
        self.on_checkout(move || maker.look(&repo, &commits, &rows))
            .await
    }

    /// Whether this host is that of `kept`, and has its bytes.
    async fn has_program(&self, repo: &str, name: &str, kept: &Value) -> Result<bool> {
        if kept["host"] != self.lane.cfg.host {
            return Ok(false);
        }
        let store = Store::new(&self.lane.cfg.root);
        let of = program_key(repo, &self.lane.platform(), name)?;
        let digest = field(kept, "digest")?.to_owned();
        Ok(tokio::task::spawn_blocking(move || store.has(&of, &digest)).await?)
    }

    /// Remove the bytes of this builder that no document names. The outer error is the hub's.
    async fn sweep_programs(&self, h: &dyn Hub, platform: &str) -> Result<Result<()>> {
        let _store = self.programs.store.lock().await;
        let mut named = BTreeMap::new();
        for doc in h.doc_list(PROGRAMS, 16).await? {
            let v = &doc.value;
            if v["platform"] == platform {
                let of = doc.name.strip_prefix(PROGRAMS).unwrap_or(&doc.name);
                let here = v["kept"]["host"] == self.lane.cfg.host;
                let digest = v["kept"]["digest"].as_str().filter(|_| here);
                named.insert(of.to_owned(), digest.map(str::to_owned));
            }
        }
        let store = Store::new(&self.lane.cfg.root);
        Ok(self.on_checkout(move || store.sweep(&named)).await)
    }

    /// Wait until any running program build has stopped and cleared its claim.
    pub(crate) async fn programs_ended(&self) {
        drop(self.programs.working.lock().await);
    }

    /// Wait until this builder may start a program build (`takes_over`), or until it stops.
    /// What it waits for is what one look found missing, and each watch is older than that
    /// look. So a change during the look ends the wait too.
    async fn wait_to_start_program(&self, h: &dyn Hub) -> Result<bool> {
        let host = &self.lane.cfg.host;
        let mut admits = self.admits.subscribe();
        let mut connection = self.lane.connection_changes();
        let mut refusal = self.lane.refusal_changes();
        let mut controls: Option<Revisions> = None;
        loop {
            let admitted = *admits.borrow_and_update();
            if let Some(connection) = &mut connection {
                drop(connection.borrow_and_update());
            }
            drop(refusal.borrow_and_update());
            let refuses = self.lane.refuses();
            let here = admitted && self.lane.available() && !refuses;
            if self.starts_none() || !self.leads(h).await? {
                return Ok(false);
            }
            let state = routing::control(h, host).await?;
            match state.as_str() {
                "active" if here => return Ok(true),
                "active" => {}
                "handover" | "retired" => return Ok(false),
                _ if controls.is_none() => {
                    // Look again: a document deleted before the watch began gives it nothing.
                    let control = format!("doc.builder.control.{host}");
                    controls = Some(h.doc_watch(&control).await?);
                    continue;
                }
                _ => {}
            }
            let controlled = async {
                let Some(updates) = &mut controls else {
                    return std::future::pending().await;
                };
                loop {
                    let row = updates.next().await.context("control stream ended")??;
                    // Without the document the builder is active.
                    if row.value["state"].as_str().unwrap_or("active") != state {
                        return anyhow::Ok(());
                    }
                }
            };
            let connected = async {
                let changed = match &mut connection {
                    Some(up) => up.changed().await.is_ok(),
                    None => false,
                };
                if !changed {
                    std::future::pending::<()>().await;
                }
            };
            // `Lane::refuses` also asks the executor, which can settle without a new look.
            let settled = async {
                if !refuses {
                    return std::future::pending().await;
                }
                let waits = &self.lane.cfg.waits;
                waits.pause(h.clock().as_ref(), |w| w.look_retry).await;
            };
            tokio::select! {
                () = self.none_starts() => return Ok(false),
                Ok(()) = admits.changed() => {}
                Ok(()) = refusal.changed() => {}
                () = connected => {}
                controlled = controlled => controlled?,
                () = settled => {}
            }
        }
    }

    async fn build_programs(&self, h: &Bus) {
        loop {
            if self.programs.due.lock().unwrap().is_empty() {
                self.programs.added.notified().await;
                continue;
            }
            match self.wait_to_start_program(h.as_ref()).await {
                Ok(true) => {}
                Ok(false) => {
                    if self.starts_none() {
                        return std::future::pending().await;
                    }
                    self.result_pause(h.as_ref()).await;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot check whether a program build may start");
                    self.result_pause(h.as_ref()).await;
                    continue;
                }
            }
            let next = self.programs.due.lock().unwrap().pop_front();
            let Some((program, due)) = next else {
                continue;
            };
            let (repo, name) = (program.0.clone(), program.1.clone());
            match self.make_program(h, program.clone(), due.clone()).await {
                Ok(true) => {}
                Ok(false) => {
                    let mut list = self.programs.due.lock().unwrap();
                    if !list.iter().any(|(of, _)| *of == program) {
                        list.push_front((program, due));
                    }
                }
                Err(error) => {
                    tracing::warn!(%repo, %name, %error, "a program of landed main needs another look");
                    self.result_pause(h.as_ref()).await;
                    self.ask_look(&repo);
                }
            }
            if self.starts_none() {
                return std::future::pending().await;
            }
        }
    }

    /// The row as the rules have it now.
    async fn program_row(&self, h: &dyn Hub, (repo, name): &Program) -> Result<Option<Row>> {
        let rules = h.doc_get(RULES).await?;
        let rows = rows(rules.as_ref()).remove(repo).and_then(Result::ok);
        Ok(rows.into_iter().flatten().find(|row| row.name == *name))
    }

    /// Wait for a place, claim the program and build the tip that main has then.
    /// `Ok(false)`: this builder cannot start builds now (drained, refusing, or not admitting).
    async fn make_program(&self, h: &Bus, program: Program, due: Due) -> Result<bool> {
        let hub = h.as_ref();
        if !self.takes_over(hub).await? {
            return Ok(false);
        }
        let (repo, name) = &program;
        let clock = h.clock();
        let id = crate::build::build_id_at(clock.now());
        // In the line it stands as the operator's build of main: after every other one.
        let r = json!({"id":id,"repo":repo,"unit":due.row.unit,"purpose":"main"});
        let cancel = Cancel::default();
        let (tree, place) = tokio::select! {
            both = self.slots.for_build(&r, &cancel) => both?,
            () = self.none_starts() => return Ok(true),
        };
        // The wait can have been long.
        if !self.takes_over(hub).await? {
            return Ok(false);
        }
        if self.program_row(hub, &program).await?.as_ref() != Some(&due.row) {
            return Ok(true);
        }
        let platform = self.lane.platform();
        let of = program_key(repo, &platform, name)?;
        let doc = format!("{PROGRAMS}{of}");
        let row = &due.row;
        let host = self.lane.cfg.host.as_str();
        let seen = self.see_main(repo, Vec::new(), vec![row.clone()]).await?;
        if !seen.elsewhere.is_empty() {
            // Main has left this platform out since the look.
            return Ok(true);
        }
        let seen_at = clock.now();
        let limit = match self.lane.cfg.waits.get().build_limit {
            Duration::ZERO => LIMIT,
            limit => limit,
        };
        let until = clock.now() + chrono::Duration::from_std(limit)?;
        let trying = json!({"main_sha":seen.tip,"host":host,"until":utc_stamp(until)});
        let _working = self.programs.working.lock().await;
        loop {
            if !self.takes_over(hub).await? {
                return Ok(false);
            }
            let old = hub.doc_get(&doc).await?;
            let mut v = match &old {
                Some(old) => old.value.clone(),
                None => json!({"repo":repo,"platform":platform,"name":name}),
            };
            let bytes = self.has_program(repo, name, &v["kept"]).await?;
            let now = clock.now();
            if next((host, now), row, &v, &seen.tip, bytes, due.again) != Next::Build {
                return Ok(true);
            }
            v["trying"] = trying.clone();
            let wrote = match old {
                Some(old) => hub.doc_update(&doc, v, old.revision).await,
                None => hub.doc_create(&doc, v).await,
            };
            match wrote {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let ask = Ask {
            id: id.clone(),
            repo: repo.clone(),
            main_sha: seen.tip.clone(),
            row: row.clone(),
        };
        let under_way = (program.clone(), row.clone(), seen.tip.clone());
        *self.programs.building.lock().unwrap() = Some(under_way);
        let _building = Building(&self.programs);
        let held = (tree, place);
        let built = self.run_program(h, (&r, held), ask, (&cancel, until)).await;
        let error = match built {
            Ok(Some(built)) => self
                .keep_program(hub, &program, (&trying, seen_at), row, built)
                .await
                .err(),
            // A stop: the next builder of the platform starts anew.
            Ok(None) => None,
            Err(error) => Some(error),
        };
        // Without an effect once the program is kept.
        self.end_program(hub, (&id, &program, row), &trying, error.as_ref())
            .await?;
        Ok(true)
    }

    /// Run the build on a thread of its own. `None`: this builder stops. The place on the host
    /// that is `held` is given back then, as the document can have to wait for the hub.
    async fn run_program(
        &self,
        h: &Bus,
        (r, held): (&Value, (Option<queue::Hold>, queue::Hold)),
        ask: Ask,
        (cancel, until): (&Cancel, Time),
    ) -> Result<Option<Built>> {
        if self.starts_none() {
            return Ok(None);
        }
        let stop = crate::exec::BuildStop::default();
        let mut end = End(cancel.clone(), Some(stop.clone()));
        let writing = self.writing(r)?;
        ensure!(
            self.live
                .take(&ask.id)
                .context("cannot hold the program build")?,
            "another process of this host runs this build"
        );
        let live_hold = LiveHold(self.live.clone(), ask.id.clone());
        let (maker, ends) = (self.programs.maker.clone(), cancel.clone());
        let work = self.blocking(writing, move || {
            let _live_hold = live_hold;
            maker.build(&ask, &ends)
        });
        let mut work = std::pin::pin!(crate::exec::BUILD_STOP.scope(stop, work));
        let clock = h.clock();
        let stopping = tokio::select! {
            built = &mut work => {
                end.1 = None;
                return built?.map(Some);
            }
            () = clock.until(until) => false,
            () = self.none_starts() => true,
        };
        // `end` keeps its own until the thread is over: where this waiter is dropped before,
        // as at a second stop, the kill does not wait for the grace.
        if let Some(stop) = end.1.clone() {
            self.stop_writer(h.as_ref(), stop);
        }
        cancel.request_stop();
        // As after the limit of any build. No other program starts beside its last command.
        drop(held);
        if !stopping {
            tokio::select! {
                _ = &mut work => {
                    end.1 = None;
                    bail!("the build took too long");
                }
                () = self.none_starts() => {}
            }
        }
        let _ = work.await;
        end.1 = None;
        Ok(None)
    }

    /// Name the program that was built, if its commit still is in main, is not older there
    /// than that of the last one, and the row is still the same.
    async fn keep_program(
        &self,
        h: &dyn Hub,
        program: &Program,
        (trying, seen_at): (&Value, Time),
        row: &Row,
        built: Built,
    ) -> Result<()> {
        let (repo, name) = program;
        let of = program_key(repo, &self.lane.platform(), name)?;
        let doc = format!("{PROGRAMS}{of}");
        let built_at = h.clock().now();
        let tip = field(trying, "main_sha")?;
        // Before the document names it, and gone with the next sweep if that never does.
        let _store = self.programs.store.lock().await;
        let store = Store::new(&self.lane.cfg.root);
        let to = of.clone();
        let built = self
            .on_checkout(move || store.keep(&to, &built).map(|()| built))
            .await?;
        // Set before the write: that can take effect although its answer is lost.
        let looks = AtomicBool::new(false);
        let kept = self.insist(h, &of, || async {
            loop {
                let Some(mut d) = h.doc_get(&doc).await? else {
                    return Ok(());
                };
                if d.value["trying"] != *trying {
                    // Another builder took over, or this was written before.
                    return Ok(());
                }
                let last = d.value["kept"]["main_sha"].as_str().map(str::to_owned);
                let commits = [Some(tip.to_owned()), last.clone()];
                let seen = self
                    .see_main(repo, commits.into_iter().flatten().collect(), Vec::new())
                    .await?;
                let now = h.clock().now();
                let behind = seen.landed.get(tip);
                let older = last
                    .and_then(|last| seen.landed.get(&last))
                    .zip(behind)
                    .is_some_and(|(last, own)| own > last);
                let same = self.program_row(h, program).await?.as_ref() == Some(row);
                let v = &mut d.value;
                remove(v, "trying");
                if behind.is_some() && !older && same {
                    remove(v, "failed");
                    let current = if seen.tip == tip { now } else { seen_at };
                    v["kept"] = json!({"main_sha":tip,"tree":built.tree,
                        "recipe_rev":built.recipe_rev,"unit":row.unit,"step":row.step,
                        "file":row.file,"host":self.lane.cfg.host,
                        "built_at":utc_stamp(built_at),"current_at":utc_stamp(current),
                        "size":built.size,"digest":built.digest});
                    if !row.with.is_empty() {
                        v["kept"]["with"] = json!(row.with);
                    }
                } else {
                    tracing::warn!(%repo, %name, %tip, "main or the row has left the build behind");
                }
                let current = d.value["kept"]["main_sha"] == seen.tip && same;
                looks.store(!current, SeqCst);
                match h.doc_update(&doc, d.value, d.revision).await {
                    Ok(_) => return Ok(()),
                    Err(HubError::Conflict { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        });
        let kept = kept.await;
        // No event need have come for what this has seen.
        if looks.into_inner() {
            self.ask_look(repo);
        }
        kept
    }

    /// The build of the claim `trying` gave no program, for `error`. Without one it was
    /// stopped, which says nothing of the commit. `kept` stays. Nor does a failure count once
    /// the row is another one or gone: then a look settles what is left.
    async fn end_program(
        &self,
        h: &dyn Hub,
        (id, program, row): (&str, &Program, &Row),
        trying: &Value,
        error: Option<&anyhow::Error>,
    ) -> Result<()> {
        let (repo, name) = program;
        let of = program_key(repo, &self.lane.platform(), name)?;
        let doc = &format!("{PROGRAMS}{of}");
        if let Some(error) = error {
            tracing::warn!(%id, %doc, %error, "a program of landed main was not built");
        }
        // As in `keep_program`. After a failure main can have gone on without an event.
        let looks = AtomicBool::new(error.is_some());
        let ended = self.insist(h, id, || async {
            loop {
                let Some(mut d) = h.doc_get(doc).await? else {
                    return Ok(());
                };
                if d.value["trying"] != *trying {
                    return Ok(());
                }
                remove(&mut d.value, "trying");
                let same = self.program_row(h, program).await?.as_ref() == Some(row);
                if let Some(error) = error.filter(|_| same) {
                    let reason = crate::redact::single_line(&error.to_string(), REASON);
                    let reason = Some(reason).filter(|r| !r.trim().is_empty());
                    d.value["failed"] = json!({"main_sha":trying["main_sha"],
                        "host":trying["host"],"at":utc_stamp(h.clock().now()),
                        "row":{"unit":row.unit,"step":row.step,"file":row.file,
                            "with":row.with,"max_age_hours":row.max_age_hours},
                        "reason":reason.as_deref().unwrap_or("the build failed")});
                }
                looks.fetch_or(!same, SeqCst);
                match h.doc_update(doc, d.value, d.revision).await {
                    Ok(_) => return Ok(()),
                    Err(HubError::Conflict { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        });
        let ended = ended.await;
        if looks.into_inner() {
            self.ask_look(repo);
        }
        ended
    }

    /// A piece of the tar that the document names now, and of no other file.
    pub(super) async fn read_program(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let b = &m.body;
        let (repo, name) = (field(b, "repo")?, field(b, "name")?);
        let of = program_key(repo, field(b, "platform")?, name)?;
        let doc = h.doc_get(&format!("{PROGRAMS}{of}")).await?;
        let kept = doc.map(|d| d.value["kept"].clone()).unwrap_or_default();
        if kept["host"] != self.lane.cfg.host
            || ["main_sha", "digest"].iter().any(|k| kept[*k] != b[*k])
        {
            return Ok(Reply::refused(CHANGED));
        }
        let path = Store::new(&self.lane.cfg.root).path(&of, field(&kept, "digest")?)?;
        let size = kept["size"].clone();
        let bytes = field(b, "bytes")?.to_owned();
        // As a piece of an artifact (log.rs).
        let limit = match b["large"] == true {
            true => 756 << 10,
            false => crate::pieces::MAX,
        };
        let read = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(path)?;
            ensure!(file.metadata()?.len() == size, "not its size");
            let mut piece = crate::pieces::reply(file, Some(&bytes), None, limit)?;
            piece["size"] = size;
            Ok(piece)
        });
        match read.await? {
            Ok(piece) => Ok(Reply::value(piece)),
            Err(error) => {
                tracing::warn!(%of, %error, "the bytes of a program are lost");
                // The next look builds the tip again.
                self.ask_look(repo);
                Ok(Reply::refused("this builder has lost the program"))
            }
        }
    }
}

#[cfg(test)]
mod tests;

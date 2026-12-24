//! The deputy's seat (design/v3/9-chat.md, "The deputy"; hgl-ai#3959): the control seat
//! that answers the owner. It is of the section `deputy` of the rules, not of a row. It has
//! one turn at a time over all threads and no topic. Each turn has a binding of its own,
//! from the menu, and a session of its own, which its adaptor forgets after it.
use super::*;
use bindings::list;

pub(super) const ROLE: &str = "deputy";

/// Which account the coordinator gives work, and why not and until when.
const ACCOUNTS: &str = "doc.coordinator.accounts";

pub(super) fn is(cfg: &SeatConfig) -> bool {
    cfg.role == ROLE
}

/// The seat of the rules' section, where it is of `host`. A fault in the section holds no
/// other seat. While no turn runs the seat shows the binding of the menu's default.
pub(super) fn config(rules: &Value, host: &str) -> Option<SeatConfig> {
    let section = rules.get("deputy")?;
    if section["host"] != host {
        return None;
    }
    let name = section["name"].as_str().unwrap_or(ROLE);
    if !kit::hub::is_seat(name) || list(rules, "seat").iter().any(|row| row["name"] == name) {
        tracing::warn!("the deputy is not served: {name} is no name for it");
        return None;
    }
    let bare = SeatConfig {
        name: name.into(),
        role: ROLE.into(),
        binding: json!({"host":host}),
        text: String::new(),
    };
    let default = section["default"].as_str().unwrap_or_default();
    let mut shown = bindings_of(&bare, rules, default).into_iter().flatten();
    Some(shown.next().unwrap_or(bare))
}

/// The bindings of a row of the menu, one for each account in its order. An account that
/// the rules cannot bind has the reason.
fn bindings_of(cfg: &SeatConfig, rules: &Value, row: &str) -> Vec<Result<SeatConfig, String>> {
    let offer = &rules["deputy"]["models"][row];
    let model = offer["model"].as_str().unwrap_or_default();
    let host = &cfg.binding["host"];
    let bind = |account: &Value| {
        let account = account.as_str().unwrap_or_default();
        let login = &rules["accounts"][account];
        let Some(family) = rules["models"][model]["family"].as_str() else {
            return Err(format!("the rules give the model {model} no family"));
        };
        if login["host"] != *host {
            return Err(format!("login {account}: not of the deputy's host"));
        }
        let mut binding = json!({"index":0,"host":host,"runtime":login["runtime"],
            "family":family,"model":model,"account":account});
        if let Some(effort) = offer.get("effort") {
            binding["effort"] = effort.clone();
        }
        Ok(SeatConfig {
            binding,
            ..cfg.clone()
        })
    };
    list(offer, "accounts").iter().map(bind).collect()
}

/// The row of the menu that a note names, else the default: the menu can have lost the row
/// since the owner chose it.
fn row_of(rules: &Value, msg: &Message) -> String {
    let section = &rules["deputy"];
    let named = msg.body["model"].as_str();
    named
        .filter(|row| section["models"].get(row).is_some())
        .or(section["default"].as_str())
        .unwrap_or_default()
        .into()
}

/// The thread that a note's words are in.
fn thread_of(msg: &Message) -> Option<&str> {
    let asked = msg.env.about.as_ref().and_then(|a| a.ask.as_deref());
    let thread = msg.body["thread"].as_str().or(asked)?;
    note_send::is_thread(thread, &json!("message")).then_some(thread)
}

/// Why no turn may start under one account now.
struct Block {
    /// None: its first reading is still out.
    why: Option<String>,
    until: Option<String>,
    spent: bool,
}

/// What the coordinator's document says of the account and model of `binding`. Only a spent
/// allowance and a sign-in count: a full or missing place is a worker's, and the holds and
/// the age of a reading are looked at here. A cause whose end has passed is over.
fn stated(accounts: &Value, binding: &Value, now: Time) -> Option<Block> {
    let name = binding["account"].as_str()?;
    let account = &accounts["accounts"][name];
    let whole = account["cause"] == "signed-out"
        || (account["cause"] == "spent" && account["scope"] == "all");
    let said = match account["models"].get(binding["model"].as_str()?) {
        Some(said) => said,
        // No worker gets this model here. What is of the whole login holds all the same.
        None if whole => account,
        None => return None,
    };
    let cause = match said["cause"].as_str()? {
        "spent" => "its allowance is spent",
        "stop" => "its use is at the stop of the rules",
        "signed-out" => "not signed in",
        _ => return None,
    };
    let until = said["until"].as_str().map(str::to_owned);
    // Stamps of one form are in the order of their times.
    if until.as_ref().is_some_and(|at| *at <= utc_stamp(now)) {
        return None;
    }
    let detail = said["detail"].as_str().unwrap_or(cause);
    Some(Block {
        why: Some(format!("login {name}: {detail}")),
        until,
        spent: said["cause"] != "signed-out",
    })
}

fn blocked(state: &RunState, cfg: &SeatConfig, accounts: &Value, now: Time) -> Option<Block> {
    // Its note is of no task: a hold on one holds no answer to the owner.
    if let Some(hold) = state.holding(cfg, &Value::Null) {
        return Some(Block {
            why: Some(format!("held by hold {} ({})", hold.id, hold.reason)),
            until: hold.until.clone(),
            spent: false,
        });
    }
    if let Some(block) = stated(accounts, &cfg.binding, now) {
        return Some(block);
    }
    let (why, spent) = match state.barred(cfg, &Value::Null, now)? {
        accounts::Bar::Unread => (None, false),
        accounts::Bar::Spent(why) => (Some(why), true),
        accounts::Bar::Not(why) => (Some(why), false),
    };
    let login = cfg.binding["account"].as_str().unwrap_or_default();
    let resets = state.logins.resets(login, &cfg.binding["model"], now);
    Some(Block {
        why,
        until: resets.filter(|_| spent).map(utc_stamp),
        spent,
    })
}

/// What a row of the menu has for a note now.
#[derive(Clone, Default)]
pub(super) struct Offer {
    /// The first free account's binding. Where none is free, the one that the operator's
    /// `deliver` starts a note under.
    pub cfg: Option<SeatConfig>,
    pub free: bool,
    why: Option<String>,
    until: Option<String>,
    spent: bool,
}

fn offer(state: &RunState, cfg: &SeatConfig, row: &str, accounts: &Value, now: Time) -> Offer {
    let mut found = Offer {
        spent: true,
        ..Default::default()
    };
    let mut whys: Vec<String> = Vec::new();
    for bound in bindings_of(cfg, &state.rules, row) {
        let block = match bound {
            Err(why) => Block {
                why: Some(why),
                until: None,
                spent: false,
            },
            Ok(cfg) => {
                let Some(block) = blocked(state, &cfg, accounts, now) else {
                    return Offer {
                        cfg: Some(cfg),
                        free: true,
                        ..Default::default()
                    };
                };
                if found.cfg.is_none() {
                    found.cfg = Some(cfg);
                }
                block
            }
        };
        let Some(why) = block.why else {
            // The first account that can run it is not known before its reading.
            return Offer {
                cfg: found.cfg,
                ..Default::default()
            };
        };
        if !whys.contains(&why) {
            whys.push(why);
        }
        found.spent &= block.spent;
        found.until = match (found.until, block.until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    if whys.is_empty() {
        found.spent = false;
        whys.push(format!("the menu has no account for {row:?}"));
    }
    found.why = Some(whys.join("; "));
    found
}

/// The notes of one row of the menu that wait for an account.
struct Wait {
    row: String,
    notes: Vec<String>,
    why: String,
    until: Option<String>,
    spent: bool,
}

impl Wait {
    fn stated(&self) -> Value {
        let mut value = json!({"model":self.row,"notes":self.notes,"for":self.why});
        if let Some(until) = &self.until {
            value["until"] = json!(until);
        }
        value
    }
}

/// What the deputy's seat keeps beside a control seat's own state.
#[derive(Default)]
pub(super) struct Desk {
    /// The binding of the turn that runs.
    pub running: Option<Value>,
    /// What each note that waits here can have now, by its id.
    offers: BTreeMap<String, Offer>,
    waits: Vec<Wait>,
    /// The adaptor forgets the sessions of the turns before. No turn starts meanwhile:
    /// it could have the same session.
    pub forgetting: bool,
    /// It could not. It is asked again at the next beat or after the next turn.
    failed: bool,
}

impl Desk {
    pub fn offer(&self, note: &str) -> Offer {
        self.offers.get(note).cloned().unwrap_or_default()
    }

    /// Why the note waits, for health.
    pub fn why(&self, note: &str) -> Option<String> {
        let has = |wait: &&Wait| wait.notes.iter().any(|id| id == note);
        self.waits.iter().find(has).map(|wait| wait.why.clone())
    }

    /// The state of the seat with no turn, and what its event says of why.
    pub fn status(
        &self,
        state: &RunState,
        cfg: &SeatConfig,
        queued: usize,
    ) -> (&'static str, Option<Value>) {
        // A hold on an account holds only the notes that have no other.
        let bare = SeatConfig {
            binding: json!({"host":cfg.binding["host"]}),
            ..cfg.clone()
        };
        if let Some(hold) = state.holding(&bare, &Value::Null) {
            let held = json!({"id":hold.id,"rules":state.revision,"reason":hold.reason,
                "queued":queued});
            return ("held", Some(held));
        }
        match self.waits.first() {
            None => ("idle", None),
            Some(_) if self.waits.iter().all(|wait| wait.spent) => ("limited", None),
            Some(wait) => ("held", Some(json!({"reason":wait.why,"queued":queued}))),
        }
    }

    pub fn started(&mut self, binding: &Value) {
        self.running = Some(binding.clone());
        self.failed = false;
    }

    pub fn rested(&mut self) {
        self.failed = false;
    }

    pub fn forgot(&mut self, name: &str, done: Result<()>) {
        self.forgetting = false;
        if let Err(error) = done {
            tracing::warn!("a session of {name} is still to be forgotten: {error:#}");
            self.failed = true;
        }
    }
}

impl SeatRt {
    /// The topic of a note. The deputy opens none.
    pub(super) fn topic_of(&self, msg: &Message) -> Result<Option<String>> {
        if is(&self.cfg) {
            return Ok(None);
        }
        topics::name(&self.cfg.name, msg)
    }

    /// The seat with the binding of the turn that runs.
    pub(super) fn bound(&self) -> SeatConfig {
        let binding = self.desk.running.as_ref().unwrap_or(&self.cfg.binding);
        SeatConfig {
            binding: binding.clone(),
            ..self.cfg.clone()
        }
    }

    /// Look which notes have an account now, and state in the seat's document what the
    /// others wait for. A note that has none goes on under the choice of a later note of
    /// its thread, the newest first: the owner picked another model since.
    pub(super) async fn choose(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        let messages = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        let notes: Vec<_> = messages
            .filter(|msg| !self.known.stays(msg))
            .map(|msg| {
                let thread = thread_of(msg).map(str::to_owned);
                (msg.env.id.clone(), thread, row_of(&state.rules, msg))
            })
            .collect();
        let accounts = if notes.is_empty() {
            Value::Null
        } else {
            coordinated(bus).await?
        };
        let now = bus.hub.clock().now();
        let mut rows = BTreeMap::new();
        for (_, _, row) in &notes {
            rows.entry(row.as_str())
                .or_insert_with(|| offer(state, &self.cfg, row, &accounts, now));
        }
        let mut waits: BTreeMap<&str, Wait> = BTreeMap::new();
        let mut offers = BTreeMap::new();
        for (i, (id, thread, row)) in notes.iter().enumerate() {
            let own = &rows[row.as_str()];
            let mut later = notes[i + 1..].iter().rev();
            let other = later
                .find(|(_, of, row)| thread.is_some() && of == thread && rows[row.as_str()].free)
                .filter(|_| !own.free && own.why.is_some());
            if let Some((_, _, row)) = other {
                offers.insert(id.clone(), rows[row.as_str()].clone());
                continue;
            }
            offers.insert(id.clone(), own.clone());
            let Some(why) = own.why.as_ref().filter(|_| !own.free) else {
                continue;
            };
            let wait = waits.entry(row).or_insert_with(|| Wait {
                row: row.clone(),
                notes: Vec::new(),
                why: why.clone(),
                until: own.until.clone(),
                spent: own.spent,
            });
            wait.notes.push(id.clone());
        }
        self.desk.waits = waits.into_values().collect();
        self.desk.offers = offers;
        let stated: Vec<_> = self.desk.waits.iter().map(Wait::stated).collect();
        let mut doc = bus.record(&self.doc).await?;
        let mut next = doc.value.clone();
        let fields = next.as_object_mut().context("no seat")?;
        if stated.is_empty() {
            fields.remove("waits");
        } else {
            fields.insert("waits".into(), json!(stated));
        }
        if next != doc.value {
            doc.save(bus, next).await?;
        }
        Ok(())
    }

    /// Whether the note runs again: its first turn died and had published nothing.
    pub(super) async fn runs_again(&mut self, note: &str) -> bool {
        is(&self.cfg) && self.doc.lock().await.value["again"]["note"] == note
    }
}

/// The coordinator's document. Null where there is none that can be read: then the
/// bridge's own readings alone decide.
async fn coordinated(bus: &Bus) -> Result<Value> {
    let doc = bus.hub.doc_get(ACCOUNTS).await?;
    let read = doc.filter(|doc| {
        bus.check("doc.coordinator.accounts.v1", &doc.value)
            .inspect_err(|error| tracing::warn!("{ACCOUNTS} is left aside: {error:#}"))
            .is_ok()
    });
    Ok(read.map_or(Value::Null, |doc| doc.value))
}

/// Give the turn on `msg` the thread's record as it is now, and when the turn before began.
/// `value`: the seat's document. `again`: its row, where the note runs for the second time.
pub(super) async fn complete(
    bus: &Bus,
    job: &mut Job,
    msg: &Message,
    value: &Value,
    again: Option<&Value>,
) -> Result<()> {
    if let Some(thread) = thread_of(msg) {
        let name = format!("doc.owner.thread.{thread}");
        match bus.hub.doc_get(&name).await? {
            Some(doc) if bus.check("doc.owner.thread.v1", &doc.value).is_ok() => {
                job.request["owner_thread"] = json!({"revision":doc.revision.0,"record":doc.value});
            }
            Some(_) => tracing::warn!("{name} is not by its contract: the turn goes without it"),
            None => tracing::warn!("{name} is not there: the turn goes without it"),
        }
    }
    let since = match again {
        // The turn that died told nobody of what it was told.
        Some(row) => row.get("since"),
        None => list(value, "turns")
            .last()
            .and_then(|end| end["body"].get("started_at")),
    };
    if let Some(since) = since {
        job.request["since"] = since.clone();
        job.turn["since"] = since.clone();
    }
    if let Some(row) = again {
        job.turn["again"] = row.clone();
    }
    Ok(())
}

/// Note in the document's next value the session that the turn under `binding` will leave,
/// so that a restart forgets it too.
pub(super) fn leaves(next: &mut Value, binding: &Value) {
    let session = json!({"host":binding["host"],"account":binding["account"],
        "runtime":binding["runtime"]});
    let mut sessions = list(next, "sessions").to_vec();
    if !sessions.contains(&session) {
        sessions.push(session);
    }
    next["sessions"] = json!(sessions);
}

/// What follows a turn of the deputy that died.
pub(super) enum Died {
    /// It had published nothing: its note has one more turn, by this row.
    Again(Value),
    /// The note is over, unanswered. The statement of that.
    Over(Value),
}

/// Whether `turn` died by its result `out`, and what follows. One that a person ended did
/// not. `spoke` is in the turn before anything of it goes out.
pub(super) fn died(turn: &Value, out: &TurnOut) -> Result<Option<Died>> {
    let ended = out
        .ending
        .as_ref()
        .is_some_and(|e| e["kind"] == "controller-ended");
    if turn["start"]["role"] != ROLE || out.outcome == "clean" || ended {
        return Ok(None);
    }
    let spoke = turn["spoke"] == true;
    if !spoke && turn.get("again").is_none() {
        let mut row = json!({"note":turn["notes"][0],"turn":turn["id"]});
        if let Some(since) = turn.get("since") {
            row["since"] = since.clone();
        }
        return Ok(Some(Died::Again(row)));
    }
    let mut notice = completion::ended_notice(turn)?.context("no notice")?;
    notice["reason"] = json!(if spoke {
        "its turn died after it had published, so it does not run again: ask again"
    } else {
        "its turn died twice, so it does not run again: ask again"
    });
    Ok(Some(Died::Over(notice)))
}

/// Has the adaptors forget the sessions of a seat's ended turns.
struct Forget {
    bus: Bus,
    doc: Document,
    seat: Value,
    sessions: Vec<Value>,
    adaptors: BTreeMap<String, PathBuf>,
    limit: chrono::Duration,
}

impl Forget {
    async fn run(self) -> Result<()> {
        let mut left = Ok(());
        let mut gone = Vec::new();
        let clock = self.bus.hub.clock();
        for session in &self.sessions {
            let runtime = session["runtime"].as_str().context("no runtime")?;
            // A seat without a topic has no number, and roles names its session by 1.
            let request = json!({"account":session["account"],
                "binding":{"seat":self.seat,"number":1}});
            let done = tokio::select! {
                biased;
                done = chores::forget(&self.bus, &self.adaptors, runtime, &request) => done,
                () = clock.until(clock.now() + self.limit) => {
                    Err(anyhow::anyhow!("seat-{runtime} forget took too long (usage_limit_s)"))
                }
            };
            match done {
                Ok(()) => gone.push(session),
                Err(error) => left = Err(error),
            }
        }
        if !gone.is_empty() {
            let mut doc = self.bus.record(&self.doc).await?;
            let mut next = doc.value.clone();
            let mut kept = list(&next, "sessions").to_vec();
            kept.retain(|session| !gone.contains(&session));
            if kept.is_empty() {
                next.as_object_mut().context("no seat")?.remove("sessions");
            } else {
                next["sessions"] = json!(kept);
            }
            doc.save(&self.bus, next).await?;
        }
        left
    }
}

impl Bridge {
    /// Once a turn of the deputy is over, end its session before the next one starts.
    pub(super) async fn forget_sessions(&mut self) {
        let host = &self.opts.host;
        for (name, seat) in &mut self.seats {
            if !is(&seat.cfg)
                || seat.held.is_some()
                || seat.running.is_some()
                || seat.desk.forgetting
                || seat.desk.failed
            {
                continue;
            }
            let value = seat.doc.lock().await.value.clone();
            let here = |session: &&Value| session["host"] == host.as_str();
            let sessions: Vec<_> = list(&value, "sessions")
                .iter()
                .filter(here)
                .cloned()
                .collect();
            if sessions.is_empty() {
                continue;
            }
            seat.desk.forgetting = true;
            let forget = Forget {
                bus: self.bus.clone(),
                doc: seat.doc.clone(),
                seat: seat.cfg.seat(),
                sessions,
                adaptors: self.opts.adaptors.clone(),
                limit: chrono::Duration::seconds(self.state.tuning.usage_limit_s.into()),
            };
            let name = name.clone();
            self.chores.spawn(async move { (name, forget.run().await) });
        }
    }
}

#[cfg(test)]
mod tests;

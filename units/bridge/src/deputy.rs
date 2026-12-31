//! The deputy's seat (design/v3/9-chat.md, "The deputy"; hgl-ai#3959): the control seat
//! that answers the owner. It is of the section `deputy` of the rules, not of a row. It has
//! one turn at a time over all threads and no topic. Each turn has a binding of its own,
//! from the menu, and a session of its own, which its adaptor forgets after it.
use super::*;
use bindings::list;

pub(super) const ROLE: &str = "deputy";

/// Which account the coordinator gives work, and why not and until when.
const ACCOUNTS: &str = "doc.coordinator.accounts";

/// The notifier's note that an event wants the deputy (`wakes` in the rules).
pub(super) const WAKE: &str = "note.wake";

/// Whether the seat takes a note of this kind from its sender. A wake is the notifier's, to
/// the deputy alone.
pub(super) fn takes(cfg: &SeatConfig, msg: &Message) -> bool {
    msg.env.kind != WAKE || (is(cfg) && msg.env.sender == "notifier")
}

/// The same by the rules alone, for a note to the seat `to` that nobody here need serve.
pub(super) fn woken(rules: &Value, msg: &Message, to: &kit::hub::Seat) -> bool {
    let deputy = |to: &kit::hub::Seat| match to {
        kit::hub::Seat::Control { name } => name_in(rules) == Some(name.as_str()),
        _ => false,
    };
    msg.env.kind != WAKE || (deputy(to) && msg.env.sender == "notifier")
}

pub(super) fn is(cfg: &SeatConfig) -> bool {
    cfg.role == ROLE
}

/// The name of the deputy's seat, where the rules have one.
pub(super) fn name_in(rules: &Value) -> Option<&str> {
    let section = rules.get("deputy")?;
    Some(section["name"].as_str().unwrap_or(ROLE))
}

/// What the seat's document says that the note waits for ([`SeatRt::choose`]), and whether
/// that is a spent allowance alone.
pub(super) fn recorded(value: &Value, note: &str) -> Option<(String, bool)> {
    let names = |wait: &&Value| list(wait, "notes").iter().any(|id| id == note);
    let wait = list(value, "waits").iter().find(names)?;
    let why = wait["for"].as_str()?;
    let why = match wait["until"].as_str() {
        Some(until) => format!("{why}, until {until}"),
        None => why.into(),
    };
    Some((why, wait["spent"] == true))
}

/// The seat of the rules' section, where it is of `host`. A fault in the section holds no
/// other seat. While no turn runs the seat shows the binding of the menu's default.
pub(super) fn config(rules: &Value, host: &str) -> Option<SeatConfig> {
    let section = rules.get("deputy")?;
    if section["host"] != host {
        return None;
    }
    let name = name_in(rules)?;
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

/// The row of the menu that a note names, where the menu still has it.
fn named<'a>(rules: &Value, msg: &'a Message) -> Option<&'a str> {
    let row = msg.body["model"].as_str()?;
    rules["deputy"]["models"].get(row).map(|_| row)
}

/// The row of the menu for a note: the one that it names, else the default.
fn row_of(rules: &Value, msg: &Message) -> String {
    let default = || rules["deputy"]["default"].as_str().unwrap_or_default();
    named(rules, msg).unwrap_or_else(default).into()
}

/// The thread that a note's words are in.
pub(super) fn thread_of(msg: &Message) -> Option<&str> {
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

fn blocked(
    state: &RunState,
    cfg: &SeatConfig,
    accounts: &Value,
    now: Time,
) -> std::result::Result<Option<String>, Block> {
    // Its note is of no task: a hold on one holds no answer to the owner.
    if let Some(hold) = state.holding(cfg, &Value::Null) {
        return Err(Block {
            why: Some(format!("held by hold {} ({})", hold.id, hold.reason)),
            until: hold.until.clone(),
            spent: false,
        });
    }
    if let Some(block) = stated(accounts, &cfg.binding, now) {
        return Err(block);
    }
    let bar = match state.admit(cfg, &Value::Null, now) {
        Ok(account) => return Ok(account),
        Err(bar) => bar,
    };
    let (why, spent) = match bar {
        accounts::Bar::Unread => (None, false),
        accounts::Bar::Spent(why) => (Some(why), true),
        accounts::Bar::Not(why) => (Some(why), false),
    };
    let login = cfg.binding["account"].as_str().unwrap_or_default();
    let resets = state.logins.resets(login, &cfg.binding, &state.rules, now);
    Err(Block {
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
    /// The vendor account fingerprint from the login reading that admitted `cfg`.
    pub account: Option<String>,
    pub free: bool,
    why: Option<String>,
    until: Option<String>,
    spent: bool,
}

/// What a look at the accounts goes by.
struct Look<'a> {
    state: &'a RunState,
    /// The coordinator's document.
    accounts: Value,
    /// The accounts that still have a session of a turn before, by a failed `forget`. A
    /// turn there would be in that session, also one that a `deliver` starts.
    left: Vec<Value>,
    now: Time,
}

fn offer(look: &Look, cfg: &SeatConfig, row: &str) -> Offer {
    let mut found = Offer {
        spent: true,
        ..Default::default()
    };
    let mut whys: Vec<String> = Vec::new();
    for bound in bindings_of(cfg, &look.state.rules, row) {
        let block = match bound {
            Err(why) => Block {
                why: Some(why),
                until: None,
                spent: false,
            },
            Ok(cfg) if look.left.contains(&cfg.binding["account"]) => {
                let login = cfg.binding["account"].as_str().unwrap_or_default();
                Block {
                    why: Some(format!(
                        "login {login}: the last session is not forgotten yet"
                    )),
                    until: None,
                    spent: false,
                }
            }
            Ok(cfg) => {
                let block = match blocked(look.state, &cfg, &look.accounts, look.now) {
                    Ok(account) => {
                        return Offer {
                            cfg: Some(cfg),
                            account,
                            free: true,
                            ..Default::default()
                        };
                    }
                    Err(block) => block,
                };
                if found.cfg.is_none() {
                    found.account = look.state.logins.account(&cfg);
                    found.cfg = Some(cfg);
                }
                block
            }
        };
        let Some(why) = block.why else {
            // The first account that can run it is not known before its reading.
            return Offer {
                cfg: found.cfg,
                account: found.account,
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

/// A note that waits here, as [`SeatRt::choose`] looks at it.
struct Queued {
    id: String,
    thread: Option<String>,
    row: String,
    /// It names the row itself.
    picked: bool,
    /// Why no turn may start for it, whatever accounts there are.
    stuck: Option<&'static str>,
}

/// The notes of one row of the menu that wait for one cause.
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
        if self.spent {
            value["spent"] = json!(true);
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
    /// The cause of the first note that waits comes first.
    waits: Vec<Wait>,
    /// The adaptor forgets the sessions of the turns before. No turn starts meanwhile:
    /// it could have the same session.
    pub forgetting: bool,
    /// It could not. It is asked again at the next beat or after the next turn.
    failed: bool,
    /// The last try failed, so an account can still have a session of a turn before.
    stuck: bool,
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
            Some(wait) if wait.spent => ("limited", None),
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
        self.stuck = done.is_err();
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

    /// The seat with the binding of the turn that runs: a move or a changed row is of the
    /// next one.
    pub(super) fn bound(&self) -> SeatConfig {
        let binding = self.desk.running.as_ref().unwrap_or(&self.cfg.binding);
        SeatConfig {
            binding: binding.clone(),
            ..self.cfg.clone()
        }
    }

    /// Look which notes have an account now, and state in the seat's document what the
    /// others wait for. A note that has none goes on with the model that the last later note
    /// of its thread names: the owner has picked another for the thread since. So the notes
    /// keep their order.
    pub(super) async fn choose(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        let undecided = self.settle_deaths(bus).await?;
        let messages = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        let notes: Vec<_> = messages
            .filter(|msg| !self.known.away(msg))
            .map(|msg| Queued {
                id: msg.env.id.clone(),
                thread: thread_of(msg).map(str::to_owned),
                row: row_of(&state.rules, msg),
                picked: named(&state.rules, msg).is_some(),
                stuck: if self.known.unread(msg) {
                    Some(passed::NOTE_UNREAD)
                } else if undecided.iter().any(|id| *id == msg.env.id) {
                    Some("whether its last turn published is not known yet")
                } else {
                    None
                },
            })
            .collect();
        let accounts = if notes.is_empty() {
            Value::Null
        } else {
            coordinated(bus).await?
        };
        let look = Look {
            state,
            accounts,
            left: self.unforgotten().await,
            now: bus.hub.clock().now(),
        };
        let mut rows = BTreeMap::new();
        for note in &notes {
            rows.entry(note.row.as_str())
                .or_insert_with(|| offer(&look, &self.cfg, &note.row));
        }
        let mut waits: Vec<Wait> = Vec::new();
        let mut offers = BTreeMap::new();
        for (i, note) in notes.iter().enumerate() {
            let (id, row) = (&note.id, &note.row);
            let stuck = note.stuck.map(|why| Offer {
                why: Some(why.into()),
                ..Default::default()
            });
            let mut offer = stuck.as_ref().unwrap_or(&rows[row.as_str()]);
            // Not while the first reading of its own account is out.
            if stuck.is_none() && !offer.free && offer.why.is_some() && note.thread.is_some() {
                let mut later = notes[i + 1..].iter().rev();
                let last = later.find(|n| n.picked && n.thread == note.thread);
                let other = last.map(|n| &rows[n.row.as_str()]);
                offer = other.filter(|other| other.free).unwrap_or(offer);
            }
            offers.insert(id.clone(), offer.clone());
            let why = match &offer.why {
                Some(why) => why.as_str(),
                None if offer.free && !waits.is_empty() => "a note before it waits",
                None => continue,
            };
            if let Some(wait) = waits.iter_mut().find(|w| w.row == *row && w.why == why) {
                wait.notes.push(id.clone());
                continue;
            }
            waits.push(Wait {
                row: row.clone(),
                notes: vec![id.clone()],
                why: why.into(),
                until: offer.until.clone(),
                spent: offer.spent,
            });
        }
        self.desk.waits = waits;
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

    /// The accounts here that still have a session of a turn before. The one of the turn
    /// that runs is not over yet.
    async fn unforgotten(&mut self) -> Vec<Value> {
        if !self.desk.stuck {
            return Vec::new();
        }
        let runs = self
            .desk
            .running
            .as_ref()
            .map(|binding| &binding["account"]);
        let doc = self.doc.lock().await;
        list(&doc.value, "sessions")
            .iter()
            .filter(|session| session["host"] == self.cfg.binding["host"])
            .map(|session| &session["account"])
            .filter(|account| runs != Some(*account))
            .cloned()
            .collect()
    }

    /// Whether the note is not over though its turn is: that died, and the note runs again
    /// or may.
    pub(super) async fn runs_again(&mut self, note: &str) -> bool {
        keeps(&self.doc.lock().await.value, note)
    }

    /// Settle what follows the turns that died in doubt, as far as their drafts are settled.
    /// Gives the notes of the others.
    async fn settle_deaths(&mut self, bus: &Bus) -> Result<Vec<Value>> {
        let mut doc = bus.record(&self.doc).await?;
        let over = settle(bus, &mut doc).await?;
        let rows = list(&doc.value, "undecided").iter();
        let left = rows.map(|row| row["note"].clone()).collect();
        drop(doc);
        for note in over {
            let is = |d: &Delivery| d.message.as_ref().is_ok_and(|m| m.env.id == note);
            if let Some(i) = self.pending.iter().position(is) {
                self.pending[i].ack().await?;
                self.pending.remove(i);
            }
        }
        Ok(left)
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

/// In a row of `again`: the turn that it is of never ran, as the bridge stopped first.
const UNSTARTED: &str = "unstarted";

/// Whether a row of `again` is of the note. That of a turn on workers' lines has a list
/// ([`gather::died`]).
fn is_of(row: &Value, note: &str) -> bool {
    row["note"] == note || list(row, "notes").iter().any(|id| id == note)
}

/// The row of a note whose first turn died, in the seat's document `value`.
pub(super) fn owed<'a>(value: &'a Value, note: &str) -> Option<&'a Value> {
    list(value, "again").iter().find(|row| is_of(row, note))
}

/// Keep the row of a note that is to run again. The ones of other notes stay.
pub(super) fn owe(next: &mut Value, row: Value) {
    let mut rows = list(next, "again").to_vec();
    rows.push(row);
    next["again"] = json!(rows);
}

/// Take the row of the note, whose second turn starts, out of the document's next value.
/// False: it had none.
pub(super) fn pay(next: &mut Value, note: &str) -> bool {
    let had = owed(next, note).is_some();
    let mut rows = list(next, "again").to_vec();
    rows.retain(|row| !is_of(row, note));
    if !rows.is_empty() {
        next["again"] = json!(rows);
    } else if let Some(fields) = next.as_object_mut() {
        fields.remove("again");
    }
    had
}

/// The turn that wrote the ends of the notes of `turn`: itself, or the one that it runs again.
pub(super) fn first(turn: &Value) -> &Value {
    let again = &turn["again"]["turn"];
    if again.is_string() {
        again
    } else {
        &turn["id"]
    }
}

/// Whether `turn` runs again after one that died. One that never ran takes no try.
pub(super) fn second(turn: &Value) -> bool {
    let again = turn.get("again");
    again.is_some_and(|row| !unstarted(row))
}

/// Whether the turn of the row of `again` never ran.
pub(super) fn unstarted(row: &Value) -> bool {
    row[UNSTARTED] == true
}

/// Give back in the document's next value a control seat's turn whose command never ran: the
/// seat waits for its `asks` again, and its notes run again. They keep their ends.
pub(super) fn give_back(next: &mut Value, turn: &Value, asks: &[Value]) {
    dispatch::wait_again(next, asks);
    let mut row = json!({"turn":first(turn)});
    if gather::on_lines(turn) {
        row["notes"] = turn["notes"].clone();
    } else {
        row["note"] = turn["notes"][0].clone();
    }
    if !second(turn) {
        row[UNSTARTED] = json!(true);
    }
    owe(next, row);
}

/// Note in the turn that the event `id` of it goes out.
pub(super) fn says(turn: &mut Value, id: &str) {
    let mut said = list(turn, "spoke").to_vec();
    said.push(json!(id));
    turn["spoke"] = json!(said);
}

/// The hub refused the event `id` of the turn `turn`, so it never goes out. The turn runs
/// still, or it died and what follows rests on this.
pub(super) fn unsaid(next: &mut Value, turn: &str, id: &str) {
    let forget = |of: &mut Value, field: &str| {
        if let Some(said) = of.get_mut(field).and_then(Value::as_array_mut) {
            said.retain(|event| event != id);
        }
    };
    if let Some(runs) = next.get_mut("turn").filter(|runs| runs["id"] == turn) {
        forget(runs, "spoke");
    }
    let rows = next.get_mut("undecided").and_then(Value::as_array_mut);
    for row in rows.into_iter().flatten() {
        forget(row, "events");
    }
}

/// Keep the row of a turn that died while nobody knows whether its words go out.
pub(super) fn doubt(next: &mut Value, row: Value) {
    let mut rows = list(next, "undecided").to_vec();
    rows.push(row);
    next["undecided"] = json!(rows);
}

/// Whether the note is not over though its turn is: it runs again, or may.
pub(super) fn keeps(value: &Value, note: &str) -> bool {
    owed(value, note).is_some() || list(value, "undecided").iter().any(|r| r["note"] == note)
}

/// Whether the event `id` is a draft that a replay still sends.
fn drafted(value: &Value, id: &Value) -> bool {
    list(value, "events").iter().any(|event| event["id"] == *id)
}

/// Decide what follows each turn in doubt whose drafts are settled: with every one refused
/// its note runs again, else the note is over. Gives the notes that are over.
pub(super) fn resolve(next: &mut Value) -> Vec<String> {
    let mut over = Vec::new();
    let mut left = Vec::new();
    for row in list(next, "undecided").to_vec() {
        let events = list(&row, "events");
        if events.is_empty() {
            let first = row.get("first").unwrap_or(&row["turn"]);
            owe(next, json!({"note":row["note"],"turn":first}));
        } else if events.iter().all(|id| drafted(next, id)) {
            left.push(row);
        } else {
            let ends = next.get_mut("turns").and_then(Value::as_array_mut);
            let mut ends = ends.into_iter().flatten();
            if let Some(end) = ends.find(|end| end["body"]["id"] == row["turn"]) {
                end["died"] = row["notice"].clone();
                end["untold"] = json!(true);
            }
            over.extend(row["note"].as_str().map(str::to_owned));
        }
    }
    if !left.is_empty() {
        next["undecided"] = json!(left);
    } else if let Some(fields) = next.as_object_mut() {
        fields.remove("undecided");
    }
    over
}

/// Give the turn on `msg` the thread's record as it is now, and when the seat's last turn
/// began. `value`: the seat's document.
pub(super) async fn complete(bus: &Bus, job: &mut Job, msg: &Message, value: &Value) -> Result<()> {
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
    let last = list(value, "turns").last();
    if let Some(since) = last.and_then(|end| end["body"].get("started_at")) {
        job.request["since"] = since.clone();
    }
    if let Some(row) = owed(value, &msg.env.id) {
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

/// Decide in the document what [`resolve`] can, and publish what that leaves to state. Gives
/// the notes that are over. A seat that is served does so at each step, and one that is not
/// before its release: nobody may serve it again.
pub(super) async fn settle(bus: &Bus, doc: &mut Record) -> Result<Vec<String>> {
    let open = !list(&doc.value, "undecided").is_empty();
    if !open && !list(&doc.value, "turns").iter().any(completion::unstated) {
        return Ok(Vec::new());
    }
    let mut next = doc.value.clone();
    let over = resolve(&mut next);
    if next != doc.value {
        doc.save(bus, next).await?;
    }
    completion::publish_owed(bus, doc).await?;
    Ok(over)
}

/// What follows a turn of the deputy that died.
pub(super) enum Died {
    /// It had published nothing: its note has one more turn, by this row.
    Again(Value),
    /// The note is over, unanswered. The statement of that.
    Over(Value),
    /// All that it said is still a draft, which the hub can refuse. The row has those
    /// events, and the statement for where one goes out ([`resolve`]).
    Unsure(Value),
}

/// Whether `turn` died by its result `out`, and what follows. One that a person ended did
/// not. `spoke` has the events of the turn that are out or still go, and `value`, the seat's
/// document, the drafts among them.
pub(super) fn died(value: &Value, turn: &Value, out: &TurnOut) -> Result<Option<Died>> {
    let ended = turn.get(gather::ENDED_BY).is_some()
        || out
            .ending
            .as_ref()
            .is_some_and(|e| e["kind"] == "controller-ended");
    if turn["start"]["role"] != ROLE || out.outcome == "clean" || ended {
        return Ok(None);
    }
    let said = list(turn, "spoke");
    let spoke = said.iter().any(|id| !drafted(value, id));
    let second = second(turn);
    if said.is_empty() && !second {
        let row = json!({"note":turn["notes"][0],"turn":first(turn)});
        return Ok(Some(Died::Again(row)));
    }
    let mut notice = completion::ended_notice(turn)?.context("no notice")?;
    let unsure = !spoke && !second;
    notice["reason"] = json!(if spoke || unsure {
        "its turn died after it had published, so it does not run again: ask again"
    } else {
        "its turn died twice, so it does not run again: ask again"
    });
    if unsure {
        let mut row = json!({"note":turn["notes"][0],"turn":turn["id"],"events":said,
            "notice":notice});
        if first(turn) != &turn["id"] {
            row["first"] = first(turn).clone();
        }
        return Ok(Some(Died::Unsure(row)));
    }
    Ok(Some(Died::Over(notice)))
}

/// Whether something of a deputy's death is still to be decided or stated.
pub(super) fn open(value: &Value) -> bool {
    !list(value, "undecided").is_empty()
        || list(value, "turns").iter().any(|end| end["untold"] == true)
}

/// The sessions on `host` that the turns of a seat left.
pub(super) fn sessions_on(value: &Value, host: &str) -> Vec<Value> {
    let sessions = list(value, "sessions").iter();
    sessions.filter(|s| s["host"] == host).cloned().collect()
}

/// The document's value with the sessions that are gone taken out.
fn without(value: &Value, gone: &[Value]) -> Result<Value> {
    let mut next = value.clone();
    let mut kept = list(&next, "sessions").to_vec();
    kept.retain(|session| !gone.contains(session));
    if kept.is_empty() {
        next.as_object_mut().context("no seat")?.remove("sessions");
    } else {
        next["sessions"] = json!(kept);
    }
    Ok(next)
}

/// Has the adaptors forget the sessions of a seat's ended turns.
struct Forget {
    bus: Bus,
    seat: Value,
    sessions: Vec<Value>,
    adaptors: BTreeMap<String, PathBuf>,
    limit: chrono::Duration,
}

impl Forget {
    /// Gives those that are gone, and why another is not.
    async fn ask(&self) -> (Vec<Value>, Result<()>) {
        let mut left = Ok(());
        let mut gone = Vec::new();
        let clock = self.bus.hub.clock();
        for session in &self.sessions {
            let runtime = session["runtime"].as_str().unwrap_or_default();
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
                Ok(()) => gone.push(session.clone()),
                Err(error) => left = Err(error),
            }
        }
        (gone, left)
    }

    /// For the seat that is served here, whose record is `doc`.
    async fn served(self, doc: Document) -> Result<()> {
        let (gone, left) = self.ask().await;
        if !gone.is_empty() {
            let mut doc = self.bus.record(&doc).await?;
            let next = without(&doc.value, &gone)?;
            doc.save(&self.bus, next).await?;
        }
        left
    }

    /// For a seat that this host serves no more. The lock keeps it from being served here
    /// meanwhile. Another host that serves it has the document to itself.
    async fn retired(self, name: String, _lock: Serving) -> Result<()> {
        let (gone, left) = self.ask().await;
        while !gone.is_empty() {
            let mut doc = Record::unknown(&name);
            seat::read(&self.bus, &mut doc).await?;
            if doc.revision.is_none() || doc.value.get("serving").is_some() {
                break;
            }
            let next = without(&doc.value, &gone)?;
            if doc.save_if_current(&self.bus, next).await? {
                break;
            }
        }
        left
    }
}

impl Bridge {
    fn forget(&self, seat: Value, sessions: Vec<Value>) -> Forget {
        Forget {
            bus: self.bus.clone(),
            seat,
            sessions,
            adaptors: self.opts.adaptors.clone(),
            limit: chrono::Duration::seconds(self.state.tuning.usage_limit_s.into()),
        }
    }

    /// Once a turn of the deputy is over, end its session before the next one starts.
    pub(super) async fn forget_sessions(&mut self) {
        let mut left = Vec::new();
        for (name, seat) in &mut self.seats {
            if !is(&seat.cfg)
                || seat.held.is_some()
                || seat.running.is_some()
                || seat.desk.forgetting
                || seat.desk.failed
            {
                continue;
            }
            let sessions = sessions_on(&seat.doc.lock().await.value, &self.opts.host);
            if !sessions.is_empty() {
                seat.desk.forgetting = true;
                left.push((name.clone(), seat.cfg.seat(), seat.doc.clone(), sessions));
            }
        }
        for (name, seat, doc, sessions) in left {
            let forget = self.forget(seat, sessions);
            self.chores
                .spawn(async move { (name, forget.served(doc).await) });
        }
    }

    /// Remember a seat that is not served here and has sessions here, as its document says.
    pub(super) fn left_behind(&mut self, key: &str, value: &Value) {
        if !sessions_on(value, &self.opts.host).is_empty() {
            self.state.left_behind.insert(key.into());
        }
    }

    /// End the sessions that seats left here which this host serves no more. One that fails
    /// is asked again at a beat, and keeps no host from its restart.
    pub(super) async fn forget_left_behind(&mut self) -> Result<()> {
        for key in std::mem::take(&mut self.state.left_behind) {
            let name = seat::name_of(&key).to_owned();
            // Served here again, it ends them itself.
            if self.seats.contains_key(&name) {
                continue;
            }
            let locks = &self.bus.bound.locks;
            let Some(lock) = locks.serve(&self.opts.data_dir, &name)? else {
                self.state.left_behind.insert(key);
                continue;
            };
            let Ok(Some(doc)) = self.bus.hub.doc_get(&key).await else {
                self.state.left_behind.insert(key);
                continue;
            };
            // The session is named by the seat, so another seat's document under this key
            // would end a session that is none of its own.
            if let Err(error) = seat::check(&self.bus, &name, Some(doc.revision), &doc.value) {
                tracing::warn!("the sessions of {name} here wait: {error:#}");
                self.state.left_behind.insert(key);
                continue;
            }
            let sessions = sessions_on(&doc.value, &self.opts.host);
            if sessions.is_empty() {
                continue;
            }
            let forget = self.forget(json!(seat::parts(&name)?), sessions);
            self.chores
                .spawn(async move { (key, forget.retired(name, lock).await) });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

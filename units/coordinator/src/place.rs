//! Where each standing role serves (#7216): the place of its next turn, of the ordered
//! list in its row of the rules. One rule serves every role that has a v3 row, by the
//! figures and stops that hold a worker, and it asks no model. The contract is
//! `contracts/README.md`, "The places of a standing role".
//!
//! This file has the document and the rule, which reads and writes nothing. `serve.rs`
//! keeps the document true and tells of it, `asks.rs` takes a pin, its release and the
//! controller's ask, and `show.rs` answers `why --seat`.
use crate::{
    Account, Cause, Pool, Rules, allowance::Offered, redact::single_line, rotation::Used,
    standing::Against,
};
use hgl_ai_kit::{Draft, Time, clock::utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod asks;
mod serve;
mod show;

pub(crate) use asks::{MOVE, WAYS, open, request, way};
pub use serve::watch_places;
pub use show::{asked, show};

pub(crate) const PREFIX: &str = "doc.coordinator.place.";
/// The contract's bound of a reason.
const REASON: usize = 200;
/// The role that is told of the others' moves, and never of its own.
const CONTROLLER: &str = "controller";

/// standing-place.v1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Serving {
    account: String,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    host: String,
}

impl Serving {
    fn is(&self, account: &str, model: &str) -> bool {
        self.account == account && self.model == model
    }

    /// For a person.
    fn named(&self) -> String {
        format!("{} ({})", self.account, self.model)
    }
}

/// standing-pin.v1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pin {
    account: String,
    model: String,
    request: String,
    by: String,
    at: String,
    reason: String,
}

/// The controller's ask that keeps the role where it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Asked {
    request: String,
    at: String,
    reason: String,
}

/// An override that was taken and whose record may not be stored yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Taken {
    request: String,
    way: String,
    at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<Pin>,
}

/// standing-first.v1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct First {
    account: String,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Waits {
    since: String,
    reason: String,
    first: First,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Waited {
    since: String,
    ended: String,
    reason: String,
}

/// What may not be out yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Tell {
    Moved,
    Waits,
    Room,
}

/// doc.coordinator.place.v1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    seat: String,
    role: String,
    number: u64,
    place: Serving,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<Serving>,
    cause: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<String>,
    since: String,
    rules: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<Pin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<Asked>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    taken: Vec<Taken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waits: Option<Waits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waited: Option<Waited>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    untold: Vec<Tell>,
}

/// `standing` of the rules: shares of a window's stop, in percent.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
struct Margins {
    leave_pct: f64,
    return_pct: f64,
}

impl Default for Margins {
    fn default() -> Self {
        Self {
            leave_pct: 5.0,
            return_pct: 20.0,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Entry {
    account: String,
    model: String,
    #[serde(default)]
    effort: Option<String>,
}

/// The v3 row of a control seat.
#[derive(Clone, Debug, Deserialize)]
struct Row {
    name: String,
    role: String,
    #[serde(flatten)]
    own: Entry,
    #[serde(default)]
    then: Vec<Entry>,
}

impl Row {
    fn list(&self) -> impl Iterator<Item = &Entry> {
        std::iter::once(&self.own).chain(&self.then)
    }

    /// The reader checks of `seat[].then` (doc.rules.v2), on the whole list: with a part
    /// of it left out, another place would be the first.
    fn check(&self, rules: &Rules) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        for Entry { account, model, .. } in self.list() {
            if !rules.accounts.contains_key(account) {
                return Err(format!("its place {account} ({model}) has no such account"));
            }
            if !rules.models.contains_key(model) {
                return Err(format!("its place {account} ({model}) has no such model"));
            }
            if !seen.insert((account, model)) {
                return Err(format!("its place {account} ({model}) stands twice"));
            }
        }
        Ok(())
    }
}

/// What the rules say of the standing roles. It is read apart from the rest: a fault in
/// a list holds up that role alone, and no task.
#[derive(Default)]
struct Roles {
    revision: u64,
    rows: Vec<Row>,
    margins: Margins,
    /// By its seat, why a row is not served.
    faults: BTreeMap<String, String>,
    /// Why the margins are not those of the rules.
    wrong: Option<String>,
}

impl Roles {
    fn read(doc: &Value, rules: &Rules, revision: u64) -> Self {
        let mut roles = Self {
            revision,
            ..Self::default()
        };
        // Of the control seats, only one of v3 names an account.
        let own = |r: &&Value| r["account"].is_string() && r["model"].is_string();
        let mut seen = BTreeSet::new();
        for row in doc["seat"].as_array().into_iter().flatten() {
            let name = row["name"].as_str().unwrap_or_default().to_owned();
            let v3 = own(&row);
            if !v3 && row.get("then").is_none() {
                continue;
            }
            let read = if !v3 {
                Err("a list of places is only for a control seat with an account".into())
            } else if !seen.insert(name.clone()) {
                Err("two rows have this name".into())
            } else {
                let row = Row::deserialize(row).map_err(|e| e.to_string());
                row.and_then(|row| row.check(rules).map(|()| row))
            };
            match read {
                Ok(row) => roles.rows.push(row),
                Err(why) => {
                    roles.rows.retain(|r| r.name != name);
                    roles.faults.insert(name, why);
                }
            }
        }
        let margins = &doc["standing"];
        if !margins.is_null() {
            match Margins::deserialize(margins) {
                Ok(m) if m.leave_pct < m.return_pct => roles.margins = m,
                Ok(_) => roles.wrong = Some("return_pct is not above leave_pct".into()),
                Err(e) => roles.wrong = Some(e.to_string()),
            }
        }
        roles
    }

    fn of(&self, seat: &str) -> Option<&Row> {
        self.rows.iter().find(|r| r.name == seat)
    }
}

/// One place of a role's list, as it stands now.
struct Spot {
    place: Serving,
    /// For a person: the account, with the model where the list has the account twice.
    label: String,
    /// What takes its room. That no reading says what is left is no room to go to, and no
    /// reason to leave.
    against: Vec<Against>,
    windows: Vec<Used>,
}

impl Spot {
    /// There is a reason to leave it.
    fn closed(&self) -> bool {
        self.against
            .iter()
            .any(|a| a.cause() != Some(Cause::Unread))
    }

    /// It has room to go to.
    fn open(&self) -> bool {
        self.against.is_empty()
    }

    /// Every window has more left than the share at which a role leaves.
    fn over(&self, margins: Margins) -> bool {
        let (leave, back) = (margins.leave_pct, margins.return_pct);
        self.windows.iter().all(|w| w.over(leave, back))
    }

    /// It has the room that a role goes back for.
    fn returns(&self, margins: Margins) -> bool {
        let (leave, back) = (margins.leave_pct, margins.return_pct);
        self.open() && self.windows.iter().all(|w| w.returns(leave, back))
    }

    fn tightest(&self) -> Option<&Used> {
        let windows = self.windows.iter();
        windows.min_by(|a, b| a.left().total_cmp(&b.left()))
    }

    /// Its fullest window, for a person.
    fn figures(&self) -> String {
        match self.tightest() {
            Some(w) => format!(
                "{}: {} is {}% used, stop {}%",
                self.label, w.window, w.pct, w.stop
            ),
            None => format!("{}: no window is known", self.label),
        }
    }

    /// The cause that counts first, of what it lacks.
    fn cause(&self) -> &'static str {
        let has = |cause| self.against.iter().any(|a| a.cause() == Some(cause));
        if has(Cause::Spent) {
            "spent"
        } else if has(Cause::Stop) {
            "stop"
        } else if self.closed() {
            "closed"
        } else {
            // The contract's list is open. It is so only after a wait.
            "unread"
        }
    }

    /// What it lacks, for a person.
    fn lacks(&self) -> String {
        let of = |cause| self.against.iter().find(|a| a.cause() == Some(cause));
        let first = of(Cause::Spent).or_else(|| of(Cause::Stop));
        let mut others = self.against.iter();
        let first = first.or_else(|| others.find(|a| a.cause() != Some(Cause::Unread)));
        match first {
            Some(against) => format!("{}: {}", self.label, against.told()),
            None => format!("{}: no reading that is new enough", self.label),
        }
    }

    /// The same for a wait, without the figure that each reading moves.
    fn full(&self) -> String {
        match self.cause() {
            "stop" => format!("{} is at its stop", self.label),
            _ => self.lacks(),
        }
    }

    /// When it has room, if that is known: when what ends last of it does, in the order
    /// that the state of the accounts goes by.
    fn ends(&self, now: Time) -> Option<Time> {
        let last = self.against.iter().max_by_key(|a| a.rank(now));
        last.and_then(|a| a.ends(now))
    }
}

/// Whether this hold takes the room of a standing role at this place. Only a hold on the
/// account or on its host does. Any other holds the role wherever it is, so no move helps.
fn takes_room(hold: &Value, role: &str, account: &str, host: &str) -> bool {
    if hold["restart"] == true {
        return false;
    }
    let covers = &hold["covers"];
    match covers["kind"].as_str() {
        Some("account") => covers["account"] == account,
        Some("host") => covers["host"] == host,
        Some(_) => false,
        // The form of v2, which spares the controller (doc.rules `dispatch_hold`).
        None => {
            hold["host"] == host
                && hold["seats"].as_array().is_none_or(Vec::is_empty)
                && role != CONTROLLER
        }
    }
}

/// The places of this role that the rules have, in order.
fn spots(pool: &Pool<'_>, row: &Row) -> Vec<Spot> {
    let counts = pool.counts_but(&row.name);
    // The places that no end of a task frees.
    let seats = pool.seats_but(Some(&row.name));
    let rules = pool.rules;
    let spot = |entry: &Entry| {
        let (login, model) = (&entry.account, &entry.model);
        let account: &Account = rules.accounts.get(login)?;
        let holds = rules.dispatch_hold.holds.iter();
        let holds: Vec<_> = holds
            .filter(|hold| takes_room(hold, &row.role, login, &account.host))
            .collect();
        let standing = pool.standing(&holds, login, account, model, &counts, &seats);
        let twice = row.list().filter(|e| e.account == *login).count() > 1;
        let place = Serving {
            account: login.clone(),
            model: model.clone(),
            effort: entry.effort.clone(),
            host: account.host.clone(),
        };
        Some(Spot {
            label: if twice { place.named() } else { login.clone() },
            place,
            against: standing.all().collect(),
            windows: rules.windows(login, account, model, pool.usage),
        })
    };
    row.list().filter_map(spot).collect()
}

/// What a decision is made by.
struct Now<'a> {
    /// At least one.
    spots: &'a [Spot],
    margins: Margins,
    at: Time,
    rules: u64,
    /// What the row says that the seat is.
    role: &'a str,
}

impl Now<'_> {
    fn find(&self, account: &str, model: &str) -> Option<usize> {
        self.spots.iter().position(|s| s.place.is(account, model))
    }

    /// Where a role without room goes: the first with room and more than the margin, else
    /// the first with room.
    fn choice(&self) -> Option<usize> {
        let first = |fits: &dyn Fn(&Spot) -> bool| self.spots.iter().position(fits);
        first(&|s| s.open() && s.over(self.margins)).or_else(|| first(&Spot::open))
    }

    /// The wait of a role with this pin.
    fn wait(&self, pin: Option<&Pin>, since: String) -> Waits {
        let pinned = pin.and_then(|p| self.find(&p.account, &p.model));
        let among = match pinned {
            Some(i) => &self.spots[i..=i],
            None => self.spots,
        };
        // Of two with one time, `min_by_key` gives the earlier in the list.
        let timed = among.iter().filter_map(|s| Some((s, s.ends(self.at)?)));
        let (first, until) = match timed.min_by_key(|(_, until)| *until) {
            Some((spot, until)) => (spot, Some(utc_stamp(until))),
            None => (&among[0], None),
        };
        let mut lacks: Vec<_> = among.iter().map(Spot::full).collect();
        if pinned.is_some() {
            lacks.push("the role is pinned to it".into());
        }
        Waits {
            since,
            reason: single_line(&lacks.join("; "), REASON),
            first: First {
                account: first.place.account.clone(),
                model: first.place.model.clone(),
                until,
            },
        }
    }
}

impl Record {
    /// The first document names the row's own place, whatever room it has.
    fn start(row: &Row, now: &Now<'_>) -> Self {
        Self {
            seat: row.name.clone(),
            role: row.role.clone(),
            number: 1,
            place: now.spots[0].place.clone(),
            from: None,
            cause: "start".into(),
            reason: "first place of the list".into(),
            request: None,
            since: utc_stamp(now.at),
            rules: now.rules,
            pin: None,
            asked: None,
            taken: Vec::new(),
            wait: None,
            waits: None,
            waited: None,
            untold: Vec::new(),
        }
    }

    /// The role goes there. An ask ends with a move, and so does a wait. Where the new
    /// place has no room either, `waits` begins the next one in the same write.
    fn moved(&self, now: &Now<'_>, to: usize, cause: &str, reason: &str, waits: bool) -> Self {
        let since = utc_stamp(now.at);
        let mut next = Self {
            number: self.number + 1,
            place: now.spots[to].place.clone(),
            from: Some(self.place.clone()),
            cause: cause.into(),
            reason: single_line(reason, REASON),
            request: None,
            since: since.clone(),
            rules: now.rules,
            asked: None,
            waits: None,
            waited: None,
            untold: vec![Tell::Moved],
            ..self.clone()
        };
        if waits {
            next.begin_wait(now, since);
        }
        next
    }

    fn begin_wait(&mut self, now: &Now<'_>, since: String) {
        self.wait = Some(self.wait.unwrap_or_default() + 1);
        self.waited = None;
        self.waits = Some(now.wait(self.pin.as_ref(), since));
        self.untold.push(Tell::Waits);
    }

    fn end_wait(&mut self, now: &Now<'_>, waits: Waits, label: &str) {
        self.waited = Some(Waited {
            since: waits.since,
            ended: utc_stamp(now.at),
            reason: format!("{label} has room again"),
        });
        self.untold.push(Tell::Room);
    }

    /// A person or the controller has the role serve there. That is one write, whatever
    /// the rule has not done yet, so no bridge sees a place between the two. The pin is in
    /// the document already, and an ask of before ends. Where the role is there and only the
    /// host of the account is new, the move is the rules' as ever, and the pin or the ask
    /// has a part of its own. Nothing may be untold.
    fn taken_to(&self, now: &Now<'_>, to: usize, cause: &str, reason: &str, request: &str) -> Self {
        let there = &now.spots[to];
        let place = &there.place;
        let mut next = Self {
            role: now.role.into(),
            asked: None,
            ..self.clone()
        };
        if self.place.is(&place.account, &place.model) {
            if self.place.host != place.host {
                return next.follows(now, to);
            }
            next.place = place.clone();
            next.cause = cause.into();
            next.reason = single_line(reason, REASON);
            next.rules = now.rules;
            match next.waits.take() {
                Some(waits) if there.open() => next.end_wait(now, waits, &there.label),
                Some(waits) => next.waits = Some(now.wait(next.pin.as_ref(), waits.since)),
                None if !there.open() => next.begin_wait(now, utc_stamp(now.at)),
                None => (),
            }
        } else {
            next = next.moved(now, to, cause, reason, !there.open());
        }
        next.request = Some(request.into());
        next
    }

    /// Whether the role waits where it is, if it goes nowhere else. One that waits or is
    /// pinned needs room there. Any other leaves only for a reason, and a reading that is
    /// missing is none.
    fn stuck(&self, here: &Spot) -> bool {
        here.closed() || ((self.waits.is_some() || self.pin.is_some()) && !here.open())
    }

    /// The account of its place is on another host now. A pin or an ask stays.
    fn follows(&self, now: &Now<'_>, at: usize) -> Self {
        let here = &now.spots[at];
        let why = format!("{} is on {} now", self.place.account, here.place.host);
        Self {
            asked: self.asked.clone(),
            role: now.role.into(),
            ..self.moved(now, at, "rules", &why, self.stuck(here))
        }
    }

    /// What the rule makes of it, if that is another document. Nothing may be untold.
    fn next(&self, now: &Now<'_>) -> Option<Self> {
        let own = Self {
            role: now.role.into(),
            ..self.clone()
        };
        let Some(at) = now.find(&self.place.account, &self.place.model) else {
            // The pin was for that place, so it ends.
            let own = Self { pin: None, ..own };
            let why = format!("the row no longer has {}", self.place.named());
            let to = now.choice();
            return Some(own.moved(now, to.unwrap_or(0), "rules", &why, to.is_none()));
        };
        let here = &now.spots[at];
        let stuck = self.stuck(here);
        let elsewhere = match self.pin {
            None if stuck => now.choice(),
            _ => None,
        };
        if here.place.host != self.place.host {
            let why = format!("{} is on {} now", self.place.account, here.place.host);
            if let Some(to) = elsewhere {
                let why = format!("{why}; {}", here.lacks());
                return Some(own.moved(now, to, "rules", &why, false));
            }
            return Some(self.follows(now, at));
        }
        if let Some(to) = elsewhere {
            let there = &now.spots[to];
            let mut why = here.lacks();
            if self.waits.is_some() {
                why += &format!("; {} has room again", there.label);
            } else if let Some(w) = there.tightest().filter(|_| !there.over(now.margins)) {
                why += &format!("; {} has {:.2}% of its stop left", there.label, w.left());
            }
            return Some(own.moved(now, to, here.cause(), &why, false));
        }
        if !stuck && self.waits.is_none() && self.pin.is_none() {
            if here.open() && !here.over(now.margins) {
                let more = |s: &Spot| s.open() && s.over(now.margins);
                if let Some(to) = now.spots.iter().position(more) {
                    return Some(own.moved(now, to, "margin", &here.figures(), false));
                }
            }
            // The controller's ask keeps it from going back, and from nothing else.
            let back = |s: &Spot| s.returns(now.margins);
            if self.asked.is_none()
                && let Some(to) = now.spots[..at].iter().position(back)
            {
                let why = now.spots[to].figures();
                return Some(own.moved(now, to, "back", &why, false));
            }
        }
        // It stays. A move above has the place before as it was, with its old effort.
        let mut next = own;
        next.place.effort.clone_from(&here.place.effort);
        match next.waits.take() {
            // Also a new explanation, such as after a release. It is no new wait.
            Some(waits) if stuck => {
                next.waits = Some(now.wait(self.pin.as_ref(), waits.since));
            }
            Some(waits) => next.end_wait(now, waits, &here.label),
            None if stuck => next.begin_wait(now, utc_stamp(now.at)),
            None => (),
        }
        (next != *self).then_some(Self {
            rules: now.rules,
            ..next
        })
    }

    /// The event that says this, by its id, and its line for the controller. All of it is
    /// made from the document, so it is the same after a restart.
    fn event(&self, tell: Tell) -> (String, Draft, String) {
        let Self { seat, number, .. } = self;
        let wait = self.wait.unwrap_or_default();
        let mut body = json!({"seat":seat,"role":self.role,"number":number});
        let (id, text) = match tell {
            Tell::Moved => {
                body["state"] = json!("moved");
                body["from"] = json!(self.from);
                body["to"] = json!(self.place);
                body["cause"] = json!(self.cause);
                body["reason"] = json!(self.reason);
                if let Some(request) = &self.request {
                    body["request"] = json!(request);
                }
                let from = self.from.as_ref().map(Serving::named).unwrap_or_default();
                let to = self.place.named();
                (
                    format!("place-moved-{seat}-{number}"),
                    format!("{seat} moved from {from} to {to}. {}.", self.reason),
                )
            }
            Tell::Waits => {
                body["state"] = json!("waits");
                body["at_place"] = json!(self.place);
                body["wait"] = json!(wait);
                let mut text = match self.pin {
                    Some(_) => format!("{seat} waits: the place that it is pinned to has no room."),
                    None => format!("{seat} waits: no place has room."),
                };
                if let Some(waits) = &self.waits {
                    body["since"] = json!(waits.since);
                    body["reason"] = json!(waits.reason);
                    body["first"] = json!(waits.first);
                    let (account, model) = (&waits.first.account, &waits.first.model);
                    text += &match &waits.first.until {
                        Some(until) => format!(" First: {account} ({model}) at {until}."),
                        None => " No time is known for any.".into(),
                    };
                }
                (format!("place-waits-{seat}-{wait}"), text)
            }
            Tell::Room => {
                body["state"] = json!("room");
                body["at_place"] = json!(self.place);
                body["wait"] = json!(wait);
                let mut text = format!("{seat} serves again at {}.", self.place.named());
                if let Some(waited) = &self.waited {
                    body["since"] = json!(waited.since);
                    body["reason"] = json!(waited.reason);
                    text += &format!(" {}.", waited.reason);
                }
                (format!("place-room-{seat}-{wait}"), text)
            }
        };
        let event = Draft::new("evt.coordinator.place", body).id(id.clone());
        (id, event, text)
    }

    fn offered(&self) -> Offered {
        Offered {
            account: self.place.account.clone(),
            model: self.place.model.clone(),
        }
    }
}

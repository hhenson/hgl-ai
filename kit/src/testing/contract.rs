//! One call that makes the contract tests of page 5 (design/v3/5-build-and-change.md)
//! from a `unit.toml`: for each contract the unit provides, all it publishes is checked
//! against the schema; for each it consumes, it accepts every `ok` example, with fields
//! it does not know, and refuses every `bad` one without failing. The unit reads only what
//! it consumes. [`documents`] and [`files`] give the documents and files it consumes to the
//! unit's reader.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::Clock as _;
use crate::clock::utc_stamp;
use crate::command::{self, Arg, Command};
use crate::hub::memory::{MemoryHub, NoteReader};
use crate::hub::{Hub, Place, covers, matches};
use crate::service::{Handled, Running, Status};
use crate::testing::hub_process::OwnedDir;
use crate::testing::player::{
    Answering, Contracts, ENVELOPE, Example, OPERATOR, PLAYED_SEAT, Player, UnitToml, seat_read,
    split_version,
};
use crate::way::{Reply, SKIP, State, UNSKIP};

/// The directory that holds `contracts/` and `kit/`: that of the pack, for a test program
/// that runs from the pack's `tests/`; else the checkout that built it. A pack never falls
/// back to the checkout.
pub fn root() -> PathBuf {
    pack().unwrap_or_else(|| {
        let kit = Path::new(env!("CARGO_MANIFEST_DIR"));
        kit.parent().expect("a directory above it").to_owned()
    })
}

/// The directory of the pack that this test program runs from, which may be where another
/// host has the checkout that built it; `None`: it runs from no pack.
pub fn pack() -> Option<PathBuf> {
    pack_of(&std::env::current_exe().expect("the path of this program"))
}

fn pack_of(program: &Path) -> Option<PathBuf> {
    let tests = program.parent().filter(|d| d.ends_with("tests"))?;
    tests.parent().map(Path::to_owned)
}

/// `contracts/common/` of [`root`]: the shapes every unit reads (`envelope.v1`,
/// `reply.v1`, `health.v1`, ...). A test that has contracts of its own lists them beside it.
pub fn common() -> PathBuf {
    root().join("contracts/common")
}

/// What a contract test played and found. Empty findings: it passed.
#[derive(Debug, Default)]
pub struct Report {
    pub unit: String,
    pub played: Vec<String>,
    /// Examples with missing files or a conversation the harness cannot play.
    pub not_run: Vec<String>,
    pub findings: Vec<String>,
}

impl Report {
    #[track_caller]
    pub fn assert_clean(&self) {
        assert!(
            self.findings.is_empty(),
            "contract tests of {}: {} finding(s)\n  {}",
            self.unit,
            self.findings.len(),
            self.findings.join("\n  ")
        );
        assert!(
            !self.played.is_empty(),
            "contract tests of {} played nothing",
            self.unit
        );
    }
}

fn open(contracts: &[PathBuf], unit_toml: &Path, r: &mut Report) -> Option<(UnitToml, Player)> {
    let unit = UnitToml::load(unit_toml)
        .map_err(|e| r.findings.push(e))
        .ok()?;
    r.unit = unit.name.clone();
    let player = Player::new(contracts)
        .map_err(|e| r.findings.push(e))
        .ok()?;
    for id in unit.provides.iter().chain(&unit.consumes) {
        if player.contracts.schema(id).is_none() {
            r.findings.push(format!(
                "unit.toml names {id}, which is not under contracts/"
            ));
        }
    }
    Some((unit, player))
}

/// The contract tests of a unit that is a service. `start` starts it on the hub it is
/// given, as the unit's identity.
pub async fn service<F, Fut>(contracts: &[PathBuf], unit_toml: &Path, start: F) -> Report
where
    F: FnOnce(Arc<dyn Hub>) -> Fut,
    Fut: Future<Output = crate::hub::Result<Running>>,
{
    service_with(contracts, unit_toml, |_| {}, start).await
}

/// [`service`], with the player first made ready by `prepare`: it gives the player's
/// [`Fixtures`](crate::testing::player::Fixtures), the documents under their keys and the
/// replies of what the unit depends on, and a test of the harness cuts what the player
/// answers there. The unit reads what its `consumes` names: any other read is a finding.
pub async fn service_with<F, Fut>(
    contracts: &[PathBuf],
    unit_toml: &Path,
    prepare: impl FnOnce(&mut Player),
    start: F,
) -> Report
where
    F: FnOnce(Arc<dyn Hub>) -> Fut,
    Fut: Future<Output = crate::hub::Result<Running>>,
{
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    player.limit_reads(&unit);
    prepare(&mut player);
    player.serves_the_seat_named();
    // What it depends on: the documents it reads, and an answer to what it asks.
    r.findings.extend(player.check_fixtures(&unit));
    r.findings.extend(player.supply_docs(&unit).await);
    let answering = player.answer_requests(&unit).await;
    let started = tokio::select! {
        started = start(player.connect(&player.identity(&unit.name))) => Some(started),
        // It waits on an answer that the player could not give: it never starts.
        () = answering.failed() => None,
    };
    let mut running = match started {
        Some(Ok(running)) => running,
        Some(Err(e)) => {
            r.findings.push(format!("{} did not start: {e}", unit.name));
            r.findings.extend(player.refused_reads(&unit));
            return r;
        }
        None => {
            r.findings.push(format!("{} did not start", unit.name));
            r.findings.extend(answering.findings());
            r.findings.extend(player.refused_reads(&unit));
            return r;
        }
    };
    let name = unit.name.clone();
    let ask = |player: &mut Player, what: &str, body: Value| player.ask_at(&name, what, body);
    // The kit's own: health, and a way out that names nothing.
    for (what, body, refused) in [
        ("health", json!({}), false),
        (
            "override",
            json!({ "way": "skip", "item": { "id": "x-kit-none" }, "reason": "the contract test" }),
            true,
        ),
    ] {
        match ask(&mut player, what, body) {
            Ok((id, place)) => {
                if wait(&mut running, &answering, |s| finished(s, &id, &place))
                    .await
                    .is_none()
                {
                    break;
                }
                r.played.push(format!("req.{name}.{what}"));
                let reply = reply_to(&player, &id);
                if reply.is_none() {
                    r.findings.push(format!("req.{name}.{what}: no answer"));
                    continue;
                }
                if reply.as_ref().map(|r| r.state == State::Refused) != Some(refused) {
                    r.findings
                        .push(format!("req.{name}.{what}: the reply {reply:?}"));
                }
                // Health is done, with its value.
                if what == "health" {
                    match reply.as_ref().and_then(|r| r.value.as_ref()) {
                        Some(v) => r.findings.extend(
                            player
                                .contracts
                                .check("health.v1", v)
                                .into_iter()
                                .map(|e| format!("req.{name}.health: health.v1: {e}")),
                        ),
                        None => r
                            .findings
                            .push(format!("req.{name}.health: the reply has no value")),
                    }
                }
            }
            Err(e) => r.findings.push(e),
        }
    }
    let by_envelope = unit.consumes.iter().any(|id| id == ENVELOPE)
        && !running.filters().iter().any(|f| f.starts_with("note."));
    for id in &unit.consumes {
        if !id.starts_with("evt.") && !id.starts_with("note.") {
            continue;
        }
        let kind = id.rsplit_once(".v").map_or(id.as_str(), |(k, _)| k);
        // A note goes to the seat the unit reads; an event is read by its kind.
        let note = kind.starts_with("note.");
        let reads = match note {
            true => running.filters().iter().any(|f| f.starts_with("note.")),
            false => running.filters().iter().any(|f| matches(f, kind)),
        };
        // Given to its inboxes, or its own event, which it fetches by its id.
        if !reads && ((by_envelope && note) || (!note && unit.provides.contains(id))) {
            continue;
        }
        if !reads {
            r.findings
                .push(format!("{name} consumes {id} but reads no subject of it"));
            continue;
        }
        if note {
            let Some(seat) = seat_read(running.filters(), &player.seat, player.served()) else {
                r.findings
                    .push(format!("{name} reads {id} by no filter of a seat's notes"));
                continue;
            };
            player.seat = seat;
        }
        if !play(&mut player, &mut running, &answering, id, &mut r).await {
            break;
        }
    }
    for id in &unit.provides {
        // Its ways out, `override.<unit>.v<N>`, are asked on its `req.<unit>.override`.
        let ways = split_version(id).is_some_and(|(stem, _)| stem == format!("override.{name}"));
        let req = id.strip_prefix(&format!("req.{name}."));
        if !ways && req.is_none_or(|req| req.starts_with("health.") || req.starts_with("override."))
        {
            continue;
        }
        ask_examples(&mut player, &mut running, &answering, id, &mut r).await;
    }
    // Last: a note can move on what a request's example is about, such as a seat's wait.
    let mut notes = Vec::new();
    if by_envelope {
        notes = give_to_inboxes(&mut player, &mut running, &answering, &unit, &mut r).await;
    }
    end(running, &answering, &name, &mut r).await;
    drop(answering);
    for sent in notes {
        if sent.named && player.hub.ended_by(&sent.inbox, &sent.place) {
            r.findings.push(format!(
                "{}: {name} refuses a note it takes by its envelope",
                sent.from
            ));
        }
    }
    r.findings.extend(player.check_published(&unit));
    r
}

/// A note that the player has put on the hub for an inbox.
struct Sent {
    inbox: NoteReader,
    /// The inbox names the seat, so the unit serves it ([`inbox_seat`]).
    named: bool,
    from: String,
    place: Place,
    /// The example that it is; `None`, it is the inbox's own.
    example: Option<Value>,
}

/// Give the fixture's seat to its most specific readers. A broader observer gets
/// its own probe and may end its copy of the seat's notes.
fn inbox_seat(
    inbox: &NoteReader,
    open: &[NoteReader],
    own: &str,
    served: Option<&str>,
) -> Option<(String, bool)> {
    if let Some(key) = served {
        let subject = format!("note.{key}");
        let serves = |filter: &String| {
            matches(filter, &subject)
                && !open.iter().flat_map(|i| &i.filters).any(|other| {
                    other != filter && covers(filter, other) && matches(other, &subject)
                })
        };
        if inbox.filters.iter().any(serves) {
            return Some((key.to_owned(), true));
        }
    }
    let fallback = if served.is_some() { PLAYED_SEAT } else { own };
    let seat = seat_read(&inbox.filters, fallback, None)?;
    let named = inbox.filters.contains(&format!("note.{seat}"));
    Some((seat, named))
}

/// The notes of a unit that takes them by their envelopes alone ([`ENVELOPE`]), given to the
/// inboxes that it has open: to each, as soon as it is open and whichever the unit reads
/// first, one of a kind that no contract names; and to the first that has taken its own,
/// each `ok` example of the notes that the unit consumes, one after another: to one that
/// names its seat, where one is open. An inbox has each one given to it, and holds it or
/// settles it as it does; one that names the seat is not to end it. One closed before it took
/// its note is waited for no more, and an example goes to the next. The unit does not read
/// their bodies, so a `bad` example is not given: it is in [`Report::not_run`]. The first
/// inbox is waited for: the unit has what opens it, such as a seat, by the player's
/// fixtures.
///
/// The last are those open once the unit, all given, has answered its health. Where a task
/// of the unit's own opens inboxes, the answer does not wait for it by itself: its
/// `checks` wait until what a taken note opens is open.
async fn give_to_inboxes(
    player: &mut Player,
    running: &mut Running,
    answering: &Answering,
    unit: &UnitToml,
    r: &mut Report,
) -> Vec<Sent> {
    let mut given = Vec::new();
    let (hub, name, own) = (player.hub.clone(), &unit.name, player.seat.clone());
    let served = player.served().map(str::to_owned);
    let served = served.as_deref();
    let ended = |r: &mut Report| {
        r.findings
            .push(format!("{name} ended before it took a note"));
    };
    // Refused, it is a finding already ([`Player::refused_reads`]).
    let opened =
        |h: &MemoryHub| !h.note_readers(name).is_empty() || !player.refused_reads(unit).is_empty();
    if !on_the_hub(running, answering, &hub, opened).await {
        ended(r);
        return given;
    }
    if hub.note_readers(name).is_empty() {
        return given;
    }
    let mut examples = VecDeque::new();
    for id in unit.consumes.iter().filter(|id| id.starts_with("note.")) {
        match player.contracts.examples(id) {
            Ok((ok, bad)) => {
                let example = |ex: Example| (ex.report_name(), ex.value);
                examples.extend(ok.into_iter().map(example));
                r.not_run.extend(bad.iter().map(Example::report_name));
            }
            Err(e) => r.findings.push(e),
        }
    }
    // Each inbox that has been given its own note, and each that has taken it.
    let (mut met, mut ready) = (BTreeSet::new(), BTreeSet::new());
    let mut out: Vec<Sent> = Vec::new();
    // The unit has answered its health since the last note.
    let mut answered = false;
    loop {
        // Closed before it took its own: if it opens again, it is a new one.
        let open = hub.note_readers(name);
        for sent in std::mem::take(&mut out) {
            if hub.given(&sent.inbox, &sent.place) > 0 {
                if sent.example.is_none() {
                    ready.insert(sent.inbox.clone());
                }
                r.played.push(sent.from.clone());
                given.push(sent);
            } else if open.contains(&sent.inbox) {
                out.push(sent);
            } else if let Some(note) = sent.example {
                examples.push_front((sent.from, note));
            } else {
                met.remove(&sent.inbox);
            }
        }
        let mut next = Vec::new();
        let mut seats = Vec::new();
        for inbox in &open {
            let first = met.insert(inbox.clone());
            let Some((seat, named)) = inbox_seat(inbox, &open, &own, served) else {
                if first {
                    r.findings.push(format!(
                        "{name} reads notes by {:?}, which no seat's notes match",
                        inbox.filters
                    ));
                }
                continue;
            };
            if first {
                let note = json!({
                    "env": { "id": "", "kind": "note.x-kit-unread", "v": 1,
                             "sender": OPERATOR, "time": utc_stamp(player.clock.now()) },
                    "body": {},
                });
                next.push((
                    inbox,
                    seat.clone(),
                    named,
                    format!("{ENVELOPE} to {seat}"),
                    note,
                    false,
                ));
            }
            seats.push((inbox, seat, named));
        }
        // To one that names its seat, where one is open: what it does with them is judged.
        let has_named = seats.iter().any(|(_, _, named)| *named);
        let mut takers = seats
            .into_iter()
            .filter(|(_, _, named)| *named == has_named);
        if !out.iter().any(|sent| sent.example.is_some())
            && let Some((inbox, seat, named)) = takers.find(|(i, _, _)| ready.contains(*i))
            && let Some((from, note)) = examples.pop_front()
        {
            next.push((inbox, seat, named, from, note, true));
        }
        for (inbox, seat, named, from, note, example) in next {
            answered = false;
            player.seat = seat;
            match player.give(&note, true) {
                Ok((_, place)) => out.push(Sent {
                    inbox: inbox.clone(),
                    named,
                    from,
                    place,
                    example: example.then_some(note),
                }),
                Err(e) => r.findings.push(format!("{from}: {e}")),
            }
        }
        if !out.is_empty() {
            let moved = |h: &MemoryHub| {
                let open = h.note_readers(name);
                open.iter().any(|i| !met.contains(i))
                    || out
                        .iter()
                        .any(|s| h.given(&s.inbox, &s.place) > 0 || !open.contains(&s.inbox))
            };
            if !on_the_hub(running, answering, &hub, moved).await {
                ended(r);
                return given;
            }
        } else if answered {
            break;
        } else {
            let asked = player.ask_at(name, "health", json!({}));
            let (id, place) = asked.expect("health is asked of any unit");
            let answer = wait(running, answering, |s| finished(s, &id, &place));
            if answer.await.is_none() {
                return given;
            }
            if reply_to(player, &id).is_none() {
                r.findings.push(format!(
                    "req.{name}.health: no answer while checking inboxes"
                ));
            }
            answered = true;
        }
    }
    for (from, _) in examples {
        r.findings
            .push(format!("{from}: {name} has no inbox open to take it"));
    }
    given
}

/// Wait on the hub until `done`; `false` where the service ended first, or the player could
/// not answer what it asked.
async fn on_the_hub(
    running: &mut Running,
    answering: &Answering,
    hub: &MemoryHub,
    done: impl Fn(&MemoryHub) -> bool,
) -> bool {
    tokio::select! {
        biased;
        () = hub.until(done) => true,
        () = answering.failed() => false,
        _ = running.wait(|_| false) => false,
    }
}

/// Stop the service first, so that all it does is in what is checked; or end it, where
/// it waits on an answer that the player could not give, before or as it stops.
async fn end(running: Running, answering: &Answering, name: &str, r: &mut Report) {
    if let Some(Err(e)) = running.stop_unless(answering.failed()).await {
        r.findings.push(format!("{name} stopped with {e}"));
    }
    r.findings.extend(answering.findings());
}

/// Wait on the service until `done`; `None` where the player could not answer what the
/// unit asked, which the unit may wait on.
async fn wait(
    running: &mut Running,
    answering: &Answering,
    done: impl Fn(&Status) -> bool,
) -> Option<Status> {
    tokio::select! {
        status = running.wait(done) => Some(status),
        () = answering.failed() => None,
    }
}

fn finished(status: &Status, id: &str, place: &Place) -> bool {
    status.settled.contains(place) || status.deferred.iter().any(|request| request == id)
}

fn reply_to(player: &Player, id: &str) -> Option<Reply> {
    player
        .reply(id)
        .and_then(|m| Reply::of(&m.body))
        .map(|(_, r)| r)
}

/// Give each example of `id`; false when the unit is stuck and nothing more can be given.
async fn play(
    player: &mut Player,
    running: &mut Running,
    answering: &Answering,
    id: &str,
    r: &mut Report,
) -> bool {
    let Ok((ok, bad)) = player
        .contracts
        .examples(id)
        .map_err(|e| r.findings.push(e))
    else {
        return true;
    };
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let place = match player.give_example(id, &ex.value, good) {
                Ok(given) => given.place,
                Err(e) => {
                    r.findings.push(format!("{}: {e}", ex.report_name()));
                    continue;
                }
            };
            // By its place: one whose envelope the kit cannot read has no id.
            let seen = |s: &Status| s.handled.iter().any(|(p, _, _)| *p == place);
            let Some(status) = wait(running, answering, |s| seen(s) || s.stuck.is_some()).await
            else {
                return false;
            };
            r.played.push(ex.report_name());
            let handled = status.handled.iter().find(|(p, _, _)| *p == place);
            match (handled.map(|(_, _, h)| h), good) {
                (Some(Handled::Done), true) | (Some(Handled::Refused(_)), false) => {}
                (Some(h), _) => r.findings.push(format!("{}: {h:?}", ex.report_name())),
                (None, _) => {
                    r.findings.push(format!(
                        "{}: the unit is stuck: {:?}",
                        ex.report_name(),
                        status.stuck
                    ));
                    return false;
                }
            }
        }
    }
    true
}

/// Ask each example request of `id`: each `ok` one, which passes its contract, is
/// accepted or done, and each `bad` one refused, or, where the kit cannot read its
/// envelope, acknowledged with no reply. Each reply names the request. Of a unit's ways
/// out (`override.<unit>.v<N>`), an `ok` example of the kit's `skip` or `unskip` acts on
/// what is set aside, which no example gives: it is answered either way, and the kit's
/// own tests hold what it does. An `ok` one that the unit puts off
/// ([`Unit::way_or_later`](crate::Unit::way_or_later)) is taken, and the unit's own tests
/// hold how it ends; a `bad` one put off is a finding.
async fn ask_examples(
    player: &mut Player,
    running: &mut Running,
    answering: &Answering,
    id: &str,
    r: &mut Report,
) {
    let Ok((ok, bad)) = player
        .contracts
        .examples(id)
        .map_err(|e| r.findings.push(e))
    else {
        return;
    };
    let ways = split_version(id).is_some_and(|(stem, _)| stem.starts_with("override."));
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let file = ex.report_name();
            if good {
                for e in player.contracts.check(id, &ex.value) {
                    r.findings.push(format!("{file}: {e}"));
                }
            }
            let kit_way = ways && matches!(ex.value["body"]["way"].as_str(), Some(SKIP | UNSKIP));
            let earlier = running.status().deferred;
            let given = match player.give_example(id, &ex.value, good) {
                Ok(given) => given,
                Err(e) => {
                    r.findings.push(format!("{file}: {e}"));
                    continue;
                }
            };
            // By its place: a bad example may share its id with another.
            // A pass settles the shared delivery without answering. The player
            // also takes the addressed copy as that host. Judge its answer.
            let destination = |s: &Status| {
                s.passed
                    .iter()
                    .find(|(from, _)| *from == given.place)
                    .map_or_else(|| given.place.clone(), |(_, to)| to.clone())
            };
            // Not yet is no answer, and none follows while the player's clock stands.
            let times = |deferred: &[String]| {
                let id = given.id.as_ref();
                deferred.iter().filter(|d| Some(*d) == id).count()
            };
            let put_off = |s: &Status| times(&s.deferred) > times(&earlier);
            let Some(status) = wait(running, answering, |s| {
                s.settled.contains(&destination(s)) || put_off(s)
            })
            .await
            else {
                return;
            };
            r.played.push(file.clone());
            if put_off(&status) && !status.settled.contains(&destination(&status)) {
                if !good {
                    r.findings.push(format!("{file}: not refused, but put off"));
                }
                continue;
            }
            if status.unread.contains(&destination(&status)) {
                if good {
                    r.findings.push(format!("{file}: the kit cannot read it"));
                }
                continue;
            }
            let reply = given
                .reply
                .as_deref()
                .and_then(|subject| player.hub.take_reply(subject))
                .and_then(|m| Reply::of(&m.body));
            match reply {
                None => r.findings.push(format!("{file}: no reply")),
                Some((to, _)) if given.id.as_ref().is_some_and(|id| *id != to) => {
                    r.findings
                        .push(format!("{file}: a reply to {to}, not to it"));
                }
                Some(_) if good && kit_way => {}
                Some((_, reply)) if good == (reply.state == State::Refused) => {
                    r.findings.push(format!("{file}: {reply:?}"));
                }
                Some(_) => {}
            }
        }
    }
}

/// The contract tests of the documents that a unit reads: each document of a contract in
/// its `consumes` (`doc.`) is written by its owner, and the unit's reader, `read`, is
/// given the hub as the unit connects and the document's name. It accepts each good
/// document and refuses each bad one, by `Ok` and `Err`. The documents are the contract's
/// examples under their file names; give others, and their keys, as
/// [`Fixtures`](crate::testing::player::Fixtures) in [`documents_with`].
pub async fn documents<F, Fut>(contracts: &[PathBuf], unit_toml: &Path, read: F) -> Report
where
    F: Fn(Arc<dyn Hub>, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    documents_with(contracts, unit_toml, |_| {}, read).await
}

/// [`documents`], with the player first made ready by `prepare`: it gives the player's
/// fixtures, the documents of a contract under the keys that the reader takes.
pub async fn documents_with<F, Fut>(
    contracts: &[PathBuf],
    unit_toml: &Path,
    prepare: impl FnOnce(&mut Player),
    read: F,
) -> Report
where
    F: Fn(Arc<dyn Hub>, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    player.limit_reads(&unit);
    prepare(&mut player);
    r.findings.extend(player.check_fixtures(&unit));
    let (cases, findings) = player.doc_cases(&unit);
    r.findings.extend(findings);
    let hub = player.connect(&player.identity(&unit.name));
    for case in cases {
        if let Err(e) = player.give_doc(&case).await {
            r.findings.push(e);
            continue;
        }
        let read = read(Arc::clone(&hub), case.name.clone()).await;
        r.played.push(case.from.clone());
        match (case.good, read) {
            (true, Err(e)) => r.findings.push(format!(
                "{}: the unit refuses {}: {e}",
                case.from, case.name
            )),
            (false, Ok(())) => r.findings.push(format!(
                "{}: the unit reads {}, which is bad",
                case.from, case.name
            )),
            _ => {}
        }
    }
    r.findings.extend(player.refused_reads(&unit));
    r
}

/// The contract tests of the files that a unit reads: each example of a `file.` contract
/// in its `consumes` is given to `read`, the unit's reader, as the value that the file
/// reads as (`contracts/README.md`, "What a schema describes"). It accepts each `ok`
/// example, with a field it does not know where the schema allows one, and refuses each
/// `bad` one, by `Ok` and `Err`. The reader takes the value to its own form: a file of
/// its own path, TOML, or JSON.
pub fn files(
    contracts: &[PathBuf],
    unit_toml: &Path,
    mut read: impl FnMut(&str, &Value) -> Result<(), String>,
) -> Report {
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    for id in unit.consumes.iter().filter(|id| id.starts_with("file.")) {
        let Ok((ok, bad)) = player
            .contracts
            .examples(id)
            .map_err(|e| r.findings.push(e))
        else {
            continue;
        };
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                let value = match good {
                    true => player.contracts.with_unknown(id, &ex.value),
                    false => ex.value.clone(),
                };
                let file = ex.report_name();
                match (good, read(id, &value)) {
                    (true, Err(e)) => r.findings.push(format!("{file}: the unit refuses it: {e}")),
                    (false, Ok(())) => r.findings.push(format!("{file}: the unit reads it")),
                    _ => {}
                }
                r.played.push(file);
            }
        }
    }
    r
}

/// Play each command example's input. Check the actual output and exit together
/// with that input, except when the command refused a bad example.
pub fn command(contracts: &[PathBuf], unit_toml: &Path, cmd: &dyn Command) -> Report {
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    let contracts = &mut player.contracts;
    let mut out = Vec::new();
    let code = command::run(
        cmd,
        &["health".into(), "--json".into()],
        &mut std::io::empty(),
        &mut out,
        &mut std::io::sink(),
    );
    r.played.push(format!("{} health", unit.name));
    match serde_json::from_slice(&out) {
        Ok(v) => r.findings.extend(
            contracts
                .check("health.v1", &v)
                .into_iter()
                .map(|e| format!("health: {e}")),
        ),
        Err(e) => r.findings.push(format!("health (exit {code}): {e}")),
    }
    for id in unit.provides.iter().filter(|id| id.starts_with("cmd.")) {
        let Ok((ok, bad)) = contracts.examples(id).map_err(|e| r.findings.push(e)) else {
            continue;
        };
        let path = contracts.schema(id).expect("listed");
        let lines = match command_has_lines(path) {
            Ok(lines) => lines,
            Err(e) => {
                r.findings.push(format!("{id}: {e}"));
                continue;
            }
        };
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                let file = ex.report_name();
                let record = match play_command(cmd, cmd.words(id), ex.value, lines) {
                    Ok(None) => {
                        r.not_run.push(file);
                        continue;
                    }
                    Ok(Some(record)) => record,
                    Err(e) => {
                        r.played.push(file.clone());
                        r.findings.push(format!("{file}: {e:#}"));
                        continue;
                    }
                };
                if good || record["exit"] == 0 {
                    let errors = contracts.check(id, &record);
                    if !errors.is_empty() {
                        r.findings.push(format!("{file}: {}", errors.join("; ")));
                    }
                }
                r.played.push(file);
            }
        }
    }
    r
}

/// Check a single record from a unit's own test. For several, reuse [Contracts::check].
pub fn check(roots: &[PathBuf], id: &str, record: &Value) -> Vec<String> {
    match Contracts::open(roots) {
        Ok(mut contracts) => contracts.check(id, record),
        Err(e) => vec![e],
    }
}

/// `expected` holds of `got`: each field it names is there and the same, recursively.
pub fn within(expected: &Value, got: &Value) -> bool {
    match (expected, got) {
        (Value::Object(e), Value::Object(g)) => e
            .iter()
            .all(|(k, v)| g.get(k).is_some_and(|w| within(v, w))),
        _ => expected == got,
    }
}

fn command_has_lines(path: &Path) -> anyhow::Result<bool> {
    fn names_lines(schema: &Value) -> bool {
        schema["properties"].get("lines").is_some()
            || schema["oneOf"]
                .as_array()
                .is_some_and(|arms| arms.iter().any(names_lines))
    }
    Ok(names_lines(&serde_json::from_slice(&std::fs::read(path)?)?))
}

/// Keep the input half intact. Only the arguments of the run see the temporary paths.
fn play_command(
    cmd: &dyn Command,
    words: Vec<String>,
    mut record: Value,
    lines: bool,
) -> anyhow::Result<Option<Value>> {
    let fields = record
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("expected a command example"))?;
    for output in ["lines", "result", "exit"] {
        fields.remove(output);
    }
    if fields
        .keys()
        .any(|k| !matches!(k.as_str(), "args" | "request" | "binding" | "env" | "input"))
    {
        return Ok(None);
    }

    let dir = OwnedDir::new("kit-command")?;
    let Some((argv, request_stdin)) = command_args(words, &record, dir.path())? else {
        return Ok(None);
    };
    let input = match record.get("input") {
        Some(Value::String(s)) => format!("{s}\n"),
        Some(_) => anyhow::bail!("input must be a string"),
        None => String::new(),
    };
    let mut parsed = command::parse(&argv, &mut request_stdin.as_bytes());
    if let Ok(ctx) = &mut parsed
        && let Some(value) = record.get("env")
    {
        let vars: std::collections::BTreeMap<String, String> =
            serde_json::from_value(value.clone())?;
        ctx.env = vars
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
    }
    let mut out = Vec::new();
    let code = command::run_parsed(
        cmd,
        &argv,
        parsed,
        &mut input.as_bytes(),
        &mut out,
        &mut std::io::sink(),
    );
    record_output(&mut record, code, &out, lines)?;
    Ok(Some(record))
}

fn command_args(
    mut argv: Vec<String>,
    record: &Value,
    dir: &Path,
) -> anyhow::Result<Option<(Vec<String>, String)>> {
    let args: Vec<String> = serde_json::from_value(record["args"].clone())?;
    let mut request_file = false;
    for arg in command::arguments(&args, true) {
        match arg? {
            Arg::Json => argv.push("--json".into()),
            Arg::Word(word) => argv.push(word.into()),
            Arg::File { flag, path, inline } => {
                let mut file = path.to_owned();
                if flag != "--host-file" {
                    let key = &flag[2..];
                    let Some(value) = record.get(key) else {
                        return Ok(None);
                    };
                    request_file |= key == "request";
                    let target = dir.join(format!("{key}.json"));
                    std::fs::write(&target, serde_json::to_vec(value)?)?;
                    file = target
                        .into_os_string()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("temporary path is not UTF-8"))?;
                }
                if inline {
                    argv.push(format!("{flag}={file}"));
                } else {
                    argv.extend([flag.into(), file]);
                }
            }
        }
    }
    if !argv.iter().any(|a| a == "--json") {
        argv.push("--json".into());
    }
    // A fixture with no request flag supplies the request on stdin for parsing.
    // The input line belongs to the command after parsing, even in that case.
    let mut request_stdin = String::new();
    if !request_file && let Some(request) = record.get("request") {
        argv.extend(["--request".into(), "-".into()]);
        request_stdin = request.to_string();
    }
    Ok(Some((argv, request_stdin)))
}

fn record_output(record: &mut Value, code: i32, out: &[u8], lines: bool) -> anyhow::Result<()> {
    record["exit"] = code.into();
    let mut printed = Vec::new();
    if code == command::EXIT_USAGE {
        anyhow::ensure!(out.is_empty(), "exit 2 with standard output");
    } else {
        for line in std::str::from_utf8(out)?.lines() {
            printed.push(
                serde_json::from_str::<Value>(line)
                    .map_err(|e| anyhow::anyhow!("invalid JSON line: {e}"))?,
            );
        }
        record["result"] = printed
            .pop()
            .ok_or_else(|| anyhow::anyhow!("printed no result"))?;
    }
    if lines {
        anyhow::ensure!(
            printed.iter().all(Value::is_object),
            "a line is not an object"
        );
        record["lines"] = Value::Array(printed);
    } else {
        anyhow::ensure!(printed.is_empty(), "unexpected lines before the result");
    }
    Ok(())
}

/// Every contract under `roots`: its schema uses only the allowed words, it has an `ok`
/// and a `bad` example, every `ok` example passes and every `bad` one fails.
pub fn examples(roots: &[PathBuf]) -> Report {
    let mut r = Report {
        unit: "contracts".into(),
        ..Report::default()
    };
    let mut contracts = match Contracts::open(roots) {
        Ok(c) => c,
        Err(e) => {
            r.findings.push(e);
            return r;
        }
    };
    let ids: Vec<String> = contracts.ids().map(str::to_owned).collect();
    for id in ids {
        let schema = contracts.schema(&id).expect("listed").to_owned();
        r.findings.extend(contracts.schemas.check_words(&schema));
        let (ok, bad) = match contracts.examples(&id) {
            Ok(e) => e,
            Err(e) => {
                r.findings.push(e);
                continue;
            }
        };
        if ok.is_empty() || bad.is_empty() {
            r.findings
                .push(format!("{id} needs an ok and a bad example"));
        }
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                let file = ex.report_name();
                let errors = contracts.check(&id, &ex.value);
                match (good, errors.is_empty()) {
                    (true, false) => r.findings.push(format!("{file}: {}", errors.join("; "))),
                    (false, true) => r.findings.push(format!("{file}: passes")),
                    _ => {}
                }
                r.played.push(file);
            }
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Service, Unit};

    fn roots() -> Vec<PathBuf> {
        crate::testing::data::sample_contracts()
    }

    #[test]
    fn a_program_of_a_pack_reads_the_pack() {
        assert_eq!(pack_of(Path::new("/p/tests/kit")), Some("/p".into()));
        // Also where the pack is at the path of the checkout.
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert_eq!(pack_of(&checkout.join("tests/kit")), Some(checkout.into()));
        for built in ["/t/debug/deps/kit-1", "/t/debug/kit"] {
            assert_eq!(pack_of(Path::new(built)), None);
        }
    }

    #[test]
    fn command_args_add_json_only_when_absent() {
        let dir = OwnedDir::new("kit-args").unwrap();
        for args in [json!(["--json"]), json!([])] {
            let record = json!({"args":args,"request":{"n":1}});
            let (argv, stdin) = command_args(vec!["ask".into()], &record, dir.path())
                .unwrap()
                .unwrap();
            assert_eq!(argv, ["ask", "--json", "--request", "-"]);
            assert_eq!(stdin, r#"{"n":1}"#);
        }
    }

    #[test]
    fn only_the_last_line_is_the_result_and_usage_has_none() {
        let mut record = json!({});
        record_output(&mut record, 0, b"{\"n\":1}\n{\"n\":2}\n{}\n", true).unwrap();
        assert_eq!(
            record,
            json!({"lines":[{"n":1},{"n":2}],"result":{},"exit":0})
        );
        let mut usage = json!({});
        record_output(&mut usage, 2, b"", false).unwrap();
        assert_eq!(usage, json!({"exit":2}));
        assert!(record_output(&mut usage, 2, b"{}\n", false).is_err());
    }

    struct Idle;

    #[tokio::test]
    async fn a_synthetic_request_cannot_wait_past_deferral_or_unread_settlement() {
        struct Silent;
        #[async_trait::async_trait]
        impl Unit for Silent {
            async fn answer_or_later(
                &self,
                _: &crate::Ctx,
                msg: &crate::Message,
                _: Reply,
            ) -> crate::hub::Result<bool> {
                if msg.env.kind.ends_with(".health") {
                    Ok(false)
                } else {
                    Err(crate::hub::HubError::Invalid("no answer".into()))
                }
            }
        }
        let mut player = Player::new(&roots()).unwrap();
        let mut running = Service::new("asker", "v1", player.connect("asker"))
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .start(Silent)
            .await
            .unwrap();
        let (health, first) = player.ask_at("asker", "health", json!({})).unwrap();
        let (skip, second) = player
            .ask_at(
                "asker",
                "override",
                json!({"way":"skip", "item":{"id":"absent"}, "reason":"test"}),
            )
            .unwrap();
        let status = running
            .wait(|s| s.deferred.contains(&health) && s.unread.contains(&second))
            .await;
        assert!(!finished(&status, "other", &first));
        assert!(finished(&status, &health, &first));
        assert!(finished(&status, &skip, &second));
    }

    #[async_trait::async_trait]
    impl Unit for Idle {}

    /// A request of the unit's that the player cannot answer ends the wait on the unit,
    /// as the unit's own wait on that answer would not on a clock that stands still.
    #[tokio::test]
    async fn a_wait_ends_where_the_player_cannot_answer() {
        let player = Player::new(&roots()).unwrap();
        let unit = UnitToml {
            name: "asker".into(),
            job: String::new(),
            platforms: Vec::new(),
            provides: Vec::new(),
            consumes: vec!["req.keeper.count.v1".into()],
            commands: Vec::new(),
        };
        player.hub.cut("reply.keeper.count", 0);
        let answering = player.answer_requests(&unit).await;
        let mut running = Service::new("asker", "v1", player.connect("asker"))
            .boot(std::time::UNIX_EPOCH.into(), None)
            .started(std::time::UNIX_EPOCH.into())
            .start(Idle)
            .await
            .unwrap();
        let asker = player.connect("asker");
        let until = crate::Clock::now(&player.clock) + chrono::Duration::days(1);
        // Its answer never comes, and the ask waits for a day that never comes.
        let ask = tokio::spawn(async move {
            let count = crate::Draft::new("req.keeper.count", json!({ "n": 1 }));
            drop(asker.request(count, until).await);
        });
        assert!(wait(&mut running, &answering, |_| false).await.is_none());
        ask.abort();
        let findings = answering.findings();
        assert!(findings[0].contains("req.keeper.count"), "{findings:?}");
    }

    /// Reads the keeper's shelf, then asks the keeper to count: a dependency of the work
    /// that it does for each message.
    struct Follow;

    #[async_trait::async_trait]
    impl Unit for Follow {
        async fn handle(&self, ctx: &crate::Ctx, _: &crate::Message) -> crate::Handled {
            drop(ctx.hub.doc_get("doc.keeper.shelf.1").await);
            let until = ctx.hub.clock().now() + chrono::Duration::days(1);
            let count = crate::Draft::new("req.keeper.count", json!({ "n": 1 }));
            drop(ctx.hub.request(count, until).await);
            crate::Handled::Done
        }
    }

    /// An answer that the player cannot give, asked by work that runs as the service is
    /// stopped, ends the service rather than the stop waiting for that work.
    #[tokio::test]
    async fn a_failed_answer_ends_a_service_as_it_stops() {
        let player = Player::new(&roots()).unwrap();
        let unit = UnitToml {
            name: "asker".into(),
            job: String::new(),
            platforms: Vec::new(),
            provides: Vec::new(),
            consumes: vec!["req.keeper.count.v1".into()],
            commands: Vec::new(),
        };
        player.hub.cut("reply.keeper.count", 0);
        let answering = player.answer_requests(&unit).await;
        let gate = player.hub.gate("get:doc.keeper.shelf.1");
        let running = Service::new("asker", "v1", player.connect("asker"))
            .boot(std::time::UNIX_EPOCH.into(), None)
            .started(std::time::UNIX_EPOCH.into())
            .consume(&["evt.feed.>"])
            .start(Follow)
            .await
            .unwrap();
        let said = crate::Draft::new("evt.feed.say", json!({ "text": "x" }));
        player.connect("feed").publish(said).await.unwrap();
        // The unit has the message, and the stop begins before it asks.
        gate.reached().await;
        let mut r = Report::default();
        {
            let ending = end(running, &answering, "asker", &mut r);
            tokio::pin!(ending);
            assert!(futures::poll!(&mut ending).is_pending());
            assert!(answering.findings().is_empty());
            gate.open();
            ending.await;
        }
        assert!(
            r.findings.iter().any(|f| f.contains("req.keeper.count")),
            "{:?}",
            r.findings
        );
    }
}

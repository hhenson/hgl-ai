//! One call that makes the contract tests of page 5 (design/v3/5-build-and-change.md)
//! from a `unit.toml`: for each contract the unit provides, all it publishes is checked
//! against the schema; for each it consumes, it accepts every `ok` example, with fields
//! it does not know, and refuses every `bad` one without failing. The unit reads only what
//! it consumes. [`documents`] and [`files`] give the documents and files it consumes to the
//! unit's reader.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::command::{self, Command};
use crate::hub::{Hub, matches};
use crate::service::{Handled, Running, Status};
use crate::testing::player::{Answering, Contracts, Player, UnitToml, split_version};
use crate::way::{Reply, SKIP, State, UNSKIP};

/// `contracts/common/` of the checkout: the shapes every unit reads (`envelope.v1`,
/// `reply.v1`, `health.v1`, ...). A test that has contracts of its own lists them beside it.
pub fn common() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../contracts/common")
}

/// What a contract test played and found. Empty findings: it passed.
#[derive(Debug, Default)]
pub struct Report {
    pub unit: String,
    pub played: Vec<String>,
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
    let ask = |player: &mut Player, what: &str, body: Value| player.ask(&name, what, body);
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
            Ok(id) => {
                if wait(&mut running, &answering, |s| s.answered.contains(&id))
                    .await
                    .is_none()
                {
                    break;
                }
                r.played.push(format!("req.{name}.{what}"));
                let reply = reply_to(&player, &id);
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
    for id in &unit.consumes {
        if !id.starts_with("evt.") && !id.starts_with("note.") {
            continue;
        }
        let kind = id.rsplit_once(".v").map_or(id.as_str(), |(k, _)| k);
        // A note goes to the seat the unit reads; an event is read by its kind.
        let note_seat = running
            .filters()
            .iter()
            .find_map(|f| f.strip_prefix("note."));
        let reads = match kind.starts_with("note.") {
            true => note_seat.is_some(),
            false => running.filters().iter().any(|f| matches(f, kind)),
        };
        if !reads {
            r.findings
                .push(format!("{name} consumes {id} but reads no subject of it"));
            continue;
        }
        if let Some(seat) = note_seat.filter(|s| !s.contains(['*', '>'])) {
            player.seat = seat.to_owned();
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
    end(running, &answering, &name, &mut r).await;
    drop(answering);
    r.findings.extend(player.check_published(&unit));
    r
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
                    r.findings.push(format!("{}: {e}", ex.file.display()));
                    continue;
                }
            };
            // By its place: one whose envelope the kit cannot read has no id.
            let seen = |s: &Status| s.handled.iter().any(|(p, _, _)| *p == place);
            let Some(status) = wait(running, answering, |s| seen(s) || s.stuck.is_some()).await
            else {
                return false;
            };
            r.played.push(ex.file.display().to_string());
            let handled = status.handled.iter().find(|(p, _, _)| *p == place);
            match (handled.map(|(_, _, h)| h), good) {
                (Some(Handled::Done), true) | (Some(Handled::Refused(_)), false) => {}
                (Some(h), _) => r.findings.push(format!("{}: {h:?}", ex.file.display())),
                (None, _) => {
                    r.findings.push(format!(
                        "{}: the unit is stuck: {:?}",
                        ex.file.display(),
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
/// own tests hold what it does.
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
            let file = ex.file.display();
            if good {
                for e in player.contracts.check(id, &ex.value) {
                    r.findings.push(format!("{file}: {e}"));
                }
            }
            let kit_way = ways && matches!(ex.value["body"]["way"].as_str(), Some(SKIP | UNSKIP));
            let given = match player.give_example(id, &ex.value, good) {
                Ok(given) => given,
                Err(e) => {
                    r.findings.push(format!("{file}: {e}"));
                    continue;
                }
            };
            // By its place: a bad example may share its id with another.
            let Some(status) = wait(running, answering, |s| s.settled.contains(&given.place)).await
            else {
                return;
            };
            r.played.push(ex.file.display().to_string());
            if status.unread.contains(&given.place) {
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
                r.played.push(ex.file.display().to_string());
                let file = ex.file.display();
                match (good, read(id, &value)) {
                    (true, Err(e)) => r.findings.push(format!("{file}: the unit refuses it: {e}")),
                    (false, Ok(())) => r.findings.push(format!("{file}: the unit reads it")),
                    _ => {}
                }
            }
        }
    }
    r
}

/// The contract tests of a unit that is a command. Each example of a `cmd.` contract it
/// provides is `{"args": [...], "request": ..., "result": ..., "exit": N}`: an `ok` one
/// is run and what it printed is checked as such an example; a `bad` one must fail.
pub fn command(contracts: &[PathBuf], unit_toml: &Path, cmd: &dyn Command) -> Report {
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    let (code, health) = run(cmd, &["health".into()], None);
    r.played.push(format!("{} health", unit.name));
    match health {
        Ok(v) => r.findings.extend(
            player
                .contracts
                .check("health.v1", &v)
                .into_iter()
                .map(|e| format!("health: {e}")),
        ),
        Err(e) => r.findings.push(format!("health (exit {code}): {e}")),
    }
    for id in unit.provides.iter().filter(|id| id.starts_with("cmd.")) {
        let Ok((ok, bad)) = player
            .contracts
            .examples(id)
            .map_err(|e| r.findings.push(e))
        else {
            continue;
        };
        for (examples, good) in [(ok, true), (bad, false)] {
            for ex in examples {
                r.played.push(ex.file.display().to_string());
                let args: Vec<String> = ex.value["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(Into::into))
                            .collect()
                    })
                    .unwrap_or_default();
                let request = ex.value.get("request");
                let (code, printed) = run(cmd, &args, request);
                let file = ex.file.display();
                // The example's exit, and its result's fields; what is printed may add more.
                // A bad one's exit is a detail of how it fails, where it names one.
                let exit = ex.value.get("exit").and_then(Value::as_i64);
                let wanted = exit.unwrap_or(if good { 0 } else { 1 });
                if i64::from(code) != wanted && (good || wanted != 0) {
                    r.findings.push(format!(
                        "{file}: exit {code}, where the example has {wanted}"
                    ));
                }
                match (good, printed) {
                    (true, Ok(result)) => {
                        let mut ran = json!({ "args": args, "result": result, "exit": code });
                        if let Some(req) = request {
                            ran["request"] = req.clone();
                        }
                        for e in player.contracts.check(id, &ran) {
                            r.findings.push(format!("{file}: what it printed: {e}"));
                        }
                        if let Some(expected) = ex.value.get("result")
                            && !within(expected, &ran["result"])
                        {
                            r.findings.push(format!(
                                "{file}: it printed {}, where the example has {expected}",
                                ran["result"]
                            ));
                        }
                    }
                    (true, Err(e)) => r.findings.push(format!("{file}: exit {code}: {e}")),
                    // A bad one fails, whatever exit its example names, as it says.
                    (false, _) if code == 0 => {
                        r.findings.push(format!("{file}: a bad example exits 0"));
                    }
                    (false, Ok(result)) => {
                        if let Some(expected) = ex.value.get("result")
                            && !within(expected, &result)
                        {
                            r.findings.push(format!(
                                "{file}: it printed {result}, where the example has {expected}"
                            ));
                        }
                    }
                    (false, Err(e)) => {
                        if let Some(expected) = ex.value.get("result") {
                            r.findings.push(format!(
                                "{file}: it printed no result, where the example has {expected}: {e}"
                            ));
                        }
                    }
                }
            }
        }
    }
    r
}

/// `expected` holds of `got`: each field it names is there and the same, recursively.
fn within(expected: &Value, got: &Value) -> bool {
    match (expected, got) {
        (Value::Object(e), Value::Object(g)) => e
            .iter()
            .all(|(k, v)| g.get(k).is_some_and(|w| within(v, w))),
        _ => expected == got,
    }
}

fn run(
    cmd: &dyn Command,
    args: &[String],
    request: Option<&Value>,
) -> (i32, Result<Value, String>) {
    let mut argv = args.to_vec();
    argv.push("--json".into());
    let stdin = match request {
        Some(req) => {
            argv.extend(["--request".into(), "-".into()]);
            req.to_string()
        }
        None => String::new(),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = command::run(cmd, &argv, &mut stdin.as_bytes(), &mut out, &mut err);
    let printed = serde_json::from_slice(&out).map_err(|e| {
        format!(
            "printed no JSON ({e}): {}",
            String::from_utf8_lossy(&err).trim()
        )
    });
    (code, printed)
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
                r.played.push(ex.file.display().to_string());
                let errors = contracts.check(&id, &ex.value);
                match (good, errors.is_empty()) {
                    (true, false) => {
                        r.findings
                            .push(format!("{}: {}", ex.file.display(), errors.join("; ")))
                    }
                    (false, true) => r.findings.push(format!("{}: passes", ex.file.display())),
                    _ => {}
                }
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
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/contracts");
        vec![common(), PathBuf::from(fixtures)]
    }

    struct Idle;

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

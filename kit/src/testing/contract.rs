//! One call that makes the contract tests of page 5 (design/v3/5-build-and-change.md)
//! from a `unit.toml`: for each contract the unit provides, all it publishes is checked
//! against the schema; for each it consumes, it accepts every `ok` example, with fields
//! it does not know, and refuses every `bad` one without failing.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::command::{self, Command};
use crate::hub::{Hub, Place, matches};
use crate::service::{Handled, Running, Status};
use crate::testing::player::{Contracts, Example, Player, UnitToml};
use crate::way::{Reply, State};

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
    let mut r = Report::default();
    let Some((unit, mut player)) = open(contracts, unit_toml, &mut r) else {
        return r;
    };
    let mut running = match start(player.connect(&unit.name)).await {
        Ok(running) => running,
        Err(e) => {
            r.findings.push(format!("{} did not start: {e}", unit.name));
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
                running.wait(|s| s.answered.contains(&id)).await;
                r.played.push(format!("req.{name}.{what}"));
                let reply = reply_to(&player, &id);
                if reply.as_ref().map(|r| r.state == State::Refused) != Some(refused) {
                    r.findings
                        .push(format!("req.{name}.{what}: the reply {reply:?}"));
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
        if !play(&mut player, &mut running, id, &mut r).await {
            break;
        }
    }
    for id in &unit.provides {
        let Some(req) = id.strip_prefix(&format!("req.{name}.")) else {
            continue;
        };
        if req.starts_with("health.") || req.starts_with("override.") {
            continue;
        }
        ask_examples(&mut player, &mut running, id, &mut r).await;
    }
    r.findings.extend(player.check_published(&unit));
    if let Err(e) = running.stop().await {
        r.findings.push(format!("{name} stopped with {e}"));
    }
    r
}

fn reply_to(player: &Player, id: &str) -> Option<Reply> {
    player
        .reply(id)
        .and_then(|m| Reply::of(&m.body))
        .map(|(_, r)| r)
}

/// Give one example of `id`. A `bad` one with no envelope to stamp goes on the hub as
/// it is. The id, where it has one, and the place.
fn give(
    player: &mut Player,
    id: &str,
    ex: &Example,
    good: bool,
) -> Result<(Option<String>, Place), String> {
    match player.give(&ex.value, good) {
        Ok((given, place)) => Ok((Some(given), place)),
        Err(_) if !good => player.give_raw(id, &ex.value).map(|place| (None, place)),
        Err(e) => Err(format!("{}: {e}", ex.file.display())),
    }
}

/// Give each example of `id`; false when the unit is stuck and nothing more can be given.
async fn play(player: &mut Player, running: &mut Running, id: &str, r: &mut Report) -> bool {
    let Ok((ok, bad)) = player
        .contracts
        .examples(id)
        .map_err(|e| r.findings.push(e))
    else {
        return true;
    };
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let place = match give(player, id, &ex, good) {
                Ok((_, place)) => place,
                Err(e) => {
                    r.findings.push(e);
                    continue;
                }
            };
            // By its place: one whose envelope the kit cannot read has no id.
            let seen = |s: &Status| s.handled.iter().any(|(p, _, _)| *p == place);
            let status = running.wait(|s| seen(s) || s.stuck.is_some()).await;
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

/// Ask each example request of `id`: a reply to each `ok`, a refusal of each `bad`. A
/// `bad` one whose envelope the kit cannot read is acknowledged with no reply.
async fn ask_examples(player: &mut Player, running: &mut Running, id: &str, r: &mut Report) {
    let Ok((ok, bad)) = player
        .contracts
        .examples(id)
        .map_err(|e| r.findings.push(e))
    else {
        return;
    };
    for (examples, good) in [(ok, true), (bad, false)] {
        for ex in examples {
            let (given, place) = match give(player, id, &ex, good) {
                Ok(given) => given,
                Err(e) => {
                    r.findings.push(e);
                    continue;
                }
            };
            let answered = |s: &Status| given.as_ref().is_some_and(|g| s.answered.contains(g));
            let status = running
                .wait(|s| answered(s) || s.unread.contains(&place))
                .await;
            r.played.push(ex.file.display().to_string());
            let file = ex.file.display();
            if status.unread.contains(&place) {
                if good {
                    r.findings.push(format!("{file}: the kit cannot read it"));
                }
                continue;
            }
            match given.as_deref().and_then(|g| reply_to(player, g)) {
                None => r.findings.push(format!("{file}: no reply")),
                Some(reply) if !good && reply.state != State::Refused => {
                    r.findings.push(format!("{file}: {reply:?}"));
                }
                Some(_) => {}
            }
        }
    }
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
                match (good, printed) {
                    (true, Ok(result)) => {
                        let mut ran = json!({ "args": args, "result": result, "exit": code });
                        if let Some(req) = request {
                            ran["request"] = req.clone();
                        }
                        for e in player.contracts.check(id, &ran) {
                            r.findings.push(format!("{file}: what it printed: {e}"));
                        }
                    }
                    (true, Err(e)) => r.findings.push(format!("{file}: exit {code}: {e}")),
                    (false, _) if code == 0 => r.findings.push(format!("{file}: exit 0")),
                    (false, _) => {}
                }
            }
        }
    }
    r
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

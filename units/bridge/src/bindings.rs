//! The bindings in a worker's or a topic's document. Every rule here is a
//! function of that document alone, so each write that applies one is guarded
//! by the revision it read.
use super::*;

pub(super) const FIRST: &str = "first binding: no session before it";
pub(super) const LATER: &str = "no session carried: this bridge hands over the task's state only";

pub(super) const REOPENED: &str = "the task was opened again: no session of its last life";

pub(super) fn list<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value[field].as_array().map_or(&[], Vec::as_slice)
}

/// The last binding that is not void.
pub(super) fn in_force(value: &Value) -> Option<&Value> {
    list(value, "bindings")
        .iter()
        .rev()
        .find(|b| b["void"] != true)
}

/// The first binding of the worker's life now: the last that a bind with
/// `again` wrote, and 0 where the task was never opened again. What the
/// document keeps from before it (bindings, turns) is a record only. It is not
/// the task's `life`, a place in EVT that a binding keeps for tree.
pub(super) fn life(value: &Value) -> u64 {
    list(value, "bindings")
        .iter()
        .rev()
        .find(|b| b["again"] == true)
        .and_then(|b| b["number"].as_u64())
        .unwrap_or(0)
}

/// Whether a turn ran in the worker's life that began with binding `life`.
pub(super) fn of_life(turn: &Value, life: u64) -> bool {
    life == 0 || turn["body"]["binding"].as_u64() >= Some(life)
}

/// The task's life that the next turn is of: a worker's binding names it, and a
/// topic's document, as no bind writes that. None: the first.
pub(super) fn task_life(value: &Value) -> Option<u64> {
    in_force(value)
        .and_then(|b| b["life"].as_u64())
        .or_else(|| value["life"].as_u64())
}

/// Take away what ended the life before, and its asks, which would hold the notes
/// of the next one.
pub(super) fn reopen(value: &mut Value) -> Result<()> {
    let fields = value.as_object_mut().context("invalid seat")?;
    for key in [
        "cleared",
        "cleared_by",
        "ended",
        "closing",
        "handoff",
        "asks",
    ] {
        fields.remove(key);
    }
    Ok(())
}

pub(super) fn host(value: &Value) -> Option<&str> {
    in_force(value)?["host"].as_str()
}

/// Whose bridge may write the seat's turns and asks: the lease of a control
/// seat, the binding in force of any other.
pub(super) fn holder(value: &Value) -> Option<&str> {
    if value["bindings"].is_array() {
        host(value)
    } else {
        value["serving"].as_str()
    }
}

pub(super) fn next_number(value: &Value) -> u64 {
    let last = list(value, "bindings")
        .iter()
        .filter_map(|b| b["number"].as_u64())
        .max()
        .unwrap_or(0);
    let voided = list(value, "voided").iter();
    let voided: std::collections::BTreeSet<_> = voided.filter_map(Value::as_u64).collect();
    (last + 1..).find(|n| !voided.contains(n)).unwrap()
}

/// Ends whose round end `host` owes, oldest first.
pub(super) fn owing<'a>(value: &'a Value, host: &str) -> impl Iterator<Item = &'a Value> {
    debts(value).filter(move |t| t["owed"]["host"] == host)
}

/// What `--over` left behind in a life that is over is owed by nobody.
fn debts(value: &Value) -> impl Iterator<Item = &Value> {
    let life = life(value);
    list(value, "turns").iter().filter(move |t| {
        t["owed"].is_object() && t["owed"].get("done").is_none() && of_life(t, life)
    })
}

/// A debt that no later `--over` left behind on its host.
pub(super) fn debt(value: &Value) -> Option<&Value> {
    debts(value).find(|t| {
        !list(value, "bindings")
            .iter()
            .any(|b| b["left_work"] == t["owed"]["host"] && later(b, &t["body"]["binding"]))
    })
}

fn later(binding: &Value, than: &Value) -> bool {
    binding["number"].as_u64() > than.as_u64()
}

/// The run that took up this debt last. One that a restart cut short did not.
fn attempt<'a>(value: &'a Value, end: &Value) -> Option<&'a Value> {
    list(value, "turns")
        .iter()
        .rev()
        .find(|t| t["body"]["from_turn"] == *end && t["body"]["ending"]["kind"] != "restart")
}

/// Whether a run already took up this debt.
pub(super) fn attempted(value: &Value, end: &Value) -> bool {
    attempt(value, end).is_some()
}

/// The debt that a run alone takes up now: the newest that no run took up.
/// A push of the tree pays every debt before it too. A task that is over, or
/// whose closure waits (`closing`), has no next note to take it up, so its
/// newest debt is tried again after each `retry`.
pub(super) fn due<'a>(
    value: &'a Value,
    host: &str,
    now: Time,
    closing: bool,
    retry: chrono::Duration,
) -> Option<&'a Value> {
    let owed: Vec<_> = owing(value, host).collect();
    if let Some(debt) = owed.iter().rev().find(|t| !attempted(value, &t["id"])) {
        return Some(debt);
    }
    let newest = owed.last()?;
    let tried = attempt(value, &newest["id"])?;
    let at = kit::clock::parse_stamp(tried["body"]["ended_at"].as_str()?)?;
    let over = value.get("ended").is_some() || closing;
    (over && value["cleared"] != true && now - at >= retry).then_some(newest)
}

/// Every decided end, and every round end stated done, is on the hub.
pub(super) fn published(value: &Value) -> bool {
    list(value, "turns").iter().all(|t| {
        t["published"] == true
            && t["owed"]
                .get("done")
                .is_none_or(|done| done["published"] == true)
    })
}

/// Whether `host` has a decided end of its own, or a debt of its own paid,
/// that is not on the hub yet.
pub(super) fn unstated(value: &Value, host: &str) -> bool {
    list(value, "turns").iter().any(|t| {
        let done = t["owed"].get("done");
        (t["published"] != true && t["body"]["host"] == host)
            || (t["owed"]["host"] == host && done.is_some_and(|d| d["published"] != true))
    })
}

/// Bindings with a copy of the session that no bridge has forgotten yet.
pub(super) fn unreleased(value: &Value) -> impl Iterator<Item = &Value> {
    list(value, "bindings")
        .iter()
        .filter(|b| b["account"].is_string() && b["released"] != true)
}

/// A copy goes at the task's end, also where the task was opened again since,
/// when its binding is void, or when a later binding is proven and no push is
/// owed. Until then it is the way back.
pub(super) fn releasable<'a>(value: &'a Value, host: &str) -> impl Iterator<Item = &'a Value> {
    let life = life(value);
    unreleased(value).filter(move |b| {
        b["host"] == host
            && (value.get("ended").is_some()
                || value["cleared"] == true
                || b["void"] == true
                || b["number"].as_u64().is_some_and(|n| n < life)
                || (debt(value).is_none()
                    && list(value, "bindings").iter().any(|n| {
                        n["void"] != true && n["proven"] == true && later(n, &b["number"])
                    })))
    })
}

pub(super) enum Bind {
    Done,
    Refused(String),
    Write(Value),
}

/// Whether the binding that a step wrote is the one that `request` asks for, so
/// that a bind asked again is done. A request without a `life` asks for any.
pub(super) fn asked(binding: &Value, request: &Value) -> bool {
    ["number", "host", "account", "model"]
        .iter()
        .all(|key| binding[*key] == request[*key])
        && binding.get("effort") == request.get("effort")
        && request
            .get("life")
            .is_none_or(|life| binding["life"] == *life)
}

/// What `req.bridge.bind` does to the document read. `host` is the host asked.
/// `admitted`: whether the note of the turn that the document shows has its
/// end naming that turn. A turn whose note has none never ran.
pub(super) fn bind(
    old: Option<&Value>,
    request: &Value,
    id: &str,
    host: &str,
    admitted: bool,
    now: Time,
) -> Result<Bind> {
    let refused = |why: String| Ok(Bind::Refused(why));
    let worker = &request["worker"];
    let number = &request["number"];
    let fresh = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],"bindings":[]});
    let old = old.unwrap_or(&fresh);
    let mut next = old.clone();
    if request["void"] == true {
        if list(old, "voided").contains(number) {
            return Ok(Bind::Done);
        }
        if list(old, "bindings").iter().any(|b| b["number"] == *number) {
            return refused(format!("binding {number} is written"));
        }
        let voided = next.as_object_mut().unwrap();
        voided
            .entry("voided")
            .or_insert(json!([]))
            .as_array_mut()
            .context("invalid voided numbers")?
            .push(number.clone());
        return Ok(Bind::Write(next));
    }
    if let Some(b) = list(old, "bindings")
        .iter()
        .find(|b| b["step"] == request["step"])
    {
        return if asked(b, request) {
            Ok(Bind::Done)
        } else {
            refused(format!("this step wrote binding {}", b["number"]))
        };
    }
    let over = request["over"] == true;
    // The task's issue was opened again, and the clearing of the life before
    // is done. On any other worker `again` changes nothing.
    let again = request["again"] == true && old["cleared"] == true;
    // A task that ended with a debt is cleared where it is paid. Only `--over`
    // takes it to another host.
    if !again && (old["cleared"] == true || (old.get("ended").is_some() && !over)) {
        return refused("the worker's task is over".into());
    }
    if list(old, "voided").contains(number) {
        return refused(format!("binding {number} was made void"));
    }
    let expected = next_number(old);
    if *number != expected {
        return refused(format!("the next binding is {expected}"));
    }
    let mut binding = json!({"number":number,"host":host,"step":request["step"],"request":id});
    if again {
        binding["again"] = json!(true);
        // An override of the life before is not of this one.
        ways::refuse_ready(&mut next, ways::OVER);
        reopen(&mut next)?;
    }
    if let Some(turn) = old.get("turn") {
        let runs_on = turn["start"]["host"].as_str().or(self::host(old));
        let turn_id = turn["id"].as_str().context("missing turn id")?;
        // This bridge answers for its own host, so its turn is never written over.
        if !over || runs_on == Some(host) {
            return refused(format!("turn {turn_id} is running"));
        }
        give_back::take(&mut next)?;
        let fields = next.as_object_mut().unwrap();
        if admitted {
            let end = completion::displaced(turn, now)?;
            let Value::Array(turns) = fields.entry("turns").or_insert(json!([])) else {
                anyhow::bail!("invalid turns");
            };
            work::add(turns, end)?;
            binding["over"] = json!(turn_id);
            // Its note's end is written, but the close may not have run, nor
            // sent all its notes: it waits to run again under the new
            // binding, with the note it kept (roles, close).
            if let Some(seq) = turn.get("ends_task") {
                let note = turn["notes"][0].as_str().or(turn["again"].as_str());
                next["closing"] = json!({"seq":seq,"note":note,"at":utc_stamp(now)});
                if let Some(message) = turn.get("closing_note") {
                    next["closing"]["message"] = message.clone();
                }
            }
        }
    }
    // With the end just decided: a displaced writer may owe its head there.
    if let Some(debt) = debt(&next).filter(|t| t["owed"]["host"] != host) {
        let owes = debt["owed"]["host"].as_str().context("no owing host")?;
        if !over {
            return refused(format!("a round end is owed on {owes}"));
        }
        binding["left_work"] = json!(owes);
    }
    for key in ["account", "model", "effort", "carried", "wrote", "life"] {
        if let Some(value) = request.get(key) {
            binding[key] = value.clone();
        }
    }
    append(&mut next, binding)?;
    Ok(Bind::Write(next))
}

/// Add a binding. An unproven one before it is void, but one of a life that is
/// over stays as it is, and a session starts new.
pub(super) fn append(value: &mut Value, mut binding: Value) -> Result<()> {
    let bindings = value["bindings"]
        .as_array_mut()
        .context("invalid bindings")?;
    if binding["account"].is_string() {
        binding["level"] = json!("task-only");
        binding["level_reason"] = json!(if bindings.is_empty() {
            FIRST
        } else if binding["again"] == true {
            REOPENED
        } else {
            LATER
        });
        binding["proven"] = json!(false);
        binding["released"] = json!(false);
    } else {
        binding["proven"] = json!(true);
    }
    if binding["again"] != true
        && let Some(last) = bindings.iter_mut().rev().find(|b| b["void"] != true)
        && last["proven"] != true
    {
        last["void"] = json!(true);
    }
    bindings.push(binding);
    Ok(())
}

/// Whether the rules let a worker of this role run there. A pin worker is
/// bound to a host alone.
pub(super) fn fits(rules: &Value, request: &Value, host: &str) -> std::result::Result<(), String> {
    let role = &request["worker"]["role"];
    if role == "pin" {
        if ["account", "model", "effort", "session"]
            .iter()
            .any(|key| request.get(*key).is_some())
        {
            return Err("a pin worker's binding is of its host alone".into());
        }
        return Ok(());
    }
    let (Some(account), Some(model)) = (request["account"].as_str(), request["model"].as_str())
    else {
        return Err("a model role needs an account and a model".into());
    };
    if rules["accounts"][account]["host"] != host {
        return Err(format!("account {account} is not on {host}"));
    }
    if !rules["models"][model]["family"].is_string() {
        return Err(format!("model {model} has no family"));
    }
    let offered = list(rules, "mix")
        .iter()
        .filter(|row| row["role"] == *role)
        .flat_map(|row| list(row, "models"))
        .any(|offer| {
            offer["model"] == model
                && offer.get("effort") == request.get("effort")
                && list(offer, "accounts").iter().any(|a| a == account)
        });
    if !offered {
        if let Some(effort) = request["effort"].as_str() {
            return Err(format!(
                "the mix gives {role} no {model} at effort {effort} on {account}"
            ));
        }
        return Err(format!("the mix gives {role} no {model} on {account}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Time {
        kit::clock::parse_stamp("20261218T000000Z").unwrap()
    }

    fn worker() -> Value {
        json!({"kind":"worker","role":"impl","repo":"demo","issue":12})
    }

    fn request(number: u64, host: &str) -> Value {
        json!({"worker":worker(),"number":number,"account":"login","model":"model-a",
            "host":host,"step":format!("step-{number}")})
    }

    fn write(old: Option<&Value>, request: &Value) -> Value {
        let host = request["host"].as_str().unwrap();
        match bind(old, request, "request", host, true, now()).unwrap() {
            Bind::Write(next) => next,
            Bind::Refused(why) => panic!("{why}"),
            Bind::Done => panic!("done"),
        }
    }

    fn refusal(old: &Value, request: &Value) -> String {
        let host = request["host"].as_str().unwrap();
        match bind(Some(old), request, "request", host, true, now()).unwrap() {
            Bind::Refused(why) => why,
            _ => panic!("not refused"),
        }
    }

    #[test]
    fn an_offer_matches_its_own_effort_including_omission() {
        let rules: Value = serde_json::from_str(include_str!(
            "../../../contracts/rules/doc.rules.v2.examples/ok/mix-effort.json"
        ))
        .unwrap();
        let mut request = json!({"worker":{"role":"review-final"},
            "account":"codex-b","model":"gpt-6.2-sol","effort":"high"});
        assert!(fits(&rules, &request, "host-b").is_ok());
        request["effort"] = json!("xhigh");
        assert!(fits(&rules, &request, "host-b").is_ok());
        request["effort"] = json!("medium");
        assert!(fits(&rules, &request, "host-b").is_err());
        request.as_object_mut().unwrap().remove("effort");
        assert!(fits(&rules, &request, "host-b").is_err());

        request["account"] = json!("claude-a");
        request["model"] = json!("claude-opus-5-5");
        assert!(fits(&rules, &request, "host-a").is_ok());
        request["effort"] = json!("high");
        assert!(fits(&rules, &request, "host-a").is_err());
    }

    /// Bound to `one`, proven, with a push owed there.
    fn owes() -> Value {
        let mut doc = write(None, &request(1, "one"));
        doc["bindings"][0]["proven"] = json!(true);
        doc["turns"] = json!([{"id":"end","body":{"binding":1},"published":true,
            "owed":{"host":"one"}}]);
        doc
    }

    #[test]
    fn a_debt_keeps_its_host_until_a_bind_leaves_it() {
        let doc = owes();
        assert!(refusal(&doc, &request(2, "two")).contains("owed on one"));
        // The owing host itself may bind again. It still has the tree.
        let same = write(Some(&doc), &request(2, "one"));
        assert!(same["bindings"][1].get("left_work").is_none());

        let mut over = request(2, "two");
        over["over"] = json!(true);
        let mut left = write(Some(&doc), &over);
        assert_eq!(left["bindings"][1]["left_work"], "one");
        assert!(left["bindings"][1].get("over").is_none());
        // The debt stays on its host, but no longer decides later binds.
        assert_eq!(owing(&left, "one").count(), 1);
        left["bindings"][1]["proven"] = json!(true);
        assert_eq!(releasable(&left, "one").count(), 1);
        write(Some(&left), &request(3, "two"));
    }

    #[test]
    fn the_first_copy_stays_until_the_next_is_proven_and_nothing_is_owed() {
        let mut doc = write(Some(&owes()), &request(2, "one"));
        assert_eq!(releasable(&doc, "one").count(), 0);
        doc["bindings"][1]["proven"] = json!(true);
        assert_eq!(releasable(&doc, "one").count(), 0);
        doc["turns"][0]["owed"]["done"] = json!({"id":"done","published":false});
        assert!(!published(&doc));
        let over: Vec<_> = releasable(&doc, "one").map(|b| &b["number"]).collect();
        assert_eq!(over, [1]);
        // At the task's end every copy goes.
        doc["ended"] = json!({"seq":1});
        assert_eq!(releasable(&doc, "one").count(), 2);
        assert!(refusal(&doc, &request(3, "one")).contains("over"));
    }

    /// hgl-ai#7576: the turn never ran, so the bind over it states no end, and the worker waits
    /// again for what its note ended.
    #[test]
    fn a_bind_over_a_turn_that_is_given_back_gives_it_back() {
        let mut doc = write(None, &request(1, "one"));
        doc["turn"] = json!({"id":"t1","notes":["n-1"],"start":{"host":"one"}});
        let undo = give_back::Undo {
            asks: vec![json!({"id":"ask-a","kind":"build"})],
            ..Default::default()
        };
        give_back::mark(&mut doc, &undo);
        let mut over = request(2, "two");
        over["over"] = json!(true);
        let Bind::Write(next) = bind(Some(&doc), &over, "r-2", "two", false, now()).unwrap() else {
            panic!("not written")
        };
        assert_eq!(next["asks"], json!(undo.asks));
        assert!(next.get("turn").is_none());
        assert_eq!(list(&next, "turns").len(), 0);
        assert!(next["bindings"][1].get("over").is_none());
    }

    #[test]
    fn a_step_is_written_once_and_for_one_binding() {
        let doc = write(None, &request(1, "one"));
        let again = bind(Some(&doc), &request(1, "one"), "again", "one", true, now()).unwrap();
        assert!(matches!(again, Bind::Done));
        let mut other = request(2, "one");
        other["step"] = json!("step-1");
        assert!(refusal(&doc, &other).contains("wrote binding 1"));
        let mut void = request(1, "one");
        void["void"] = json!(true);
        assert!(refusal(&doc, &void).contains("is written"));
    }

    /// The task was opened again: each bind of that life says so, for a worker
    /// that the task never had before too.
    #[test]
    fn a_binding_keeps_the_life_that_its_bind_names() {
        let of = |n: u64, life: u64| {
            let mut bind = request(n, "one");
            bind["again"] = json!(true);
            bind["life"] = json!(life);
            bind
        };
        let new = write(None, &of(1, 118204));
        assert_eq!(new["bindings"][0]["life"], 118204);
        // Its own numbers and lives are counted as before.
        assert_eq!(life(&new), 0);

        let doc = write(Some(&cleared()), &of(4, 118204));
        assert_eq!(in_force(&doc).unwrap()["life"], 118204);
        assert_eq!(life(&doc), 4);
        for n in 0..2 {
            assert!(doc["bindings"][n].get("life").is_none());
        }
        // The same step is done with this life or with none, and is of no other.
        let mut same = of(4, 118204);
        for _ in 0..2 {
            let asked = bind(Some(&doc), &same, "again", "one", true, now()).unwrap();
            assert!(matches!(asked, Bind::Done));
            same.as_object_mut().unwrap().remove("life");
        }
        assert!(refusal(&doc, &of(4, 118205)).contains("wrote binding 4"));
        let first = write(None, &request(1, "one"));
        assert!(refusal(&first, &of(1, 118204)).contains("wrote binding 1"));
    }

    #[test]
    fn a_round_end_that_a_restart_cut_short_is_run_again() {
        let mut doc = owes();
        assert!(!attempted(&doc, &json!("end")));
        let run = json!({"id":"alone","body":{"binding":1,"from_turn":"end",
            "ending":{"kind":"restart"}},"published":true});
        doc["turns"].as_array_mut().unwrap().push(run);
        assert!(!attempted(&doc, &json!("end")));
        doc["turns"][1]["body"]["ending"] = json!({"kind":"crashed"});
        assert!(attempted(&doc, &json!("end")));
    }

    /// Bound to `one` and `--over` to `two`, which left a debt on `one`. The
    /// task ended and the worker was cleared.
    fn cleared() -> Value {
        let mut over = request(2, "two");
        over["over"] = json!(true);
        let mut doc = write(Some(&owes()), &over);
        doc["voided"] = json!([3]);
        doc["ended"] = json!({"seq":9,"ended_at":"20261217T230000Z"});
        doc["cleared"] = json!(true);
        doc["cleared_by"] = json!({"revision":4,"drained":true});
        doc["asks"] = json!([{"id":"q-0123abcd","kind":"question"}]);
        doc
    }

    #[test]
    fn a_cleared_worker_is_bound_again_only_where_the_bind_says_so() {
        let old = cleared();
        // A bind of the life before that comes late.
        assert!(refusal(&old, &request(4, "one")).contains("over"));
        let mut over = request(4, "one");
        over["over"] = json!(true);
        assert!(refusal(&old, &over).contains("over"));

        let mut again = request(4, "one");
        again["again"] = json!(true);
        let doc = write(Some(&old), &again);
        for key in ["cleared", "cleared_by", "ended", "closing", "asks"] {
            assert!(doc.get(key).is_none(), "{key}");
        }
        assert_eq!(doc["voided"], old["voided"]);
        assert_eq!(doc["turns"], old["turns"]);
        // The old bindings stand as they were, an unproven one too.
        for n in 0..2 {
            assert_eq!(doc["bindings"][n], old["bindings"][n]);
        }
        let new = in_force(&doc).unwrap();
        assert_eq!(new["number"], 4);
        assert_eq!(new["level"], "task-only");
        assert_eq!(new["level_reason"], REOPENED);
        assert!(new.get("session").is_none());
        assert_eq!(life(&doc), 4);
        // Asked again for the step, it is done. The late one still is not written.
        let same = bind(Some(&doc), &again, "again", "one", true, now()).unwrap();
        assert!(matches!(same, Bind::Done));
        let mut late = request(3, "one");
        assert!(refusal(&doc, &late).contains("void"));
        late["number"] = json!(4);
        assert!(refusal(&doc, &late).contains("next binding is 5"));
        // The next bind of this life needs no `again`, and voids as ever.
        let next = write(Some(&doc), &request(5, "two"));
        assert_eq!(next["bindings"][2]["void"], true);
        assert_eq!(life(&next), 4);
    }

    #[test]
    fn a_new_life_releases_the_old_copies_and_owes_nothing_of_the_old_debts() {
        let mut again = request(4, "one");
        again["again"] = json!(true);
        let doc = write(Some(&cleared()), &again);
        assert_eq!(owing(&doc, "one").count(), 0);
        assert!(debt(&doc).is_none());
        let of = |host: &str| -> Vec<_> {
            let over = releasable(&doc, host);
            over.map(|b| b["number"].as_u64().unwrap()).collect()
        };
        assert_eq!((of("one"), of("two")), (vec![1], vec![2]));
    }

    #[test]
    fn again_changes_nothing_on_a_worker_that_is_not_cleared() {
        let mut first = request(1, "one");
        first["again"] = json!(true);
        let doc = write(None, &first);
        assert_eq!(doc, write(None, &request(1, "one")));
        // Over and not cleared yet: refused as without it.
        let mut over = doc;
        over["ended"] = json!({"seq":1,"ended_at":"20261217T230000Z"});
        let mut next = request(2, "one");
        next["again"] = json!(true);
        assert!(refusal(&over, &next).contains("over"));
    }

    /// Bound to `one`, with a turn there whose note is the task's closure.
    fn closing() -> Value {
        let mut doc = write(None, &request(1, "one"));
        doc["turn"] = json!({"id":"t1","end_id":"t1-end","binding":1,"ends_task":7,
            "started_at":"20261217T230000Z","notes":["landed"],
            "start":{"phase":"started","id":"t1","host":"one","binding":1}});
        doc
    }

    #[test]
    fn a_bind_over_a_closing_turn_keeps_the_close_to_run_again() {
        let mut over = request(2, "two");
        over["over"] = json!(true);
        let next = write(Some(&closing()), &over);
        assert!(next.get("turn").is_none());
        assert_eq!(next["turns"][0]["body"]["outcome"], "displaced");
        assert_eq!(next["bindings"][1]["over"], "t1");
        // The close runs again under binding 2: the task is not over yet.
        assert!(next.get("ended").is_none());
        assert_eq!(next["closing"]["seq"], 7);
        assert_eq!(next["closing"]["note"], "landed");
    }

    #[test]
    fn a_bind_over_a_turn_that_never_ran_takes_it_back() {
        let mut over = request(2, "two");
        over["over"] = json!(true);
        let next = match bind(Some(&closing()), &over, "request", "two", false, now()).unwrap() {
            Bind::Write(next) => next,
            _ => panic!("not written"),
        };
        assert!(next.get("turn").is_none());
        assert!(next.get("turns").is_none());
        assert!(next["bindings"][1].get("over").is_none());
        assert!(next.get("ended").is_none());
    }

    fn end(id: &str, host: &str, at: &str, from: Option<&str>) -> Value {
        let mut body = json!({"binding":1,"ended_at":at});
        if let Some(from) = from {
            body["from_turn"] = json!(from);
        }
        let mut turn = json!({"id":id,"body":body,"published":true});
        if from.is_none() {
            turn["owed"] = json!({"host":host});
        }
        turn
    }

    #[test]
    fn the_newest_untried_debt_is_due_and_an_ended_task_retries_hourly() {
        let hour = Tuning::default().debt_retry();
        let mut doc = write(None, &request(1, "one"));
        doc["turns"] = json!([
            end("a", "one", "20261217T200000Z", None),
            end("b", "one", "20261217T210000Z", None),
        ]);
        assert_eq!(due(&doc, "one", now(), false, hour).unwrap()["id"], "b");
        assert!(due(&doc, "two", now(), false, hour).is_none());
        let turns = doc["turns"].as_array_mut().unwrap();
        turns.push(end("r", "one", "20261217T233000Z", Some("b")));
        // `a` was never taken up alone, but a push for `b` pays it too.
        assert_eq!(due(&doc, "one", now(), false, hour).unwrap()["id"], "a");
        let turns = doc["turns"].as_array_mut().unwrap();
        turns.push(end("s", "one", "20261217T233000Z", Some("a")));
        assert!(due(&doc, "one", now(), false, hour).is_none());
        doc["ended"] = json!({"seq":3});
        assert!(due(&doc, "one", now(), false, hour).is_none());
        let later = now() + chrono::Duration::hours(1);
        assert_eq!(due(&doc, "one", later, false, hour).unwrap()["id"], "b");
        // A closure that waits retries it the same way, before the task ends.
        let mut waiting = doc.clone();
        waiting.as_object_mut().unwrap().remove("ended");
        assert!(due(&waiting, "one", later, false, hour).is_none());
        assert_eq!(due(&waiting, "one", later, true, hour).unwrap()["id"], "b");
        doc["cleared"] = json!(true);
        assert!(due(&doc, "one", later, false, hour).is_none());
    }
}

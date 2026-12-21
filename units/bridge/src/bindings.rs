//! The bindings in a worker's or a topic's document. Every rule here is a
//! function of that document alone, so each write that applies one is guarded
//! by the revision it read.
use super::*;

pub(super) const FIRST: &str = "first binding: no session before it";
pub(super) const LATER: &str = "no session carried: this bridge hands over the task's state only";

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
    let voided = list(value, "voided");
    (last + 1..)
        .find(|n| !voided.iter().any(|v| v == n))
        .unwrap()
}

/// Ends whose round end `host` owes, oldest first.
pub(super) fn owing<'a>(value: &'a Value, host: &str) -> impl Iterator<Item = &'a Value> {
    debts(value).filter(move |t| t["owed"]["host"] == host)
}

fn debts(value: &Value) -> impl Iterator<Item = &Value> {
    list(value, "turns")
        .iter()
        .filter(|t| t["owed"].is_object() && t["owed"].get("done").is_none())
}

/// A debt that no later `--over` left behind on its host.
fn debt(value: &Value) -> Option<&Value> {
    debts(value).find(|t| {
        !list(value, "bindings")
            .iter()
            .any(|b| b["left_work"] == t["owed"]["host"] && later(b, &t["body"]["binding"]))
    })
}

fn later(binding: &Value, than: &Value) -> bool {
    binding["number"].as_u64() > than.as_u64()
}

/// Whether a run already took up this debt. One that a restart cut short did not.
pub(super) fn attempted(value: &Value, end: &Value) -> bool {
    list(value, "turns")
        .iter()
        .any(|t| t["body"]["from_turn"] == *end && t["body"]["ending"]["kind"] != "restart")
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

/// Bindings with a copy of the session that no bridge has forgotten yet.
pub(super) fn unreleased(value: &Value) -> impl Iterator<Item = &Value> {
    list(value, "bindings")
        .iter()
        .filter(|b| b["account"].is_string() && b["released"] != true)
}

/// A copy goes at the task's end, when its binding is void, or when a later
/// binding is proven and no push is owed. Until then it is the way back.
pub(super) fn releasable<'a>(value: &'a Value, host: &str) -> impl Iterator<Item = &'a Value> {
    unreleased(value).filter(move |b| {
        b["host"] == host
            && (value.get("ended").is_some()
                || value["cleared"] == true
                || b["void"] == true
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

/// What `req.bridge.bind` does to the document read. `host` is the host asked.
pub(super) fn bind(
    old: Option<&Value>,
    request: &Value,
    id: &str,
    host: &str,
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
        let same = ["number", "host", "account", "model"]
            .iter()
            .all(|key| b[*key] == request[*key]);
        return if same {
            Ok(Bind::Done)
        } else {
            refused(format!("this step wrote binding {}", b["number"]))
        };
    }
    if old["cleared"] == true || old.get("ended").is_some() {
        return refused("the worker's task is over".into());
    }
    if list(old, "voided").contains(number) {
        return refused(format!("binding {number} was made void"));
    }
    let expected = next_number(old);
    if *number != expected {
        return refused(format!("the next binding is {expected}"));
    }
    let over = request["over"] == true;
    let mut binding = json!({"number":number,"host":host,"step":request["step"],"request":id});
    if let Some(turn) = old.get("turn") {
        let runs_on = turn["start"]["host"].as_str().or(self::host(old));
        let turn_id = turn["id"].as_str().context("missing turn id")?;
        // This bridge answers for its own host, so its turn is never written over.
        if !over || runs_on == Some(host) {
            return refused(format!("turn {turn_id} is running"));
        }
        let end = completion::displaced(turn, now)?;
        let fields = next.as_object_mut().unwrap();
        fields.remove("turn");
        fields
            .entry("turns")
            .or_insert(json!([]))
            .as_array_mut()
            .context("invalid turns")?
            .push(end);
        binding["over"] = json!(turn_id);
    }
    if let Some(debt) = debt(old).filter(|t| t["owed"]["host"] != host) {
        let owes = debt["owed"]["host"].as_str().context("no owing host")?;
        if !over {
            return refused(format!("a round end is owed on {owes}"));
        }
        binding["left_work"] = json!(owes);
    }
    for key in ["account", "model", "carried", "wrote"] {
        if let Some(value) = request.get(key) {
            binding[key] = value.clone();
        }
    }
    append(&mut next, binding)?;
    Ok(Bind::Write(next))
}

/// Add a binding. An unproven one before it is void, and a session starts new.
pub(super) fn append(value: &mut Value, mut binding: Value) -> Result<()> {
    let bindings = value["bindings"]
        .as_array_mut()
        .context("invalid bindings")?;
    if binding["account"].is_string() {
        binding["level"] = json!("task-only");
        binding["level_reason"] = json!(if bindings.is_empty() { FIRST } else { LATER });
        binding["proven"] = json!(false);
        binding["released"] = json!(false);
    } else {
        binding["proven"] = json!(true);
    }
    if let Some(last) = bindings.iter_mut().rev().find(|b| b["void"] != true)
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
            offer["model"] == model && list(offer, "accounts").iter().any(|a| a == account)
        });
    if !offered {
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
        match bind(old, request, "request", host, now()).unwrap() {
            Bind::Write(next) => next,
            Bind::Refused(why) => panic!("{why}"),
            Bind::Done => panic!("done"),
        }
    }

    fn refusal(old: &Value, request: &Value) -> String {
        let host = request["host"].as_str().unwrap();
        match bind(Some(old), request, "request", host, now()).unwrap() {
            Bind::Refused(why) => why,
            _ => panic!("not refused"),
        }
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

    #[test]
    fn a_step_is_written_once_and_for_one_binding() {
        let doc = write(None, &request(1, "one"));
        let again = bind(Some(&doc), &request(1, "one"), "again", "one", now()).unwrap();
        assert!(matches!(again, Bind::Done));
        let mut other = request(2, "one");
        other["step"] = json!("step-1");
        assert!(refusal(&doc, &other).contains("wrote binding 1"));
        let mut void = request(1, "one");
        void["void"] = json!(true);
        assert!(refusal(&doc, &void).contains("is written"));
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
}

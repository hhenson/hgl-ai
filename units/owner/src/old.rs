//! `hgl-ai thread import FILE`: the rows of a file, each asked of the unit as one
//! `req.owner.import` ([`crate::import`]). A row is a thread as v2's `thread list --json` or
//! `thread show --json` prints it, or a decision, or a whole body of the request.

use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, HubError, State,
    command::{Done, WithValue},
};
use serde_json::{Value, json};

use crate::{
    import::plan,
    index::Index,
    model::{Limits, decision_id},
    schema,
    store::{Error, Taken},
    text::plain,
    way::Order,
};

/// One row, as the file has it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// `1` for the first.
    pub n: usize,
    /// The thread or the decision, where the row says one.
    pub id: String,
    /// The request's body, or why there is none.
    pub body: Result<Value, String>,
}

impl Row {
    fn new(n: usize, v: Result<Value, String>) -> Self {
        let body = v.and_then(body);
        let id = body.as_ref().ok().and_then(|b| {
            let id = b["thread"]["id"].as_str().or(b["decision"]["id"].as_str());
            id.map(str::to_owned)
        });
        Self {
            n,
            id: id.unwrap_or_default(),
            body,
        }
    }

    fn part(&self, of: &str) -> Option<&Value> {
        self.body.as_ref().ok()?.get(of)
    }
}

/// The request for the row `v`.
fn body(v: Value) -> Result<Value, String> {
    let mut b = if v["thread"].is_object() || v["decision"].is_object() {
        v
    } else if v["line"].is_string() {
        json!({ "decision": v })
    } else {
        json!({ "thread": v })
    };
    let d = &mut b["decision"];
    if d.is_object() && d["id"].is_null() {
        // The same row has the same id, whichever file it is in.
        let of = ["thread", "day", "link", "line"].map(|f| d[f].as_str().unwrap_or_default());
        d["id"] = json!(decision_id(&format!("import:{}", of.join("\n"))));
    }
    if b["decision"].is_null() {
        b.as_object_mut().map(|b| b.remove("decision"));
    }
    match schema::accepts("req.owner.import.v1", &b) {
        true => Ok(b),
        false => Err("it does not match req.owner.import.v1".into()),
    }
}

/// The rows of `text`: one JSON value on each line, or values one after another on as many
/// lines as they take, or a list of them. The threads come first, then the decisions as they
/// were made, so that each finds what it names.
pub fn rows(text: &str) -> Vec<Row> {
    let whole = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let values: Vec<Result<Value, String>> = match whole.collect::<Result<Vec<_>, _>>() {
        Ok(values) => {
            let flat = values.into_iter().flat_map(|v| match v {
                Value::Array(rows) => rows,
                v => vec![v],
            });
            flat.map(Ok).collect()
        }
        // A bad row holds up no other.
        Err(_) => {
            let lines = text.lines().filter(|l| !l.trim().is_empty());
            let read = |l| serde_json::from_str(l).map_err(|e| format!("it is no JSON: {e}"));
            lines.map(read).collect()
        }
    };
    let rows = values.into_iter().zip(1..);
    let mut rows: Vec<_> = rows.map(|(v, n)| Row::new(n, v)).collect();
    let made = |r: &Row| r.part("decision").map(|d| d["at"].to_string());
    rows.sort_by_cached_key(made);
    rows
}

/// What became of a row.
enum End {
    In(Taken),
    Refused(String),
}

/// Bring in `rows`, or with `dry` say what would come in and write nothing.
pub async fn bring(
    hub: &dyn Hub,
    rows: Vec<Row>,
    dry: bool,
    wait: Duration,
    limits: &Limits,
) -> Result<Done> {
    let index = Index::new(hub.clock().now());
    if dry {
        index.load(hub).await?;
    }
    // Of this file, for what comes after them.
    let mut coming = BTreeSet::new();
    let (mut all, mut lines) = (Vec::new(), String::new());
    let mut counts = [[0; 3]; 2];
    for row in rows {
        let end = match &row.body {
            Err(why) => End::Refused(why.clone()),
            Ok(body) if dry => look(hub, &index, body, &mut coming, limits).await?,
            Ok(body) => ask(hub, &row, body, wait).await?,
        };
        let (state, n, why) = match &end {
            End::In(taken) if taken.repeated => ("same", 1, None),
            End::In(_) => ("in", 0, None),
            End::Refused(why) => ("refused", 2, Some(why)),
        };
        counts[usize::from(row.part("decision").is_some())][n] += 1;
        let mut value = json!({ "row": row.n, "id": row.id, "state": state });
        let mut line = format!("{state}\t{}\trow {}", row.id, row.n);
        if let Some(why) = why {
            value["reason"] = json!(why);
            line.push_str(&format!("\t{}", plain(why, false)));
        }
        all.push(value);
        lines.push_str(&(line + "\n"));
    }
    let of = |[new, same, refused]: [usize; 3]| {
        let new_is = if dry { "would come in" } else { "came in" };
        format!("{new} {new_is}, {same} were there already, {refused} refused")
    };
    let [threads, decisions] = counts;
    lines.push_str(&format!(
        "threads: {}\ndecisions: {}\n",
        of(threads),
        of(decisions)
    ));
    let count = |c: [usize; 3]| json!({ "in": c[0], "same": c[1], "refused": c[2] });
    let value = json!({ "dry_run": dry, "threads": count(threads),
        "decisions": count(decisions), "rows": all });
    match threads[2] + decisions[2] {
        0 => Ok(Done::new(value, lines)),
        n => {
            let why = anyhow!("{n} rows refused, the others are as listed");
            Err(WithValue::new(why, value).text(lines).into())
        }
    }
}

/// Ask the unit for one row. One that the hub does not take holds up no other; a hub that is
/// away ends the run, which is then given again as it was.
async fn ask(hub: &dyn Hub, row: &Row, body: &Value, wait: Duration) -> Result<End> {
    let order = Order {
        kind: "req.owner.import",
        what: format!("import {}", row.id),
        // The unit knows what it has by the row itself.
        id: None,
        body: body.clone(),
    };
    let again = || format!("stopped at row {} ({}): run the same again", row.n, row.id);
    let reply = match order.ask(hub, wait).await {
        Ok((_, reply)) => reply,
        Err(e) => {
            return match e.downcast_ref::<HubError>() {
                Some(HubError::Invalid(why)) => Ok(End::Refused(why.clone())),
                _ => Err(e).with_context(again),
            };
        }
    };
    let Some(reply) = reply else {
        bail!("no answer in {} seconds, {}", wait.num_seconds(), again());
    };
    Ok(match reply.state {
        State::Refused => End::Refused(reply.with_reason().reason.unwrap_or_default()),
        _ => End::In(Taken {
            thread: String::new(),
            repeated: reply.repeated,
            decision: None,
        }),
    })
}

/// Whether the unit would take one row, as far as the hub and the rows before it say.
async fn look(
    hub: &dyn Hub,
    index: &Index,
    body: &Value,
    coming: &mut BTreeSet<String>,
    limits: &Limits,
) -> Result<End> {
    let mut body = body.clone();
    let d = &mut body["decision"];
    if d.is_object() {
        let id = d["id"].as_str().unwrap_or_default().to_owned();
        let older = d["replaces"]["id"].as_str().map(str::to_owned);
        if older.is_some_and(|older| coming.contains(&older)) {
            d.as_object_mut().map(|d| d.remove("replaces"));
        }
        let new = d["thread"].as_str().is_some_and(|t| coming.contains(t));
        coming.insert(id.clone());
        if new && index.held().decided_in(&id).is_none() {
            return Ok(End::In(Taken {
                thread: String::new(),
                repeated: false,
                decision: Some(id),
            }));
        }
    } else {
        body.as_object_mut().map(|b| b.remove("decision"));
    }
    let has = |id: &str| index.held().decided_in(id);
    match plan(hub, &body, has, limits).await {
        Ok(plan) => {
            if !plan.taken.repeated && body["thread"].is_object() {
                coming.insert(plan.taken.thread.clone());
            }
            Ok(End::In(plan.taken))
        }
        Err(Error::Refused(why)) => Ok(End::Refused(why.0)),
        Err(e) => Err(e.into()),
    }
}

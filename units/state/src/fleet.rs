//! v2 bus/hosts.rs and bus/power.rs, projected from heartbeats, service
//! starts, turn records and drains. A heartbeat replaces that host's trees.
use super::*;
use serde::{Deserialize, Serialize};

pub fn address(seat: &Value) -> String {
    if let Some(s) = seat.as_str() {
        return token(s);
    }
    let name = token(text(&seat["name"]));
    let suffix = Task::read(seat).map(|t| t.key()).unwrap_or_default();
    match text(&seat["kind"]) {
        "worker" => format!("worker.{}.{suffix}", token(text(&seat["role"]))),
        "control" => format!("control.{name}"),
        "topic" => format!("topic.{name}.{suffix}"),
        _ => String::new(),
    }
}

// A test or debug worker's turn runs in a tree of its own (bridge seat.rs,
// `tree`). The event's target names only the task.
fn own_tree(e: &Event) -> Option<String> {
    let seat = &e.b["seat"];
    let role = text(&seat["role"]);
    if e.kind != "evt.bridge.turn" || seat["kind"] != "worker" || !matches!(role, "test" | "debug")
    {
        return None;
    }
    let Task { repo, issue } = Task::read(seat)?;
    Some(format!("{}={repo}={issue}={role}", text(&e.b["host"])))
}

type TreeKey = (String, Task, String, bool);
type Login = (String, String);

/// What a limited seat waits for. The arms of `waits` in doc.state.seat.v2
/// refuse an `on` of `account`, so the detail names the account.
/// The bridge can also stop a seat at a limit of the rules, below 100%, and its
/// event does not say at which. So this states the reading's fullest window
/// with its reset, and never that the wait ends there.
fn account_wait(login: &Login, reading: Option<&Value>, model: &str, now: &str) -> String {
    let name = match login.1.as_str() {
        "" => "its account".to_owned(),
        name => format!("account {name}"),
    };
    match reading.and_then(|v| fullest(v, model, now)) {
        Some(window) => format!("{name}: {window}"),
        None => name,
    }
}

// Among equally full windows one with no known reset goes first, then the
// latest reset. Stamps of one form order as text. A window whose reset has
// passed is over.
fn fullest(reading: &Value, model: &str, now: &str) -> Option<String> {
    let open = |w: &&Value| {
        (w["scope"] == "all" || w["scope"] == model)
            && w["resets_at"].as_str().is_none_or(|at| at > now)
    };
    let spent: Vec<_> = rows(&reading["exhaustion"]).iter().filter(open).collect();
    // A spent window outlives a newer figure of it.
    let listed = |w: &&Value| {
        spent
            .iter()
            .any(|e| e["scope"] == w["scope"] && e["window"] == w["window"])
    };
    let buckets = rows(&reading["buckets"]).iter().filter(open);
    let (used, reset, w) = buckets
        .filter(|w| !listed(w))
        .map(|w| (w["used_pct"].as_f64().unwrap_or(100.0), w))
        .chain(spent.iter().map(|&w| (100.0, w)))
        .map(|(used, w)| (used, w["resets_at"].as_str(), w))
        .max_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.is_none().cmp(&b.1.is_none()))
                .then_with(|| a.1.cmp(&b.1))
        })?;
    let level = if used >= 100.0 {
        "spent".to_owned()
    } else {
        format!("{used}% used")
    };
    let reset = match reset {
        Some(at) => format!("resets at {at}"),
        None => "reset not known".to_owned(),
    };
    let (scope, window) = (text(&w["scope"]), text(&w["window"]));
    Some(format!("{scope} {window} is {level}, {reset}"))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Binding {
    pub row: Value,
    pub place: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Fleet {
    hosts: BTreeMap<String, Value>,
    seats: BTreeMap<String, Value>,
    units: BTreeMap<String, Value>,
    unit_parts: BTreeMap<String, usize>,
    topics: BTreeMap<String, Vec<Value>>,
    active_turns: BTreeMap<String, String>,
    #[serde(with = "saved::pairs")]
    trees: BTreeMap<TreeKey, Value>,
    #[serde(with = "saved::pairs")]
    handoffs: BTreeMap<TreeKey, Value>,
    // By tree key, from a turn in that tree. It can precede the inventory.
    tree_seats: BTreeMap<String, Value>,
    bindings: BTreeMap<String, Binding>,
    bridge_waits: BTreeMap<String, Value>,
    // The last reading of each login, by host and login name.
    #[serde(with = "saved::pairs")]
    logins: BTreeMap<Login, Value>,
    // The seats that the bridge last called limited, with their login.
    limited: BTreeMap<String, Login>,
    // Questions that the owner answered or the operator closed. A thread never
    // opens again.
    pub(super) ended_asks: BTreeSet<String>,
    pub(super) requests: requests::Requests,
}
impl Fleet {
    pub fn skip(&mut self, e: &Event, seq: u64, wire: Value) {
        let v = self
            .units
            .entry(e.unit.into())
            .or_insert_with(|| json!({"unit":e.unit}));
        let mut aside = rows(&v["aside"]).to_vec();
        aside.retain(|a| a["message"]["env"]["id"] != wire["env"]["id"]);
        aside.push(json!({"message":wire,"place":Place::new(EVENTS,seq),"since":e.msg.place,"skip":e.b["request"]}));
        v["aside"] = json!(aside);
    }
    /// Whether the bridge calls the seat with this note address `waiting`. A
    /// topic's notes come to its control seat's address. That seat's own asks
    /// can be of another task, so they do not count.
    pub fn awaits(&self, t: &Task, address: &str) -> bool {
        let topic = address
            .strip_prefix("control.")
            .map(|name| format!("topic.{name}.{}", t.key()));
        self.seats
            .get(topic.as_deref().unwrap_or(address))
            .is_some_and(|s| s["state"] == "waiting")
    }
    pub fn binding(&self, parts: &Value) -> Option<&Binding> {
        self.bindings.get(&address(parts))
    }
    // A release acknowledges a copy on its old host. It can change the
    // pending copy list, never the current binding or its task.
    pub fn current(&self, e: &Event) -> bool {
        if !matches!(
            e.kind,
            "evt.bridge.turn" | "evt.bridge.seat" | "evt.coordinator.decision"
        ) {
            return true;
        }
        let b = e.b;
        let coordinator = e.kind == "evt.coordinator.decision";
        if e.kind == "evt.bridge.seat" && b["state"] == "released" {
            return false;
        }
        let parts = if coordinator {
            &b["binding"]["worker"]
        } else {
            &b["seat"]
        };
        let Some(old) = self.binding(parts) else {
            return true;
        };
        let old = &old.row;
        let host = if coordinator {
            &b["binding"]["host"]
        } else {
            &b["host"]
        };
        let number = b["binding"]["number"].as_u64().or(b["binding"].as_u64());
        match (number, old["number"].as_u64()) {
            (Some(n), Some(m)) if n != m => n > m,
            _ => old["host"] == *host,
        }
    }
    /// Each host as it was last given to `out`, by its document's key.
    pub fn hosts(&self) -> impl Iterator<Item = (String, &Value)> {
        let key = |host: &str| format!("doc.state.host.{}", token(host));
        self.hosts.iter().map(move |(host, v)| (key(host), v))
    }
    pub fn trees(&self, t: &Task) -> Vec<Value> {
        self.trees
            .iter()
            .filter(|((_, task, ..), _)| task == t)
            .map(|(key, v)| {
                let mut tree = v.clone();
                if let Some(h) = self.handoffs.get(key) {
                    tree["handoff"] = h.clone();
                }
                tree
            })
            .collect()
    }
    pub fn fold(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) -> BTreeSet<Task> {
        let b = e.b;
        let mut tasks = BTreeSet::new();
        match e.kind {
            "evt.bridge.host" | "evt.bridge.drain" | "evt.bridge.seat" | "evt.bridge.turn" => {
                let host = text(&b["host"]);
                if !hgl_ai_kit::hub::is_host(host) {
                    return tasks;
                }
                let h = self
                    .hosts
                    .entry(host.into())
                    .or_insert_with(|| json!({"host":host}));
                match e.kind {
                    "evt.bridge.host" => {
                        let mut old = BTreeMap::new();
                        self.trees.retain(|k, v| {
                            if k.0 != host {
                                return true;
                            }
                            tasks.insert(k.1.clone());
                            old.insert(k.clone(), v.clone());
                            false
                        });
                        let mut trees = Vec::new();
                        let mut inventory = Vec::new();
                        // A tree that was listed and is gone takes its seat along.
                        for row in rows(&h["tree_inventory"]) {
                            if !rows(&b["trees"]).iter().any(|t| t["key"] == row["key"]) {
                                self.tree_seats.remove(text(&row["key"]));
                            }
                        }
                        for tree in rows(&b["trees"]) {
                            let mut row = pick(
                                tree,
                                &[
                                    "key",
                                    "kind",
                                    "seat",
                                    "task",
                                    "review",
                                    "repo",
                                    "user",
                                    "size_bytes",
                                    "build_bytes",
                                ],
                            );
                            if let Some(seat) = self.tree_seats.get(text(&tree["key"])) {
                                row["seat"] = seat.clone();
                            }
                            inventory.push(row);
                            if let Some(t) = Task::read(&tree["task"]) {
                                tasks.insert(t.clone());
                                if let Some(s) = tree["seat"].as_str() {
                                    let review = tree["review"] == true;
                                    let key = (host.to_owned(), t, s.to_owned(), review);
                                    let v=old.remove(&key).unwrap_or_else(||{
                                        json!({"host":host,"seat":s,"review":review,"created_at":e.at})
                                    });
                                    self.trees.insert(key, v);
                                }
                            }
                            if let Some(v) = host_tree(tree) {
                                trees.push(v)
                            }
                        }
                        for key in old.keys() {
                            self.handoffs.remove(key);
                        }
                        let state = pick(h, &["units", "boot", "drain", "seats"]);
                        *h = pick(
                            b,
                            &[
                                "host",
                                "memcap_gb",
                                "min_free_gb",
                                "free_measured",
                                "work_root_free_gb",
                                "main_node",
                                "can_sleep",
                                "portable",
                                "bridge",
                                "power",
                                "accounts_capable",
                                "seat_builds",
                            ],
                        );
                        extend(h, state);
                        if !schema::field("doc.state.host.v1", "power", &h["power"]) {
                            remove(h, &["power"]);
                        }
                        // Only main trees can be idle and seatless in host.v1.
                        // Keep the bridge's complete inventory too, without paths.
                        h["tree_inventory"] = Value::Array(inventory);
                        h["trees"] = json!(trees);
                        h["updated_at"] = json!(e.stamp);
                    }
                    "evt.bridge.drain" => {
                        h["drain"] = pick(b, &["hold", "boot", "outcome"]);
                        if h["bridge"].is_object() {
                            extend(&mut h["bridge"], pick(b, &["draining_since"]));
                        }
                        for s in rows(&b["seats"]) {
                            if let Some(t) = Task::read(s) {
                                tasks.insert(t);
                            }
                            if let Some(seat) = self.seats.get_mut(&address(s))
                                && seat["host"] == host
                                && b["outcome"] == "stopped"
                            {
                                seat["state"] = json!("stopped");
                                emit(seat, e, out);
                            }
                        }
                    }
                    _ => {
                        let current = self.current(e);
                        if current || (e.kind == "evt.bridge.seat" && b["state"] == "released") {
                            self.seat(e, out);
                        }
                        let own = own_tree(e);
                        // A close removes the tree. Its end, or its run again,
                        // can follow the heartbeat that no longer lists it.
                        if current
                            && !e.admitted.is_empty()
                            && !admits_close(e)
                            && let Some(key) = &own
                        {
                            let seat = pick(&b["seat"], &["kind", "role", "repo", "issue"]);
                            let inventory = self
                                .hosts
                                .get_mut(host)
                                .and_then(|h| h.get_mut("tree_inventory"))
                                .and_then(Value::as_array_mut);
                            for row in inventory.into_iter().flatten() {
                                if row["key"] == *key {
                                    row["seat"] = seat.clone();
                                }
                            }
                            self.tree_seats.insert(key.clone(), seat);
                        }
                        // A handoff is of the task's tree, not of a tree beside it.
                        if current
                            && own.is_none()
                            && e.kind == "evt.bridge.turn"
                            && b["target"]["review"] != true
                            && let Some(t) = e.task()
                        {
                            for n in rows(&b["trigger"]) {
                                let Some(s) = n["to"].as_str() else { continue };
                                let Some(seq) = n["seq"].as_u64().filter(|&s| s > 0) else {
                                    continue;
                                };
                                let key = (host.into(), t.clone(), s.into(), false);
                                if self.handoffs.get(&key).is_none_or(|old| {
                                    matches!(text(&n["kind"]), "assign" | "sendback")
                                        && old["seq"].as_u64() < Some(seq)
                                }) {
                                    let handoff = json!({"seq":seq,"at":n["at"].as_str().unwrap_or(&e.stamp)});
                                    self.handoffs.insert(key, handoff);
                                }
                            }
                        }
                    }
                }
                let h = self.hosts.get_mut(host).unwrap();
                h["folded"] = e.folded.clone();
                out.insert(format!("doc.state.host.{}", token(host)), h.clone());
            }
            "evt.coordinator.decision" if b["state"] == "applied" && b["binding"].is_object() => {
                let k = address(&b["binding"]["worker"]);
                let binding = pick(&b["binding"], &["number", "host", "model", "account"]);
                if self
                    .bindings
                    .get(&k)
                    .is_none_or(|v| v.row["number"].as_u64() < binding["number"].as_u64())
                {
                    self.bindings.insert(
                        k.clone(),
                        Binding {
                            row: binding.clone(),
                            place: e.msg.place.seq,
                        },
                    );
                    if let Some(s) = self.seats.get_mut(&k)
                        && s["binding"]["number"].as_u64() < binding["number"].as_u64()
                    {
                        s["binding"] = binding.clone();
                        s["host"] = binding["host"].clone();
                        extend(s, pick(&binding, &["model"]));
                        emit(s, e, out);
                    }
                }
            }
            "evt.bridge.account" => self.login(e, out),
            "evt.owner.answer" => self
                .ended_asks
                .extend(tasks::ended_ask(e).map(str::to_owned)),
            "evt.tester.run" if b["event"] == "started" => self.requests.started(e),
            "evt.tester.run" if b["event"] == "ended" => self.requests.finished(e),
            "evt.builder.not_run"
            | "evt.tester.not_run"
            | "evt.builder.built"
            | "evt.tester.verdict" => self.result(e, out),
            _ if e.kind.ends_with(".up") => {
                let host = b["host"]
                    .as_str()
                    .or_else(|| e.msg.env.sender.split_once('.').map(|(_, host)| host));
                if let Some(host) = host.filter(|h| hgl_ai_kit::hub::is_host(h)) {
                    let h = self
                        .hosts
                        .entry(host.into())
                        .or_insert_with(|| json!({"host":host}));
                    if b.get("boot").is_some() && h["boot"] != b["boot"] {
                        remove(h, &["units", "drain"]);
                        h["boot"] = b["boot"].clone();
                    }
                    let mut units = rows(&h["units"]).to_vec();
                    units.retain(|s| s["unit"] != e.unit);
                    let mut unit = json!({"unit":e.unit,"version":b["running_version"]});
                    extend(&mut unit, pick(b, &["boot"]));
                    units.push(unit);
                    h["units"] = json!(units);
                    h["folded"] = e.folded.clone();
                    out.insert(format!("doc.state.host.{}", token(host)), h.clone());
                }
                self.unit(e, out);
            }
            _ if e.kind.ends_with(".override") => {
                self.ended_asks
                    .extend(tasks::ended_ask(e).map(str::to_owned));
                self.unit(e, out);
            }
            _ => {}
        }
        tasks
    }
    fn seat(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) {
        let b = e.b;
        let parts = &b["seat"];
        let key = address(parts);
        // Settlement is about a previous end. It is not a seat snapshot
        // and does not finish a turn that happens to be running now.
        if e.kind == "evt.bridge.turn" && b["phase"] == "round-end-done" {
            return;
        }
        let s = self
            .seats
            .entry(key.clone())
            .or_insert_with(|| json!({"parts":parts}));
        if e.kind == "evt.bridge.seat" && b["state"] == "released" {
            if let Some(p) = s["pending"].as_array_mut() {
                p.retain(|v| v["host"] != b["host"] || v["number"] != b["binding"]["number"]);
                emit(s, e, out);
            }
            return;
        }
        let mut binding = b["binding"].clone();
        if binding.is_u64() {
            binding = json!({"number":binding});
            extend(&mut binding, pick(b, &["account", "model"]));
        }
        if binding.is_object() {
            binding["host"] = b["host"].clone();
            match self.bindings.get_mut(&key) {
                Some(old) if old.row["number"].as_u64() > binding["number"].as_u64() => return,
                Some(old) if old.row["number"] == binding["number"] => {
                    // The decision and bound notice confirm one binding in either order.
                    if e.kind == "evt.bridge.seat" && b["state"] == "bound" {
                        old.row = binding;
                    }
                }
                _ => {
                    self.bindings.insert(
                        key.clone(),
                        Binding {
                            row: binding,
                            place: e.msg.place.seq,
                        },
                    );
                }
            }
        }
        if let Some(binding) = self.bindings.get(&key) {
            let binding = &binding.row;
            if binding["host"] != b["host"] {
                return;
            }
            s["binding"] = binding.clone();
        }
        if let Some(task) = Task::read(parts) {
            s["task"] = task.value();
        }
        for k in [
            "host", "role", "family", "model", "effort", "profile", "runtime", "activity", "state",
            "pending",
        ] {
            let value = e.field(k);
            if !value.is_null() {
                s[k] = value.clone();
            } else if e.kind == "evt.bridge.seat" && k == "profile" {
                remove(s, &[k]);
            }
        }
        if e.kind == "evt.bridge.turn" {
            if b["phase"] == "started" {
                remove(s, &["held"]);
                self.bridge_waits.remove(&key);
                self.limited.remove(&key);
                self.active_turns.insert(key.clone(), text(&b["id"]).into());
                s["turn"] = pick(b, &["started_at", "task", "runbook"]);
                s["state"] = json!("busy");
                if parts["kind"] == "worker" {
                    let assign = e.admitted.iter().any(|n| n["kind"] == "assign");
                    self.requests.turn(&key, text(&b["id"]), assign);
                }
            } else if s["turn"].is_object()
                && s["turn"]["started_at"].is_string()
                && s["turn"]["started_at"] == b["started_at"]
                && self.active_turns.get(&key).is_none_or(|id| b["id"] == *id)
            {
                self.active_turns.remove(&key);
                remove(s, &["turn"]);
                s["state"] = json!("idle");
            }
            // Not each end: only one that says so, which `valid_turn` checked.
            // The seat's own state can come before it, or be another than
            // `idle` for another cause.
            if b["idle"].is_object() {
                self.requests.ended_idle(&key, text(&b["id"]));
            }
            self.requests.admit(&key, e);
        } else {
            if b["turn"]["started_at"].is_null()
                || b["turn"]["started_at"] != s["turn"]["started_at"]
            {
                self.active_turns.remove(&key);
            }
            remove(s, &["turn", "held"]);
            extend(s, pick(b, &["turn", "held"]));
            let state = text(&b["state"]);
            let wait = match state {
                "held" => Some(json!({"on":"hold","since":e.at,"detail":b["held"]["reason"]})),
                "waiting" => Some(json!({"on":"seat","since":e.at})),
                "limited" => {
                    let account = b["account"].as_str().or(b["binding"]["account"].as_str());
                    let login = (
                        text(&b["host"]).to_owned(),
                        account.unwrap_or_default().to_owned(),
                    );
                    let reading = self.logins.get(&login);
                    let detail = account_wait(&login, reading, text(&s["model"]), &e.stamp);
                    // Each beat repeats the state. The wait began at the first.
                    let since = self
                        .limited
                        .insert(key.clone(), login)
                        .and_then(|_| self.bridge_waits.get(&key))
                        .map_or_else(|| json!(e.at), |wait| wait["since"].clone());
                    Some(json!({"on":"seat","since":since,"detail":detail}))
                }
                _ => None,
            };
            if state != "limited" {
                self.limited.remove(&key);
            }
            if let Some(wait) = wait {
                self.bridge_waits.insert(key.clone(), wait);
            } else {
                self.bridge_waits.remove(&key);
            }
            self.requests.stated(&key, state);
            if state == "cleared" {
                self.requests.clear(&key);
            } else if state == "bound" {
                remove(s, &["pending"]);
            }
        }
        project_wait(s, self.requests.visible(&key), self.bridge_waits.get(&key));
        if let Some(topics) = self.topics.get(&key) {
            s["topics"] = json!(topics);
        }
        emit(s, e, out);
        if parts["kind"] == "topic" {
            let control = format!("control.{}", token(text(&parts["name"])));
            let topics = self.topics.entry(control.clone()).or_default();
            let task = pick(parts, &["repo", "issue"]);
            if e.kind == "evt.bridge.seat" && b["state"] == "cleared" {
                topics.retain(|x| x["task"] != task);
            } else if !topics.iter().any(|x| x["task"] == task) {
                topics.push(json!({"task":task,"since":e.at}));
            }
            if let Some(c) = self.seats.get_mut(&control) {
                c["topics"] = json!(topics);
                project_wait(
                    c,
                    self.requests.visible(&control),
                    self.bridge_waits.get(&control),
                );
                emit(c, e, out);
            }
        }
    }
    // A reading can follow the seat's notice. It changes the wait's detail,
    // never its start, and ends no wait: the bridge says when the seat may run.
    fn login(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) {
        // A login that is not signed in is stated without its host.
        let host = e.b["host"]
            .as_str()
            .or_else(|| e.msg.env.sender.split_once('.').map(|(_, host)| host));
        let Some(host) = host else { return };
        let login = (host.to_owned(), text(&e.b["login"]).to_owned());
        let reading = pick(e.b, &["buckets", "exhaustion"]);
        for (key, _) in self.limited.iter().filter(|(_, l)| **l == login) {
            let (Some(s), Some(wait)) = (self.seats.get_mut(key), self.bridge_waits.get_mut(key))
            else {
                continue;
            };
            let detail = account_wait(&login, Some(&reading), text(&s["model"]), &e.stamp);
            if wait["detail"] != detail {
                wait["detail"] = json!(detail);
                project_wait(s, self.requests.visible(key), Some(&*wait));
                emit(s, e, out);
            }
        }
        self.logins.insert(login, reading);
    }
    fn result(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) {
        // Other seats can reuse the work even after this seat cleared.
        self.requests.discover(e);
        let early = self.requests.seen(e);
        let Ok(Some(request)) = &e.request else {
            return;
        };
        let key = &request.seat;
        if self.seats.get(key).is_some_and(|s| s["state"] == "cleared") {
            return;
        }
        let mut changed = self.requests.result(request.clone(), e);
        for msg in &early {
            let verdict = Event::new(msg, e.at.clone());
            changed |= self.requests.result(request.clone(), &verdict);
        }
        if !changed {
            return;
        }
        if let Some(s) = self.seats.get_mut(key) {
            project_wait(s, self.requests.visible(key), self.bridge_waits.get(key));
            emit(s, e, out);
        }
    }
    fn unit(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) {
        let v = self
            .units
            .entry(e.unit.into())
            .or_insert_with(|| json!({"unit":e.unit}));
        if e.kind.ends_with(".override") {
            let mut records = rows(&v["overrides"]).to_vec();
            let mut r = pick(e.b, &["request", "way", "outcome", "by", "reason", "item"]);
            r["place"] = json!(e.msg.place);
            r["time"] = json!(e.stamp);
            records.push(r);
            v["overrides"] = json!(records);
            if e.b["outcome"] == "done" && e.b["way"] == "unskip" {
                let mut aside = rows(&v["aside"]).to_vec();
                aside.retain(|a| a["message"]["env"]["id"] != e.b["item"]["id"]);
                list(v, "aside", aside);
            }
        }
        v["folded"] = e.folded.clone();
        let key = format!("doc.state.unit.{}", token(e.unit));
        let parts = unit_parts(v);
        let count = parts.len();
        let old = self.unit_parts.insert(e.unit.into(), count).unwrap_or(1);
        for (index, part) in parts.into_iter().enumerate() {
            let name = if index == 0 {
                key.clone()
            } else {
                format!("{key}.{}", index + 1)
            };
            out.insert(name, part);
        }
        for n in count + 1..=old {
            out.insert(
                format!("{key}.{n}"),
                json!({"unit":e.unit,"folded":e.folded,"part":n,"withdrawn":true}),
            );
        }
    }
}

fn project_wait(seat: &mut Value, work: Option<&Value>, bridge: Option<&Value>) {
    if let Some(wait) = work
        .filter(|w| w["result"] == "not-run")
        .or(bridge)
        .or(work)
    {
        seat["waits"] = wait.clone();
    } else {
        remove(seat, &["waits"]);
    }
}

// A wire message fits in a single bucket value with room for its
// metadata. Keep each entry whole and both arrays in their original order.
fn unit_parts(v: &Value) -> Vec<Value> {
    use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    let base = pick(v, &["unit", "folded"]);
    // Reserve both arrays, a full-width part number and a set digest.
    let overhead = serde_json::to_vec(&base).unwrap().len() + 176;
    let mut parts = Vec::new();
    let mut part = base.clone();
    let mut size = overhead;
    for field in ["overrides", "aside"] {
        for row in rows(&v[field]) {
            let bytes = serde_json::to_vec(row).unwrap().len() + 1;
            if size + bytes > MAX_DOC_BYTES && size > overhead {
                parts.push(part);
                part = base.clone();
                part["part"] = json!(parts.len() + 1);
                size = overhead;
            }
            if part.get(field).is_none() {
                part[field] = json!([]);
            }
            part[field].as_array_mut().unwrap().push(row.clone());
            size += bytes;
        }
    }
    parts.push(part);
    if parts.len() > 1 {
        // An unskip can change the prefix without changing the last
        // event. Bind all parts to the same ordered history on replay.
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &parts).unwrap();
        let id = format!("{:x}", hash.finalize());
        for part in &mut parts {
            part["set_id"] = json!(id);
        }
        parts[0]["parts"] = json!(parts.len());
    }
    parts
}

fn emit(v: &mut Value, e: &Event, out: &mut BTreeMap<String, Value>) {
    v["folded"] = e.folded.clone();
    // Some bridge fields have a wider domain than their seat equivalent.
    // Never discard an otherwise complete binding for optional metadata.
    for field in [
        "profile", "effort", "activity", "held", "turn", "pending", "waits", "topics",
    ] {
        if let Some(value) = v.get(field)
            && !schema::field("doc.state.seat.v2", field, value)
        {
            remove(v, &[field]);
        }
    }
    // A decision alone lacks the runtime and family. Wait for the bridge
    // to complete the record, including when replay starts mid-binding.
    if schema::accepts("doc.state.seat.v2", v) {
        out.insert(
            format!("doc.state.seat.{}", address(&v["parts"])),
            v.clone(),
        );
    }
}

fn host_tree(tree: &Value) -> Option<Value> {
    let mut v = pick(
        tree,
        &[
            "key",
            "kind",
            "seat",
            "task",
            "review",
            "repo",
            "size_bytes",
            "build_bytes",
        ],
    );
    // A v1 builder task needs a v3 key. Keep legacy seat rows as-is.
    if v["seat"].is_null() && matches!(text(&tree["user"]["kind"]), "build" | "run") {
        v["user"] = json!("builder");
    }
    if v["kind"] == "main" {
        return Some(v);
    }
    if v["seat"].is_null() && v["user"].is_null() {
        return None;
    }
    if matches!(text(&tree["kind"]), "gate" | "debug" | "test" | "review") {
        v["kind"] = json!("copy");
        v["purpose"] = tree["kind"].clone();
        v["key"] = json!(format!("{}-1", text(&tree["key"])));
    } else if v["review"].is_null() {
        // The bridge can omit both kind (task) and review.
        v["review"] = json!(false);
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(fleet: &mut Fleet, docs: &mut BTreeMap<String, Value>, wire: &Value, seq: u64) {
        let msg =
            Message::decode(&serde_json::to_vec(wire).unwrap(), Place::new(EVENTS, seq)).unwrap();
        let event = Event::new(&msg, utc_stamp(msg.env.time));
        assert!(event.valid(), "invalid fixture for {}", event.kind);
        fleet.fold(&event, docs);
    }

    fn refused(wire: &Value) {
        let msg =
            Message::decode(&serde_json::to_vec(wire).unwrap(), Place::new(EVENTS, 1)).unwrap();
        assert!(!Event::new(&msg, utc_stamp(msg.env.time)).valid());
    }

    fn check_result_wait(seat: &Value, key: &str, blocked: &Value, complete: &Value, on: &str) {
        let ask = &blocked["env"]["about"]["ask"];
        let mut other = complete.clone();
        other["env"]["id"] = json!("completion-for-another-ask");
        other["env"]["about"]["ask"] = json!("another-ask");
        for before_seat in [false, true] {
            let mut fleet = Fleet::default();
            let mut docs = BTreeMap::new();
            let pair = if before_seat {
                [blocked, seat]
            } else {
                [seat, blocked]
            };
            fold(&mut fleet, &mut docs, pair[0], 1);
            if before_seat {
                assert!(!docs.contains_key(key));
            } else {
                assert!(docs[key].get("waits").is_none());
            }
            fold(&mut fleet, &mut docs, pair[1], 2);
            let wait = docs[key]["waits"].clone();
            assert_eq!(wait["on"], on);
            assert_eq!(wait["result"], "not-run");
            assert_eq!(&wait["ask"], ask);
            let id = if on == "build" { "build_id" } else { "run_id" };
            assert_eq!(wait[id], blocked["body"]["id"]);

            fold(&mut fleet, &mut docs, &other, 3);
            assert_eq!(docs[key]["waits"], wait);
            fold(&mut fleet, &mut docs, complete, 4);
            assert!(docs[key].get("waits").is_none());
        }

        let mut fleet = Fleet::default();
        let mut docs = BTreeMap::new();
        fold(&mut fleet, &mut docs, blocked, 1);
        fold(&mut fleet, &mut docs, complete, 2);
        assert!(!docs.contains_key(key));
        fold(&mut fleet, &mut docs, seat, 3);
        assert!(docs[key].get("waits").is_none());
    }

    // Its pattern alone would take any word. An arm of `waits` must match too.
    #[test]
    fn the_contract_refuses_a_wait_on_an_account() {
        for (on, taken) in [("seat", true), ("account", false), ("allowance", false)] {
            let wait = json!({"on":on,"since":"20261223T160100Z","detail":"account claude-b"});
            assert_eq!(schema::field("doc.state.seat.v2", "waits", &wait), taken);
        }
    }

    fn control_seat() -> Value {
        json!({
            "env": {"id":"seat-online","kind":"evt.bridge.seat","v":1,
                "time":"20261220T020000Z","sender":"bridge.host-a"},
            "body": {"seat":{"kind":"control","name":"seat_a"},"host":"host-a",
                "role":"controller","runtime":"codex","family":"gpt","model":"gpt-6.2-sol",
                "state":"idle"}
        })
    }

    const CONTROL: &str = "doc.state.seat.control.seat_5fa";
    const WORKER: &str = "doc.state.seat.worker.impl.demo.7";
    const TOPIC: &str = "doc.state.seat.topic.seat_5fa.demo.7";

    fn worker_seat() -> Value {
        let mut seat: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/evt.bridge.seat.v1.examples/ok/bound.json"
        ))
        .unwrap();
        seat["body"]["seat"]["issue"] = json!(7);
        seat["body"]["task"]["issue"] = json!(7);
        seat
    }

    fn topic_seat() -> Value {
        let mut seat = control_seat();
        seat["body"]["seat"] = json!({"kind":"topic","name":"seat_a","repo":"demo","issue":7});
        seat["body"]["task"] = json!({"repo":"demo","issue":7});
        seat
    }

    fn builder_results() -> (Value, Value) {
        let blocked: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/evt.builder.not_run.v1.examples/ok/ready-worker.json"
        ))
        .unwrap();
        let mut complete: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/evt.builder.built.v1.examples/ok/ready-pass-asked.json"
        ))
        .unwrap();
        complete["env"]["about"] = blocked["env"]["about"].clone();
        (blocked, complete)
    }

    fn tester_results() -> (Value, Value) {
        let mut blocked: Value = serde_json::from_str(include_str!(
            "../../../contracts/tester/evt.tester.not_run.v1.examples/ok/custom-topic.json"
        ))
        .unwrap();
        let complete: Value = serde_json::from_str(include_str!(
            "../../../contracts/tester/evt.tester.verdict.v1.examples/ok/ready-worker.json"
        ))
        .unwrap();
        blocked["env"]["about"] = complete["env"]["about"].clone();
        blocked["body"]["notify_parts"] = complete["body"]["notify_parts"].clone();
        blocked["body"]["kind"] = json!("release");
        (blocked, complete)
    }

    fn notify_control(event: &mut Value) {
        remove(&mut event["body"], &["notify_parts"]);
        event["body"]["notify"] = json!("seat_a");
    }

    #[test]
    fn legacy_result_names_project_build_and_test_waits_to_control_seats() {
        for (on, (mut blocked, mut complete)) in
            [("build", builder_results()), ("test", tester_results())]
        {
            notify_control(&mut blocked);
            notify_control(&mut complete);
            if on == "build" {
                // A failure is terminal. A pass with tests is a handoff.
                complete["body"]["status"] = json!("fail");
                remove(&mut complete["body"], &["test"]);
            }
            check_result_wait(&control_seat(), CONTROL, &blocked, &complete, on);
        }
    }

    #[test]
    fn typed_tester_results_project_waits_to_the_named_worker() {
        let (blocked, complete) = tester_results();
        check_result_wait(&worker_seat(), WORKER, &blocked, &complete, "test");
    }

    #[test]
    fn a_verdict_that_waits_for_its_build_goes_with_its_ask() {
        let verdict: Value = serde_json::from_str(include_str!(
            "../../../contracts/tester/evt.tester.verdict.v2.examples/ok/ready-merged.json"
        ))
        .unwrap();
        let built: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/evt.builder.built.v4.examples/ok/ready-merged.json"
        ))
        .unwrap();
        let held = |fleet: &Fleet| {
            let requests = serde_json::to_value(&fleet.requests).unwrap();
            rows(&requests["early"]).len()
        };
        let worker = address(&verdict["body"]["notify_parts"]);
        let (mut stopped, _) = builder_results();
        stopped["env"]["about"] = verdict["env"]["about"].clone();
        for (waits, end) in [
            (false, "assign"),
            (true, "assign"),
            (false, "idle"),
            (true, "idle"),
            (false, "built"),
            (true, "built"),
        ] {
            let mut fleet = Fleet::default();
            let mut docs = BTreeMap::new();
            fold(&mut fleet, &mut docs, &worker_seat(), 1);
            fleet.requests.turn(&worker, "first", true);
            if waits {
                fold(&mut fleet, &mut docs, &stopped, 2);
            }
            fold(&mut fleet, &mut docs, &verdict, 3);
            assert_eq!(held(&fleet), 1);
            // Another worker's turn and build leave it.
            fleet.requests.turn("worker.impl.demo.8", "other", true);
            let mut other = built.clone();
            other["env"]["about"]["ask"] = json!("another-ask");
            fold(&mut fleet, &mut docs, &other, 4);
            assert_eq!(held(&fleet), 1);
            match end {
                "assign" => fleet.requests.turn(&worker, "second", true),
                "idle" => fleet.requests.stated(&worker, "idle"),
                _ => fold(&mut fleet, &mut docs, &built, 5),
            }
            assert_eq!(held(&fleet), 0, "{waits} {end}");
        }
    }

    #[test]
    fn late_not_run_does_not_restore_retry_after_clear() {
        let (blocked, _) = builder_results();
        for (seat, key) in [(worker_seat(), WORKER), (topic_seat(), TOPIC)] {
            let mut blocked = blocked.clone();
            blocked["body"]["notify_parts"] = seat["body"]["seat"].clone();
            let mut cleared = seat.clone();
            cleared["body"]["state"] = json!("cleared");
            cleared["body"]["pending"] = json!([]);
            let mut fleet = Fleet::default();
            let mut docs = BTreeMap::new();
            fold(&mut fleet, &mut docs, &seat, 1);
            fold(&mut fleet, &mut docs, &blocked, 2);
            assert_eq!(docs[key]["waits"]["on"], "build");
            fold(&mut fleet, &mut docs, &cleared, 3);
            assert_eq!(docs[key]["state"], "cleared");
            assert!(docs[key].get("waits").is_none());
            fold(&mut fleet, &mut docs, &blocked, 4);
            assert!(docs[key].get("waits").is_none());
            fold(&mut fleet, &mut docs, &seat, 5);
            assert!(docs[key].get("waits").is_none());
        }
    }

    #[test]
    fn contradictory_result_tasks_can_neither_create_nor_clear_a_wait() {
        let seat = topic_seat();
        let (mut blocked, mut complete) = tester_results();
        blocked["body"]["notify_parts"] = seat["body"]["seat"].clone();
        complete["body"]["notify_parts"] = seat["body"]["seat"].clone();
        let mut wrong_issue = blocked.clone();
        wrong_issue["env"]["about"]["issue"] = json!(8);
        let mut wrong_repo = blocked.clone();
        remove(&mut wrong_repo["env"]["about"], &["repo", "issue"]);
        wrong_repo["body"]["repo"] = json!("other");
        let mut wrong_verdict = complete.clone();
        wrong_verdict["env"]["about"]["issue"] = json!(8);

        let mut fleet = Fleet::default();
        let mut docs = BTreeMap::new();
        refused(&wrong_issue);
        fold(&mut fleet, &mut docs, &seat, 2);
        assert!(docs[TOPIC].get("waits").is_none());
        refused(&wrong_repo);
        assert!(docs[TOPIC].get("waits").is_none());
        fold(&mut fleet, &mut docs, &blocked, 4);
        let wait = docs[TOPIC]["waits"].clone();
        assert_eq!(wait["on"], "test");
        refused(&wrong_verdict);
        assert_eq!(docs[TOPIC]["waits"], wait);
        fold(&mut fleet, &mut docs, &complete, 6);
        assert!(docs[TOPIC].get("waits").is_none());
    }

    #[test]
    fn mismatched_body_issue_cannot_create_a_worker_retry() {
        let (mut blocked, _) = builder_results();
        let mut fleet = Fleet::default();
        let mut docs = BTreeMap::new();
        fold(&mut fleet, &mut docs, &worker_seat(), 1);

        blocked["body"]["issue"] = json!(8);
        refused(&blocked);
        assert!(docs[WORKER].get("waits").is_none());
        remove(&mut blocked["env"]["about"], &["issue"]);
        refused(&blocked);
        assert!(docs[WORKER].get("waits").is_none());

        blocked["body"]["issue"] = json!(7);
        fold(&mut fleet, &mut docs, &blocked, 4);
        assert_eq!(docs[WORKER]["waits"]["build_id"], blocked["body"]["id"]);
    }

    #[test]
    fn mismatched_body_issue_cannot_clear_a_worker_retry() {
        let (blocked, mut complete) = tester_results();
        let mut fleet = Fleet::default();
        let mut docs = BTreeMap::new();
        fold(&mut fleet, &mut docs, &worker_seat(), 1);
        fold(&mut fleet, &mut docs, &blocked, 2);
        let wait = docs[WORKER]["waits"].clone();
        assert_eq!(wait["run_id"], blocked["body"]["id"]);

        remove(&mut complete["env"]["about"], &["issue"]);
        complete["body"]["issue"] = json!(8);
        refused(&complete);
        assert_eq!(docs[WORKER]["waits"], wait);

        complete["body"]["issue"] = json!(7);
        fold(&mut fleet, &mut docs, &complete, 4);
        assert!(docs[WORKER].get("waits").is_none());
    }

    #[test]
    fn build_completion_restores_the_current_bridge_wait() {
        let (mut blocked, mut complete) = builder_results();
        notify_control(&mut blocked);
        notify_control(&mut complete);
        for state in ["held", "waiting"] {
            let mut seat = control_seat();
            seat["body"]["state"] = json!(state);
            if state == "held" {
                seat["body"]["held"] = json!({"reason":"requested hold","queued":1});
            }
            let mut fleet = Fleet::default();
            let mut docs = BTreeMap::new();
            fold(&mut fleet, &mut docs, &seat, 1);
            let mut blocked = blocked.clone();
            let mut complete = complete.clone();
            let original = docs[CONTROL]["waits"].clone();
            assert_eq!(
                original["on"],
                if state == "held" { "hold" } else { "seat" }
            );
            fold(&mut fleet, &mut docs, &blocked, 2);
            assert_eq!(docs[CONTROL]["waits"]["on"], "build");
            fold(&mut fleet, &mut docs, &complete, 3);
            assert_eq!(docs[CONTROL]["waits"], original);
            for event in [&mut blocked, &mut complete] {
                event["env"]["about"]["ask"] = json!("second");
            }

            fold(&mut fleet, &mut docs, &blocked, 4);
            seat["env"]["time"] = json!("20261220T020100Z");
            if state == "held" {
                seat["body"]["held"]["reason"] = json!("updated hold");
            }
            fold(&mut fleet, &mut docs, &seat, 5);
            assert_eq!(docs[CONTROL]["waits"]["on"], "build");
            fold(&mut fleet, &mut docs, &complete, 6);
            let mut latest = original;
            latest["since"] = seat["env"]["time"].clone();
            if state == "held" {
                latest["detail"] = seat["body"]["held"]["reason"].clone();
            }
            assert_eq!(docs[CONTROL]["waits"], latest);
        }
    }

    #[test]
    fn gate_work_leaves_seat_waits_to_the_roles_own_requests() {
        let (mut gate_build, _) = builder_results();
        notify_control(&mut gate_build);
        gate_build["body"]["purpose"] = json!("gate");
        let (mut custom, _) = tester_results();
        notify_control(&mut custom);
        custom["body"]["kind"] = json!("custom");
        custom["body"]["purpose"] = json!("gate");
        let mut gate_test = custom.clone();
        gate_test["body"]["kind"] = json!("release");
        let mut gate_verdict: Value = serde_json::from_str(include_str!(
            "../../../contracts/tester/evt.tester.verdict.v1.examples/ok/gate-pass.json"
        ))
        .unwrap();
        gate_verdict["env"]["about"]["ask"] = custom["env"]["about"]["ask"].clone();
        notify_control(&mut gate_verdict);

        let mut fleet = Fleet::default();
        let mut docs = BTreeMap::new();
        refused(&gate_build);
        fold(&mut fleet, &mut docs, &control_seat(), 2);
        assert!(docs[CONTROL].get("waits").is_none());
        refused(&gate_test);
        assert!(docs[CONTROL].get("waits").is_none());
        fold(&mut fleet, &mut docs, &custom, 4);
        let wait = docs[CONTROL]["waits"].clone();
        assert_eq!(wait["run_id"], custom["body"]["id"]);
        refused(&gate_verdict);
        assert_eq!(docs[CONTROL]["waits"], wait);
    }
}

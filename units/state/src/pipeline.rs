//! v2 gh/table.rs Row, task_prs and gh/pipeline.rs View and judge.
//! A lander status supplies the gate's own lines. Never run a gate here.
use super::*;
use crate::redact::single_line;

#[derive(Default)]
pub struct Table {
    rows: BTreeMap<(String, u64), Row>,
    replaced: BTreeMap<String, Vec<Value>>,
    links: BTreeMap<(String, u64), Task>,
    history: BTreeMap<((String, u64), String), Task>,
    review_heads: BTreeMap<((String, u64), u64), String>,
    comment_reviews: BTreeMap<((String, u64), u64), u64>,
    closed: BTreeSet<(String, u64)>,
    pub orphans: BTreeSet<(String, u64)>,
}
#[derive(Default)]
struct Row {
    doc: Value,
    opened: u64,
    authoritative: bool,
    merged: bool,
    items: Vec<Value>,
    active: Option<Value>,
    wait: Option<Value>,
}
fn forge_action<'a>(e: &'a Event) -> &'a str {
    if e.kind == "evt.forge.pr" {
        text(&e.b["kind"])
    } else {
        ""
    }
}
// The lander can report the merged head before the forge reports its push.
fn names_head(e: &Event) -> bool {
    e.kind == "evt.lander.landed"
        || matches!(
            forge_action(e),
            "pull-request-read"
                | "pull-request-synchronized"
                | "pull-request-opened"
                | "pull-request-merged"
        )
}
impl Table {
    // A link can arrive after comments or reviews. Discover it before
    // replay, subject to the same forge head that was known at its place.
    pub fn discover(&mut self, e: &Event, heads: &mut BTreeMap<(String, u64), String>) {
        let Some(key) = e.pr() else { return };
        if let Some(h) = e.head() {
            if names_head(e) {
                heads.insert(key.clone(), h.to_owned());
            }
            if let Some(t) = e.task().filter(|t| t.repo == key.0) {
                self.history.entry((key.clone(), h.into())).or_insert(t);
            }
            if heads.get(&key).is_some_and(|current| current != h) {
                return;
            }
        }
        if let Some(t) = e.task().filter(|t| t.repo == key.0) {
            self.links.entry(key).or_insert(t);
        }
    }
    // Inline comments name a review without a head. Edits and deletions
    // name only the comment. Follow those identities for history alone.
    fn historical_task(&mut self, key: &(String, u64), e: &Event) -> Option<Task> {
        let mut head = e.head();
        match e.kind {
            "evt.forge.review" => {
                if let (Some(review), Some(h)) = (e.field("review").as_u64(), head) {
                    self.review_heads.insert((key.clone(), review), h.into());
                }
            }
            "evt.forge.comment" => {
                let comment = (key.clone(), e.b["comment"].as_u64()?);
                if let Some(review) = e.field("review").as_u64() {
                    self.comment_reviews.insert(comment.clone(), review);
                }
                if let Some(review) = self.comment_reviews.get(&comment) {
                    head = self
                        .review_heads
                        .get(&(key.clone(), *review))
                        .map(String::as_str)
                        .or(head);
                }
            }
            _ => {}
        }
        self.history.get(&(key.clone(), head?.into())).cloned()
    }
    pub fn task_prs(&self, t: &Task) -> Option<Value> {
        self.rows
            .iter()
            .filter(|(key, r)| {
                !self.closed.contains(*key) && Task::read(&r.doc["task"]).as_ref() == Some(t)
            })
            .map(|(_, r)| r)
            .max_by_key(|r| r.opened)
            .map(|r| pick(&r.doc, &["number", "head"]))
    }
    // Historical reviews still belong to the task. Only the current PR
    // and head can change its review and landing state.
    pub fn current(&self, t: &Task, e: &Event) -> bool {
        if e.kind == "evt.lander.landed" {
            return e.task().as_ref() == Some(t);
        }
        let Some(key) = e.pr() else { return true };
        if self.closed.contains(&key) {
            return false;
        }
        let Some(row) = self.rows.get(&key) else {
            return true;
        };
        e.head().is_none_or(|h| row.doc["head"] == h)
            && self.task_prs(t).is_some_and(|pr| pr["number"] == key.1)
    }
    pub fn fold(&mut self, e: &Event, out: &mut BTreeMap<String, Value>) -> Option<Task> {
        let b = e.b;
        let repo = e.about["repo"]
            .as_str()
            .or_else(|| e.field("repo").as_str())?;
        if !hgl_ai_kit::hub::is_repo(repo) {
            return None;
        }
        let pr = e.pr();
        let historical = pr.as_ref().and_then(|key| {
            if e.kind == "evt.lander.landed" {
                // Picture folds the named task. Reconcile the displaced
                // task's current PR from the actual row, even without discovery.
                Task::read(&self.rows.get(key)?.doc["task"])
            } else {
                self.historical_task(key, e)
            }
        });
        let replaced = self.replaced.entry(repo.into()).or_default();
        if matches!(
            e.kind,
            "evt.builder.built"
                | "evt.builder.not_run"
                | "evt.tester.verdict"
                | "evt.tester.not_run"
        ) && b["replaces"].is_string()
            && !replaced.contains(&b["replaces"])
        {
            replaced.push(b["replaces"].clone());
            for ((r, _), row) in &mut self.rows {
                if r == repo {
                    row.items.retain(|i| {
                        !replaced.contains(&i["id"]) && !replaced.contains(&i["build"])
                    });
                    row.publish(e, replaced, out);
                }
            }
        }
        let key = pr?;
        let pr = key.1;
        let head = e.head();
        let action = forge_action(e);
        // A second opened event can supply comparison files after merge.
        let opens =
            action == "pull-request-opened" && !self.rows.get(&key).is_some_and(|row| row.merged);
        let closes = matches!(action, "pull-request-closed" | "pull-request-merged")
            || e.kind == "evt.lander.landed";
        let authoritative = names_head(e);
        let was_closed = self.closed.contains(&key);
        if opens {
            self.closed.remove(&key);
        }
        if was_closed && !opens && !closes {
            if !self.links.contains_key(&key) {
                self.orphans.insert(key.clone());
            }
            return historical.or_else(|| self.links.get(&key).cloned());
        }
        if let Some(row) = self.rows.get(&key) {
            let stale = head.is_some_and(|h| row.doc["head"] != h)
                && !(authoritative || (!row.authoritative && e.kind == "evt.roles.ready"));
            if stale {
                return historical.or_else(|| self.links.get(&key).cloned());
            }
        }
        if closes {
            self.closed.insert(key.clone());
        }
        if let Some(t) = e.task().filter(|t| t.repo == repo) {
            if let Some(h) = head {
                self.history.insert((key.clone(), h.into()), t.clone());
            }
            self.links.insert(key.clone(), t);
        }
        let task = self.links.get(&key).cloned();
        if task.is_none() {
            self.orphans.insert(key.clone());
        }
        if let Some(head) = head {
            let row = self.rows.entry(key.clone()).or_default();
            if row.doc["head"] != head || (opens && was_closed) {
                let opened = if row.opened == 0 || opens {
                    e.msg.place.seq
                } else {
                    row.opened
                };
                *row = Row {
                    doc: json!({"repo":repo,"number":pr,"head":head}),
                    opened,
                    ..Default::default()
                };
            }
            row.authoritative |= authoritative;
        }
        let Some(row) = self.rows.get_mut(&key) else {
            return historical.or(task);
        };
        if let Some(t) = &task {
            row.doc["task"] = t.value();
        }
        if opens {
            remove(&mut row.doc, &["closed", "landed"]);
        }
        if closes {
            row.merged |= action == "pull-request-merged" || e.kind == "evt.lander.landed";
            row.doc["closed"] = json!(true);
            row.items.clear();
            row.wait = None;
        }
        match e.kind {
            "evt.forge.pr" if b["kind"] == "pull-request-read" => {
                extend(
                    &mut row.doc,
                    pick(b, &["draft", "bot", "unresolved", "checks"]),
                );
                remove(&mut row.doc, &["detail"]);
                if b.get("counts").is_some() {
                    row.doc["detail"] = pick(b, &["counts"]);
                }
                row.doc["updated"] = json!(e.stamp);
            }
            "evt.lander.landed" => {
                row.items.clear();
                row.wait = None;
                row.doc["landed"] = json!({"merge":b["merge"]["merge_commit"],"main":b["merge"]["resulting_main"],"at":e.at});
            }
            "evt.lander.status" | "evt.lander.refused" => row.judge(e),
            "evt.builder.not_run"
            | "evt.tester.not_run"
            | "evt.builder.built"
            | "evt.tester.verdict"
                if head.is_some() =>
            {
                row.result(e, replaced)
            }
            _ => {}
        }
        row.publish(e, replaced, out);
        historical.or(task)
    }
}
impl Row {
    fn judge(&mut self, e: &Event) {
        let b = e.b;
        if b["main"].is_string() {
            self.doc["gate_main"] = b["main"].clone();
            self.items.retain(|v| v["main"] == b["main"]);
            self.active = Some(b["main"].clone());
        }
        if matches!(text(&b["outcome"]), "ready" | "fails")
            || (e.kind == "evt.lander.refused" && b["failure"] != "build_not_run")
        {
            self.items.clear();
        }
        self.wait = None;
        if b["outcome"] == "ready" {
            return;
        }
        let line = rows(&b["lines"]).iter().find(|x| x["status"] != "holds");
        let on = match line.map(|l| text(&l["name"])) {
            Some("receipt") => "review",
            Some("sign-off") => "signoff",
            Some("gate") => "gate",
            Some("holds") => "hold",
            _ => "landing",
        };
        let reason = line
            .and_then(|v| v["record"].as_str())
            .or(b["summary"].as_str())
            .unwrap_or(text(&b["line"]));
        let mut wait = json!({"on":on,"since":e.stamp});
        if !reason.is_empty() {
            wait["detail"] = json!(single_line(reason, 200));
        }
        if let Some(q) = b.get("queue") {
            wait["queue"] = q.clone();
        }
        self.wait = Some(wait);
    }
    fn result(&mut self, e: &Event, replaced: &[Value]) {
        let b = e.b;
        let test = e.unit == "tester";
        let id = b["reused"].get("from").unwrap_or(&b["id"]);
        if b["purpose"] != "gate"
            || (test && b["kind"] != "release")
            || replaced.contains(id)
            || replaced.contains(&b["build"])
            || !b["base_sha"].is_string()
        {
            return;
        }
        let main = &b["base_sha"];
        if !matches!(text(&b["arch"]), "aarch64" | "arm64" | "x86_64")
            || !matches!(text(&b["platform"]), "linux" | "macos" | "windows")
        {
            return;
        }
        let platform = format!(
            "{}-{}",
            text(&b["platform"]),
            match text(&b["arch"]) {
                "aarch64" => "arm64",
                s => s,
            }
        );
        let work = if test { "test" } else { "build" };
        let same = |i: &Value| i["work"] == work && i["main"] == *main && i["platform"] == platform;
        if !e.kind.ends_with("not_run") {
            self.items
                .retain(|i| !same(i) || (test && i["build"] != b["build"]));
            return;
        }
        let since = self
            .items
            .iter()
            .find(|v| v["main"] == *main)
            .map(|v| text(&v["since"]))
            .unwrap_or(&e.stamp);
        let mut item = json!({"id":id,"work":work,"main":main,"platform":platform,"reason":b["reason"],"since":since});
        if test {
            item["build"] = b["build"].clone();
        }
        if let Some(cause) = b.get("not_run_cause") {
            item["cause"] = cause.clone();
        }
        if let Some(old) = self.items.iter_mut().find(|i| same(i)) {
            *old = item;
        } else {
            self.items.push(item);
        }
    }
    fn publish(&mut self, e: &Event, replaced: &[Value], out: &mut BTreeMap<String, Value>) {
        let d = &mut self.doc;
        if d["gate_main"].is_null()
            && !self
                .items
                .iter()
                .any(|i| Some(&i["main"]) == self.active.as_ref())
        {
            self.active = self.items.first().map(|i| i["main"].clone());
        }
        let (current, held): (Vec<_>, Vec<_>) = self
            .items
            .iter()
            .cloned()
            .partition(|i| Some(&i["main"]) == self.active.as_ref());
        list(d, "gate_held", held);
        list(d, "gate_replaced", replaced.to_vec());
        remove(d, &["waits"]);
        if let Some(first) = current.first() {
            let platforms: Vec<_> = current
                .iter()
                .map(|i| pick(i, &["work", "platform", "id", "reason", "cause", "build"]))
                .collect();
            d["waits"] = json!({"on":"gate","since":first["since"],"result":"not-run","main":first["main"],"platforms":platforms});
        } else if let Some(wait) = &self.wait {
            d["waits"] = wait.clone();
        }
        d["folded"] = e.folded.clone();
        out.insert(
            format!("doc.state.pr.{}.{}", token(text(&d["repo"])), d["number"]),
            d.clone(),
        );
    }
}

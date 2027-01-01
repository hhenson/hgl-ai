//! doc.state.day.<YYYY-MM-DD>: one line for each release, landing, deploy and
//! changed rule of a day (hgl-ai#3950). The day is that of the hub's time, in
//! UTC, which the index keeps, so a replay gives the same days.
use super::*;
use hgl_ai_kit::{clock::parse_stamp, redact::redact};
use serde::{Deserialize, Serialize};

// The bound of the contract. HEAD is room for the fields beside the lines.
#[cfg(test)]
const LINES: usize = 2_000;
#[cfg(test)]
const BYTES: usize = 512 * 1024;
const HEAD: usize = 1024;
const TEXT_CHARS: usize = 300;
pub const PREFIX: &str = "doc.state.day.";

/// Whether `key` is of a day that began before the oldest event kept.
pub fn past(key: &str, now: hgl_ai_kit::Time, keep_days: i64) -> bool {
    key.strip_prefix(PREFIX)
        .and_then(|day| parse_stamp(&format!("{}T000000Z", day.replace('-', ""))))
        .is_some_and(|start| start < now - chrono::Duration::days(keep_days))
}

/// Why a rebuild leaves such a day alone, in words for the operator.
pub fn left_alone(key: &str, keep_days: i64) -> String {
    format!(
        "state uses at most {keep_days} days of event history, so {} cannot be folded again; it is left as it is",
        key.strip_prefix(PREFIX).unwrap_or(key)
    )
}

/// One version of a unit on one day.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Deploy {
    line: usize,
    /// The hosts that have it, by the events of the day so far.
    hosts: Vec<String>,
    /// The hosts on which it was rolled and not rolled back since.
    rolled: Vec<String>,
    /// The last roll-back on each host.
    backs: Vec<Back>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Back {
    host: String,
    reason: String,
    /// Another build of the same version was put back, so the host has it still.
    same: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Day {
    folded: Value,
    /// Every line, also those that the document leaves out.
    lines: Vec<Value>,
    #[serde(with = "saved::pairs")]
    deploys: BTreeMap<(String, String), Deploy>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Days {
    days: BTreeMap<String, Day>,
    changed: BTreeSet<String>,
    #[serde(skip)]
    limits: Option<(i64, usize, usize, usize)>,
}

impl Days {
    /// `task` is the task of a landing, and `words` its headline or title.
    pub fn fold(&mut self, e: &Event, task: Option<Task>, words: Option<&str>) {
        if !matches!(
            e.kind,
            "evt.release.published"
                | "evt.lander.landed"
                | "evt.deploy.rolled"
                | "evt.deploy.rolled_back"
                | "evt.rules.changed"
        ) {
            return;
        }
        let Some(date) = parse_stamp(&e.at).map(|at| at.format("%Y-%m-%d").to_string()) else {
            return;
        };
        let day = self.days.entry(date.clone()).or_default();
        match e.kind {
            "evt.release.published" => day.lines.push(release(e)),
            "evt.lander.landed" => day.lines.push(landing(e, task, words)),
            "evt.rules.changed" => day.lines.extend(rules(e)),
            _ => day.deploy(e),
        }
        day.folded = e.folded.clone();
        self.changed.insert(date);
    }

    pub fn refresh(&mut self, policy: Policy, now: hgl_ai_kit::Time) {
        let limits = (
            policy.event_keep_days,
            policy.day_lines,
            policy.day_bytes,
            policy.text_chars,
        );
        if self.limits != Some(limits) {
            self.limits = Some(limits);
            self.changed.extend(
                self.days
                    .keys()
                    .filter(|date| !past(&format!("{PREFIX}{date}"), now, policy.event_keep_days))
                    .cloned(),
            );
        }
    }

    /// The documents that changed since the last call. A replay asks once.
    pub fn documents(&mut self, policy: Policy) -> Vec<(String, Value)> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .map(|date| {
                (
                    format!("{PREFIX}{date}"),
                    self.days[&date].document(&date, policy),
                )
            })
            .collect()
    }
}

impl Day {
    fn deploy(&mut self, e: &Event) {
        let b = e.b;
        let (unit, version, host) = (text(&b["unit"]), text(&b["version"]), text(&b["host"]));
        let next = self.lines.len();
        let deploy = self
            .deploys
            .entry((unit.into(), version.into()))
            .or_insert_with(|| Deploy {
                line: next,
                ..Default::default()
            });
        let rolled = e.kind == "evt.deploy.rolled";
        // What the host has after the event.
        let now = if rolled { version } else { text(&b["prior"]) };
        if rolled {
            if !deploy.rolled.iter().any(|h| h == host) {
                deploy.rolled.push(host.into());
            }
        } else {
            let same = now == version;
            if !same {
                deploy.rolled.retain(|h| h != host);
            }
            deploy.backs.retain(|back| back.host != host);
            deploy.backs.push(Back {
                host: host.into(),
                reason: text(&b["reason"]).into(),
                same,
            });
        }
        if deploy.line == next {
            self.lines.push(json!({"at":e.at,"kind":"deploy",
                "unit":unit,"version":version}));
        }
        self.lines[deploy.line]["text"] = json!(line(&deploy.text(unit, version)));
        // A host has one version of a unit, so the unit's other lines change too.
        for ((_, version), deploy) in self.deploys.iter_mut().filter(|((u, _), _)| u == unit) {
            if version != now {
                deploy.hosts.retain(|h| h != host);
            } else if !deploy.hosts.iter().any(|h| h == host) {
                deploy.hosts.push(host.into());
            }
            self.lines[deploy.line]["hosts"] = json!(deploy.hosts);
        }
    }

    // Landings are left out first, then any other, each the oldest first.
    fn document(&self, date: &str, policy: Policy) -> Value {
        let lines: Vec<_> = self
            .lines
            .iter()
            .map(|line| {
                let mut line = std::borrow::Cow::Borrowed(line);
                if let Some(text) = line["text"].as_str()
                    && text.chars().count() > policy.text_chars
                {
                    let shortened = cut_text(text, policy.text_chars);
                    line.to_mut()["text"] = json!(shortened);
                }
                line
            })
            .collect();
        let sizes: Vec<_> = lines
            .iter()
            .map(|l| serde_json::to_vec(l).unwrap().len() + 1)
            .collect();
        let mut bytes = HEAD + sizes.iter().sum::<usize>();
        let (landings, others): (Vec<_>, Vec<_>) =
            (0..self.lines.len()).partition(|&i| self.lines[i]["kind"] == "landing");
        let mut cut = BTreeSet::new();
        for i in landings.into_iter().chain(others) {
            if lines.len() - cut.len() <= policy.day_lines && bytes <= policy.day_bytes {
                break;
            }
            bytes -= sizes[i];
            cut.insert(i);
        }
        let shown: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !cut.contains(i))
            .map(|(_, l)| l)
            .collect();
        let mut doc = json!({"day":date,"folded":self.folded,"lines":shown});
        if !cut.is_empty() {
            doc["cut"] = json!(cut.len());
        }
        doc
    }
}

impl Deploy {
    fn text(&self, unit: &str, version: &str) -> String {
        let mut said = format!("{unit} {}", version.get(..7).unwrap_or(version));
        match self.rolled.as_slice() {
            [] => {}
            [host] => write!(said, " rolled on {host}").unwrap(),
            hosts => write!(said, " rolled on {} hosts", hosts.len()).unwrap(),
        }
        for (n, back) in self.backs.iter().enumerate() {
            if n > 0 || !self.rolled.is_empty() {
                said.push(';');
            }
            let how = if back.same {
                " rolled back to another build of it"
            } else if self.rolled.contains(&back.host) {
                // It was rolled there again since.
                " was rolled back"
            } else {
                " rolled back"
            };
            write!(said, "{how} on {}: {}", back.host, back.reason).unwrap();
        }
        said
    }
}

fn release(e: &Event) -> Value {
    let version = ["version", "tag"]
        .iter()
        .map(|k| line(text(&e.b[k])))
        .find(|s| !s.is_empty());
    let mut row = json!({"at":e.at,"kind":"release"});
    // A release by an override can state neither.
    let shown = version
        .clone()
        .unwrap_or_else(|| text(&e.b["release_commit"]).chars().take(7).collect());
    let repo = e.repo().filter(|r| hgl_ai_kit::hub::is_repo(r));
    row["text"] = json!(line(&format!("{} {shown}", repo.unwrap_or_default())));
    if let Some(repo) = repo {
        row["repo"] = json!(repo);
    }
    if let Some(version) = version {
        row["version"] = json!(version);
    }
    row
}

fn landing(e: &Event, task: Option<Task>, words: Option<&str>) -> Value {
    let mut row = json!({"at":e.at,"kind":"landing"});
    extend(&mut row, pick(&e.about, &["repo", "pr"]));
    if let Some(task) = task {
        row["issue"] = json!(task.issue);
    }
    let words = words.map(line).filter(|s| !s.is_empty());
    row["text"] =
        json!(words.unwrap_or_else(|| format!("{} PR #{}", text(&row["repo"]), row["pr"])));
    row
}

fn rules(e: &Event) -> Vec<Value> {
    let row = |name: &str, key: Option<&Value>| {
        let said = line(&format!("{name}: {}", text(&e.b["reason"])));
        let mut row = json!({"at":e.at,"kind":"rule","text":said});
        if let Some(key) = key {
            row["key"] = key.clone();
        }
        extend(&mut row, pick(e.b, &["revision", "thread"]));
        row
    };
    let keys = rows(&e.b["keys"]);
    if keys.is_empty() {
        return vec![row(&format!("revision {}", e.b["revision"]), None)];
    }
    keys.iter().map(|key| row(text(key), Some(key))).collect()
}

/// One line with its secrets masked, and only then cut to the contract's length.
fn line(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let s = redact(&s.split_whitespace().collect::<Vec<_>>().join(" "));
    if s.chars().count() <= TEXT_CHARS {
        return s;
    }
    cut_text(&s, TEXT_CHARS)
}

fn cut_text(s: &str, limit: usize) -> String {
    let mut cut: String = s.chars().take(limit - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, n: usize, size: usize) -> Value {
        json!({"at":"20261222T000000Z","kind":kind,"text":"x".repeat(size),"revision":n + 1})
    }

    fn numbers(doc: &Value) -> Vec<u64> {
        rows(&doc["lines"])
            .iter()
            .map(|l| l["revision"].as_u64().unwrap() - 1)
            .collect()
    }

    #[test]
    fn the_oldest_landings_are_left_out_first_and_counted() {
        let mut day = Day {
            folded: json!({"id":"e","place":1}),
            ..Default::default()
        };
        day.lines.push(row("rule", 0, 5));
        day.lines.extend((1..LINES).map(|n| row("landing", n, 5)));
        assert!(
            day.document("2026-12-22", Policy::default())
                .get("cut")
                .is_none()
        );
        day.lines.push(row("deploy", LINES, 5));
        day.lines.push(row("landing", LINES + 1, 5));
        let doc = day.document("2026-12-22", Policy::default());
        assert_eq!(doc["cut"], 2);
        let shown = numbers(&doc);
        assert_eq!(shown.len(), LINES);
        assert_eq!(shown[..2], [0, 3]);
        assert_eq!(shown[LINES - 1], LINES as u64 + 1);
        assert!(schema::accepts("doc.state.day.v1", &doc));

        // With no landing left, the oldest of the others go.
        day.lines = (0..LINES + 3).map(|n| row("rule", n, 5)).collect();
        day.lines[1]["kind"] = json!("landing");
        let doc = day.document("2026-12-22", Policy::default());
        assert_eq!(doc["cut"], 3);
        assert_eq!(numbers(&doc)[0], 3);
    }

    #[test]
    fn a_day_keeps_to_its_bytes() {
        let mut day = Day {
            folded: json!({"id":"e".repeat(160),"place":u64::MAX}),
            ..Default::default()
        };
        const ROWS: usize = 1_800;
        day.lines = (0..ROWS).map(|n| row("landing", n, TEXT_CHARS)).collect();
        let doc = day.document("2026-12-22", Policy::default());
        let size = serde_json::to_vec(&doc).unwrap().len();
        assert!(size <= BYTES && size > BYTES - 4_096, "{size}");
        let cut = doc["cut"].as_u64().unwrap();
        assert_eq!(rows(&doc["lines"]).len() as u64 + cut, ROWS as u64);
        assert_eq!(numbers(&doc)[0], cut);
    }

    #[test]
    fn a_line_is_one_line_masked_before_it_is_cut() {
        assert_eq!(line(" a\r\n b\tc "), "a b c");
        let secret = format!("{} token=abcdefghijklmnop", "x".repeat(285));
        let said = line(&secret);
        assert!(!said.contains("abc"), "{said}");
        assert_eq!(line(&"é".repeat(301)).chars().count(), 300);
    }

    #[test]
    fn a_day_is_past_once_its_first_event_can_be_gone() {
        let now = parse_stamp("20261222T000000Z").unwrap();
        assert!(!past("doc.state.day.2026-12-08", now, 14));
        assert!(past(
            "doc.state.day.2026-12-08",
            now + chrono::Duration::seconds(1),
            14
        ));
        assert!(!past("doc.state.task.2026-12-01", now, 14));
    }
}

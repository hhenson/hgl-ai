//! Failures of the full runs of a fixed `main` (#7984), as `contracts/README.md` has them in
//! "The controller's note of a failure". Each platform of a unit has a record of the last
//! known pass of each step and test, and of what fails now. A failure is told when it begins,
//! and not again for a later main on which it goes on.
use super::*;
use crate::schema::accepts;
use hgl_ai_kit::{About, Draft, Time};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

const RULE: &str = "main-failure";

const RESULTS: &str = "doc.coordinator.main-results.";

/// The characters that `note.main-failure.v1` allows for its text.
const TEXT: usize = 8192;

/// How long an outcome and its decision stay on record. EVT keeps an event for 14 days.
const KEEP_DAYS: i64 = 28;

/// The longest name of a test in the text, in bytes, so that each entry fits.
const NAME: usize = 1024;

const BUILDS: &str = "doc.builder.build.";

const LINES: &str = "doc.builder.main-line.";

/// Whether this is an outcome of a run of `main`.
pub(crate) fn of_main(m: &Message) -> bool {
    matches!(
        (m.env.kind.as_str(), m.env.v),
        ("evt.builder.built", 5)
            | ("evt.builder.not_run", 2)
            | ("evt.tester.verdict", 3)
            | ("evt.tester.not_run", 2)
    )
}

/// The contract's rules for the body, the envelope (`main-envelope.v1`) and the sender, whose
/// host the body names.
pub(crate) fn check(m: &Message) -> Result<()> {
    let (env, b) = (&m.env, &m.body);
    ensure!(
        accepts(&format!("{}.v{}", env.kind, env.v), b) && b["repo"].as_str().is_some_and(is_repo),
        "invalid result of a main run"
    );
    let unit = env.kind.split('.').nth(1).unwrap_or_default();
    ensure!(
        b["host"].as_str() == env.sender.strip_prefix(&format!("{unit}.")),
        "invalid sender of a main run"
    );
    ensure!(
        unit != "builder" || b.get("checkout_sha").is_none_or(|sha| *sha == b["head"]),
        "a main run has another checkout than its head"
    );
    let agrees = env.about.as_ref().is_none_or(|a| {
        a.issue.is_none()
            && a.pr.is_none()
            && a.repo.as_ref().is_none_or(|repo| b["repo"] == **repo)
            && a.head.as_ref().is_none_or(|head| b["head"] == **head)
    });
    ensure!(
        agrees && env.seat.is_none() && env.seat_parts.is_none() && env.role.is_none(),
        "a main run has a repository and a head alone"
    );
    Ok(())
}

/// The `main_place` of a build record: its places count on one line of main.
#[derive(Clone, Serialize, Deserialize)]
struct MainPlace {
    line: String,
    /// The tip of main at the admission, and its place.
    tip: (String, u64),
    /// None where the head came in by another parent of a merge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<u64>,
}

/// A tested commit as its build record places it (`contracts/README.md`, "The place of a
/// tested commit on main").
#[derive(Clone, Serialize, Deserialize)]
struct Tested {
    head: String,
    /// None where the record has no place, or a faulty one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<MainPlace>,
}

impl Tested {
    /// `build` is the record of the build or its outcome.
    fn new(head: &str, build: Option<&Value>) -> Self {
        let place = build.and_then(|build| {
            let place = &build["main_place"];
            let main = build["main_head"].as_str()?;
            let (own, tip) = (place["head"].as_u64(), place["main_head"].as_u64()?);
            let sound = match own {
                Some(own) if head == main => own == tip,
                Some(own) => own < tip,
                None => head != main,
            };
            sound.then_some(MainPlace {
                line: place["line"].as_str()?.to_owned(),
                tip: (main.to_owned(), tip),
                head: own,
            })
        });
        Self {
            head: head.to_owned(),
            place,
        }
    }

    fn line(&self) -> Option<&str> {
        self.place.as_ref().map(|place| place.line.as_str())
    }

    /// How it stands to `other` on main. None is unknown.
    fn order(&self, other: &Self) -> Option<Ordering> {
        let same = self.head == other.head;
        let (Some(a), Some(b)) = (&self.place, &other.place) else {
            return same.then_some(Ordering::Equal);
        };
        if a.line != b.line {
            return same.then_some(Ordering::Equal);
        }
        let places = |of: &Self, place: &MainPlace| {
            let own = place.head.map(|at| (of.head.clone(), at));
            [Some(place.tip.clone()), own].into_iter().flatten()
        };
        // One place for two commits, or two places for one.
        let clash = places(self, a).any(|x| places(other, b).any(|y| (x.0 == y.0) != (x.1 == y.1)));
        if clash {
            return None;
        }
        if same {
            return Some(Ordering::Equal);
        }
        match (a.head, b.head) {
            (Some(a), Some(b)) => Some(a.cmp(&b)),
            (None, Some(other)) if other >= a.tip.1 => Some(Ordering::Less),
            (Some(own), None) if own >= b.tip.1 => Some(Ordering::Greater),
            _ => None,
        }
    }
}

/// A failure that goes on.
#[derive(Serialize, Deserialize)]
struct Streak {
    /// The main on which it began.
    since: String,
    /// The `env.id` of the outcome with which it began.
    outcome: String,
}

/// What is known of a step or a test.
#[derive(Default, Serialize, Deserialize)]
struct Case {
    /// The main of its last known pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    streak: Option<Streak>,
}

impl Case {
    fn pass(&mut self, head: &str) {
        self.passed = Some(head.to_owned());
        self.streak = None;
    }

    /// Whether a streak begins with this failure.
    fn fail(&mut self, head: &str, outcome: &str) -> bool {
        let begins = self.streak.is_none();
        self.streak.get_or_insert_with(|| Streak {
            since: head.to_owned(),
            outcome: outcome.to_owned(),
        });
        begins
    }

    /// Whether the streak that began with this outcome goes on.
    fn began_with(&self, outcome: &str) -> bool {
        self.streak.as_ref().is_some_and(|s| s.outcome == outcome)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Step {
    own: Case,
    /// The last main on which each of its tests passed that is not in `tests`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    all: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tests: BTreeMap<String, Case>,
}

/// A step that failed, as its entry in the text has it.
#[derive(Serialize, Deserialize)]
struct Entry {
    step: String,
    /// Its streak began with this outcome.
    new: bool,
    /// Since when it fails, if it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tests: Vec<Failed>,
}

#[derive(Serialize, Deserialize)]
struct Failed {
    name: String,
    /// The outcome with which the streak began that it had then.
    streak: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<String>,
}

impl Step {
    /// Take its row, `pass` or `fail`, with the names in `tests.failures` under it. Where
    /// the order of this main is not `known`, a pass in it proves nothing of now.
    fn take(
        &mut self,
        row: &Value,
        listed: &[&str],
        head: &str,
        outcome: &str,
        known: bool,
    ) -> Option<Entry> {
        let name = row["name"].as_str().unwrap_or_default();
        let passes = row["status"] == "pass";
        if passes && !known {
            return None;
        }
        // Under the step's own name the tester says that it could read no failed test.
        let failed: BTreeSet<&str> = listed.iter().copied().filter(|t| *t != name).collect();
        let new = if passes {
            self.own.pass(head);
            false
        } else {
            self.own.fail(head, outcome)
        };
        let mut tests = Vec::new();
        for test in &failed {
            let all = &self.all;
            let case = self
                .tests
                .entry((*test).to_owned())
                .or_insert_with(|| Case {
                    passed: all.clone(),
                    streak: None,
                });
            // Only a step that failed is told, so a test begins no streak in another.
            let begins = !passes && case.fail(head, outcome);
            if begins || new {
                tests.push(Failed {
                    name: (*test).to_owned(),
                    streak: case
                        .streak
                        .as_ref()
                        .map(|s| s.outcome.clone())
                        .unwrap_or_default(),
                    passed: case.passed.clone(),
                });
            }
        }
        let counts = &row["tests"];
        if known && counts["failed"].as_u64() == Some(failed.len() as u64) {
            if passes && counts["skipped"] == 0 {
                self.tests.retain(|test, _| failed.contains(test.as_str()));
                self.all = Some(head.to_owned());
            }
            let ran = counts["cases"]["names"].as_array().into_iter().flatten();
            for test in ran.filter_map(Value::as_str) {
                if !failed.contains(test) {
                    self.tests.entry(test.to_owned()).or_default().pass(head);
                }
            }
        }
        let since = self.own.streak.as_ref().filter(|_| !new);
        (!passes && (new || !tests.is_empty())).then(|| Entry {
            step: name.to_owned(),
            new,
            since: since.map(|s| s.since.clone()),
            passed: self.own.passed.clone(),
            tests,
        })
    }
}

type Steps = BTreeMap<String, Step>;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Delivery {
    Pending,
    Confirmed,
}

/// The decision and its note, as they go out.
#[derive(Serialize, Deserialize)]
struct Sent {
    to: String,
    text: String,
    decision: Delivery,
    note: Delivery,
}

/// What one outcome has to tell. It stays after its streaks end.
#[derive(Serialize, Deserialize)]
struct Told {
    outcome: String,
    /// The outcome's EVT place.
    trigger: u64,
    at: Time,
    build: bool,
    repo: String,
    head: String,
    /// The first line of the text.
    title: String,
    entries: Vec<Entry>,
    /// None while the rules name no single controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent: Option<Sent>,
}

/// What the first line says of a main whose order is unknown.
const UNKNOWN: &str = " It is not known whether this main is older than the newest one judged.";

fn last_pass(passed: Option<&String>) -> String {
    match passed {
        Some(main) => format!("Last known pass on {main}."),
        None => "No earlier pass known.".to_owned(),
    }
}

impl Told {
    fn new(m: &Message, build: bool, known: bool, at: Time, entries: Vec<Entry>) -> Self {
        let text = |field: &str| m.body[field].as_str().unwrap_or_default();
        let arch = match text("arch") {
            "aarch64" => "arm64",
            arch => arch,
        };
        let title = format!(
            "[coord] Main failed: {} at {}, unit {}, {}-{arch}, {} {}.{}\n",
            text("repo"),
            text("head"),
            text("unit"),
            text("platform"),
            if build { "build" } else { "test run" },
            text("id"),
            if known { "" } else { UNKNOWN },
        );
        Self {
            outcome: m.env.id.clone(),
            trigger: m.place.seq,
            at,
            build,
            repo: text("repo").to_owned(),
            head: text("head").to_owned(),
            title,
            entries,
            sent: None,
        }
    }

    fn id(&self) -> String {
        format!("{RULE}-{:x}", Sha256::digest(self.outcome.as_bytes()))
    }

    /// Keep what still fails since this outcome, and say whether anything does.
    fn stands(&mut self, steps: &Steps) -> bool {
        let outcome = self.outcome.as_str();
        self.entries.retain_mut(|entry| {
            let step = steps.get(&entry.step);
            entry.new &= step.is_some_and(|s| s.own.began_with(outcome));
            let new = entry.new;
            entry.tests.retain_mut(|test| {
                let case = step.and_then(|s| s.tests.get(&test.name));
                case.is_some_and(|c| c.began_with(&test.streak)) && (new || test.streak == outcome)
            });
            new || !entry.tests.is_empty()
        });
        !self.entries.is_empty()
    }

    /// The text, cut between two entries where it is longer than `max` characters.
    fn text(&self, max: usize) -> String {
        // What stays together, with the number of its entries.
        let mut parts: Vec<(String, usize)> = Vec::new();
        for entry in &self.entries {
            let since = entry.since.as_ref();
            let since = since.map_or(String::new(), |main| format!(" Failing since {main}."));
            let passed = last_pass(entry.passed.as_ref());
            parts.push((format!("- Step {}.{since} {passed}\n", entry.step), 1));
            for (n, test) in entry.tests.iter().enumerate() {
                let name = crate::redact::plain(&test.name);
                let name = crate::redact::bound(name, NAME);
                let line = format!("  - Test {name}. {}\n", last_pass(test.passed.as_ref()));
                match parts.last_mut() {
                    // A step that failed before is there for its new tests alone.
                    Some((step, entries)) if n == 0 && !entry.new => {
                        step.push_str(&line);
                        *entries += 1;
                    }
                    _ => parts.push((line, 1)),
                }
            }
        }
        let size = |text: &str| text.chars().count();
        let all: usize = parts.iter().map(|(_, entries)| entries).sum();
        let whole = self.title.clone() + &parts.iter().map(|(p, _)| p.as_str()).collect::<String>();
        if size(&whole) <= max {
            return whole;
        }
        let rest = |left: usize| format!("Left out: {left} of {all} entries.\n");
        let mut room = max.saturating_sub(size(&self.title) + rest(all).len());
        let (mut text, mut left) = (self.title.clone(), all);
        for (part, entries) in &parts {
            let Some(after) = room.checked_sub(size(part)) else {
                break;
            };
            room = after;
            text.push_str(part);
            left -= entries;
        }
        text + &rest(left)
    }

    fn about(&self) -> About {
        About {
            repo: Some(self.repo.clone()),
            head: Some(self.head.clone()),
            ..About::default()
        }
    }

    fn decision(&self, sent: &Sent) -> Draft {
        let body = json!({"trigger":self.trigger,"rule":RULE,"action":"alert",
            "state":"applied","to":sent.to,"candidates":[],"reason":sent.text});
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id())
            .about(self.about())
    }

    fn note(&self, sent: &Sent) -> Draft {
        let id = self.id();
        Draft::new("note.main-failure", json!({"text":sent.text}))
            .id(format!("note-{id}"))
            .about(About {
                step: Some(id),
                ..self.about()
            })
    }
}

/// What is known of the builds or of the test runs of one platform of a unit.
#[derive(Default, Serialize, Deserialize)]
struct Results {
    /// The newest main that was judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    newest: Option<Tested>,
    #[serde(default)]
    steps: Steps,
}

impl Results {
    /// Whether the order of `tested` to the newest main judged is known. None is for one
    /// that is older, which says nothing of how main stands. `current` is the line on which
    /// main stands now: judging goes over to it from an earlier line.
    fn judge(&mut self, tested: &Tested, current: Option<&str>) -> Option<bool> {
        let Some(newest) = &self.newest else {
            self.newest = Some(tested.clone());
            return Some(true);
        };
        let order = tested.order(newest);
        let on = |main: &Tested| current.is_some() && main.line() == current;
        let moves = on(tested) && !on(newest);
        if order == Some(Ordering::Less) {
            return None;
        }
        let placed = order == Some(Ordering::Equal) && newest.place.is_none();
        if moves || placed || order == Some(Ordering::Greater) {
            self.newest = Some(tested.clone());
        }
        Some(moves || order.is_some())
    }
}

/// The record of one platform of a unit.
#[derive(Default, Serialize, Deserialize)]
struct Target {
    /// The outcomes that were read, by their `env.id`, and when.
    #[serde(default)]
    counted: BTreeMap<String, Time>,
    #[serde(default)]
    build: Results,
    #[serde(default)]
    tests: Results,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    told: Vec<Told>,
}

impl Target {
    fn key(b: &Value) -> Result<String> {
        let part = |field: &str| token(b[field].as_str().unwrap_or_default());
        Ok(format!(
            "{RESULTS}{}.{}.{}-{}",
            part("repo")?,
            part("unit")?,
            part("platform")?,
            part("arch")?
        ))
    }

    fn results(&mut self, build: bool) -> &mut Results {
        if build {
            &mut self.build
        } else {
            &mut self.tests
        }
    }

    /// Take an outcome whose body the contract accepts.
    fn take(
        &mut self,
        m: &Message,
        build: bool,
        tested: &Tested,
        current: Option<&str>,
        now: Time,
    ) {
        let b = &m.body;
        let old = now - chrono::Duration::days(KEEP_DAYS);
        self.counted.retain(|_, at| *at > old);
        self.told.retain(|told| {
            let sent = told.sent.as_ref();
            told.at > old || sent.is_none_or(|sent| sent.note == Delivery::Pending)
        });
        self.counted.insert(m.env.id.clone(), now);
        let results = self.results(build);
        let Some(known) = results.judge(tested, current) else {
            return;
        };
        let failures = || b["tests"]["failures"].as_array().into_iter().flatten();
        let mut entries = Vec::new();
        for row in b["steps"].as_array().into_iter().flatten() {
            // One that did not run to its end says nothing of the step.
            if !matches!(row["status"].as_str(), Some("pass" | "fail")) {
                continue;
            }
            let name = row["name"].as_str().unwrap_or_default();
            let listed: Vec<_> = failures()
                .filter(|f| f["step"] == name)
                .filter_map(|f| f["name"].as_str())
                .collect();
            let step = results.steps.entry(name.to_owned()).or_default();
            entries.extend(step.take(row, &listed, &tested.head, &m.env.id, known));
        }
        if !entries.is_empty() {
            self.told.push(Told::new(m, build, known, now, entries));
        }
    }

    fn waits(&self) -> bool {
        self.told.iter().any(|told| told.sent.is_none())
    }

    /// Word what waits for its recipient, and drop what no longer fails.
    fn settle(&mut self, to: Option<&str>) {
        let (build, tests) = (&self.build.steps, &self.tests.steps);
        self.told.retain_mut(|told| {
            if told.sent.is_some() {
                return true;
            }
            let stands = told.stands(if told.build { build } else { tests });
            if let Some(to) = to.filter(|_| stands) {
                told.sent = Some(Sent {
                    to: to.to_owned(),
                    text: told.text(TEXT),
                    decision: Delivery::Pending,
                    note: Delivery::Pending,
                });
            }
            stands
        });
    }
}

/// The name of the one controller, if the rules have one.
async fn controller(hub: &dyn Hub) -> Result<Option<String>> {
    Ok(match routing::control(&rules(hub).await?, "controller") {
        Some(Seat::Control { name }) => Some(name),
        _ => None,
    })
}

/// The tested commit of a checked outcome. The place of a test run is that of its build.
async fn tested(hub: &dyn Hub, b: &Value, build: bool) -> Result<Tested> {
    let head = b["head"].as_str().context("missing head")?;
    if build {
        return Ok(Tested::new(head, Some(b)));
    }
    let id = b["build"].as_str().context("missing build")?;
    let record = hub.doc_get(&format!("{BUILDS}{id}")).await?;
    let record = record.map(|doc| doc.value).filter(|record| {
        let same = ["repo", "head", "tree", "unit", "platform", "arch", "ask"];
        record["id"] == id
            && same.iter().all(|field| record[field] == b[field])
            && accepts("main-build.v1", record)
    });
    Ok(Tested::new(head, record.as_ref()))
}

/// The line on which the main of a repository stands now.
async fn current_line(hub: &dyn Hub, repo: &str) -> Result<Option<String>> {
    let doc = hub.doc_get(&format!("{LINES}{}", token(repo)?)).await?;
    Ok(doc
        .filter(|doc| doc.value["repo"] == repo)
        .and_then(|doc| doc.value["line"].as_str().map(str::to_owned)))
}

impl Handling<'_> {
    /// Take a checked outcome of a main run. Work that did not run is no result of the
    /// main: it begins no failure and ends none.
    pub(super) async fn main_result(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        let build = match m.env.kind.as_str() {
            "evt.builder.built" => true,
            "evt.tester.verdict" if b["status"] != "skipped" => false,
            _ => return Ok(()),
        };
        let key = Target::key(b)?;
        let (mut target, mut revision) = match crate::evidence::recover::<Target>(hub, &key).await?
        {
            Some((target, revision)) => (target, Some(revision)),
            None => (Target::default(), None),
        };
        if !target.counted.contains_key(&m.env.id) {
            let tested = tested(hub, b, build).await?;
            let newest = target.results(build).newest.as_ref();
            let current = if newest.is_some_and(|newest| newest.line() != tested.line()) {
                current_line(hub, b["repo"].as_str().context("missing repo")?).await?
            } else {
                None
            };
            target.take(m, build, &tested, current.as_deref(), hub.clock().now());
            if target.waits() {
                target.settle(controller(hub).await?.as_deref());
            }
            revision = Some(crate::evidence::save(hub, &key, revision, json!(target)).await?);
        }
        let revision = revision.context("missing record of a main run")?;
        self.tell_main(hub, &key, target, revision).await
    }

    /// Tell what waited until the rules named a controller.
    pub(super) async fn main_failures(&self, hub: &dyn Hub) -> Result<()> {
        let keys = hub.doc_keys(RESULTS).await?;
        if keys.is_empty() {
            return Ok(());
        }
        let Some(to) = controller(hub).await? else {
            return Ok(());
        };
        for key in keys {
            let found = crate::evidence::recover::<Target>(hub, &key).await?;
            let Some((mut target, mut revision)) = found else {
                continue;
            };
            if target.waits() {
                target.settle(Some(&to));
                revision = crate::evidence::save(hub, &key, Some(revision), json!(target)).await?;
            }
            self.tell_main(hub, &key, target, revision).await?;
        }
        Ok(())
    }

    /// Send what is saved and pending, each decision before its note. What is out already
    /// is only confirmed.
    async fn tell_main(
        &self,
        hub: &dyn Hub,
        key: &str,
        mut target: Target,
        mut revision: Revision,
    ) -> Result<()> {
        for at in 0..target.told.len() {
            let told = &target.told[at];
            let Some(sent) = &told.sent else {
                continue;
            };
            let to = Seat::Control {
                name: sent.to.clone(),
            };
            let (decision, note) = (told.decision(sent), told.note(sent));
            if sent.decision == Delivery::Pending {
                if routing::published(hub, &decision, None).await?.is_none() {
                    hub.publish(decision).await?;
                }
                let sent = target.told[at].sent.as_mut();
                sent.context("missing decision")?.decision = Delivery::Confirmed;
                revision = crate::evidence::save(hub, key, Some(revision), json!(target)).await?;
            }
            let sent = target.told[at].sent.as_mut().context("missing note")?;
            if sent.note == Delivery::Pending {
                if routing::published(hub, &note, Some(&to)).await?.is_none() {
                    self.notes.send(hub, &to, note).await?;
                }
                sent.note = Delivery::Confirmed;
                revision = crate::evidence::save(hub, key, Some(revision), json!(target)).await?;
            }
        }
        Ok(())
    }
}

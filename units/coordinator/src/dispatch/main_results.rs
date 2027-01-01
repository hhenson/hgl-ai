//! Failures of the full runs of a fixed `main` (#7984), as `contracts/README.md` has them in
//! "The controller's note of a failure". Each platform of a unit has a record of the last
//! known pass of each step and test, and of what fails now. A failure is told when it begins,
//! and not again for a later main on which it goes on.
use super::*;
use crate::schema::accepts;
use hgl_ai_kit::{About, Draft, Time};
use serde_json::json;
use sha2::{Digest, Sha256};

const RULE: &str = "main-failure";

const RESULTS: &str = "doc.coordinator.main-results.";

/// The characters that `note.main-failure.v1` allows for its text.
const TEXT: usize = 8192;

/// How long an outcome and its decision stay on record. EVT keeps an event for 14 days.
const KEEP_DAYS: i64 = 28;

/// How many landings of a repository are kept to put its mains in order.
const MAINS: usize = 1024;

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

/// The contract's rules for the body and for the envelope (`main-envelope.v1`). The caller
/// has checked the sender.
pub(crate) fn check(m: &Message) -> Result<()> {
    let (env, b) = (&m.env, &m.body);
    ensure!(
        accepts(&format!("{}.v{}", env.kind, env.v), b) && b["repo"].as_str().is_some_and(is_repo),
        "invalid result of a main run"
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

/// The mains of a repository in the order in which they landed, oldest first. It begins
/// with the first result of a main run.
#[derive(Default, Serialize, Deserialize)]
struct Mains {
    through: Option<At>,
    order: Vec<String>,
}

impl Mains {
    fn key(repo: &str) -> Result<String> {
        Ok(format!("doc.coordinator.main-order.{}", token(repo)?))
    }

    /// Whether `head` landed before `than`. One that is not in the list landed before all
    /// that are. Two that are not in it count in the order of their results.
    fn older(&self, head: &str, than: &str) -> bool {
        let place = |main: &str| self.order.iter().position(|known| known == main);
        head != than && place(head) < place(than)
    }

    fn landed(&mut self, at: At, mains: [Option<&str>; 2]) -> bool {
        if self.through.is_some_and(|through| !at.newer(&through)) {
            return false;
        }
        self.through = Some(at);
        for main in mains.into_iter().flatten() {
            if !self.order.iter().any(|known| known == main) {
                self.order.push(main.to_owned());
            }
        }
        let extra = self.order.len().saturating_sub(MAINS);
        self.order.drain(..extra);
        true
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
    new: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<String>,
}

impl Step {
    /// Take its row, `pass` or `fail`, with the names in `tests.failures` under it.
    fn take(&mut self, row: &Value, listed: &[&str], head: &str, outcome: &str) -> Option<Entry> {
        let name = row["name"].as_str().unwrap_or_default();
        let passes = row["status"] == "pass";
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
                    new: begins,
                    passed: case.passed.clone(),
                });
            }
        }
        let counts = &row["tests"];
        if counts["failed"].as_u64() == Some(failed.len() as u64) {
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

fn last_pass(passed: Option<&String>) -> String {
    match passed {
        Some(main) => format!("Last known pass on {main}."),
        None => "No earlier pass known.".to_owned(),
    }
}

impl Told {
    fn new(m: &Message, build: bool, at: Time, entries: Vec<Entry>) -> Self {
        let text = |field: &str| m.body[field].as_str().unwrap_or_default();
        let arch = match text("arch") {
            "aarch64" => "arm64",
            arch => arch,
        };
        let title = format!(
            "[coord] Main failed: {} at {}, unit {}, {}-{arch}, {} {}.\n",
            text("repo"),
            text("head"),
            text("unit"),
            text("platform"),
            if build { "build" } else { "test run" },
            text("id"),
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
                test.new &= case.is_some_and(|c| c.began_with(outcome));
                test.new || new
            });
            new || !entry.tests.is_empty()
        });
        !self.entries.is_empty()
    }

    /// The text, cut between two entries where it is longer than `max` characters.
    fn text(&self, max: usize) -> String {
        let blocks = self.entries.iter().map(|entry| {
            let since = entry.since.as_ref();
            let since = since.map_or(String::new(), |main| format!(" Failing since {main}."));
            let passed = last_pass(entry.passed.as_ref());
            let step = format!("- Step {}.{since} {passed}\n", entry.step);
            let tests = entry.tests.iter().map(|test| {
                let name = crate::redact::plain(&test.name);
                format!("  - Test {name}. {}\n", last_pass(test.passed.as_ref()))
            });
            (step, tests.collect::<Vec<_>>())
        });
        let blocks: Vec<_> = blocks.collect();
        let size = |line: &String| line.chars().count();
        let lines = || {
            blocks
                .iter()
                .flat_map(|(step, tests)| [step].into_iter().chain(tests))
        };
        let (title, all) = (size(&self.title), lines().count());
        if title + lines().map(size).sum::<usize>() <= max {
            return self.title.clone() + &lines().map(String::as_str).collect::<String>();
        }
        let rest = |left: usize| format!("Left out: {left} of {all} entries.\n");
        let mut room = max.saturating_sub(title + rest(all).len());
        let mut fits = |line: &String| {
            let fits = size(line) <= room;
            room -= if fits { size(line) } else { 0 };
            fits
        };
        let (mut text, mut shown) = (self.title.clone(), 0);
        for (step, tests) in &blocks {
            if !fits(step) {
                continue;
            }
            for line in std::iter::once(step).chain(tests.iter().filter(|test| fits(test))) {
                text.push_str(line);
                shown += 1;
            }
        }
        text + &rest(all - shown)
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

/// The record of one platform of a unit.
#[derive(Default, Serialize, Deserialize)]
struct Target {
    /// The newest main of which an outcome counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    /// The outcomes that were read, by their `env.id`, and when.
    #[serde(default)]
    counted: BTreeMap<String, Time>,
    #[serde(default)]
    build: Steps,
    #[serde(default)]
    tests: Steps,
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

    /// Take an outcome whose body the contract accepts.
    fn take(&mut self, m: &Message, build: bool, mains: &Mains, now: Time) {
        let b = &m.body;
        let old = now - chrono::Duration::days(KEEP_DAYS);
        self.counted.retain(|_, at| *at > old);
        self.told.retain(|told| {
            let sent = told.sent.as_ref();
            told.at > old || sent.is_none_or(|sent| sent.note == Delivery::Pending)
        });
        self.counted.insert(m.env.id.clone(), now);
        let head = b["head"].as_str().unwrap_or_default();
        // A later main has been judged, and this one says nothing of how that stands.
        if self
            .head
            .as_ref()
            .is_some_and(|last| mains.older(head, last))
        {
            return;
        }
        self.head = Some(head.to_owned());
        let steps = if build {
            &mut self.build
        } else {
            &mut self.tests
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
            let step = steps.entry(name.to_owned()).or_default();
            entries.extend(step.take(row, &listed, head, &m.env.id));
        }
        if !entries.is_empty() {
            self.told.push(Told::new(m, build, now, entries));
        }
    }

    fn waits(&self) -> bool {
        self.told.iter().any(|told| told.sent.is_none())
    }

    /// Word what waits for its recipient, and drop what no longer fails.
    fn settle(&mut self, to: Option<&str>) {
        let (build, tests) = (&self.build, &self.tests);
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

impl Handling<'_> {
    /// Keep the order of the mains of a repository that has had a main run.
    pub(super) async fn main_landed(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let Some(repo) = m.env.about.as_ref().and_then(|a| a.repo.as_deref()) else {
            return Ok(());
        };
        let key = Mains::key(repo)?;
        let Some((mut mains, revision)) = crate::evidence::recover::<Mains>(hub, &key).await?
        else {
            return Ok(());
        };
        let at = self.place_of(hub, m.place.seq).await?;
        let merge = &m.body["merge"];
        let named = ["merge_commit", "resulting_main"].map(|field| merge[field].as_str());
        if mains.landed(at, named) {
            crate::evidence::save(hub, &key, Some(revision), json!(mains)).await?;
        }
        Ok(())
    }

    /// Take a checked outcome of a main run. Work that did not run is no result of the
    /// main: it begins no failure and ends none.
    pub(super) async fn main_result(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        let build = match m.env.kind.as_str() {
            "evt.builder.built" => true,
            "evt.tester.verdict" if b["status"] != "skipped" => false,
            _ => return Ok(()),
        };
        let order = Mains::key(b["repo"].as_str().context("missing repo")?)?;
        let mains = match crate::evidence::recover::<Mains>(hub, &order).await? {
            Some((mains, _)) => mains,
            None => {
                let mains = Mains::default();
                crate::evidence::save(hub, &order, None, json!(mains)).await?;
                mains
            }
        };
        let key = Target::key(b)?;
        let (mut target, mut revision) = match crate::evidence::recover::<Target>(hub, &key).await?
        {
            Some((target, revision)) => (target, Some(revision)),
            None => (Target::default(), None),
        };
        if !target.counted.contains_key(&m.env.id) {
            target.take(m, build, &mains, hub.clock().now());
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

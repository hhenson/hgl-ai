//! Failures of the full runs of a fixed `main` (#7984). Each platform of a unit has a record
//! of the last main on which each step passed, and of what fails now. A failure is told when
//! it begins, and not again for a later main on which it goes on.
use super::*;
use crate::schema::accepts;
use hgl_ai_kit::Draft;
use serde_json::json;
use sha2::{Digest, Sha256};

const RULE: &str = "main-failure";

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

/// One step, or a whole build or test run that failed with no failed step.
#[derive(Default, Serialize, Deserialize)]
struct Step {
    /// The last main on which it passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<String>,
    /// The last main of which it is known which tests failed, if any did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    known: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fails: bool,
    /// The last failure did not name each failed test, so a name that comes next can be of
    /// one that failed already.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unnamed: bool,
    /// The tests that fail, each with the last main on which it is known not to have.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tests: BTreeMap<String, Option<String>>,
}

/// What of a step is to be told.
struct News {
    step: String,
    /// The step itself began to fail, and did not only get more failed tests.
    began: bool,
    passed: Option<String>,
    tests: Vec<String>,
    /// The last main without these failures.
    without: Option<String>,
}

impl Step {
    fn pass(&mut self, head: &str) {
        *self = Self {
            passed: Some(head.to_owned()),
            known: Some(head.to_owned()),
            ..Self::default()
        };
    }

    /// It failed with these tests. `all` says that no other one of its tests did.
    fn fail(&mut self, name: &str, head: &str, tests: BTreeSet<String>, all: bool) -> Option<News> {
        let began = !std::mem::replace(&mut self.fails, true);
        let without = self.known.clone();
        if all {
            self.tests.retain(|test, _| tests.contains(test));
            self.known = Some(head.to_owned());
        }
        let mut new = Vec::new();
        for test in tests {
            if !self.tests.contains_key(&test) {
                self.tests.insert(test.clone(), without.clone());
                new.push(test);
            }
        }
        let unnamed = std::mem::replace(&mut self.unnamed, !all);
        if !began && (unnamed || new.is_empty()) {
            return None;
        }
        Some(News {
            step: name.to_owned(),
            began,
            passed: self.passed.clone(),
            tests: new,
            without,
        })
    }
}

/// The builds or the test runs of one platform of a unit.
#[derive(Default, Serialize, Deserialize)]
struct Phase {
    /// The newest main that was judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    #[serde(default)]
    steps: BTreeMap<String, Step>,
    #[serde(default)]
    whole: Step,
}

impl Phase {
    /// Take an outcome whose body the contract accepts.
    fn take(&mut self, b: &Value) -> Vec<News> {
        let head = b["head"].as_str().unwrap_or_default();
        self.head = Some(head.to_owned());
        let rows: Vec<_> = b["steps"].as_array().into_iter().flatten().collect();
        // It has a row for each step of the recipe. Any other has left the recipe.
        self.steps
            .retain(|name, _| rows.iter().any(|row| row["name"] == **name));
        let mut news = Vec::new();
        let mut failed = false;
        for row in rows {
            let name = row["name"].as_str().unwrap_or_default();
            let status = row["status"].as_str();
            // One that did not run says nothing of the step.
            if !matches!(status, Some("pass" | "fail")) {
                continue;
            }
            let step = self.steps.entry(name.to_owned()).or_default();
            if status == Some("pass") {
                step.pass(head);
                continue;
            }
            failed = true;
            let listed = b["tests"]["failures"].as_array().into_iter().flatten();
            let listed: Vec<_> = listed
                .filter(|f| f["step"] == name)
                .filter_map(|f| f["name"].as_str())
                .collect();
            // A step that broke off can count no failed test.
            let count = row["tests"]["failed"].as_u64().unwrap_or(0);
            let all = count > 0 && count == listed.len() as u64;
            let tests = listed.into_iter().map(str::to_owned).collect();
            news.extend(step.fail(name, head, tests, all));
        }
        if b["status"] == "pass" {
            self.whole.pass(head);
        } else if b["status"] == "fail" && !failed {
            news.extend(self.whole.fail("", head, BTreeSet::new(), false));
        }
        news
    }
}

/// The record of one platform of a unit.
#[derive(Default, Serialize, Deserialize)]
struct Target {
    through: Option<At>,
    #[serde(default)]
    build: Phase,
    #[serde(default)]
    tests: Phase,
    /// Saved before it goes out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<(String, Value)>,
}

impl Target {
    fn key(b: &Value) -> Result<String> {
        let part = |field: &str| token(b[field].as_str().unwrap_or_default());
        Ok(format!(
            "doc.coordinator.main-results.{}.{}.{}-{}",
            part("repo")?,
            part("unit")?,
            part("platform")?,
            part("arch")?
        ))
    }

    async fn flush(
        &mut self,
        hub: &dyn Hub,
        key: &str,
        revision: Option<Revision>,
    ) -> Result<Revision> {
        let pending = self.pending.take();
        let pending = pending
            .into_iter()
            .map(|(id, body)| Draft::new("evt.coordinator.decision", body).v(2).id(id));
        publish_pending(hub, key, revision, pending, json!(self)).await
    }
}

/// These names, as many as fit, and how many more there are.
fn names(tests: &[String], room: usize) -> String {
    let mut text = String::new();
    let mut shown = 0;
    for test in tests {
        if text.len() + test.len() + 2 > room {
            break;
        }
        if shown > 0 {
            text.push_str(", ");
        }
        text.push_str(test);
        shown += 1;
    }
    match (shown, tests.len() - shown) {
        (_, 0) => text,
        (0, left) => format!("{left} tests"),
        (_, left) => format!("{text} and {left} more"),
    }
}

fn told(b: &Value, build: bool, news: &[News], max: usize) -> String {
    let text = |field: &str| b[field].as_str().unwrap_or_default();
    let arch = match text("arch") {
        "aarch64" => "arm64",
        arch => arch,
    };
    let line = |room: usize| {
        let parts = news.iter().map(|n| {
            let what = match (n.step.as_str(), build) {
                ("", true) => "the build".to_owned(),
                ("", false) => "the test run".to_owned(),
                (step, _) => format!("step {step}"),
            };
            let last = |main: &Option<String>| main.clone().unwrap_or("none on record".into());
            let mut part = if n.began {
                format!(
                    "{what} fails, last main that passed it: {}",
                    last(&n.passed)
                )
            } else {
                format!("{what} fails in more tests")
            };
            if !n.tests.is_empty() {
                part += &format!(
                    "; failed: {}; last main without these failures: {}",
                    names(&n.tests, room),
                    last(&n.without)
                );
            }
            part
        });
        format!(
            "main {} of {}, {} of {} on {}-{arch}: {}",
            text("head"),
            text("repo"),
            if build { "build" } else { "tests" },
            text("unit"),
            text("platform"),
            parts.collect::<Vec<_>>().join(". ")
        )
    };
    // The names take what the commits and the steps leave.
    let room = max.saturating_sub(line(0).len()) / news.len().max(1);
    crate::redact::single_line(&line(room), max)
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
            "evt.tester.verdict" => false,
            _ => return Ok(()),
        };
        let (repo, head) = (b["repo"].as_str(), b["head"].as_str());
        let (repo, head) = (repo.context("missing repo")?, head.context("missing head")?);
        let order = Mains::key(repo)?;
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
        if target.pending.is_some() {
            revision = Some(target.flush(hub, &key, revision).await?);
        }
        let at = self.place_of(hub, m.place.seq).await?;
        if target.through.is_some_and(|through| !at.newer(&through)) {
            return Ok(());
        }
        let phase = match build {
            true => &mut target.build,
            false => &mut target.tests,
        };
        // A later main has been judged, and this one says nothing of how that stands.
        if phase
            .head
            .as_ref()
            .is_some_and(|last| mains.older(head, last))
        {
            return Ok(());
        }
        let news = phase.take(b);
        target.through = Some(at);
        if !news.is_empty() {
            let reason = told(b, build, &news, self.tuning.get().escalation_bytes);
            let body = json!({"trigger":m.place.seq,"rule":RULE,"action":"escalate",
                "state":"applied","to":null,"candidates":[],"reason":reason});
            let id = format!("{RULE}-{:x}", Sha256::digest(m.env.id.as_bytes()));
            target.pending = Some((id, body));
        }
        let revision = crate::evidence::save(hub, &key, revision, json!(target)).await?;
        if target.pending.is_some() {
            target.flush(hub, &key, Some(revision)).await?;
        }
        Ok(())
    }
}

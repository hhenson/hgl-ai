//! A bridge job becomes one checked request, with the binding already chosen.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
pub struct Binding {
    pub host: String,
    /// 0 where the request has none, as a control seat's turn without a topic. Every other turn
    /// has one, and [`Job::take_seat`] takes one from the note.
    #[serde(default)]
    pub number: u64,
    /// This and the next three are empty for the pin updater, whose binding has none.
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub account: String,
    pub effort: Option<String>,
    pub session: Option<String>,
    pub level: Option<String>,
}

/// Whether `runtime` is listed in the seat-vendor table (`file.seat.vendors.v1`).
pub(crate) fn known_runtime(runtime: &str) -> bool {
    hgl_ai_kit::adaptor::frame::vendors()
        .iter()
        .any(|row| row.runtime == runtime)
}

impl Binding {
    /// Validate `self` against the raw `binding` object (which also carries `index` and pin
    /// fields). `need_number` is false only for a triage pass, which carries no binding number.
    pub(crate) fn check(&self, raw: &Value, pins: bool, need_number: bool) -> bool {
        let runs = if pins {
            // A pin worker's binding names a host alone (review 11006, 6):
            // no login, model or option of a run. A reader ignores a part
            // it does not know (V5).
            crate::pin::host_alone(raw)
        } else {
            matches(&self.account, r"^[a-z0-9][a-z0-9_-]{0,31}$")
                && matches(&self.family, r"^[a-z][a-z0-9-]{0,22}$")
                && known_runtime(&self.runtime)
                && (1..=128).contains(&self.model.chars().count())
                && !self.model.contains(char::is_control)
                && self
                    .effort
                    .iter()
                    .chain(&self.session)
                    .all(|s| !s.is_empty() && !s.contains(char::is_control))
                && matches!(
                    self.level.as_deref(),
                    None | Some("full" | "replay" | "task-only")
                )
        };
        (self.number > 0) == need_number
            && raw.get("index").is_none_or(Value::is_u64)
            && matches(&self.host, r"^[a-z0-9][a-z0-9-]{0,31}$")
            && runs
    }
}

#[derive(Deserialize)]
pub struct Item {
    pub seq: u64,
    pub delivery: u64,
    pub note: Value,
    /// The wait that the note ends, as the bridge proved it.
    pub matched: Option<Value>,
}

#[derive(Deserialize)]
pub struct Owed {
    /// The id of the end that owes it, which is no turn's.
    pub turn: String,
    /// The turn that owes it, as the bridge recorded it. An older bridge names none.
    #[serde(default, deserialize_with = "named")]
    pub writer: Option<String>,
    pub refusal: Option<String>,
    /// The head that was committed for the turn, once one was.
    pub committed: Option<String>,
}

/// A field that is there names something: null is not the same as absent.
pub(crate) fn named<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// The operator's way past a release test or a check that is itself at fault.
#[derive(Deserialize)]
pub struct Override {
    pub request: String,
    way: String,
    repo: String,
    issue: u64,
    pub head: String,
}

#[derive(Deserialize)]
pub struct TextRules {
    pub revision: u64,
    pub text: String,
}

#[derive(Deserialize)]
pub struct Job {
    pub turn_id: String,
    pub binding: Binding,
    pub seat: Value,
    pub target: Value,
    pub role: String,
    #[serde(skip)]
    pub review: Option<crate::review::Review>,
    /// The ask of a debugger's `note.debug`.
    #[serde(skip)]
    pub debug: Option<crate::debug::Asked>,
    /// Each `note.pin` of a pin updater's turn, in delivery order.
    #[serde(skip)]
    pub pins: Vec<crate::pin::Pin>,
    /// The ask of a test writer's `note.write-tests`.
    #[serde(skip)]
    pub tests: Option<crate::test_writer::Ask>,
    /// The layers of a `note.distil` turn, once the turn has prepared them.
    #[serde(skip)]
    pub lines: std::cell::OnceCell<crate::lines::Plan>,
    /// The layers that its session starts from.
    #[serde(skip)]
    pub base: std::cell::OnceCell<crate::base::Base>,
    /// The rules' `roles`, as the turn read them for its base. Null where it could not.
    #[serde(skip)]
    pub figures: std::cell::OnceCell<Value>,
    /// Whether a builder has places for an author's builds of the repository, as the same read
    /// of the rules has it. Not set where that failed.
    #[serde(skip)]
    pub places: std::cell::OnceCell<bool>,
    /// The same of the builder of this host alone.
    #[serde(skip)]
    pub own_places: std::cell::OnceCell<bool>,
    /// Whether the author has Cargo directories, by the first look of the turn: its prompt, its
    /// sandbox and `run-build` have to agree.
    #[serde(skip)]
    cargo: std::cell::OnceCell<bool>,
    /// The groups of the installed `hgl-ai`, as the turn read them for its prompt.
    #[serde(skip)]
    pub groups: std::cell::OnceCell<crate::groups::Groups>,
    /// The versions of the base layers that the session has. A new session reads them at
    /// these, and without one at `main`'s.
    #[serde(default)]
    pub layers: Value,
    /// A control seat's open topics.
    pub topics: Option<Vec<Value>>,
    /// The one `note.triage` of a triage turn.
    #[serde(skip)]
    pub triage: Option<crate::triage::Pass>,
    pub create: Option<Value>,
    /// The EVT place at which the task's issue was opened again. Absent: its first life.
    pub life: Option<u64>,
    pub notes: Option<Vec<Item>>,
    pub owed: Option<Owed>,
    /// The turn makes the Ready at its head, and nothing else (hgl-ai#4378).
    #[serde(rename = "override")]
    pub ready: Option<Override>,
    /// A wrong-branch Ready for the service to mend without a model (cmd.roles.turn.v5, hgl-ai#8803).
    pub mend: Option<crate::mend::Request>,
    /// The bridge-selected Ready rule at the start of this turn.
    pub flow: Option<Value>,
    pub thread: Option<Value>,
    pub history: Option<Vec<Value>>,
    pub handoff: Option<Value>,
    pub notes_stream: Option<i128>,
    pub hold: Option<String>,
    /// The controller's text rules. No other role is given them.
    pub rules: Option<TextRules>,
    /// This and the next two fields are the deputy's.
    pub owner_thread: Option<crate::deputy::Thread>,
    /// The deputy's messages, whole, that the turn read beside that record.
    #[serde(skip)]
    pub whole: std::cell::OnceCell<Vec<Value>>,
    /// What the deputy's message may link.
    #[serde(skip)]
    pub reads: crate::links::Reads,
    /// When the seat's last turn started.
    pub since: Option<String>,
    /// The owner's ways of working that are for the role.
    pub ways: Option<crate::owner_ways::Ways>,
    /// The programs of landed main for an implementor or a reviewer (hgl-ai#7877).
    pub programs: Option<Vec<crate::programs::Row>>,
    /// What the turn made of them, for its prompt and its sandbox.
    #[serde(skip)]
    pub runnable: std::cell::OnceCell<crate::programs::Programs>,
    pub mode: Option<String>,
}

pub fn matches(s: &str, pattern: &str) -> bool {
    regex::Regex::new(pattern)
        .expect("static pattern")
        .is_match(s)
}
pub fn id(s: &str) -> bool {
    matches(s, r"^[A-Za-z0-9_-]{1,160}$")
}
pub fn turn_id(s: &str) -> bool {
    matches(s, r"^[0-9]{8}T[0-9]{6}Z-[A-Za-z0-9_-]{1,143}$")
}
pub fn build_id(s: &str) -> bool {
    matches(s, r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{6}$")
}

/// The handoff record in force, as a turn request carries it.
pub fn check_handoff(h: &Value) -> Result<()> {
    let role = &h["record"]["role"];
    ensure!(
        h["revision"].is_u64()
            && role["turn"].as_str().is_some_and(turn_id)
            && role.get("asked").is_none_or(|v| v
                .as_array()
                .is_some_and(|a| a.iter().all(|i| i.as_str().is_some_and(id))))
            && role
                .get("commits")
                .is_none_or(|v| v.as_array().is_some_and(|a| a
                    .iter()
                    .all(|i| i.as_str().is_some_and(|s| crate::check_head(s).is_ok()))))
            && role.get("owed").is_none_or(Value::is_boolean)
            && ["branch", "host"].iter().all(|k| role
                .get(*k)
                .is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty())))
            && h["record"].get("model").is_none_or(|m| {
                m["turn"].as_str().is_some_and(turn_id)
                    && ["done", "next", "open", "found"].iter().all(|k| {
                        m.get(*k)
                            .is_none_or(|t| t.as_str().is_some_and(|t| t.chars().count() <= 4000))
                    })
                    && m.get("layer").is_none_or(Value::is_array)
            })
            && role["head"]
                .as_str()
                .is_some_and(|s| crate::check_head(s).is_ok()),
        "bad handoff record"
    );
    Ok(())
}

/// Whether `row` is a row of the rules' `flow`, as `evt.roles.ready.v1` has it in `rule`.
pub(crate) fn flow(row: &Value) -> bool {
    let text = |v: &Value, pattern: &str| v.as_str().is_some_and(|s| matches(s, pattern));
    text(&row["id"], r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
        && row["rev"].is_u64()
        && row["needs"]
            .as_array()
            .is_some_and(|all| all.iter().all(|n| text(n, r"^[a-z][a-z0-9-]{0,63}$")))
}

impl Job {
    /// What the turn read of the installed `hgl-ai`. Before that nothing counts as missing.
    pub fn installed(&self) -> &crate::groups::Groups {
        self.groups.get_or_init(Default::default)
    }
    pub fn build_places(&self) -> Option<bool> {
        self.places.get().copied()
    }
    /// The one answer of the turn, by the rules that it read at its start and then by the host
    /// file. The first look comes after that read.
    pub fn author_cargo(&self, limits: &crate::limits::Limits) -> bool {
        *self.cargo.get_or_init(|| {
            let figures = self.figures.get().unwrap_or(&Value::Null);
            limits.author_cargo_on(figures, &self.binding.host, self.repo())
        })
    }
    pub fn parse(v: &Value) -> Result<Self> {
        let mut j: Self = serde_json::from_value(v.clone()).context("invalid worker request")?;
        let reviewer = j.role == "reviewer";
        let triage = j.role == "triage";
        let deputy = j.deputy();
        let control =
            triage || deputy || matches!(j.role.as_str(), "architect" | "designer" | "controller");
        let pins = j.role == "pin-updater";
        let debugs = j.debugs();
        let tests = j.test_writer();
        let lines = crate::lines::is(v);
        if triage {
            j.triage = Some(crate::triage::Pass::parse(&j, v)?);
        } else if lines {
            j.take_seat(v)?;
        } else if deputy {
            j.take_seat(v)?;
            // The number under which the bridge has the session forgotten after each turn.
            j.binding.number = 1;
        } else if control {
            if v["topic"].is_null() && (j.owners_words() || j.reported()) {
                j.take_seat(v)?;
            } else {
                j.take_topic(&v["topic"])?;
            }
        }
        let b = &j.binding;
        let worker = j.seat["role"].as_str().unwrap_or_default();
        ensure!(
            control
                || ((j.role == "implementor" && worker == "impl")
                    || (pins && worker == "pin")
                    || (debugs && worker == "debug")
                    || (tests && worker == "test")
                    || (reviewer && matches(worker, r"^review(-[a-z][a-z0-9-]{0,30})?$")))
                    && j.seat["kind"] == "worker"
                    && j.seat.get("name").is_none()
                    && j.target["kind"] == "tree"
                    && j.target
                        .get("review")
                        .is_none_or(|r| r == false || (reviewer && r == true))
                    && j.target.get("tree")
                        == (tests || debugs).then(|| json!(j.tree_key())).as_ref()
                    && j.target["repo"] == j.seat["repo"]
                    && j.target["issue"] == j.seat["issue"]
                    && matches(j.repo(), r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$")
                    && j.issue() > 0,
            "expected the worker's own task tree"
        );
        if let Some(head) = j.target.get("resume_head") {
            ensure!(
                matches!(j.role.as_str(), "implementor" | "pin-updater"),
                "resume_head requires an implementor or pin-updater task tree"
            );
            ensure!(
                j.owed.is_none(),
                "resume_head cannot be used while a round end is owed"
            );
            ensure!(
                j.create
                    .as_ref()
                    .is_none_or(|create| create["kind"] == "implement"),
                "resume_head requires implement creation"
            );
            ensure!(
                head.as_str()
                    .is_some_and(|head| crate::check_head(head).is_ok()),
                "resume_head must be a full commit id"
            );
        }
        ensure!(
            turn_id(&j.turn_id) && b.check(&v["binding"], pins, !triage),
            "invalid turn id or binding"
        );
        ensure!(
            v["probe"].is_null() && (control || v["topic"].is_null()) && v["set_trees"].is_null(),
            "expected a task turn"
        );
        ensure!(
            v.get("life")
                .is_none_or(|l| l.as_u64().is_some_and(|n| n > 0)),
            "invalid life"
        );
        // Only checked: a Ready still waits for its own tests, whatever the row leaves out.
        ensure!(v.get("flow").is_none_or(flow), "invalid flow");
        if let Some(o) = &j.ready {
            ensure!(
                j.role == "implementor"
                    && j.notes.is_none()
                    && j.owed.is_none()
                    && j.mend.is_none(),
                "an override is an implementor's turn of its own"
            );
            ensure!(
                id(&o.request)
                    && o.way == "ready"
                    && o.repo == j.repo()
                    && o.issue == j.issue()
                    && crate::check_head(&o.head).is_ok(),
                "expected a `ready` override of this task"
            );
        }
        if let Some(mend) = &j.mend {
            ensure!(
                j.role == "implementor"
                    && j.notes.is_none()
                    && j.owed.is_none()
                    && j.ready.is_none(),
                "a mend is an implementor's turn of its own"
            );
            mend.check_schema()?;
        }
        if let Some(owed) = &j.owed {
            ensure!(
                id(&owed.turn)
                    && owed
                        .writer
                        .as_ref()
                        .is_none_or(|w| turn_id(w) && *w != owed.turn && *w != j.turn_id)
                    && owed.refusal.as_deref() != Some("")
                    && owed
                        .committed
                        .as_deref()
                        .is_none_or(|h| crate::check_head(h).is_ok()),
                "invalid debt"
            );
        }
        if let Some(h) = &j.handoff {
            check_handoff(h)?;
        }
        if let Some(ways) = &j.ways {
            ways.check()?;
        }
        for row in j.programs.iter().flatten() {
            row.check()?;
        }
        if let Some(t) = &j.thread {
            ensure!(
                t["revision"].is_u64() && t["text"].is_object(),
                "bad thread"
            );
        }
        if let Some(h) = &j.history {
            ensure!(
                h.iter()
                    .all(|n| n["env"].is_object() && n.get("body").is_some()),
                "bad history"
            );
        }
        if lines {
            crate::lines::check(&j)?;
            return Ok(j);
        }
        if triage {
            return Ok(j);
        }
        if deputy {
            crate::deputy::check(&j)?;
            return Ok(j);
        }
        if debugs {
            j.debug = crate::debug::parse(&j)?;
            return Ok(j);
        }
        if reviewer || control {
            if j.closes() {
                crate::distil::check(&j)?;
            } else if j.owners_words() {
                crate::said::check(&j)?;
            } else if j.main_failed() {
                crate::main_failure::check(&j)?;
            } else if j.placed() {
                crate::place::check(&j)?;
            } else if j.escalated() {
                crate::escalate::check(&j)?;
            } else {
                j.review = Some(crate::review::Review::parse(&j)?);
            }
            ensure!(
                j.taskless() || j.resume().is_some() || j.thread.is_some(),
                "new session needs the task thread"
            );
            return Ok(j);
        }
        ensure!(
            !tests || j.create.is_none(),
            "a test writer's tree is a copy, and creates nothing"
        );
        if let Some(create) = &j.create {
            let d = &create["delivery"];
            ensure!(
                d["seq"].is_u64()
                    && (d["stream_created"].is_u64() || d["stream_created"].is_i64())
                    && ((create["kind"] == "implement" && create["title"].is_string())
                        || (create["kind"] == "pull-request"
                            && create["branch"].as_str().is_some_and(|s| !s.is_empty())
                            && create["verdict_heads"]
                                .as_array()
                                .is_some_and(|a| a.iter().all(|h| h
                                    .as_str()
                                    .is_some_and(|s| crate::check_head(s).is_ok()))))),
                "invalid tree creation"
            );
        }
        if let Some(notes) = &j.notes {
            ensure!(!notes.is_empty(), "empty note batch");
            for item in notes {
                let e = &item.note["env"];
                let about = &e["about"];
                ensure!(
                    item.delivery > 0
                        && e["id"].as_str().is_some_and(id)
                        && if pins {
                            e["kind"] == "note.pin" && e["v"] == 1 && e["sender"] == "coordinator"
                        } else if tests {
                            // Which kinds, and what an ask has, is `test_writer::check`'s.
                            true
                        } else {
                            matches!(
                                e["kind"].as_str(),
                                Some(
                                    "note.assign"
                                        | "note.said"
                                        | "note.answer"
                                        | "note.build"
                                        | "note.test"
                                        | "note.sendback"
                                        | "note.report"
                                )
                            )
                        }
                        && about.get("repo").is_none_or(|r| r == j.repo())
                        && about.get("issue").is_none_or(|n| n == j.issue())
                        && item.note["body"].is_object(),
                    "bad or foreign delivery"
                );
                if let Some(conflict) = conflict(item) {
                    ensure!(
                        conflict["base"]
                            .as_str()
                            .is_some_and(|b| crate::check_head(b).is_ok()),
                        "bad conflict base"
                    );
                }
                let asked = j.handoff.as_ref().map(|h| &h["record"]["role"]["asked"]);
                crate::replies::check(&j.seat, asked, &item.note, item.matched.as_ref())?;
            }
            ensure!(
                notes.len() == 1 || j.pass().is_none(),
                "deliver a Ready test pass separately"
            );
            if pins {
                let mut sent: Vec<_> = notes.iter().collect();
                sent.sort_by_key(|i| i.seq);
                let parse = |i: &Item| crate::pin::Pin::parse(&i.note["body"]);
                j.pins = sent.into_iter().map(parse).collect::<Result<_>>()?;
            }
            // The ask itself says what to test, so a new session can start without the thread.
            if tests {
                j.tests = crate::test_writer::check(&j, notes)?;
            }
            ensure!(
                pins || tests || j.pass().is_some() || j.resume().is_some() || j.thread.is_some(),
                "new session needs the task thread"
            );
        } else {
            ensure!(
                j.owed.is_some() || j.ready.is_some() || j.mend.is_some(),
                "no note, owed round end, override or mend"
            );
        }
        Ok(j)
    }
    /// Whether the seat is a control seat with a turn from its own inbox.
    fn in_own_inbox(&self) -> bool {
        let name = self.seat["name"].as_str();
        self.seat["kind"] == "control"
            && name.is_some_and(|s| matches(s, r"^[a-z0-9][a-z0-9_-]{0,31}$"))
            && self.target["kind"] == "inbox"
    }
    /// A note that names no task opens no topic: the control seat itself has the turn, with
    /// no binding of a number.
    fn take_seat(&mut self, v: &Value) -> Result<()> {
        ensure!(
            self.in_own_inbox() && v["topic"].is_null() && self.binding.number == 0,
            "expected the control seat's own turn, without a topic"
        );
        // The seat adaptor keeps each session in a directory by this number, which the run can
        // read and write. A note's place in its stream gives each note one of its own.
        self.binding.number = self.items().first().map_or(0, |i| i.seq);
        self.seat = json!({"kind":"control","name":self.seat["name"]});
        Ok(())
    }
    /// A control seat works on a task in that task's topic, which has the
    /// binding, the session and the tree's claim, as a worker has its own.
    fn take_topic(&mut self, topic: &Value) -> Result<()> {
        let seat = &topic["seat"];
        let name = &self.seat["name"];
        ensure!(
            self.in_own_inbox()
                && seat["kind"] == "topic"
                && seat["name"] == *name
                && seat["repo"]
                    .as_str()
                    .is_some_and(|s| matches(s, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$"))
                && seat["issue"].as_u64().is_some_and(|n| n > 0),
            "expected the control seat's own topic of a task"
        );
        if let Some(session) = topic.get("session") {
            let session = session.as_str().context("invalid topic session")?;
            let bound = self.binding.session.get_or_insert_with(|| session.into());
            ensure!(bound == session, "two sessions for one topic");
        }
        self.seat = json!({"kind":"topic","name":name,"repo":seat["repo"],"issue":seat["issue"]});
        Ok(())
    }
    /// Whether a control seat runs the turn, in a topic of its own or without one.
    pub fn control(&self) -> bool {
        self.seat["kind"] == "topic" || self.taskless()
    }
    /// Whether a control seat runs the turn without a topic, and so without a task: a triage
    /// pass, lines for a layer, an event that woke the deputy, a failure of main, a
    /// seat's place, or the owner's words that name no task.
    pub fn taskless(&self) -> bool {
        self.seat["kind"] == "control"
    }
    /// Whether the turn is for the owner's words that name no task.
    pub fn inbox(&self) -> bool {
        self.taskless() && self.owners_words()
    }
    /// Whether a control seat's turn brings the owner's words (hgl-ai#3867). It has no
    /// checkout. A worker gets them in its task's tree, as any other note.
    pub fn owners_words(&self) -> bool {
        matches!(
            self.role.as_str(),
            "architect" | "designer" | "controller" | crate::deputy::ROLE
        ) && self.items().iter().any(|i| {
            let kind = &i.note["env"]["kind"];
            kind == "note.answer" || kind == "note.said"
        })
    }
    /// Whether the deputy runs the turn, which writes to the owner in one thread.
    pub fn deputy(&self) -> bool {
        self.role == crate::deputy::ROLE
    }
    /// Whether a test writer runs the turn, in the task's test tree (hgl-ai#5372).
    pub fn test_writer(&self) -> bool {
        self.role == crate::test_writer::ROLE
    }
    /// Whether an event woke the deputy, and not the owner's words (hgl-ai#3986).
    pub fn woken(&self) -> bool {
        self.deputy()
            && self
                .items()
                .iter()
                .any(|i| i.note["env"]["kind"] == crate::deputy::WAKE)
    }
    /// Whether the architect runs the turn, for `note.distil` notes.
    pub fn has_lines(&self) -> bool {
        self.taskless()
            && self.triage.is_none()
            && !self.owners_words()
            && !self.deputy()
            && !self.reported()
    }
    /// Why the turn may send no note and no question, if it may send neither.
    pub fn silent(&self) -> Option<&'static str> {
        if self.has_lines() {
            return Some(crate::lines::NOTHING_SENT);
        }
        self.closes().then_some(crate::distil::NOTHING_SENT)
    }
    /// Whether the controller runs the turn, for one `note.escalate`. It has no checkout.
    pub fn escalated(&self) -> bool {
        self.role == "controller" && !self.owners_words() && !self.closes() && !self.reported()
    }
    /// Whether the controller itself runs the turn, for one `note.main-failure`, which names
    /// no task (hgl-ai#8300).
    pub fn main_failed(&self) -> bool {
        self.told_of(crate::main_failure::KIND)
    }
    /// Whether the controller itself runs the turn, for one `note.place`, which names no
    /// task (hgl-ai#8585).
    pub fn placed(&self) -> bool {
        self.told_of(crate::place::KIND)
    }
    /// Whether the controller itself runs the turn, for a note of the coordinator that names
    /// no task.
    pub fn reported(&self) -> bool {
        self.main_failed() || self.placed()
    }
    fn told_of(&self, kind: &str) -> bool {
        let of_kind = |i: &Item| i.note["env"]["kind"] == kind;
        self.role == "controller" && self.taskless() && self.items().iter().any(of_kind)
    }
    /// Whether the note ends the task of a control seat's topic (hgl-ai#3424). The turn
    /// has no checkout.
    pub fn closes(&self) -> bool {
        let closing = |i: &Item| crate::close::closing_kind(&i.note);
        self.control() && self.items().iter().any(closing)
    }
    /// Whether the turn has no checkout, and so no round end.
    pub fn apart(&self) -> bool {
        self.escalated() || self.owners_words() || self.closes() || self.taskless()
    }
    /// Whether the run may write its tree: the task's, or a test writer's own copy.
    pub fn writes(&self) -> bool {
        self.review.is_none() && !self.apart() && !self.debugs()
    }
    /// Whether the run may write the checkout that it starts in: the task's tree, or a
    /// debugger's own copy.
    pub fn edits(&self) -> bool {
        self.writes() || self.debugs()
    }
    /// Whether a debugger runs the turn, in the task's debug tree (hgl-ai#5371).
    pub fn debugs(&self) -> bool {
        self.role == crate::debug::ROLE
    }
    /// Who answers for a verdict: a worker, or the control seat of a topic.
    pub fn reviewer(&self) -> Value {
        match self.seat.get("name") {
            Some(name) => json!({"kind":"control","name":name}),
            None => self.seat.clone(),
        }
    }
    pub fn resume(&self) -> Option<&str> {
        // The bridge records every run, even if it produced no receipt.
        // A first review (including a retry) always starts with the thread.
        // A control seat has no rounds. The bridge gives its topic one or the other.
        if self
            .review
            .as_ref()
            .is_some_and(|r| r.kind == crate::review::Kind::Review && r.stamp.round == 1)
        {
            return None;
        }
        self.binding.session.as_deref()
    }
    /// The task's place on the binding's host, as tree names it.
    pub fn key(&self) -> String {
        format!("{}={}={}", self.binding.host, self.repo(), self.issue())
    }
    /// The name of the turn's locks: a reader has its own, so the author can have a turn
    /// meanwhile (hgl-ai#8157). The bridge knows the names too (units/bridge, `claims.rs`).
    pub fn locks(&self) -> String {
        let key = self.key();
        if self.review.is_none() {
            return key;
        }
        // Parsed: the seat is a reviewer's, or the topic of a control seat.
        match self.seat["role"].as_str() {
            Some(role) => format!("{key}=read-{role}"),
            None => {
                let name = self.seat["name"].as_str().unwrap_or_default();
                format!("{key}=read-topic-{name}")
            }
        }
    }
    /// The tree that the worker's turns use there: a test writer and a debugger have copies.
    pub fn tree_key(&self) -> String {
        if self.test_writer() {
            return format!("{}=test", self.key());
        }
        if self.debugs() {
            return format!("{}=debug", self.key());
        }
        self.key()
    }
    pub fn repo(&self) -> &str {
        match &self.triage {
            Some(pass) => &pass.repo,
            None => self.seat["repo"].as_str().unwrap_or_default(),
        }
    }
    pub fn issue(&self) -> u64 {
        self.seat["issue"].as_u64().unwrap_or_default()
    }
    pub fn serves(&self) -> String {
        if self.taskless() {
            return self.seat["name"].as_str().unwrap_or_default().into();
        }
        format!(
            "{}-{}#{}",
            self.seat["role"]
                .as_str()
                .or(self.seat["name"].as_str())
                .unwrap(),
            self.repo(),
            self.issue()
        )
    }
    pub fn session_name(&self) -> String {
        hgl_ai_kit::adaptor::binding::session_name(&self.binding.model, &self.serves())
    }
    /// Null in a turn without a task.
    pub fn task(&self) -> Value {
        if self.taskless() {
            return Value::Null;
        }
        json!({"repo":self.repo(),"issue":self.issue()})
    }
    /// What the turn's messages are about: its task, or for a triage pass the repository.
    /// Null in any other turn without a task, whose messages leave it out ([`Job::told`]).
    pub fn about(&self) -> Value {
        match &self.triage {
            Some(pass) => json!({"repo":pass.repo}),
            None => self.task(),
        }
    }
    /// `message` with what it is about, where the turn has that.
    pub fn told(&self, mut message: Value) -> Value {
        let about = self.about();
        if !about.is_null() {
            message["about"] = about;
        }
        message
    }
    /// The binding as the seat adaptors take it. A triage pass has no number, and they need
    /// one: its session is forgotten after each turn, so it is always the first.
    pub fn copy(&self) -> Value {
        json!({"seat":self.seat,"number":self.binding.number.max(1)})
    }
    pub fn items(&self) -> &[Item] {
        self.notes.as_deref().unwrap_or_default()
    }
    /// The task's pull request, where a note names it: this turn's before an earlier one.
    pub fn pr(&self) -> Option<u64> {
        let now = self.items().iter().rev().map(|i| &i.note);
        now.chain(self.history.iter().flatten().rev())
            .find_map(|n| n["env"]["about"]["pr"].as_u64().filter(|n| *n > 0))
    }
    /// The seat's outstanding asks before this turn.
    pub fn asked(&self) -> Vec<Value> {
        self.handoff
            .as_ref()
            .and_then(|h| h["record"]["role"]["asked"].as_array())
            .cloned()
            .unwrap_or_default()
    }
    /// Those that no delivery of this turn answers. The bridge adds the turn's own asks:
    /// only it knows the ids that it gave them.
    pub fn waits(&self) -> Vec<Value> {
        let mut asked = self.asked();
        let ended = |id: &Value| {
            let ends = |i: &Item| i.matched.as_ref().is_some_and(|m| m["id"] == *id);
            self.items().iter().any(ends)
        };
        asked.retain(|id| !ended(id));
        asked
    }
    /// Whether a send-back can hold a reviewer's findings: not one for a conflict or a
    /// failed pre-check.
    pub fn findings(&self) -> bool {
        self.items().iter().any(|i| {
            i.note["env"]["kind"] == "note.sendback"
                && conflict(i).is_none()
                && i.note["body"].get("sendback_class").is_none()
        })
    }
    pub fn ready_on_push(&self) -> bool {
        self.role == "implementor"
            && self.flow.as_ref().is_some_and(|rule| {
                rule["needs"]
                    .as_array()
                    .is_some_and(|needs| !needs.iter().any(|need| need == "tested-alone"))
            })
    }

    /// The matched release pass of a Ready build.
    pub fn pass(&self) -> Option<&Item> {
        self.items()
            .iter()
            .find(|i| crate::replies::ready(&i.note, i.matched.as_ref()))
    }
    /// The newest assign or send-back of the turn, by its kind and body: the coordinator
    /// sends the request of a failed turn again with both unchanged, under another id.
    pub fn order(&self) -> Option<String> {
        let kind = |i: &Item| i.note["env"]["kind"].as_str().map(str::to_owned);
        let orders = self.items().iter().filter_map(|i| Some((i, kind(i)?)));
        let (newest, kind) = orders
            .filter(|(_, kind)| matches!(kind.as_str(), "note.assign" | "note.sendback"))
            .max_by_key(|(i, _)| i.seq)?;
        let text = format!("{kind}\n{}", newest.note["body"]);
        Some(format!("{:x}", Sha256::digest(text)))
    }
    /// The commit of `main` to merge, where the newest send-back names a real conflict.
    pub fn conflict(&self) -> Option<&str> {
        conflict(self.sent_back()?)?["base"].as_str()
    }
    /// The newest send-back of the turn.
    fn sent_back(&self) -> Option<&Item> {
        let items = self.items().iter();
        items
            .filter(|i| i.note["env"]["kind"] == "note.sendback")
            .max_by_key(|i| i.seq)
    }
    /// Why the conflict sent back is not one of the checkout at `head`, if it is not: the
    /// note can be late, and the branch have moved since.
    pub fn stale_conflict(&self, head: &str) -> Option<String> {
        let env = &self.sent_back()?.note["env"];
        let about = &env["about"];
        let sender = env["sender"].as_str().unwrap_or_default();
        if sender != "coordinator" && !matches(sender, r"^bridge\.[a-z0-9][a-z0-9-]{0,31}$") {
            return Some(
                "the conflict that was sent back is not from the coordinator or a bridge".into(),
            );
        }
        if about["repo"] != self.repo() || about["issue"] != self.issue() {
            return Some("the conflict that was sent back does not name this task".into());
        }
        match about["head"].as_str() {
            Some(of) if of == head => None,
            Some(of) => Some(format!(
                "the conflict that was sent back is of head {}, and the branch is at {head}",
                crate::redact::single_line(of, 64)
            )),
            None => Some("the conflict that was sent back names no head".into()),
        }
    }
    /// Whether the turn, with the branch at `head`, starts from the main of the moment
    /// (hgl-ai#3793): it begins or repairs the work. In any other a Ready build or a review
    /// can be running at the head, which a new one would lose. So it can where a send-back is
    /// of a head that the branch has left, such as a Ready refused as `moved` (hgl-ai#7324).
    /// A conflict sent back names its own commit.
    pub fn takes_main(&self, head: &str) -> bool {
        self.items().iter().any(|i| {
            let ready = |m: &Value| m["purpose"] == "ready";
            match i.note["env"]["kind"].as_str() {
                Some("note.assign") => true,
                Some("note.sendback") => {
                    let of = i.note["env"]["about"]["head"].as_str();
                    conflict(i).is_none() && of.is_none_or(|of| of == head)
                }
                Some("note.build" | "note.test") => {
                    i.note["body"]["status"] == "fail" && i.matched.as_ref().is_some_and(ready)
                }
                _ => false,
            }
        })
    }
    /// The request to `tree make`. Without its `life`, tree refuses a reopened task's place.
    pub fn make(&self) -> Value {
        let mut ask = self.place();
        if let Some(life) = self.life {
            ask["life"] = life.into();
        }
        if let Some(turn) = self.recovers() {
            ask["recover"] = json!({"turn":turn});
        }
        ask
    }
    /// The dead turn whose claim on the task's tree this turn may take over: only the writer
    /// that the bridge names, and never the end's id.
    pub fn recovers(&self) -> Option<&str> {
        self.owed.as_ref()?.writer.as_deref()
    }
    pub fn resume_head(&self) -> Option<&str> {
        self.target["resume_head"].as_str()
    }

    /// The task's branch, where the last round end was on another host. Tree has no record
    /// of it here, or an older one. On the same host tree's own is newer: an operator can
    /// have set it since.
    fn moved_branch(&self) -> Option<&str> {
        let role = &self.handoff.as_ref()?["record"]["role"];
        (role["host"].as_str()? != self.binding.host)
            .then(|| role["branch"].as_str())
            .flatten()
    }

    fn place(&self) -> Value {
        let user = json!({"kind":"turn","seat":self.seat,"turn":self.turn_id});
        if let Some(review) = &self.review {
            return json!({"task":self.task(),"user":user,"at":review.head});
        }
        // An implementor takes the existing tree, even with an unpaid push. "at"
        // would ask for a clean review checkout and make recovery impossible.
        let mut create = self.create.clone().unwrap_or_else(|| {
            let mut d = json!({"seq":self.items().first().map_or(0,|i|i.seq)});
            if let Some(stream) = self.notes_stream {
                d["stream_created"] = json!(stream);
            }
            let title = self
                .thread
                .as_ref()
                .and_then(|t| t["text"]["issue"]["title"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    self.items().first()?.note["body"]["text"]
                        .as_str()?
                        .lines()
                        .next()
                })
                .unwrap_or_default();
            json!({"kind":"implement","title":title,"delivery":d})
        });
        if let Some(head) = self.resume_head() {
            create["head"] = json!(head);
        }
        if create["kind"] == "implement"
            && create.get("branch").is_none()
            && let Some(branch) = self.moved_branch()
        {
            create["branch"] = json!(branch);
        }
        json!({"kind":"task","task":self.task(),"user":user,"create":create})
    }
}

fn conflict(item: &Item) -> Option<&Value> {
    (item.note["env"]["kind"] == "note.sendback")
        .then(|| item.note["body"].get("conflict"))
        .flatten()
}

/// The contract file at `path` under `contracts/`.
#[cfg(test)]
pub fn contract(path: &str) -> Value {
    serde_json::from_str(&crate::inputs::CONTRACTS[path]).unwrap()
}

#[cfg(test)]
pub fn example(name: &str) -> Value {
    contract(&format!("roles/cmd.roles.turn.v3.examples/ok/{name}.json"))["request"].take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_writers_without_debt_can_request_a_resume_head() {
        for name in ["reassigned-implementor", "reassigned-pin-updater"] {
            let mut request = example(name);
            let make = Job::parse(&request).unwrap().make();
            assert_eq!(make["create"]["head"], request["target"]["resume_head"]);
            assert_eq!(make["create"]["kind"], "implement");
            request["owed"] = json!({"turn":"evt-0111-7c1e"});
            let Err(error) = Job::parse(&request) else {
                panic!("accepted a resume head with debt");
            };
            assert_eq!(
                error.to_string(),
                "resume_head cannot be used while a round end is owed"
            );
        }

        let mut request = example("reassigned-implementor");
        request["create"]["kind"] = json!("pull-request");
        assert!(Job::parse(&request).is_err());
        request["create"]["kind"] = json!("implement");
        request["target"]["resume_head"] = json!("0e9d8c7");
        assert!(Job::parse(&request).is_err());

        let mut request = example("reassigned-pin-updater");
        request.as_object_mut().unwrap().remove("notes_stream");
        let make = Job::parse(&request).unwrap().make();
        assert_eq!(
            make["create"]["delivery"],
            json!({"seq": request["notes"][0]["seq"]})
        );
    }

    #[test]
    fn a_moved_task_asks_for_the_branch_that_its_last_round_end_was_on() {
        let mut owing = example("round-end-alone");
        owing["handoff"] = json!({"revision":1,"record":{"role":{
            "turn":"20261219T083000Z-host-a-impl-demo-12-1-1","head":"a".repeat(40)}}});
        let mut resumed = example("reassigned-implementor");
        resumed["handoff"] = owing["handoff"].clone();
        for mut v in [owing, resumed] {
            let here = v["binding"]["host"].clone();
            // A record from before this names neither.
            let make = Job::parse(&v).unwrap().make();
            assert!(make["create"].get("branch").is_none(), "{make}");
            for (host, branch) in [(json!("elsewhere"), Some("topic")), (here, None)] {
                v["handoff"]["record"]["role"]["branch"] = json!("topic");
                v["handoff"]["record"]["role"]["host"] = host;
                let make = Job::parse(&v).unwrap().make();
                assert_eq!(make["create"]["branch"].as_str(), branch, "{make}");
            }
            // A branch that the request itself names is the one asked for.
            let mut named = v.clone();
            named["handoff"]["record"]["role"]["host"] = json!("elsewhere");
            named["create"] = json!({"kind":"implement","title":"Fix","branch":"given",
                "delivery":{"seq":1,"stream_created":1}});
            let make = Job::parse(&named).unwrap().make();
            assert_eq!(make["create"]["branch"], "given");
            for field in ["branch", "host"] {
                let mut bad = v.clone();
                bad["handoff"]["record"]["role"][field] = json!("");
                assert!(Job::parse(&bad).is_err(), "{field}");
            }
        }
    }

    #[test]
    fn only_the_writer_that_the_bridge_names_is_recovered_from_tree() {
        let v = example("recovery-lost-handoff");
        let writer = v["owed"]["writer"].clone();
        let mut alone = v.clone();
        alone.as_object_mut().unwrap().remove("notes");
        for v in [&v, &alone] {
            let make = Job::parse(v).unwrap().make();
            assert_eq!(make["recover"], json!({"turn":writer}));
            assert_eq!(make["user"]["turn"], v["turn_id"]);
            assert_eq!(make["create"]["kind"], "implement");
        }
        // An older bridge names no writer, and the end is none.
        let mut older = v.clone();
        older["owed"].as_object_mut().unwrap().remove("writer");
        let make = Job::parse(&older).unwrap().make();
        assert!(make.get("recover").is_none(), "{make}");
        let none = Job::parse(&example("assign")).unwrap().make();
        assert!(none.get("recover").is_none(), "{none}");

        for writer in [
            v["owed"]["turn"].clone(),
            v["turn_id"].clone(),
            json!(""),
            Value::Null,
        ] {
            let mut bad = v.clone();
            bad["owed"]["writer"] = writer.clone();
            assert!(Job::parse(&bad).is_err(), "{writer}");
        }
        // Also an end whose id has the form of a turn's.
        let mut same = v;
        same["owed"]["turn"] = writer;
        assert!(Job::parse(&same).is_err());
    }

    #[test]
    fn a_worker_needs_its_number_and_model_and_a_new_session_needs_its_thread() {
        let v = example("assign");
        assert!(Job::parse(&v).is_ok());
        for field in ["number", "runtime", "family", "model", "account"] {
            let mut bad = v.clone();
            bad["binding"].as_object_mut().unwrap().remove(field);
            assert!(Job::parse(&bad).is_err(), "{field}");
        }
        let mut bad = v.clone();
        bad["binding"] = json!({"number":1,"host":"host-a"});
        assert!(Job::parse(&bad).is_err());
        let mut resume = v;
        resume.as_object_mut().unwrap().remove("thread");
        assert!(Job::parse(&resume).is_err());
        resume["binding"]["session"] = "continued".into();
        assert!(Job::parse(&resume).is_ok());
        assert!(Job::parse(&example("round-end-alone")).is_ok());
    }

    #[test]
    fn a_reopened_tasks_life_goes_to_tree_make_and_a_first_life_names_none() {
        let mut v = example("assign");
        let first = Job::parse(&v).unwrap().make();
        assert!(first.get("life").is_none());
        v["life"] = json!(118204);
        let mut make = Job::parse(&v).unwrap().make();
        assert_eq!(make["life"], 118204);
        make.as_object_mut().unwrap().remove("life");
        assert_eq!(make, first);
        for life in [json!(0), json!(-1), json!("118204"), Value::Null] {
            let mut bad = v.clone();
            bad["life"] = life.clone();
            assert!(Job::parse(&bad).is_err(), "{life}");
        }
    }

    #[test]
    fn a_mend_request_comes_alone_for_an_implementor() {
        for name in [
            "mend-wrong-branch-ready",
            "mend-work-does-not-contain-branch",
        ] {
            let v =
                contract(&format!("roles/cmd.roles.turn.v5.examples/ok/{name}.json"))["request"]
                    .take();
            assert!(Job::parse(&v).unwrap().mend.is_some(), "{name}");
        }
        for name in ["mend-with-notes", "mend-without-refusal"] {
            let v =
                contract(&format!("roles/cmd.roles.turn.v5.examples/bad/{name}.json"))["request"]
                    .take();
            assert!(Job::parse(&v).is_err(), "{name}");
        }
        let v =
            contract("roles/cmd.roles.turn.v5.examples/ok/mend-wrong-branch-ready.json")["request"]
                .take();
        for (key, value) in [
            ("owed", json!({"turn":"evt-1"})),
            ("override", example("ready-override")["override"].clone()),
            ("probe", json!({"expect":"n-1"})),
        ] {
            let mut bad = v.clone();
            bad[key] = value;
            assert!(Job::parse(&bad).is_err(), "{key}");
        }
    }

    #[test]
    fn an_override_is_of_the_implementors_own_task_and_comes_alone() {
        let v = example("ready-override");
        assert!(Job::parse(&v).unwrap().ready.is_some());
        for (key, value) in [
            ("request", json!("two words")),
            ("way", json!("drop")),
            ("repo", json!("other")),
            ("issue", json!(25)),
            ("head", json!("fa52335")),
            ("head", Value::Null),
        ] {
            let mut bad = v.clone();
            bad["override"][key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{key} {value}");
        }
        for (key, value) in [
            ("owed", json!({"turn":"evt-1"})),
            ("notes", example("assign")["notes"].clone()),
            ("probe", json!({})),
        ] {
            let mut bad = v.clone();
            bad[key] = value;
            assert!(Job::parse(&bad).is_err(), "{key}");
        }
        let mut pins = example("pin-worker");
        pins.as_object_mut().unwrap().remove("notes");
        pins["override"] = v["override"].clone();
        pins["override"]["repo"] = pins["seat"]["repo"].clone();
        pins["override"]["issue"] = pins["seat"]["issue"].clone();
        assert!(Job::parse(&pins).is_err());
    }

    #[test]
    fn a_pin_updater_has_its_host_alone_and_takes_pins_alone() {
        let v = example("pin-worker");
        let j = Job::parse(&v).unwrap();
        assert!(j.pins.len() == 1 && !j.takes_main("") && j.pass().is_none());
        for key in crate::pin::REFUSED_BINDING {
            let mut bad = v.clone();
            bad["binding"][key] = json!("claude");
            assert!(Job::parse(&bad).is_err(), "{key}");
        }
        for (path, value) in [
            ("/seat/role", json!("impl")),
            ("/role", json!("implementor")),
            ("/target/issue", json!(14)),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/about/issue", json!(14)),
            ("/notes/0/note/body/want", json!([])),
        ] {
            let mut bad = v.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(Job::parse(&bad).is_err(), "{path}");
        }
        // No other worker takes a pin.
        let mut other = example("assign");
        other["notes"][0]["note"]["env"]["kind"] = "note.pin".into();
        assert!(Job::parse(&other).is_err());
        // Two are taken in the order that they were sent.
        let mut two = v.clone();
        let mut late = v["notes"][0].clone();
        late["seq"] = json!(116300);
        late["note"]["body"]["want"][0]["path"] = json!("vendor/late");
        two["notes"].as_array_mut().unwrap().insert(0, late);
        let pins = Job::parse(&two).unwrap().pins;
        let paths: Vec<_> = pins.iter().flat_map(|p| p.paths()).collect();
        assert_eq!(paths, ["vendor/demo", "vendor/late"]);
        // Its debt alone is a turn, as an implementor's is.
        let mut alone = v;
        alone.as_object_mut().unwrap().remove("notes");
        alone["owed"] = json!({"turn":"evt-1"});
        assert!(Job::parse(&alone).unwrap().pins.is_empty());
    }

    #[test]
    fn only_the_coordinator_or_a_bridge_can_send_a_conflict_at_this_head() {
        let mut v = example("assign");
        v["notes"][0]["note"] = contract("roles/note.sendback.v1.examples/ok/conflict.json");
        let about = v["notes"][0]["note"]["env"]["about"].clone();
        v["seat"]["repo"] = about["repo"].clone();
        v["seat"]["issue"] = about["issue"].clone();
        v["target"]["repo"] = about["repo"].clone();
        v["target"]["issue"] = about["issue"].clone();
        let head = about["head"].as_str().unwrap();
        let stale = |v: &Value, head: &str| Job::parse(v).unwrap().stale_conflict(head);
        for sender in ["coordinator", "bridge.host-a"] {
            v["notes"][0]["note"]["env"]["sender"] = json!(sender);
            assert_eq!(stale(&v, head), None);
            let moved = "b".repeat(40);
            let why = stale(&v, &moved).unwrap();
            assert!(why.contains(head) && why.contains(&moved), "{why}");
        }
        for (path, part) in [
            ("/sender", "not from the coordinator"),
            ("/about/repo", "does not name this task"),
            ("/about/issue", "does not name this task"),
            ("/about/head", "names no head"),
        ] {
            let mut bad = v.clone();
            let env = &mut bad["notes"][0]["note"]["env"];
            let (parent, key) = path.rsplit_once('/').unwrap();
            let of = env.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            if key == "sender" {
                of.insert(key.into(), json!("bridge.host-a.extra"));
            } else {
                of.remove(key);
            }
            let why = stale(&bad, head).unwrap();
            assert!(why.contains(part), "{path}: {why}");
        }
    }

    #[test]
    fn only_a_turn_that_begins_or_repairs_the_work_takes_main() {
        let head = "b".repeat(40);
        let takes = |v: &Value| Job::parse(v).unwrap().takes_main(&head);
        assert!(takes(&example("assign")));
        assert!(!takes(&example("round-end-alone")));
        let mut failed = example("matched-build-failure");
        crate::service::sent(&mut failed["notes"][0]["note"]);
        assert!(takes(&failed));
        let mut news = failed.clone();
        news["notes"][0].as_object_mut().unwrap().remove("matched");
        assert!(!takes(&news));
        let mut debug = failed;
        debug["notes"][0]["matched"]["purpose"] = "custom".into();
        debug["notes"][0]["note"]["body"]["purpose"] = "custom".into();
        assert!(!takes(&debug));
        let mut note = example("assign");
        note["notes"][0]["note"]["env"]["kind"] = "note.said".into();
        assert!(!takes(&note));
        note["notes"][0]["note"]["env"]["kind"] = "note.sendback".into();
        assert!(takes(&note));
        note["notes"][0]["note"]["env"]["about"]["head"] = json!(head);
        assert!(takes(&note));
        // The branch has left the head that the note is of.
        let mut left = note.clone();
        left["notes"][0]["note"]["env"]["about"]["head"] = "c".repeat(40).into();
        assert!(!takes(&left));
        // Another note of the turn that is of the present head still takes it.
        let mut both = left;
        let mut second = note["notes"][0].clone();
        second["seq"] = json!(second["seq"].as_u64().unwrap() + 1);
        second["note"]["env"]["id"] = "note-0008-7c1e".into();
        both["notes"].as_array_mut().unwrap().push(second);
        assert!(takes(&both));
        note["notes"][0]["note"]["body"]["conflict"] = json!({"base":"a".repeat(40)});
        assert!(!takes(&note));
    }

    #[test]
    fn binding_runtime_comes_from_the_vendors_table() {
        let vendors = hgl_ai_kit::adaptor::frame::vendors();
        assert!(!vendors.is_empty());
        for row in vendors {
            let mut v = example("assign");
            v["binding"]["runtime"] = json!(row.runtime);
            assert!(Job::parse(&v).is_ok(), "{}", row.runtime);
        }
        for bad in ["", "unknown", "Claude", "gpt"] {
            let mut v = example("assign");
            v["binding"]["runtime"] = json!(bad);
            assert!(Job::parse(&v).is_err(), "{bad}");
        }
        for bad_index in [json!(-1), json!("0")] {
            let mut v = example("assign");
            v["binding"]["index"] = bad_index.clone();
            assert!(Job::parse(&v).is_err(), "{bad_index}");
        }
    }
}

//! A failed event can narrow a train only with the exact work behind it.
//! Never interpret the text of a log or a refusal as a work identifier.
use super::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TrainFailure {
    /// Of a unit train. A train of the whole repository has one target: [Self::unit].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub platform: String,
    pub request: String,
    pub build: String,
    build_revision: u64,
    run: Option<(String, u64)>,
}

impl std::fmt::Display for TrainFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(unit) = &self.unit {
            write!(f, "{unit} ")?;
        }
        match &self.run {
            Some((run, _)) => write!(
                f,
                "{}: tests failed: {run} (build {})",
                self.platform, self.build
            ),
            None => write!(f, "{}: build failed: {}", self.platform, self.build),
        }
    }
}
impl std::error::Error for TrainFailure {}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn cut(text: &str, room: usize) -> String {
    let mut line = standing::line(text);
    line.truncate(room);
    line
}

/// Give each row its share of the remaining line, passing unused space on.
fn share<T>(items: &[T], room: usize, render: impl Fn(&T, usize) -> String) -> String {
    let mut out = String::new();
    let mut spare = room.saturating_sub(items.len().saturating_sub(1) * 2);
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str("; ");
        }
        let part = render(item, spare / (items.len() - i));
        spare -= part.len();
        out.push_str(&part);
    }
    out.truncate(room);
    out
}

fn describe(record: &Value, step: &Value, room: usize) -> String {
    let of = |row: &&Value| row["step"] == step["name"];
    let name = step["name"].as_str().unwrap_or_default();
    let mut head = cut(&format!("step {name}: "), room);
    let room = room - head.len();
    let tests = rows(&record["tests"]["failures"])
        .filter(of)
        .map(|t| (t, "name"));
    let errors = rows(&record["errors"]).filter(of).map(|e| (e, "file"));
    let details: Vec<_> = tests.chain(errors).collect();
    if details.is_empty() {
        head.push_str(&cut(step["reason"].as_str().unwrap_or_default(), room));
    } else {
        head.push_str(&share(&details, room, |(row, key), room| {
            let label = row[*key].as_str().unwrap_or_default();
            let message = row["message"].as_str().unwrap_or_default();
            let prefix = if label.is_empty() {
                String::new()
            } else {
                format!("{label}: ")
            };
            if *key == "name" {
                reasons(&prefix, message, room)
            } else {
                cut(&format!("{prefix}{message}"), room)
            }
        }));
    }
    head
}

/// The tester flattens the blocks into lines, with only the total in the footer
/// (#7234). Recognize starts in the saved text and use the footer for the count.
fn reasons(prefix: &str, message: &str, room: usize) -> String {
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:thread '.*' .*panicked at |assertion (?:failed|`)|",
            r"FAILED[ :]|error(?:\[[^\]]+\])?: |CMake Error|E   |",
            r"[\w.]*(?:Error|Exception)(?:: |$)|",
            r"\S.*(?:\.hgl:\d+:\d+: |: (?:fatal )?error(?: [A-Z]+\d+)?: |",
            r"undefined reference to |: FAILED:|(?:FATAL )?ERROR: ))"
        ))
        .expect("reason starts")
    });
    let count = message
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("[reasons "))
        .and_then(|line| line.split_once(','))
        .and_then(|(n, _)| n.parse::<usize>().ok());
    let mut blocks = Vec::<String>::new();
    let mut panic_line = false;
    let mut raised = false;
    for line in message.lines() {
        if line == "[the last lines]"
            || line.starts_with("[reasons ")
            || line.starts_with("[no reason found;")
        {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let continued =
            (panic_line && line.starts_with("assertion ")) || (raised && line.starts_with("E   "));
        if blocks.is_empty() || (!continued && START.is_match(line)) {
            blocks.push(String::new());
        }
        panic_line = line.starts_with("thread ") && line.contains("panicked at ");
        raised = line.starts_with("E   ");
        let block = blocks.last_mut().unwrap();
        if !block.is_empty() {
            block.push(' ');
        }
        block.push_str(line);
    }
    let more = count.unwrap_or(blocks.len()).saturating_sub(2);
    let suffix = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    if suffix.len() >= room {
        return cut(prefix, room);
    }
    let mut text = cut(prefix, room.saturating_sub(suffix.len()));
    let room = room.saturating_sub(text.len() + suffix.len());
    text.push_str(&share(
        &blocks[..blocks.len().min(2)],
        room,
        |block, room| cut(block, room),
    ));
    text.push_str(&suffix);
    text
}

impl Gate<'_> {
    /// `unit`: whether the failure is to name it, as one of several targets.
    pub(super) async fn failure(
        &self,
        hub: &dyn Hub,
        platform: &str,
        request: &Draft,
        built: &Value,
        verdict: Option<&Value>,
        unit: bool,
    ) -> Result<TrainFailure> {
        let id = built["id"].as_str().context("missing build id")?;
        let build = hub
            .doc_get(&format!("{BUILD}.{id}"))
            .await?
            .context("missing train build")?;
        let b = &build.value;
        let req = &b["asked"]["request"];
        let job = request.id.as_ref().context("missing request id")?;
        let exact = |row: &Value| {
            row["repo"] == self.ask.repo
                && row["head"] == self.staged.merge
                && row["base_sha"] == self.staged.main
                && row["tree"] == self.staged.tree
                && row["unit"] == self.unit
                && row["purpose"] == "gate"
                && stated(row) == platform
        };
        ensure!(
            exact(built)
                && exact(b)
                && b["id"] == id
                && b["status"] == built["status"]
                && match self.unit {
                    REPOSITORY => b["compared"] == self.staged.main,
                    _ => b["compared"].is_null(),
                }
                && req["env"]["id"] == *job
                && req["env"]["sender"] == "lander"
                && req["env"]["kind"] == "req.builder.run"
                && req["body"] == request.body
                && b["replaced"].is_null(),
            "failed work does not match the train build"
        );
        let run = if let Some(v) = verdict {
            let run = v["id"].as_str().context("missing run id")?;
            let doc = hub
                .doc_get(&format!("{RUN}.{run}"))
                .await?
                .context("missing train run")?;
            let r = &doc.value;
            ensure!(
                b["status"] == "pass"
                    && exact(v)
                    && v["word"] == "fail"
                    && exact(r)
                    && r["id"] == run
                    && r["status"] == "fail"
                    && r["kind"] == "release"
                    && r["build"] == id
                    && r["recipe_rev"] == self.test_recipe
                    && r["asked"]["event"]["kind"] == "evt.builder.built"
                    && r["asked"]["event"]["build"] == id
                    && r["asked"]["request"].is_null()
                    && r["replaced"].is_null()
                    && r["replaces"].is_null()
                    && (r["retry_of"].is_null() || r["automatic_retry"] == true),
                "failed work does not match the train tests"
            );
            Some((run.to_owned(), doc.revision.0))
        } else {
            ensure!(b["status"] == "fail", "train build did not fail");
            None
        };
        Ok(TrainFailure {
            unit: unit.then(|| self.unit.to_owned()),
            platform: platform.to_owned(),
            request: job.clone(),
            build: id.to_owned(),
            build_revision: build.revision.0,
            run,
        })
    }
}

impl TrainFailure {
    pub(crate) fn kept(
        job: &crate::ahead::Job,
        build: &hgl_ai_kit::Doc,
        run: Option<&hgl_ai_kit::Doc>,
        units: bool,
    ) -> Self {
        Self {
            unit: units.then(|| job.body["unit"].as_str().unwrap_or_default().to_owned()),
            platform: crate::builds::platform(&job.body),
            request: job.id.clone(),
            build: job.build().into(),
            build_revision: build.revision.0,
            run: run.map(|r| {
                (
                    r.value["id"].as_str().unwrap_or_default().to_owned(),
                    r.revision.0,
                )
            }),
        }
    }

    /// The target that failed.
    pub(crate) fn unit(&self) -> &str {
        self.unit.as_deref().unwrap_or(REPOSITORY)
    }

    pub(crate) fn failed_id(&self) -> &str {
        self.run.as_ref().map_or(&self.build, |(id, _)| id)
    }

    /// The bridge can read only its own task's log. The train request may be
    /// for a different member. Use the record the log reader checks (#4334).
    fn command(&self, record: &Value, ask: &LandAsk) -> String {
        let about = &record["asked"]["request"]["env"]["about"];
        let (kind, issue) = if self.run.is_some() {
            let about = if record["about"].is_null() {
                about
            } else {
                &record["about"]
            };
            ("test", about["issue"].as_u64())
        } else {
            (
                "build",
                about["issue"].as_u64().or_else(|| about["pr"].as_u64()),
            )
        };
        if record["repo"] == ask.repo && issue == Some(ask.task()) && ask.task() > 0 {
            format!(". hgl-ai {kind} log {}", self.failed_id())
        } else {
            String::new()
        }
    }

    pub(crate) fn told(&self, record: &Value, ask: &LandAsk, room: usize) -> String {
        let mut why = standing::line(&format!("{self}: "));
        let mut command = self.command(record, ask);
        if why.len() + command.len() >= room {
            command.clear();
        }
        let available = room.saturating_sub(why.len() + command.len());
        let steps: Vec<_> = rows(&record["steps"])
            .filter(|step| step["status"] == "fail")
            .collect();
        if steps.is_empty() {
            let reason = record["reason"].as_str().filter(|s| !s.is_empty());
            why.push_str(&cut(reason.unwrap_or("no step is named"), available));
        } else {
            why.push_str(&share(&steps, available, |step, room| {
                describe(record, step, room)
            }));
        }
        why.push_str(&command);
        why.truncate(room);
        why
    }

    /// Recheck the failed upper bound even after a passing probe.
    pub(crate) async fn evidence(&self, hub: &dyn Hub) -> Result<Value> {
        let build = hub
            .doc_get(&format!("{BUILD}.{}", self.build))
            .await?
            .context("lost failed train build")?;
        ensure!(
            build.revision.0 == self.build_revision
                && !any_replaced(&records(hub, BUILD, &self.build).await?),
            "train build changed during isolation"
        );
        if let Some((run, revision)) = &self.run {
            let doc = hub
                .doc_get(&format!("{RUN}.{run}"))
                .await?
                .context("lost failed train run")?;
            ensure!(
                doc.revision.0 == *revision && !run_replaced(hub, run).await?,
                "train run changed during isolation"
            );
            Ok(doc.value)
        } else {
            Ok(build.value)
        }
    }
}

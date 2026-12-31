//! A failed event can narrow a train only with the exact work behind it.
//! Never interpret the text of a log or a refusal as a work identifier.
use super::*;
use serde::{Deserialize, Serialize};

mod reason;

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
    let tests = rows(&record["tests"]["failures"])
        .filter(of)
        .map(|t| (t, "name"));
    let errors = rows(&record["errors"]).filter(of).map(|e| (e, "file"));
    let details: Vec<_> = tests.chain(errors).collect();
    if details.is_empty() {
        return cut(step["reason"].as_str().unwrap_or_default(), room);
    }
    share(&details, room, |(row, key), room| {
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
    })
}

fn reasons(prefix: &str, message: &str, room: usize) -> String {
    let (blocks, total) = reason::blocks(message);
    // Count only blocks with space for text. Reserve the count before the label.
    for shown in (0..=blocks.len()).rev() {
        let more = total.saturating_sub(shown);
        let suffix = if more == 0 {
            String::new()
        } else {
            format!(" (+{more} more)")
        };
        let need = suffix.len() + shown + 2 * shown.saturating_sub(1);
        if need > room {
            continue;
        }
        // A long test name should leave room for the reason itself.
        let mut text = cut(prefix, (room - need).min(room / 2));
        let available = room - text.len() - suffix.len();
        match &blocks[..shown] {
            [first, second] => {
                // Reserve the second block's share, returning any unused space
                // to the first before cutting it.
                let space = available - 2;
                let reserved = second.len().min(space / 2);
                let first = cut(first, space - reserved);
                text.push_str(&first);
                text.push_str("; ");
                text.push_str(&cut(second, space - first.len()));
            }
            [first] => text.push_str(&cut(first, available)),
            _ => {}
        }
        text.push_str(&suffix);
        return text;
    }
    String::new()
}

struct Step<'a> {
    head: String,
    record: &'a Value,
    step: Option<&'a Value>,
    command: String,
}

impl Step<'_> {
    fn detail(&self, room: usize) -> String {
        match self.step {
            Some(step) => describe(self.record, step, room),
            None => {
                let reason = self.record["reason"].as_str().filter(|s| !s.is_empty());
                cut(reason.unwrap_or("no step is named"), room)
            }
        }
    }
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

    /// Reserve the identifiers of every failure before sharing the rest of the
    /// refusal between steps. A short explanation leaves more for the next one.
    pub(crate) fn told(records: &[(&Self, Value)], ask: &LandAsk, context: &str) -> String {
        let mut steps = Vec::new();
        for (index, (failure, record)) in records.iter().enumerate() {
            let mut head = format!("{failure}: ");
            let mut failed = rows(&record["steps"])
                .filter(|step| step["status"] == "fail")
                .peekable();
            if failed.peek().is_none() {
                steps.push(Step {
                    head,
                    record,
                    step: None,
                    command: String::new(),
                });
            } else {
                for step in failed {
                    let name = step["name"].as_str().unwrap_or_default();
                    steps.push(Step {
                        head: standing::line(&format!("{head}step {name}: ")),
                        record,
                        step: Some(step),
                        command: String::new(),
                    });
                    head = "; ".into();
                }
            }
            let last = steps.last_mut().unwrap();
            last.command = failure.command(record, ask);
            if index + 1 < records.len() {
                last.command.push_str(". ");
            }
        }
        let required: usize = steps.iter().map(|s| s.head.len() + s.command.len()).sum();
        let mut why = String::new();
        if context.len() + required <= standing::LINE {
            why.push_str(context);
        }
        let mut spare = standing::LINE.saturating_sub(required + why.len());
        for (i, step) in steps.iter().enumerate() {
            why.push_str(&step.head);
            let detail = step.detail(spare / (steps.len() - i));
            spare -= detail.len();
            why.push_str(&detail);
            why.push_str(&step.command);
        }
        standing::line(&why)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parser_lead_is_separate_from_the_two_comparisons() {
        let message = "parser lead\n  left: 1\n right: 2\n  left: 3\n right: 4\n\
                       error: later\n[reasons 3, shown 3; output: LOG]";
        assert_eq!(
            reasons("case: ", message, 100),
            "case:   left: 1  right: 2;   left: 3  right: 4 (+1 more)"
        );
        let panic = "thread 'a' panicked at a.rs:1:1:\nassertion failed: a\n\
                     left: 1\n right: 2\nerror: b\nerror: c\n[reasons 3, shown 3; output: LOG]";
        let shown = reasons("", panic, 100);
        assert!(shown.ends_with("right: 2; error: b (+1 more)"), "{shown}");
    }

    #[test]
    fn the_count_uses_the_blocks_that_fit_and_the_blocks_saved() {
        let message = "error: a\nerror: b\n[reasons 5, shown 2; output: LOG]";
        let short = reasons(&"long".repeat(100), message, 11);
        assert!(short.ends_with("e (+4 more)"), "{short}");
        let saved = "error: a\n[reasons 5, shown at most 1; output: LOG]";
        assert_eq!(reasons("case: ", saved, 100), "case: error: a (+4 more)");
    }
}

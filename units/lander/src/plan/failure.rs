//! A failed event can narrow a train only with the exact work behind it.
//! Never interpret the text of a log or a refusal as a work identifier.
use super::*;
use serde::{Deserialize, Serialize};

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
        if let Some(reason) = step["reason"].as_str().filter(|s| !s.trim().is_empty()) {
            return cut(reason, room);
        }
        if let Some(code) = step["exit"].as_i64() {
            return cut(&format!("exit code {code}"), room);
        }
        return cut("no reason or exit code recorded", room);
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

/// The tester counts masked lines after shortening (#7601). Only the footer
/// distinguishes a parser lead from the first line of a report.
fn selected(message: &str) -> Option<(usize, Vec<String>)> {
    let mut lines = message.split('\n');
    let footer = lines.next_back()?;
    let (total, layout) = footer.strip_prefix("[reasons ")?.split_once(", shown ")?;
    let (shown, layout) = layout.split_once("; parser ")?;
    let (parser, sizes) = layout.split_once("; block lines ")?;
    let sizes = sizes.split_once(';')?.0;
    let total = total.parse::<usize>().ok()?;
    let shown = shown.parse::<usize>().ok()?;
    if shown > total || !matches!(parser, "0" | "1") {
        return None;
    }
    if parser == "1" {
        lines.next()?;
    }
    let mut blocks = Vec::new();
    let mut count = 0;
    let sizes = if sizes == "-" { "" } else { sizes };
    for size in sizes.split_terminator(',') {
        let n = size.parse::<usize>().ok()?;
        if n == 0 {
            return None;
        }
        let mut block = Vec::new();
        for _ in 0..n {
            let line = lines.next()?.trim();
            if count < 2 && !line.is_empty() {
                block.push(line);
            }
        }
        if !block.is_empty() {
            let visible = standing::line(&block.join(" "));
            if !visible.trim().is_empty() {
                blocks.push(visible.trim().to_owned());
            }
        }
        count += 1;
    }
    if count != shown || lines.next().is_some_and(|line| line != "[the last lines]") {
        return None;
    }
    Some((total, blocks))
}

/// Reserve the omission count before the test label. Each shown block must
/// have room for visible text and a short second block leaves room for the first.
fn render_blocks(prefix: &str, total: usize, blocks: &[String], room: usize) -> String {
    for shown in (0..=blocks.len()).rev() {
        let omitted = total - shown;
        let suffix = if omitted > 0 {
            format!("(+{omitted} more)")
        } else {
            String::new()
        };
        let separator = usize::from(shown > 0 && omitted > 0);
        let minimum = suffix.len() + separator + shown + 2 * shown.saturating_sub(1);
        if minimum > room {
            continue;
        }
        let mut text = cut(prefix, (room - minimum).min(room / 2));
        let space = room - text.len() - suffix.len() - separator;
        match &blocks[..shown] {
            [first, second] => {
                let space = space - 2;
                let reserved = second.len().min(space / 2);
                let first = cut(first, space - reserved);
                text.push_str(&first);
                text.push_str("; ");
                text.push_str(&cut(second, space - first.len()));
            }
            [first] => text.push_str(&cut(first, space)),
            _ => {}
        }
        if separator > 0 {
            text.push(' ');
        }
        text.push_str(&suffix);
        return text;
    }
    String::new()
}

fn reasons(prefix: &str, message: &str, room: usize) -> String {
    if let Some((total, blocks)) = selected(message) {
        return render_blocks(prefix, total, &blocks, room);
    }
    // Older records have only a flattened excerpt and the total.
    let excerpt = message
        .lines()
        .take_while(|line| {
            *line != "[the last lines]"
                && !line.starts_with("[reasons ")
                && !line.starts_with("[no reason found;")
        })
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let counts = message
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("[reasons "))
        .and_then(|line| line.split_once(", shown "))
        .and_then(|(n, shown)| Some((n.parse::<usize>().ok()?, shown.split_once(';')?.0)));
    let suffix = match counts {
        Some((n, "1" | "at most 1")) if n > 1 && !excerpt.is_empty() => {
            format!(" (+{} more)", n - 1)
        }
        Some((n, _)) if n > 1 => format!(" ({n} reasons)"),
        _ => String::new(),
    };
    let space = room.saturating_sub(suffix.len());
    if space == 0 {
        return String::new();
    }
    let mut text = cut(prefix, space / 2);
    text.push_str(&cut(&excerpt, space - text.len()));
    text.push_str(&suffix);
    text
}

struct Step<'a> {
    head: String,
    name: String,
    record: &'a Value,
    step: Option<&'a Value>,
    command: String,
}

impl Step<'_> {
    fn required(&self) -> usize {
        self.head.len() + self.name.len() + self.command.len()
    }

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
            format!("`hgl-ai {kind} log {}`", self.failed_id())
        } else {
            String::new()
        }
    }

    /// A compact heading uses the command itself as the identifier. Keep it
    /// separate from the step names so overflow can drop a name on its own.
    fn steps<'a>(records: &'a [(&Self, Value)], ask: &LandAsk, compact: bool) -> Vec<Step<'a>> {
        let mut steps = Vec::new();
        for (index, (failure, record)) in records.iter().enumerate() {
            let command = failure.command(record, ask);
            let mut head = if compact {
                let id = if command.is_empty() {
                    failure.failed_id()
                } else {
                    &command
                };
                let target = failure.unit.as_deref().unwrap_or_default();
                format!("{target} {} {id}: ", failure.platform)
                    .trim_start()
                    .to_owned()
            } else {
                format!("{failure}: ")
            };
            let mut failed = rows(&record["steps"])
                .filter(|step| step["status"] == "fail")
                .peekable();
            if failed.peek().is_none() {
                steps.push(Step {
                    head,
                    name: String::new(),
                    record,
                    step: None,
                    command: String::new(),
                });
            } else {
                for step in failed {
                    let name = step["name"].as_str().unwrap_or_default();
                    let label = if compact { "" } else { "step " };
                    steps.push(Step {
                        head,
                        name: format!("{label}{name}: "),
                        record,
                        step: Some(step),
                        command: String::new(),
                    });
                    head = "; ".into();
                }
            }
            let last = steps.last_mut().unwrap();
            if !compact && !command.is_empty() {
                last.command = format!(". {command}");
            }
            if index + 1 < records.len() {
                last.command.push_str(". ");
            }
        }
        steps
    }

    /// Reserve the identifiers of every failure before sharing the rest of the
    /// refusal between steps. A short explanation leaves more for the next one.
    pub(crate) fn told(records: &[(&Self, Value)], ask: &LandAsk, context: &str) -> String {
        let mut steps = Self::steps(records, ask, false);
        let mut required: usize = steps.iter().map(Step::required).sum();
        if required > standing::LINE {
            steps = Self::steps(records, ask, true);
            required = steps.iter().map(Step::required).sum();
        }
        if required > standing::LINE {
            return Self::overflow(&steps);
        }
        let mut why = String::new();
        if context.len() + required <= standing::LINE {
            why.push_str(context);
        }
        let room = standing::LINE - required - why.len();
        // A short diagnostic later in the line can leave enough space for
        // every reason. Only divide the room when the full set won't fit.
        let mut details: Vec<_> = steps.iter().map(|step| step.detail(room)).collect();
        if details.iter().map(String::len).sum::<usize>() > room {
            let mut spare = room;
            for (i, (step, detail)) in steps.iter().zip(&mut details).enumerate() {
                let share = spare / (steps.len() - i);
                if detail.len() > share {
                    *detail = step.detail(share);
                }
                spare -= detail.len();
            }
        }
        for (step, detail) in steps.iter().zip(details) {
            why.push_str(&step.head);
            why.push_str(&step.name);
            why.push_str(&detail);
            why.push_str(&step.command);
        }
        standing::line(&why)
    }

    /// Reserve whole headings before spending any room on names. A run that
    /// loses its heading must lose its names too.
    fn overflow(steps: &[Step<'_>]) -> String {
        const OMITTED: &str = " [more failures omitted]";
        let mut spare = standing::LINE - OMITTED.len();
        let mut runs = Vec::new();
        for run in steps.chunk_by(|_, next| next.head == "; ") {
            let head = run[0].head.trim_end();
            let cost = head.len() + usize::from(!runs.is_empty());
            if cost <= spare {
                spare -= cost;
                runs.push((head, run));
            }
        }
        let mut line = String::new();
        for (head, run) in runs {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(head);
            for step in run {
                let name = step.name.trim_end_matches(": ");
                let cost = 1 + name.len();
                if !name.is_empty() && cost <= spare {
                    spare -= cost;
                    line.push(' ');
                    line.push_str(name);
                }
            }
        }
        line.push_str(OMITTED);
        standing::line(&line)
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
    fn the_footer_distinguishes_a_parser_lead_from_a_report_reason() {
        for report in ["it is\nerror: so", "m\nerror: e"] {
            let message =
                format!("{report}\n[reasons 2, shown 2; parser 0; block lines 1,1; output: LOG]");
            assert_eq!(
                reasons("case: ", &message, 100),
                format!("case: {}", report.replace('\n', "; "))
            );
            let lead = format!("why\n{}", message.replace("parser 0", "parser 1"));
            assert_eq!(
                reasons("case: ", &lead, 100),
                reasons("case: ", &message, 100)
            );
        }
        let message = "parser lead\n  left: 1\n right: 2\n  left: 3\n right: 4\n\
                       error: later\n[reasons 3, shown 3; parser 1; block lines 2,2,1; output: LOG]";
        assert_eq!(
            reasons("case: ", message, 100),
            "case: left: 1 right: 2; left: 3 right: 4 (+1 more)"
        );
        let panic = "thread 'a' panicked at a.rs:1:1:\nassertion failed: a\n\
                     left: 1\n right: 2\nerror: b\nerror: c\n[reasons 3, shown 3; parser 0; block lines 4,1,1; output: LOG]";
        let shown = reasons("", panic, 100);
        assert!(shown.ends_with("right: 2; error: b (+1 more)"), "{shown}");
    }

    #[test]
    fn the_count_uses_visible_blocks_after_shortening_and_cutting() {
        let message = "  left: 1\n right: 2\n  left: 3\n right: 4\n[reasons 2, shown 2; parser 0; block lines 2,2; output: LOG]";
        assert_eq!(reasons("", message, 4), "l; l");
        let short = "why\nit is\n[reasons 5, shown 1; parser 1; block lines 1; output: LOG]";
        assert_eq!(reasons("case: ", short, 100), "case: it is (+4 more)");
        let empty = "why\n[reasons 5, shown 0; parser 1; block lines -; output: LOG]";
        assert_eq!(reasons("case: ", empty, 100), "case: (+5 more)");
        let saved =
            "error: a\nerror: b\n[reasons 5, shown 2; parser 0; block lines 1,1; output: LOG]";
        assert!(reasons(&"long".repeat(100), saved, 11).ends_with("e (+4 more)"));
        let blank = "  \nerror: b\n[reasons 2, shown 2; parser 0; block lines 1,1; output: LOG]";
        assert_eq!(reasons("", blank, 100), "error: b (+1 more)");
    }

    #[test]
    fn flattened_reports_keep_their_first_line_and_the_testers_count() {
        for report in ["it is\nerror: so", "m\nerror: e"] {
            let message = format!("{report}\n[reasons 2, shown 2; output: LOG]");
            let expected = format!("case: {} (2 reasons)", report.replace('\n', " "));
            assert_eq!(reasons("case: ", &message, 100), expected);
        }
        let message = "parser lead\n  left: 1\n right: 2\n  left: 3\n right: 4\n\
                       error: later\n[reasons 3, shown 3; output: LOG]";
        assert_eq!(
            reasons("case: ", message, 100),
            "case: parser lead left: 1 right: 2 left: 3 right: 4 error: later (3 reasons)"
        );
        let panic = "thread 'a' panicked at a.rs:1:1:\nassertion failed: a\n\
                     left: 1\n right: 2\nerror: b\nerror: c\n[reasons 3, shown 3; output: LOG]";
        let shown = reasons("", panic, 100);
        assert!(
            shown.ends_with("right: 2 error: b error: c (3 reasons)"),
            "{shown}"
        );
    }

    #[test]
    fn a_shortened_message_keeps_its_total_and_indentation_uses_no_room() {
        let message =
            "  left: 1\n right: 2\n  left: 3\n right: 4\n[reasons 2, shown 2; output: LOG]";
        assert_eq!(reasons("", message, 4), "");
        assert_eq!(reasons("", message, 16), "left (2 reasons)");
        let saved = "error: a\n[reasons 5, shown at most 1; output: LOG]";
        assert_eq!(reasons("case: ", saved, 100), "case: error: a (+4 more)");
    }
}

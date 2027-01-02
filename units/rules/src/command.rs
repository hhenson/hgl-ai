//! Commands read the public document and its archive. All edits go through
//! req.rules.set with the caller's hub identity.
use crate::{edit, flow, hold, store, view, waiver, ways};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, builder::NonEmptyStringValueParser};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State, Time,
    command::{Done, NotReady, Usage},
};
use serde_json::{Value, json};
use std::num::NonZeroUsize;

#[derive(Parser)]
enum Group {
    #[command(subcommand)]
    Rules(Cmd),
    #[command(subcommand)]
    Hold(hold::Cmd),
}

#[derive(Subcommand)]
enum Cmd {
    Show {
        /// Only this section, as lines. Without it, the whole document.
        section: Option<Section>,
        #[arg(long)]
        revision: Option<u64>,
    },
    Diff {
        /// Starting revision.
        from: u64,
        /// Target revision. Defaults to the current live revision.
        to: Option<u64>,
    },
    /// List the changes, oldest first, one line each.
    Log(LogFilter),
    Set {
        key: String,
        value: String,
        #[command(flatten)]
        meta: Meta,
    },
    Revert {
        revision: u64,
        #[command(flatten)]
        meta: Meta,
    },
}

#[derive(clap::Args)]
struct LogFilter {
    /// At most the newest N matching changes.
    #[arg(long, value_name = "N")]
    limit: Option<NonZeroUsize>,
    /// Only changes of this key or of one below it: `ways` also matches
    /// `ways.short`, but not `wakes`, and `ways.short` does not match `ways`.
    #[arg(long, value_name = "KEY", value_parser = NonEmptyStringValueParser::new())]
    key: Option<String>,
    /// Only changes by this actor.
    #[arg(long, value_name = "ACTOR", value_parser = NonEmptyStringValueParser::new())]
    by: Option<String>,
    /// Only this revision and later ones.
    #[arg(long, value_name = "REV")]
    from: Option<u64>,
    /// Only this revision and earlier ones.
    #[arg(long, value_name = "REV")]
    to: Option<u64>,
}
impl LogFilter {
    fn check(&self) -> Result<()> {
        if let (Some(from), Some(to)) = (self.from, self.to)
            && from > to
        {
            return Err(Usage(format!("--from {from} is after --to {to}")).into());
        }
        Ok(())
    }

    fn matches(&self, event: &Value) -> bool {
        let revision = event["revision"].as_u64();
        let by = event["by"].as_str();
        self.from.is_none_or(|n| revision.is_some_and(|r| r >= n))
            && self.to.is_none_or(|n| revision.is_some_and(|r| r <= n))
            && self.by.as_deref().is_none_or(|actor| by == Some(actor))
            && self.key.as_deref().is_none_or(|key| {
                event["keys"].as_array().is_some_and(|keys| {
                    keys.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|k| k.strip_prefix(key))
                        .any(|rest| rest.is_empty() || rest.starts_with('.'))
                })
            })
    }

    fn apply(&self, mut events: Vec<Value>) -> Vec<Value> {
        events.retain(|event| self.matches(event));
        if let Some(limit) = self.limit {
            events.drain(..events.len().saturating_sub(limit.get()));
        }
        events
    }

    fn is_filtered(&self) -> bool {
        self.key.is_some() || self.by.is_some() || self.from.is_some() || self.to.is_some()
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Section {
    Ways,
    Flow,
    Waivers,
    Schedules,
    #[value(alias = "screen_rules")]
    Screen,
    Mix,
    Repos,
    #[value(alias = "stall_limits")]
    Limits,
    Deputy,
    #[value(alias = "dispatch_hold")]
    Holds,
}

#[derive(clap::Args)]
struct Meta {
    #[arg(long)]
    reason: String,
    #[arg(long, default_value = "operator")]
    by: String,
    #[arg(long)]
    thread: Option<String>,
    #[arg(long)]
    if_revision: Option<u64>,
}
impl Meta {
    fn request(self, mut body: Value) -> Value {
        body["by"] = json!(self.by);
        body["reason"] = json!(self.reason);
        if let Some(thread) = self.thread {
            body["thread"] = json!(thread)
        }
        if let Some(rev) = self.if_revision {
            body["if_revision"] = json!(rev)
        }
        body
    }
}

pub(crate) async fn ask(h: &dyn Hub, body: Value) -> Result<Value> {
    edit::check_pair_length(&body)?;
    let deadline = h.clock().now() + chrono::Duration::minutes(5);
    match h
        .request(Draft::new("req.rules.set", body), deadline)
        .await?
    {
        Answer::NoAnswer { id } => bail!("no answer for {id}, outcome unknown"),
        Answer::Reply(m) => {
            let (_, reply) = Reply::of(&m.body).context("invalid rules reply")?;
            if reply.state == State::Refused {
                bail!("{}", reply.reason.unwrap_or_default())
            }
            reply.value.context("missing rules result")
        }
    }
}
fn output(value: Value) -> Result<Done> {
    if let Some(stale) = value.get("stale") {
        return Err(NotReady(format!(
            "expected revision {}, current {}",
            stale["expected"], stale["current"]
        ))
        .into());
    }
    Ok(Done::new(
        value.clone(),
        serde_json::to_string_pretty(&value)?,
    ))
}

async fn load_revision(h: &dyn Hub, revision: Option<u64>) -> Result<(u64, Value)> {
    let (revision, document) = if let Some(n) = revision {
        let doc = store::at(h, n)
            .await
            .with_context(|| format!("revision {n}"))?;
        (n, doc)
    } else {
        let doc = store::current(h).await?;
        (doc.revision.0, doc.value)
    };
    if document.get("review").is_some() {
        crate::validate::typed(&document)?;
    }
    Ok((revision, document))
}

fn show_section(
    section: Section,
    revision: u64,
    document: &Value,
    now: Time,
    preview: usize,
) -> Result<Done> {
    let (key, kept, text) = match section {
        Section::Flow => {
            let kept = document.get("flow").cloned().unwrap_or_else(|| json!([]));
            let mut value = json!({"revision":revision,"flow":kept});
            let warnings = flow::warnings(&value["flow"]);
            if !warnings.is_empty() {
                value["warnings"] = json!(warnings);
            }
            return output(value);
        }
        Section::Waivers => {
            let kept = document
                .get("waivers")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut value = json!({"revision":revision,"waivers":kept});
            let warnings = waiver::warnings(&value["waivers"], now);
            if !warnings.is_empty() {
                value["warnings"] = json!(warnings);
            }
            return output(value);
        }
        Section::Ways => {
            let kept = document.get("ways").cloned().unwrap_or_else(|| json!({}));
            let text = ways::lines(&kept);
            ("ways", kept, text)
        }
        Section::Schedules => {
            let kept = document
                .get("schedules")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let text = view::schedules_lines(&kept, preview);
            ("schedules", kept, text)
        }
        Section::Screen => {
            let kept = document
                .get("screen_rules")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let text = view::screen_lines(&kept);
            ("screen_rules", kept, text)
        }
        Section::Mix => {
            let kept = document.get("mix").cloned().unwrap_or_else(|| json!([]));
            let text = view::mix_lines(&kept);
            ("mix", kept, text)
        }
        Section::Repos => {
            let kept = document.get("repos").cloned().unwrap_or_else(|| json!([]));
            let text = view::repos_lines(&kept);
            ("repos", kept, text)
        }
        Section::Limits => {
            let kept = document
                .get("stall_limits")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let text = view::limits_lines(&kept, preview);
            ("stall_limits", kept, text)
        }
        Section::Deputy => {
            let kept = document.get("deputy").cloned().unwrap_or(Value::Null);
            let text = view::deputy_lines(&kept, preview);
            ("deputy", kept, text)
        }
        Section::Holds => {
            let kept = document
                .get("dispatch_hold")
                .cloned()
                .unwrap_or_else(|| json!({"next":0,"holds":[]}));
            let text = view::holds_lines(document, preview)?;
            ("dispatch_hold", kept, text)
        }
    };
    let mut value = json!({"revision":revision});
    value[key] = kept;
    Ok(Done::new(value, text))
}

pub async fn run(h: &dyn Hub, args: &[String], request: Option<&Value>) -> Result<Done> {
    if let Some(body) = request {
        if args != ["rules", "set"] {
            bail!("--request requires rules set")
        }
        return output(ask(h, body.clone()).await?);
    }
    let group =
        Group::try_parse_from(std::iter::once("hgl-ai").chain(args.iter().map(String::as_str)))
            .map_err(|e| Usage(e.to_string()))?;
    let body = match group {
        Group::Hold(cmd) => return hold::run(h, cmd).await,
        Group::Rules(Cmd::Show { section, revision }) => {
            let historical = revision.is_some();
            let (revision, document) = load_revision(h, revision).await?;
            let now = h.clock().now();
            if let Some(section) = section {
                let preview = if historical
                    && matches!(
                        section,
                        Section::Schedules | Section::Limits | Section::Deputy | Section::Holds
                    ) {
                    view::preview_bytes(&crate::operating::live(h).await?)
                } else {
                    view::preview_bytes(&document)
                };
                return show_section(section, revision, &document, now, preview);
            }
            let mut value = json!({"revision":revision,"document":document});
            let mut warnings = flow::warnings(&value["document"]["flow"]);
            warnings.extend(waiver::warnings(&value["document"]["waivers"], now));
            if !warnings.is_empty() {
                value["warnings"] = json!(warnings);
            }
            return output(value);
        }
        Group::Rules(Cmd::Diff { from, to }) => {
            let (from_rev, from_doc) = load_revision(h, Some(from)).await?;
            let (to_rev, to_doc) = load_revision(h, to).await?;
            let preview = if to.is_none() {
                view::preview_bytes(&to_doc)
            } else {
                view::preview_bytes(&crate::operating::live(h).await?)
            };
            let diff = view::Diff::between(from_rev, &from_doc, to_rev, &to_doc);
            let text = diff.render(preview);
            return Ok(Done::new(json!(diff), text));
        }
        Group::Rules(Cmd::Log(filter)) => {
            filter.check()?;
            let events = filter.apply(store::log(h).await?);
            let document = crate::operating::live(h).await?;
            let text = view::log_lines(&events, filter.is_filtered(), &document);
            return Ok(Done::new(json!(events), text));
        }
        Group::Rules(Cmd::Set { key, value, meta }) => {
            let value: Value = serde_json::from_str(&value).context("value must be JSON")?;
            meta.request(json!({"key":key,"value":value}))
        }
        Group::Rules(Cmd::Revert { revision, meta }) => meta.request(json!({"revert":revision})),
    };
    output(ask(h, body).await?)
}

//! Commands read the public document and its archive. All edits go through
//! req.rules.set with the caller's hub identity.
use crate::{hold, store, ways};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{Done, NotReady, Usage},
};
use serde_json::{Value, json};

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
    Log,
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
#[derive(Clone, Copy, clap::ValueEnum)]
enum Section {
    Ways,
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
            let (revision, document) = if let Some(n) = revision {
                (n, store::at(h, n).await?)
            } else {
                let doc = store::current(h).await?;
                (doc.revision.0, doc.value)
            };
            if document.get("review").is_some() {
                crate::validate::typed(&document)?;
            }
            if let Some(Section::Ways) = section {
                let kept = document.get("ways").cloned().unwrap_or_else(|| json!({}));
                let text = ways::lines(&kept);
                return Ok(Done::new(json!({"revision":revision,"ways":kept}), text));
            }
            return output(json!({"revision":revision,"document":document}));
        }
        Group::Rules(Cmd::Log) => return output(json!(store::log(h).await?)),
        Group::Rules(Cmd::Set { key, value, meta }) => {
            let value: Value = serde_json::from_str(&value).context("value must be JSON")?;
            meta.request(json!({"key":key,"value":value}))
        }
        Group::Rules(Cmd::Revert { revision, meta }) => meta.request(json!({"revert":revision})),
    };
    output(ask(h, body).await?)
}

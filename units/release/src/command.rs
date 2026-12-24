//! `hgl-ai release status` and `hgl-ai release plan REPO`. Both only read.

use anyhow::{Result, anyhow};
use hgl_ai_kit::{
    Hub,
    command::{Ctx, Done, Usage},
    hub::is_repo,
};

use crate::{list::List, plan, status};

const TEXT: &str = "usage: hgl-ai release <serve|status|plan REPO>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Serve,
    Status,
    Plan(String),
}

/// Read the arguments. The front passes its group word on, and that word alone is a usage
/// error; the program with no words serves.
pub fn parse(ctx: &Ctx) -> Result<Cmd> {
    let usage = |why: String| -> anyhow::Error { Usage(format!("{why}\n{TEXT}")).into() };
    if ctx.request.is_some() {
        return Err(usage("release takes no --request".into()));
    }
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    match args.strip_prefix(&["release"]).unwrap_or(&args) {
        [] if args.is_empty() => Ok(Cmd::Serve),
        ["serve"] => Ok(Cmd::Serve),
        ["status"] => Ok(Cmd::Status),
        ["plan", repo] if is_repo(repo) => Ok(Cmd::Plan((*repo).to_owned())),
        ["plan", _] => Err(usage("REPO is not a repository name".into())),
        ["plan"] => Err(usage("plan needs a repository".into())),
        [] => Err(usage("release needs a command".into())),
        _ => Err(usage("unknown command".into())),
    }
}

/// By the list alone: no hub and no settings.
pub fn plan(list: &List, repo: &str) -> Result<Done> {
    let (value, text) = plan::plan(list, repo).ok_or_else(|| {
        anyhow!("{repo} is not in the release list, so it is neither released nor synced")
    })?;
    Ok(Done::new(value, text))
}

pub async fn status(hub: &dyn Hub, list: &List) -> Result<Done> {
    status::status(hub, list).await
}

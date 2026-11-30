//! Read coordinator routing decisions.
use super::{Ctx, EXIT_OK};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{ROUTING_PREFIX, STREAM_ROUTING, routing::RoutingEvent};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(clap::Subcommand)]
enum Cmd {
    /// List recent decisions.
    List {
        #[arg(long)]
        exceptions: bool,
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show a decision by ID.
    Show { id: String },
}
pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let bus = Bus::connect(&ctx.load_config()?).await?;
    match args.cmd {
        Cmd::List { exceptions, repo } => {
            let filter = match &repo {
                Some(repo) => format!(
                    "{ROUTING_PREFIX}.{}.>",
                    hgl_ai_proto::routing::repo_token(repo)
                        .map_err(|_| anyhow::anyhow!("invalid repository"))?
                ),
                None => format!("{ROUTING_PREFIX}.>"),
            };
            let rows = bus
                .history(STREAM_ROUTING, &filter, chrono::DateTime::UNIX_EPOCH, 10000)
                .await?;
            let mut events: Vec<RoutingEvent> = rows
                .into_iter()
                .map(|m| serde_json::from_slice(&m.payload))
                .collect::<Result<_, _>>()?;
            events.retain(|e| {
                (!exceptions
                    || matches!(
                        e.action.as_str(),
                        "escalate" | "rejected_receipt" | "superseded"
                    ))
                    && repo
                        .as_ref()
                        .is_none_or(|r| hgl_ai_proto::repo_key(r) == e.task.repo)
            });
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else {
                for e in events {
                    println!("{}", serde_json::to_string(&e)?);
                }
            }
        }
        Cmd::Show { id } => {
            let event = bus
                .routing_find(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("routing event not found"))?;
            println!("{}", serde_json::to_string_pretty(&event)?);
        }
    }
    Ok(EXIT_OK)
}

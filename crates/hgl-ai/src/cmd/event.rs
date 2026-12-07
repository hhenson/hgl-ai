//! Read hub events (design/components/hub.md §2, §6): one subject per kind on
//! `HGL_EVENTS`, no receiver. E2 (hgl-ai#1007) publishes beside today's notes and records.
use super::{Ctx, EXIT_OK};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{EVENTS_PREFIX, Event, EventKind, STREAM_EVENTS};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// The newest events, oldest first.
    Tail {
        /// Only events of this kind (one subject per kind).
        #[arg(long, value_name = "KIND")]
        kind: Option<EventKind>,
        /// At most this many (the newest when there are more).
        #[arg(long, default_value_t = 50)]
        n: usize,
    },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let bus = Bus::connect(&ctx.load_config()?).await?;
    match args.cmd {
        Cmd::Tail { kind, n } => {
            let filter = kind.map_or_else(|| format!("{EVENTS_PREFIX}.>"), |k| k.subject());
            let rows = bus
                .history(STREAM_EVENTS, &filter, chrono::DateTime::UNIX_EPOCH, n)
                .await?;
            // A malformed retained row is skipped, as `event_find` skips it; it never
            // hides the valid events around it.
            let events: Vec<Event> = rows
                .into_iter()
                .filter_map(|m| serde_json::from_slice(&m.payload).ok())
                .collect();
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else {
                for e in events {
                    println!("{}", serde_json::to_string(&e)?);
                }
            }
        }
    }
    Ok(EXIT_OK)
}

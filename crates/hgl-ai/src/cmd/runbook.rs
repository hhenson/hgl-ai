//! `hgl-ai runbook`: the controller's runbook and fleet policy, one versioned document in
//! `HGL_STATE` (OWN-7, hgl-ai#721). `publish` compare-and-sets `controller.runbook` on its
//! revision, then copies the winner to its history key `controller.runbook.r<N>`.

use std::path::PathBuf;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::runbook::{self, KEY, Runbook};

use super::note::read_bounded;
use super::{Ctx, EXIT_FAIL, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Publish FILE with this host's rendered fleet policy as the next revision.
    Publish {
        /// The runbook source, e.g. skill/controller-runbook.md at a merged commit.
        #[arg(long)]
        file: PathBuf,
        /// Where the text came from, e.g. `hgl-ai@<sha> skill/controller-runbook.md`.
        #[arg(long)]
        source: String,
        #[arg(long)]
        reason: String,
        #[arg(long, value_name = "SEAT", env = "HGL_AI_SEAT")]
        author: String,
        /// Print the document that would be published; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the current revision, or revision N from the history.
    Show {
        #[arg(long, value_name = "N")]
        revision: Option<u64>,
    },
    /// List the revisions, newest first.
    Log,
}

/// The next document, or `None` when `text` is already the current text.
fn next(
    current: Option<&Runbook>,
    text: String,
    author: &str,
    source: &str,
    reason: &str,
    date: String,
) -> Result<Option<Runbook>, String> {
    if current.is_some_and(|c| c.text == text) {
        return Ok(None);
    }
    let doc = Runbook {
        v: 1,
        revision: current.map_or(1, |c| c.revision + 1),
        author: author.trim().to_string(),
        date,
        source: source.trim().to_string(),
        reason: reason.trim().to_string(),
        text,
    };
    doc.validate()?;
    Ok(Some(doc))
}

/// The current document and the key's revision (0: never written).
async fn current(bus: &Bus) -> anyhow::Result<(Option<Runbook>, u64)> {
    let (entry, rev) = bus.state_last(KEY).await?;
    let doc = match entry {
        Some(e) => Some(
            Runbook::parse(&e.value)
                .map_err(|e| anyhow::anyhow!("hub {KEY}: {}", single_line(&e, 256)))?,
        ),
        None => None,
    };
    Ok((doc, rev))
}

/// Copy the current document to its history key when a publish stopped before doing so.
/// Every writer copies the same bytes, so a race is harmless.
async fn repair_history(bus: &Bus, doc: &Runbook) -> anyhow::Result<()> {
    let key = runbook::revision_key(doc.revision);
    if bus.state_get(&key).await?.is_none() {
        bus.state_put(&key, &doc.to_json()).await?;
    }
    Ok(())
}

fn print_doc(ctx: &Ctx, d: &Runbook) {
    if ctx.json {
        println!("{}", d.to_json());
    } else {
        println!(
            "revision {} by {} at {} ({})\nreason: {}\n\n{}",
            d.revision,
            single_line(&d.author, 128),
            d.date,
            single_line(&d.source, 256),
            single_line(&d.reason, 512),
            d.text.trim_end()
        );
    }
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    match args.cmd {
        Cmd::Publish {
            file,
            source,
            reason,
            author,
            dry_run,
        } => {
            let f = std::fs::File::open(&file)
                .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let body = read_bounded(f, &file.display().to_string(), runbook::MAX_TEXT)?;
            let text = format!(
                "{}\n\n{}",
                body.trim_end(),
                hgl_ai_config::fleet::render(&cfg)
            );
            let bus = Bus::connect(&cfg).await?;
            let (cur, rev) = current(&bus).await?;
            if let Some(c) = &cur {
                repair_history(&bus, c).await?;
            }
            let doc = next(
                cur.as_ref(),
                text,
                &author,
                &source,
                &reason,
                hgl_ai_proto::utc_now_stamp(),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            let Some(doc) = doc else {
                println!(
                    "unchanged: revision {} already has this text",
                    cur.map_or(0, |c| c.revision)
                );
                return Ok(EXIT_OK);
            };
            if dry_run {
                print_doc(ctx, &doc);
                return Ok(EXIT_OK);
            }
            bus.state_replace(KEY, &doc.to_json(), rev)
                .await
                .map_err(|e| match e {
                    BusError::Conflict { .. } => anyhow::Error::from(NotReady(format!(
                        "another publish changed {KEY}; read it and publish again"
                    ))),
                    other => other.into(),
                })?;
            repair_history(&bus, &doc).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({"key": KEY, "revision": doc.revision})
                );
            } else {
                println!("published revision {}", doc.revision);
            }
            Ok(EXIT_OK)
        }
        Cmd::Show { revision } => {
            let bus = Bus::connect(&cfg).await?;
            let key = revision.map_or_else(|| KEY.to_string(), runbook::revision_key);
            let Some(e) = bus.state_get(&key).await? else {
                eprintln!("hgl-ai: no {key}");
                return Ok(EXIT_FAIL);
            };
            let d = Runbook::parse(&e.value)
                .map_err(|e| anyhow::anyhow!("hub {key}: {}", single_line(&e, 256)))?;
            print_doc(ctx, &d);
            Ok(EXIT_OK)
        }
        Cmd::Log => {
            let bus = Bus::connect(&cfg).await?;
            let mut revs: Vec<u64> = bus
                .state_keys(&format!("{KEY}.r"))
                .await?
                .iter()
                .filter_map(|k| runbook::key_revision(k))
                .collect();
            revs.sort_unstable_by(|a, b| b.cmp(a));
            for n in revs {
                let key = runbook::revision_key(n);
                let Some(e) = bus.state_get(&key).await? else {
                    continue;
                };
                match Runbook::parse(&e.value) {
                    Ok(d) if ctx.json => println!(
                        "{}",
                        serde_json::json!({"revision": d.revision, "author": d.author,
                            "date": d.date, "source": d.source, "reason": d.reason})
                    ),
                    Ok(d) => println!(
                        "r{} {} {} {}: {}",
                        d.revision,
                        d.date,
                        single_line(&d.author, 128),
                        single_line(&d.source, 256),
                        single_line(&d.reason, 512)
                    ),
                    Err(err) => println!("r{n} unreadable: {}", single_line(&err, 256)),
                }
            }
            Ok(EXIT_OK)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "20261202T150000Z";

    #[test]
    fn publish_counts_revisions_and_skips_unchanged_text() {
        let first = next(None, "a\n".into(), "controller", "src", "why", NOW.into())
            .unwrap()
            .unwrap();
        assert_eq!(first.revision, 1);
        assert!(
            next(Some(&first), "a\n".into(), "x", "s", "r", NOW.into())
                .unwrap()
                .is_none()
        );
        let second = next(Some(&first), "b\n".into(), " doc2 ", "src", "r", NOW.into())
            .unwrap()
            .unwrap();
        assert_eq!((second.revision, second.author.as_str()), (2, "doc2"));
        for (text, author, reason) in [("", "a", "r"), ("t", "", "r"), ("t", "a", "two\nlines")] {
            assert!(next(None, text.into(), author, "s", reason, NOW.into()).is_err());
        }
        let big = "x".repeat(runbook::MAX_TEXT + 1);
        assert!(next(None, big, "a", "s", "r", NOW.into()).is_err());
    }
}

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

/// What a publish does, decided before any write.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// The text is already current; `repair` archives the current revision first.
    Unchanged { revision: u64, repair: bool },
    /// Replace the current key with `doc`; `repair` archives the current revision first.
    Publish { doc: Runbook, repair: bool },
}

/// What the hub holds before a publish.
struct Hub {
    current: Option<Runbook>,
    /// The archive of the current revision, when it has one.
    current_archive: Option<Runbook>,
    /// The highest archived revision (0: none).
    max_archived: u64,
}

/// The plan for publishing `body` (the runbook source) with `policy`. Refuses an empty
/// source and a hub whose current key and history disagree; with the current key gone,
/// numbering resumes after the newest archived revision so no revision is reused.
/// What a publish asks for.
struct Request<'a> {
    body: &'a str,
    policy: &'a str,
    author: &'a str,
    source: &'a str,
    reason: &'a str,
    date: String,
    /// The periodic status cadence in seconds (`[fleet] status_post_every`).
    cadence: Option<u64>,
}

fn plan(hub: &Hub, r: &Request<'_>) -> Result<Plan, String> {
    let Request {
        body,
        policy,
        author,
        source,
        reason,
        cadence,
        ..
    } = *r;
    let date = r.date.clone();
    if body.trim().is_empty() {
        return Err("the runbook source is empty".into());
    }
    // The request itself (author, source, reason, date) is valid before any plan that
    // writes, an unchanged one's archive repair included.
    Runbook {
        v: 1,
        revision: 1,
        author: author.trim().to_string(),
        date: date.clone(),
        source: source.trim().to_string(),
        reason: reason.trim().to_string(),
        text: body.to_string(),
        status_post_secs: None,
    }
    .validate()?;
    let text = format!("{}\n\n{}", body.trim_end(), policy);
    let (revision, repair) = match &hub.current {
        Some(c) => {
            if hub.current_archive.as_ref().is_some_and(|a| a != c) {
                return Err(format!(
                    "{KEY} revision {} differs from its archive; resolve the history first",
                    c.revision
                ));
            }
            if hub.max_archived > c.revision {
                return Err(format!(
                    "the history holds revision {} beyond {KEY} revision {}; resolve it first",
                    hub.max_archived, c.revision
                ));
            }
            let repair = hub.current_archive.is_none();
            // The structured cadence is part of what is published: a document without it
            // (or with another) is not unchanged, or the bridge keeps the wrong cadence.
            if c.text == text && c.status_post_secs == cadence {
                return Ok(Plan::Unchanged {
                    revision: c.revision,
                    repair,
                });
            }
            (c.revision + 1, repair)
        }
        None => (hub.max_archived + 1, false),
    };
    let doc = Runbook {
        v: 1,
        revision,
        author: author.trim().to_string(),
        date,
        source: source.trim().to_string(),
        reason: reason.trim().to_string(),
        text,
        status_post_secs: cadence,
    };
    doc.validate()?;
    Ok(Plan::Publish { doc, repair })
}

/// Read what [`plan`] needs.
async fn hub_state(bus: &Bus) -> anyhow::Result<(Hub, u64)> {
    let (current, rev) = current(bus).await?;
    let current_archive = match &current {
        Some(c) => read_doc(bus, &runbook::revision_key(c.revision)).await?,
        None => None,
    };
    let max_archived = bus
        .state_keys(&format!("{KEY}.r"))
        .await?
        .iter()
        .filter_map(|k| runbook::key_revision(k))
        .max()
        .unwrap_or(0);
    Ok((
        Hub {
            current,
            current_archive,
            max_archived,
        },
        rev,
    ))
}

async fn read_doc(bus: &Bus, key: &str) -> anyhow::Result<Option<Runbook>> {
    match bus.state_get(key).await? {
        Some(e) => Ok(Some(Runbook::parse(&e.value).map_err(|e| {
            anyhow::anyhow!("hub {key}: {}", single_line(&e, 256))
        })?)),
        None => Ok(None),
    }
}

/// Archive `doc` at its history key, create-only: an archive already there must be `doc`.
async fn archive(bus: &Bus, doc: &Runbook) -> anyhow::Result<()> {
    let key = runbook::revision_key(doc.revision);
    match bus.state_create(&key, &doc.to_json()).await {
        Ok(_) => Ok(()),
        Err(BusError::Conflict { .. }) => match read_doc(bus, &key).await? {
            Some(a) if &a == doc => Ok(()),
            _ => Err(NotReady(format!("{key} holds another document; resolve the history")).into()),
        },
        Err(e) => Err(e.into()),
    }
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

fn print_doc(ctx: &Ctx, d: &Runbook) {
    if ctx.json {
        println!("{}", d.to_json());
    } else {
        println!(
            "revision {} by {} at {} ({})\nreason: {}\nstatus cadence: {}\n\n{}",
            d.revision,
            single_line(&d.author, 128),
            d.date,
            single_line(&d.source, 256),
            single_line(&d.reason, 512),
            d.status_post_secs
                .map_or_else(|| "every tick".to_string(), |s| format!("{s} s")),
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
            let policy = hgl_ai_config::fleet::render(&cfg);
            let bus = Bus::connect(&cfg).await?;
            let (hub, rev) = hub_state(&bus).await?;
            let cadence = cfg
                .fleet
                .status_post_every
                .as_deref()
                .and_then(hgl_ai_config::parse_duration)
                .map(|d| d.as_secs());
            let plan = plan(
                &hub,
                &Request {
                    body: &body,
                    policy: &policy,
                    author: &author,
                    source: &source,
                    reason: &reason,
                    date: hgl_ai_proto::utc_now_stamp(),
                    cadence,
                },
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            // A dry run writes nothing, not even a repair.
            if dry_run {
                match &plan {
                    Plan::Unchanged { revision, .. } => {
                        println!("unchanged: revision {revision} already has this text")
                    }
                    Plan::Publish { doc, .. } => print_doc(ctx, doc),
                }
                return Ok(EXIT_OK);
            }
            let (Plan::Unchanged { repair, .. } | Plan::Publish { repair, .. }) = &plan;
            if *repair && let Some(c) = &hub.current {
                archive(&bus, c).await?;
            }
            let doc = match plan {
                Plan::Unchanged { revision, .. } => {
                    println!("unchanged: revision {revision} already has this text");
                    return Ok(EXIT_OK);
                }
                Plan::Publish { doc, .. } => doc,
            };
            bus.state_replace(KEY, &doc.to_json(), rev)
                .await
                .map_err(|e| match e {
                    BusError::Conflict { .. } => anyhow::Error::from(NotReady(format!(
                        "another publish changed {KEY}; read it and publish again"
                    ))),
                    other => other.into(),
                })?;
            archive(&bus, &doc).await?;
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

    fn hub(current: Option<&Runbook>, archived: Option<&Runbook>, max: u64) -> Hub {
        Hub {
            current: current.cloned(),
            current_archive: archived.cloned(),
            max_archived: max,
        }
    }

    fn req<'a>(body: &'a str, author: &'a str, source: &'a str, reason: &'a str) -> Request<'a> {
        Request {
            body,
            policy: "POLICY",
            author,
            source,
            reason,
            date: NOW.into(),
            cadence: None,
        }
    }

    fn publish(hub: &Hub, body: &str) -> Result<Plan, String> {
        plan(hub, &req(body, "controller", "src", "why"))
    }

    fn doc_of(p: Plan) -> Runbook {
        match p {
            Plan::Publish { doc, .. } => doc,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn publish_counts_revisions_and_skips_unchanged_text() {
        let first = doc_of(publish(&hub(None, None, 0), "a").unwrap());
        assert_eq!(first.revision, 1);
        assert_eq!(first.text, "a\n\nPOLICY");
        let h = hub(Some(&first), Some(&first), 1);
        assert_eq!(
            publish(&h, "a\n").unwrap(),
            Plan::Unchanged {
                revision: 1,
                repair: false
            }
        );
        let second = doc_of(publish(&h, "b").unwrap());
        assert_eq!(second.revision, 2);
        let big = "x".repeat(runbook::MAX_TEXT + 1);
        assert!(publish(&h, &big).is_err());
        assert!(plan(&h, &req("t", "", "s", "r")).is_err());
        assert!(plan(&h, &req("t", "a", "s", "two\nlines")).is_err());
    }

    /// r6: a whitespace-only source published, the policy making the text non-empty.
    #[test]
    fn an_empty_source_is_refused_before_the_policy_is_added() {
        for body in ["", "  \n\t\n"] {
            assert!(publish(&hub(None, None, 0), body).is_err(), "{body:?}");
        }
    }

    /// r6: with the current key removed, publishing reused revision 1 while r1 held A.
    #[test]
    fn a_missing_current_key_resumes_after_the_newest_archive() {
        let c = doc_of(publish(&hub(None, None, 0), "c").unwrap());
        let resumed = doc_of(publish(&hub(None, None, 2), "c").unwrap());
        assert_eq!((c.revision, resumed.revision), (1, 3));
    }

    /// r6: an unchanged publish with an empty reason exited 0 and repaired the archive.
    #[test]
    fn an_invalid_request_is_refused_even_when_the_text_is_unchanged() {
        let one = doc_of(publish(&hub(None, None, 0), "a").unwrap());
        let missing_archive = hub(Some(&one), None, 0);
        for (author, source, reason) in [("a", "s", ""), ("", "s", "r"), ("a", " ", "r")] {
            assert!(
                plan(&missing_archive, &req("a", author, source, reason)).is_err(),
                "{author:?} {source:?} {reason:?}"
            );
        }
        // A valid unchanged retry still repairs the archive.
        assert_eq!(
            publish(&missing_archive, "a").unwrap(),
            Plan::Unchanged {
                revision: 1,
                repair: true
            }
        );
    }

    /// r6: the dry run omitted the cadence publish stored, and a legacy document without
    /// the field returned unchanged, leaving the bridge on every-tick reports.
    #[test]
    fn the_cadence_is_planned_and_compared_like_the_text() {
        let three = Some(3 * 3600);
        let with = |h: &Hub, cadence| {
            plan(
                h,
                &Request {
                    cadence,
                    ..req("a", "controller", "src", "why")
                },
            )
        };
        // The plan (what a dry run prints and a publish stores) carries the cadence.
        let first = doc_of(with(&hub(None, None, 0), three).unwrap());
        assert_eq!(first.status_post_secs, three);
        // Same text and cadence: unchanged.
        let h = hub(Some(&first), Some(&first), 1);
        assert!(matches!(with(&h, three).unwrap(), Plan::Unchanged { .. }));
        // A legacy document without the field (or another cadence): a new revision.
        let mut legacy = first.clone();
        legacy.status_post_secs = None;
        let h = hub(Some(&legacy), Some(&legacy), 1);
        let next = doc_of(with(&h, three).unwrap());
        assert_eq!((next.revision, next.status_post_secs), (2, three));
        assert!(matches!(with(&h, None).unwrap(), Plan::Unchanged { .. }));
        let h = hub(Some(&first), Some(&first), 1);
        assert_eq!(
            doc_of(with(&h, Some(3600)).unwrap()).status_post_secs,
            Some(3600)
        );
    }

    #[test]
    fn a_current_key_that_disagrees_with_its_history_is_refused() {
        let one = doc_of(publish(&hub(None, None, 0), "a").unwrap());
        let mut other = one.clone();
        other.text = "rewritten".into();
        assert!(publish(&hub(Some(&one), Some(&other), 1), "b").is_err());
        assert!(publish(&hub(Some(&one), Some(&one), 3), "b").is_err());
        // An archive the last publish did not write is repaired, by a real publish only.
        assert_eq!(
            publish(&hub(Some(&one), None, 0), "a").unwrap(),
            Plan::Unchanged {
                revision: 1,
                repair: true
            }
        );
        assert!(matches!(
            publish(&hub(Some(&one), None, 0), "b").unwrap(),
            Plan::Publish { repair: true, .. }
        ));
    }
}

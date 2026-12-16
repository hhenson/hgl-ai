//! `hgl-ai runbook`: the controller's runbook and fleet policy, one versioned document in
//! `HGL_STATE` (OWN-7, hgl-ai#721). `publish` compare-and-sets `controller.runbook` on its
//! revision, then copies the winner to its history key `controller.runbook.r<N>`.

use sha2::{Digest, Sha256};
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
        #[command(flatten)]
        guard: Guard,
    },
    /// Restore only the missing archive of the current document.
    Repair {
        #[command(flatten)]
        guard: Guard,
    },
    /// Print the current revision, or revision N from the history.
    Show {
        #[arg(long, value_name = "N")]
        revision: Option<u64>,
    },
    /// List the revisions, newest first.
    Log,
}

#[derive(clap::Args)]
struct Guard {
    /// Print the hub snapshot, proposed document and approval digest as JSON.
    #[arg(long, conflicts_with = "approve")]
    preview: bool,
    /// Require the digest from a reviewed --preview before any write.
    #[arg(long, value_name = "SHA256")]
    approve: Option<String>,
}

impl Guard {
    // The same snapshot supplies the active-key CAS. The only volatile field
    // in a new publication is its UTC write time. Retain the full base date.
    fn reviewed(
        &self,
        hub: &Hub,
        rev: u64,
        operation: &str,
        next: Option<&Runbook>,
    ) -> anyhow::Result<bool> {
        let mut candidate = next.cloned();
        if let Some(d) = &mut candidate {
            d.date.clear();
        }
        let mut snapshot = serde_json::json!({
            "destination": hub.destination, "operation": operation, "key_revision": rev, "active": hub.current,
            "archive": hub.current_archive, "latest_archive": hub.max_archived,
            "candidate": candidate,
        });
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&snapshot)?));
        if self.preview {
            snapshot["approval"] = digest.into();
            println!("{snapshot}");
            return Ok(false);
        }
        if self.approve.as_deref() != Some(&digest) {
            return Err(NotReady(
                "missing or stale runbook approval; review --preview again".into(),
            )
            .into());
        }
        Ok(true)
    }
}

/// What a publish does, decided before any write.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// The text is already current; `repair` requires separate archive recovery.
    Unchanged { revision: u64, repair: bool },
    /// Replace the current key with `doc`; `repair` requires separate archive recovery.
    Publish { doc: Runbook, repair: bool },
}

/// What the hub holds before a publish.
struct Hub {
    destination: String,
    identity: i128,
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

// A restored store may keep its creation time. Include the endpoint, but
// never print a connection string or rely on it alone for bucket identity.
fn destination(bus: &Bus, identity: i128) -> String {
    let mut hash = Sha256::new();
    hash.update(b"HGL_STATE/runbook/v1");
    hash.update(identity.to_be_bytes());
    hash.update(bus.url().as_bytes());
    hex::encode(hash.finalize())
}

/// Read what [`plan`] needs.
async fn hub_state(bus: &Bus) -> anyhow::Result<(Hub, u64)> {
    let identity = bus.state_identity().await?;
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
            destination: destination(bus, identity),
            identity,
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
async fn archive(bus: &Bus, doc: &Runbook, identity: i128) -> anyhow::Result<()> {
    let key = runbook::revision_key(doc.revision);
    // A tombstone still has a revision. Never overwrite a live entry.
    let (entry, revision) = bus.state_last(&key).await?;
    let expected = if entry.is_some() { 0 } else { revision };
    match bus
        .runbook_cas(&key, &doc.to_json(), expected, identity)
        .await
    {
        Ok(_) => Ok(()),
        Err(BusError::Conflict { .. }) => match read_doc(bus, &key).await? {
            Some(a) if &a == doc && bus.state_identity().await? == identity => Ok(()),
            None => Err(NotReady(format!("state moved before {key}; preview repair")).into()),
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
            guard,
        } => {
            anyhow::ensure!(
                !dry_run || (!guard.preview && guard.approve.is_none()),
                "use --dry-run separately"
            );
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
            let next = match &plan {
                Plan::Unchanged { .. } => None,
                Plan::Publish { doc, .. } => Some(doc),
            };
            if hub.current.is_some() && hub.current_archive.is_none() {
                return Err(NotReady(
                    "current archive missing; use runbook repair --preview".into(),
                )
                .into());
            }
            if !guard.reviewed(&hub, rev, "publish", next)? {
                return Ok(EXIT_OK);
            }
            let doc = match plan {
                Plan::Unchanged { revision, .. } => {
                    println!("unchanged: revision {revision} already has this text");
                    return Ok(EXIT_OK);
                }
                Plan::Publish { doc, .. } => doc,
            };
            anyhow::ensure!(
                bus.state_identity().await? == hub.identity,
                "publication destination changed"
            );
            bus.runbook_cas(KEY, &doc.to_json(), rev, hub.identity)
                .await
                .map_err(|e| match e {
                    BusError::Conflict { .. } => anyhow::Error::from(NotReady(format!(
                        "state moved before writing {KEY}; preview again"
                    ))),
                    other => other.into(),
                })?;
            anyhow::ensure!(
                bus.state_identity().await? == hub.identity,
                "destination changed after publication; reconcile the archive"
            );
            // The controller keeps serving the previous archive until this
            // succeeds. Do not advance again on an unarchived revision.
            archive(&bus, &doc, hub.identity).await?;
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
        Cmd::Repair { guard } => {
            let bus = Bus::connect(&cfg).await?;
            let (hub, rev) = hub_state(&bus).await?;
            let doc = hub
                .current
                .as_ref()
                .ok_or_else(|| NotReady("no active runbook".into()))?;
            anyhow::ensure!(
                hub.current_archive.is_none() && hub.max_archived < doc.revision,
                "repair requires a missing current archive and no later history"
            );
            if !guard.reviewed(&hub, rev, "repair", None)? {
                return Ok(EXIT_OK);
            }
            // Publishers refuse to advance an unarchived base. Concurrent
            // repairs can only create the same immutable history entry.
            anyhow::ensure!(
                current(&bus).await? == (Some(doc.clone()), rev)
                    && bus.state_identity().await? == hub.identity,
                "active runbook moved before repair"
            );
            archive(&bus, doc, hub.identity).await?;
            let (checked, after) = hub_state(&bus).await?;
            anyhow::ensure!(
                after == rev
                    && checked.destination == hub.destination
                    && checked.current == hub.current
                    && checked.current_archive == hub.current
                    && checked.max_archived == doc.revision,
                "runbook changed during repair; reconcile history"
            );
            print_doc(ctx, doc);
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
            destination: "fixture".into(),
            identity: 1,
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
        // An unchanged preview still flags the missing archive.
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
        // A missing archive requires repair even for an unchanged plan.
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

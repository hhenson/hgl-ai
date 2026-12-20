//! `hgl-ai review policy`: the review policy, one versioned document in `HGL_STATE`
//! (hgl-ai#2526, comment 90732 section 6; comment 90777 point 3). `set` and `revert` write
//! the current revision plus one under the runbook's fence: the archive
//! `review.policy.r<N>` first (create-only, so of two writers at one revision one wins),
//! then a `decisions.log` line, then `review.policy` compare-and-set on the revision read.
//! A base without its archive is refused. Only the hub user that writes
//! `controller.runbook` may write them; the hub refuses the others.

use std::path::PathBuf;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::review_policy::{self, KEY, PolicyDoc};

use super::note::read_bounded;
use super::{Ctx, EXIT_FAIL, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    /// The review policy: which receipts let a change land.
    Policy {
        #[command(subcommand)]
        cmd: Cmd,
    },
}

#[derive(clap::Args)]
struct Write {
    #[arg(long)]
    reason: String,
    /// The owner thread the change answers.
    #[arg(long, value_name = "ID")]
    thread: Option<String>,
    #[arg(long, value_name = "SEAT", env = "HGL_AI_SEAT")]
    author: String,
    /// Refuse unless the current revision is N (0: none yet).
    #[arg(long, value_name = "N")]
    if_revision: Option<u64>,
    /// Validate and print what would be written; write nothing.
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Validate FILE (TOML) and publish it as the next revision.
    Set {
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        write: Write,
    },
    /// Print the current revision and whether it is in force, or revision N.
    Show {
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        revision: Option<u64>,
    },
    /// List the revisions, newest first.
    Log,
    /// Publish revision N's text again as the next revision.
    Revert {
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        revision: u64,
        #[command(flatten)]
        write: Write,
    },
}

/// What the hub holds before a write.
struct Hub {
    current: Option<PolicyDoc>,
    /// The archive of the current revision, when it has one.
    current_archive: Option<PolicyDoc>,
    /// The archive of the revision after the current one: a write stopped before its
    /// current key.
    next_archive: Option<PolicyDoc>,
    /// The highest archived revision (0: none).
    max_archived: u64,
}

/// What a write asks for.
struct Request<'a> {
    text: &'a str,
    author: &'a str,
    reason: &'a str,
    thread: Option<&'a str>,
    date: String,
    if_revision: Option<u64>,
}

impl Request<'_> {
    /// The document this request writes as `revision`.
    fn document(&self, revision: u64) -> PolicyDoc {
        PolicyDoc {
            v: 1,
            revision,
            date: self.date.clone(),
            author: self.author.trim().to_string(),
            reason: self.reason.trim().to_string(),
            thread: self.thread.map(|t| t.trim().to_string()),
            text: self.text.to_string(),
        }
    }
}

/// What a write does, decided before it writes.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// The text is already current.
    Unchanged(u64),
    /// The next revision is archived with this text but not current: a stopped write.
    Finish(PolicyDoc),
    /// Archive and then publish this document.
    Write(PolicyDoc),
}

/// The plan for publishing `r.text` as the current revision plus one. Refuses an invalid
/// request or document, a stale `--if-revision`, a current revision without its archive
/// or unlike it, and a history beyond the next revision. A next revision archived but not
/// current is finished by the same text and blocks any other.
fn plan(hub: &Hub, r: &Request<'_>) -> Result<Plan, String> {
    // The request and the document are valid before any plan, an unchanged one included.
    r.document(1).validate()?;
    let at = hub.current.as_ref().map_or(0, |c| c.revision);
    if let Some(want) = r.if_revision
        && want != at
    {
        return Err(format!("{KEY} is at revision {at}, not {want}"));
    }
    if let Some(c) = &hub.current {
        match &hub.current_archive {
            None => {
                return Err(format!(
                    "{KEY} revision {at} has no archive; resolve the history first"
                ));
            }
            Some(a) if a != c => {
                return Err(format!(
                    "{KEY} revision {at} differs from its archive; resolve the history first"
                ));
            }
            Some(_) => {}
        }
    }
    let next = next_revision(at)?;
    if hub.max_archived > next {
        return Err(format!(
            "the history holds revision {} beyond {KEY} revision {at}; resolve it first",
            hub.max_archived
        ));
    }
    if hub.max_archived == next {
        return match &hub.next_archive {
            // A pinned writer finishes only its own stopped write: the same text,
            // author, reason and thread. Another writer's archive at the pinned revision
            // took it first.
            Some(p) if r.if_revision.is_some() && !same_request(p, r) => Err(format!(
                "{KEY} revision {next} is archived by another set: {KEY} moved past revision {at}; read it and set again"
            )),
            Some(p) if p.text == r.text => Ok(Plan::Finish(p.clone())),
            _ => Err(format!(
                "{KEY} revision {next} is archived but not current: set its text again to finish it first"
            )),
        };
    }
    match &hub.current {
        Some(c) if c.text == r.text => Ok(Plan::Unchanged(at)),
        _ => Ok(Plan::Write(r.document(next))),
    }
}

/// The revision after `at`; a history at the last revision takes no more.
fn next_revision(at: u64) -> Result<u64, String> {
    at.checked_add(1)
        .ok_or_else(|| format!("{KEY} is at revision {at}, the last; its history takes no more"))
}

/// Whether `d` is what `r` writes, whatever its date and revision.
fn same_request(d: &PolicyDoc, r: &Request<'_>) -> bool {
    let want = r.document(d.revision);
    (&d.text, &d.author, &d.reason, &d.thread)
        == (&want.text, &want.author, &want.reason, &want.thread)
}

/// One line for a revision: `r<N> <date> by <author>: <reason>`, with its thread.
fn summary(d: &PolicyDoc) -> String {
    let thread = d
        .thread
        .as_deref()
        .map(|t| format!(" (thread {})", single_line(t, 128)))
        .unwrap_or_default();
    format!(
        "r{} {} by {}: {}{thread}",
        d.revision,
        d.date,
        single_line(&d.author, 128),
        single_line(&d.reason, 512)
    )
}

/// The `decisions.log` line of a revision: revision, time, author and reason.
fn decision_line(d: &PolicyDoc) -> String {
    format!("{KEY} {}", summary(d))
}

/// Read a history key; its document must hold the key's own revision.
async fn read_doc(bus: &Bus, key: &str) -> anyhow::Result<Option<PolicyDoc>> {
    match bus.state_get(key).await? {
        Some(e) => Ok(Some(PolicyDoc::parse_at(&e.value, key).map_err(|e| {
            anyhow::anyhow!("hub {key}: {}", single_line(&e, 256))
        })?)),
        None => Ok(None),
    }
}

async fn archived(bus: &Bus) -> anyhow::Result<Vec<u64>> {
    let mut revs: Vec<u64> = bus
        .state_keys(&format!("{KEY}.r"))
        .await?
        .iter()
        .filter_map(|k| review_policy::key_revision(k))
        .collect();
    revs.sort_unstable_by(|a, b| b.cmp(a));
    Ok(revs)
}

/// Read what [`plan`] needs, with the current key's KV revision (0: never written).
async fn hub_state(bus: &Bus) -> anyhow::Result<(Hub, u64)> {
    let (entry, rev) = bus.state_last(KEY).await?;
    let current = match entry {
        Some(e) => Some(
            PolicyDoc::parse(&e.value)
                .map_err(|e| anyhow::anyhow!("hub {KEY}: {}", single_line(&e, 256)))?,
        ),
        None => None,
    };
    let at = current.as_ref().map_or(0, |c| c.revision);
    let current_archive = match &current {
        Some(_) => read_doc(bus, &review_policy::revision_key(at)).await?,
        None => None,
    };
    let next = next_revision(at).map_err(|e| anyhow::Error::from(NotReady(e)))?;
    let next_archive = read_doc(bus, &review_policy::revision_key(next)).await?;
    let max_archived = archived(bus).await?.first().copied().unwrap_or(0);
    Ok((
        Hub {
            current,
            current_archive,
            next_archive,
            max_archived,
        },
        rev,
    ))
}

/// Another writer's fence between this one's marker and write refuses it with nothing
/// written; the write is tried again while its key is unchanged, this many times.
const TRIES: usize = 8;

/// Archive `doc` at its history key, create-only: an archive already there must be `doc`,
/// else another `set` took this revision first.
async fn archive(bus: &Bus, doc: &PolicyDoc, identity: i128) -> anyhow::Result<()> {
    let key = review_policy::revision_key(doc.revision);
    for _ in 0..TRIES {
        // A tombstone still has a revision. Never overwrite a live entry.
        let (entry, revision) = bus.state_last(&key).await?;
        let expected = if entry.is_some() { 0 } else { revision };
        match bus
            .review_policy_cas(&key, &doc.to_json(), expected, identity)
            .await
        {
            Ok(()) => return Ok(()),
            Err(BusError::Conflict { .. }) => match read_doc(bus, &key).await? {
                Some(a) if &a == doc && bus.state_identity().await? == identity => return Ok(()),
                None => continue,
                _ => {
                    return Err(NotReady(format!(
                        "another set wrote revision {} first; read it and set again",
                        doc.revision
                    ))
                    .into());
                }
            },
            Err(e) => return Err(e.into()),
        }
    }
    Err(NotReady(format!(
        "other writes keep moving state before {key}; set again"
    ))
    .into())
}

/// Make `doc` current: compare-and-set `review.policy` on `rev`, the revision read.
async fn make_current(bus: &Bus, doc: &PolicyDoc, rev: u64, identity: i128) -> anyhow::Result<()> {
    for _ in 0..TRIES {
        match bus
            .review_policy_cas(KEY, &doc.to_json(), rev, identity)
            .await
        {
            Ok(()) => return Ok(()),
            Err(BusError::Conflict { .. }) => {
                let (entry, now) = bus.state_last(KEY).await?;
                if now == rev {
                    continue;
                }
                if entry.is_some_and(|e| PolicyDoc::parse(&e.value).as_ref() == Ok(doc)) {
                    return Ok(());
                }
                return Err(NotReady(format!(
                    "{KEY} moved before this write; read it and set again"
                ))
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(NotReady(format!(
        "other writes keep moving state before {KEY}; set again"
    ))
    .into())
}

/// Publish `text` as the current revision plus one: archive it, record the decision,
/// then make it current, each write fenced on the stream `identity` the caller captured
/// before it read anything the write depends on. A write stopped before its current key
/// is finished by the same text set again; the decision line is written once.
async fn publish(
    ctx: &Ctx,
    bus: &Bus,
    identity: i128,
    text: &str,
    w: &Write,
) -> anyhow::Result<i32> {
    let request = Request {
        text,
        author: &w.author,
        reason: &w.reason,
        thread: w.thread.as_deref(),
        date: hgl_ai_proto::utc_now_stamp(),
        if_revision: w.if_revision,
    };
    // An invalid request or document fails (exit 1) before any read; a hub that moved
    // or disagrees with its history is not ready (exit 3).
    request
        .document(1)
        .validate()
        .map_err(|e| anyhow::anyhow!(e))?;
    let (hub, rev) = hub_state(bus).await?;
    same_stream(bus, identity).await?;
    let plan = plan(&hub, &request).map_err(|e| anyhow::Error::from(NotReady(e)))?;
    let (doc, note) = match plan {
        Plan::Unchanged(n) => {
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({"key": KEY, "revision": n, "unchanged": true})
                );
            } else {
                println!("unchanged: revision {n} already has this text");
            }
            return Ok(EXIT_OK);
        }
        Plan::Finish(doc) => (doc, "finished"),
        Plan::Write(doc) => (doc, "published"),
    };
    if w.dry_run {
        if ctx.json {
            println!("{}", doc.to_json());
        } else {
            println!(
                "dry run: would write revision {} ({note}); wrote nothing",
                doc.revision
            );
        }
        return Ok(EXIT_OK);
    }
    // A finished write's archive is there already: the create-only write checks it is
    // this document, on this stream.
    archive(bus, &doc, identity).await?;
    same_stream(bus, identity).await?;
    bus.review_policy_decision(&decision_line(&doc), identity)
        .await?;
    make_current(bus, &doc, rev, identity).await?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({"key": KEY, "revision": doc.revision, "result": note})
        );
    } else {
        println!("{note} revision {}", doc.revision);
    }
    Ok(EXIT_OK)
}

/// Refuse a write whose hub state stream is no longer the one it read.
async fn same_stream(bus: &Bus, identity: i128) -> anyhow::Result<()> {
    anyhow::ensure!(
        bus.state_identity().await? == identity,
        "the hub's state changed during the write; reconcile the history"
    );
    Ok(())
}

fn print_doc(ctx: &Ctx, d: &PolicyDoc, in_force: Option<Result<(), String>>) {
    if ctx.json {
        // The stored document as is, so the current and archived reads compare whole;
        // whether it is in force goes to standard error.
        if let Some(Err(why)) = &in_force {
            eprintln!("hgl-ai: not in force: {}", single_line(why, 256));
        }
        println!("{}", d.to_json());
        return;
    }
    println!(
        "revision {} by {} at {}\nreason: {}",
        d.revision,
        single_line(&d.author, 128),
        d.date,
        single_line(&d.reason, 512)
    );
    if let Some(t) = &d.thread {
        println!("thread: {}", single_line(t, 128));
    }
    match in_force {
        Some(Ok(())) => println!("in force: yes"),
        Some(Err(why)) => println!("in force: no ({})", single_line(&why, 256)),
        None => {}
    }
    println!("\n{}", d.text.trim_end());
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let Top::Policy { cmd } = args.cmd;
    let bus = Bus::connect(&cfg).await?;
    match cmd {
        Cmd::Set { file, write } => {
            let f = std::fs::File::open(&file)
                .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let text = read_bounded(f, &file.display().to_string(), review_policy::MAX_TEXT)?;
            let identity = bus.state_identity().await?;
            publish(ctx, &bus, identity, &text, &write).await
        }
        Cmd::Revert { revision, write } => {
            // The source is read on the stream the write is fenced on.
            let identity = bus.state_identity().await?;
            let key = review_policy::revision_key(revision);
            let Some(old) = read_doc(&bus, &key).await? else {
                return Err(NotReady(format!("no {key}")).into());
            };
            publish(ctx, &bus, identity, &old.text, &write).await
        }
        Cmd::Show { revision: Some(n) } => {
            let key = review_policy::revision_key(n);
            let Some(d) = read_doc(&bus, &key).await? else {
                eprintln!("hgl-ai: no {key}");
                return Ok(EXIT_FAIL);
            };
            print_doc(ctx, &d, None);
            Ok(EXIT_OK)
        }
        Cmd::Show { revision: None } => {
            let Some(e) = bus.state_get(KEY).await? else {
                eprintln!("hgl-ai: no {KEY}");
                return Ok(EXIT_FAIL);
            };
            let d = PolicyDoc::parse(&e.value)
                .map_err(|e| anyhow::anyhow!("hub {KEY}: {}", single_line(&e, 256)))?;
            let kept = bus
                .state_get(&review_policy::revision_key(d.revision))
                .await?
                .map(|e| e.value);
            let in_force = review_policy::served(Some(&e.value), |_| kept).map(|_| ());
            print_doc(ctx, &d, Some(in_force));
            Ok(EXIT_OK)
        }
        Cmd::Log => {
            // Every revision is listed; an unreadable one is a record of its own and
            // fails the command.
            let mut code = EXIT_OK;
            for n in archived(&bus).await? {
                let key = review_policy::revision_key(n);
                let Some(e) = bus.state_get(&key).await? else {
                    continue;
                };
                match PolicyDoc::parse_at(&e.value, &key) {
                    Ok(d) if ctx.json => println!(
                        "{}",
                        serde_json::json!({"revision": d.revision, "author": d.author,
                            "date": d.date, "reason": d.reason, "thread": d.thread})
                    ),
                    Ok(d) => println!("{}", summary(&d)),
                    Err(err) => {
                        code = EXIT_FAIL;
                        let why = single_line(&err, 256);
                        if ctx.json {
                            println!("{}", serde_json::json!({"revision": n, "unreadable": why}));
                        } else {
                            println!("r{n} unreadable: {why}");
                        }
                    }
                }
            }
            Ok(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"stamp\"]\nmain = \"any\"\n";
    const TWO: &str = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"key\"]\nmain = \"any\"\n";

    /// A hub at `current`, archived when `kept`, with `next` archived after it.
    fn hub(current: Option<&PolicyDoc>, kept: bool, next: Option<&PolicyDoc>) -> Hub {
        let at = current.map_or(0, |c| c.revision);
        Hub {
            current: current.cloned(),
            current_archive: current.filter(|_| kept).cloned(),
            next_archive: next.cloned(),
            max_archived: next.map_or(if kept { at } else { 0 }, |n| n.revision),
        }
    }

    fn req(text: &str) -> Request<'_> {
        Request {
            text,
            author: "owner",
            reason: "why",
            thread: None,
            date: "20261220T120000Z".into(),
            if_revision: None,
        }
    }

    fn written(p: Result<Plan, String>) -> PolicyDoc {
        match p {
            Ok(Plan::Write(d)) => d,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn set_writes_the_current_revision_plus_one_and_skips_unchanged_text() {
        let first = written(plan(&hub(None, false, None), &req(ONE)));
        assert_eq!((first.revision, first.text.as_str()), (1, ONE));
        let h = hub(Some(&first), true, None);
        assert_eq!(plan(&h, &req(ONE)), Ok(Plan::Unchanged(1)));
        assert_eq!(written(plan(&h, &req(TWO))).revision, 2);
    }

    #[test]
    fn an_invalid_request_or_document_is_refused_before_any_plan() {
        let first = written(plan(&hub(None, false, None), &req(ONE)));
        let h = hub(Some(&first), true, None);
        for r in [
            Request {
                reason: " ",
                ..req(ONE)
            },
            Request {
                author: "",
                ..req(ONE)
            },
            Request {
                thread: Some("a\nb"),
                ..req(ONE)
            },
            req("[[rule]]\nid = \"r\"\n"),
            req("unknown = 1\n"),
        ] {
            assert!(plan(&h, &r).is_err(), "{:?}", r.text);
        }
    }

    /// PC-11: two writers that read one revision; the second is refused by revision.
    #[test]
    fn if_revision_refuses_a_moved_policy() {
        let first = written(plan(&hub(None, false, None), &req(ONE)));
        let h = hub(Some(&first), true, None);
        let at = |n| Request {
            if_revision: Some(n),
            ..req(TWO)
        };
        assert_eq!(written(plan(&h, &at(1))).revision, 2);
        assert_eq!(
            plan(&h, &at(0)),
            Err("review.policy is at revision 1, not 0".into())
        );
        let none = Request {
            if_revision: Some(0),
            ..req(ONE)
        };
        assert_eq!(written(plan(&hub(None, false, None), &none)).revision, 1);
    }

    /// PC-10: a write stopped between its archive and the current key is finished by the
    /// same set; any other text waits until it is. A base without its archive, or unlike
    /// it, and a history beyond the next revision are refused.
    #[test]
    fn a_stopped_write_is_finished_and_a_bad_history_refused() {
        let first = written(plan(&hub(None, false, None), &req(ONE)));
        let h = hub(Some(&first), true, None);
        let second = written(plan(&h, &req(TWO)));
        let stopped = hub(Some(&first), true, Some(&second));
        assert_eq!(plan(&stopped, &req(TWO)), Ok(Plan::Finish(second.clone())));
        assert!(
            plan(&stopped, &req(ONE))
                .unwrap_err()
                .contains("archived but not current")
        );
        // The very first write stopped the same way.
        assert_eq!(
            plan(&hub(None, false, Some(&first)), &req(ONE)),
            Ok(Plan::Finish(first.clone()))
        );
        assert!(
            plan(&hub(Some(&first), false, None), &req(TWO))
                .unwrap_err()
                .contains("has no archive")
        );
        let mut other = first.clone();
        other.reason = "rewritten".into();
        let unlike = Hub {
            current_archive: Some(other),
            ..hub(Some(&first), true, None)
        };
        assert!(plan(&unlike, &req(TWO)).unwrap_err().contains("differs"));
        let beyond = Hub {
            max_archived: 3,
            ..hub(Some(&first), true, None)
        };
        assert!(plan(&beyond, &req(TWO)).unwrap_err().contains("beyond"));
    }

    /// PC-11: of two pinned writers at one revision, one archived the next revision and
    /// stopped. Its own retry finishes it; the other, with the same text and another
    /// reason, is refused by revision rather than reported as its own write.
    #[test]
    fn a_pinned_set_finishes_only_its_own_stopped_write() {
        let first = written(plan(&hub(None, false, None), &req(ONE)));
        let h = hub(Some(&first), true, None);
        let pinned = |reason| Request {
            reason,
            if_revision: Some(1),
            date: "20261220T130000Z".into(),
            ..req(TWO)
        };
        let a = written(plan(&h, &pinned("a")));
        let stopped = hub(Some(&first), true, Some(&a));
        assert_eq!(plan(&stopped, &pinned("a")), Ok(Plan::Finish(a.clone())));
        assert_eq!(
            plan(&stopped, &pinned("b")),
            Err(
                "review.policy revision 2 is archived by another set: review.policy moved \
                 past revision 1; read it and set again"
                    .into()
            )
        );
        let other_author = Request {
            author: "w1",
            ..pinned("a")
        };
        assert!(
            plan(&stopped, &other_author)
                .unwrap_err()
                .contains("by another set")
        );
        // Unpinned, the same text finishes it under its own record.
        assert_eq!(plan(&stopped, &req(TWO)), Ok(Plan::Finish(a)));
    }

    #[test]
    fn a_history_at_the_last_revision_takes_no_more() {
        let mut last = written(plan(&hub(None, false, None), &req(ONE)));
        last.revision = u64::MAX;
        let h = hub(Some(&last), true, None);
        assert_eq!(
            plan(&h, &req(TWO)),
            Err(format!(
                "review.policy is at revision {}, the last; its history takes no more",
                u64::MAX
            ))
        );
    }

    #[test]
    fn the_decision_line_names_revision_time_and_reason() {
        let mut d = written(plan(&hub(None, false, None), &req(ONE)));
        assert_eq!(
            decision_line(&d),
            "review.policy r1 20261220T120000Z by owner: why"
        );
        d.thread = Some("q-12".into());
        d.reason = "two\nlines".into();
        assert_eq!(
            decision_line(&d),
            "review.policy r1 20261220T120000Z by owner: two\\nlines (thread q-12)"
        );
    }
}

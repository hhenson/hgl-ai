//! Review receipts, designer contract reads and architect objections as pull request comments. The
//! comment is saved first, masked, so a forge that is away holds back no other event,
//! and one worker writes. What the author wrote stands in a code block: there it
//! mentions nobody, refers to no issue and is no markup.
use super::{
    Ingress,
    due::{Due, Job, Trouble},
    figures::Source,
    landings,
    missed::{Missed, Scan, Which, create},
    ready,
};
use crate::{
    MAX_JSON,
    fact::{digest, exact_commit},
};
use hgl_ai_kit::hub::{is_head, is_host};
use hgl_ai_kit::{Check, Handled, Hub, HubError, Message, redact::redact};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

pub(super) const SUBJECT: &str = "evt.roles.receipt";
pub(super) const BLOCKED: &str = "evt.roles.blocked";
pub(super) const DONE: &str = "evt.roles.done";
const PREFIX: &str = "doc.forge.receipt.";
/// How far the receipts in EVT are saved: a start reads on from there.
const THROUGH: &str = "doc.forge.receipts";
/// The most characters of others that a [`block`] shows.
const SHOWN: usize = 60_000;
/// A longer line is broken between words: a code block does not wrap.
const WIDTH: usize = 100;

/// `[forge.receipt]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// A comment that could not be written is tried again after this.
    pub retry_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self { retry_s: 30 }
    }
}

impl Figures {
    pub(super) fn valid(self) -> crate::Result<Self> {
        if self.retry_s == 0 {
            return Err(crate::invalid("a figure of [forge.receipt] is 0"));
        }
        Ok(self)
    }
}

/// One comment, shared by receipts, contract reads and objections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Comment {
    /// The digest of the event's ID, or the objection's identity and part number.
    event: String,
    repo: String,
    pr: u64,
    /// Empty once it is settled: the forge has it then.
    text: String,
    settled: bool,
}

impl Comment {
    fn key(&self) -> String {
        format!("{PREFIX}{}", self.event)
    }

    fn name(&self) -> String {
        format!("{}#{}", self.repo, self.pr)
    }

    /// In the comment, so that a repeat finds it.
    fn marker(&self) -> String {
        format!("<!-- forge-receipt-{} -->", self.event)
    }
}

/// None: a batch, which v3's roles do not make.
fn receipt(msg: &Message) -> Result<Option<Comment>, Handled> {
    let refuse = || Handled::Refused("invalid review receipt".into());
    let body = &msg.body;
    if msg.env.kind != SUBJECT
        || msg.env.v != 2
        || !msg.env.sender.starts_with("bridge.")
        || !crate::schema::accepts("evt.roles.receipt.v2", body)
    {
        return Err(refuse());
    }
    if body.get("batch").is_some() {
        return Ok(None);
    }
    let about = msg.env.about.as_ref().ok_or_else(refuse)?;
    let repo = about.repo.clone().filter(|repo| body["repo"] == **repo);
    let pr = about.pr.filter(|pr| body["pr"] == *pr);
    Ok(Some(Comment {
        event: digest(&msg.env.id),
        repo: repo.ok_or_else(refuse)?,
        pr: pr.ok_or_else(refuse)?,
        text: text(body),
        settled: false,
    }))
}

fn contract_read(msg: &Message, outcome: &str) -> Option<Comment> {
    if msg.env.role.as_deref() != Some("designer") {
        return None;
    }
    let about = msg.env.about.as_ref()?;
    about
        .step
        .as_deref()
        .filter(|step| step.starts_with("read-"))?;
    let head = about.head.as_deref().filter(|head| is_head(head))?;
    let pr = about.pr.filter(|pr| *pr > 0)?;
    let repo = about.repo.clone()?;
    if msg.env.kind == DONE && (msg.body.get("for").is_some() || msg.body.get("ask").is_some()) {
        return None;
    }
    let said = block(msg.body["text"].as_str()?);
    let seq = msg.place.seq;
    Some(Comment {
        event: digest(&msg.env.id),
        repo,
        pr,
        text: format!(
            "Designer contract read: **{outcome}** for head {head} at EVT {seq}.\n\n{said}"
        ),
        settled: false,
    })
}

fn bridge(msg: &Message) -> bool {
    msg.env.sender.strip_prefix("bridge.").is_some_and(is_host)
}

/// A withheld sign-off can name the PR alone, without a task or a step.
fn objection(msg: &Message) -> Option<Vec<Comment>> {
    if msg.body.get("commit_refused").is_some() {
        return None;
    }
    let about = msg.env.about.as_ref()?;
    let repo = about.repo.as_ref()?;
    let pr = about.pr.filter(|pr| *pr > 0)?;
    let head = about.head.as_deref().filter(|head| exact_commit(head))?;
    let seq = msg.place.seq;
    let id = digest(&(&msg.env.id, head, seq));
    // Mask the whole objection before a boundary can divide a secret.
    let said = redact(&plain(msg.body["text"].as_str()?));
    let parts = parts(&said);
    let total = parts.len();
    Some(parts.into_iter().enumerate().map(|(index, part)| {
        let number = index + 1;
        Comment {
            event: format!("{id}-{number:08}"),
            repo: repo.clone(),
            pr,
            text: format!(
                "Architect sign-off: **withheld** for head {head} at EVT {seq}, part {number} of {total}.\n\n{}",
                fenced(part)
            ),
            settled: false,
        }
    }).collect())
}

/// Leave room for the heading, marker and both fences even in a run of backticks.
fn parts(text: &str) -> Vec<&str> {
    const MAX_FENCE: usize = 2000;
    let mut parts = Vec::new();
    let mut start = 0;
    let mut count = 0;
    let mut ticks = 0;
    for (at, ch) in text.char_indices() {
        if count == SHOWN || (ch == '`' && ticks == MAX_FENCE - 1) {
            parts.push(&text[start..at]);
            start = at;
            count = 0;
            ticks = 0;
        }
        count += 1;
        ticks = if ch == '`' { ticks + 1 } else { 0 };
    }
    parts.push(&text[start..]);
    parts
}

fn comments(msg: &Message) -> Result<Vec<Comment>, Handled> {
    // The subscription receives every role's result. Check the event contract
    // before deciding whether valid text belongs on a pull request.
    let (schema, outcome) = match (msg.env.kind.as_str(), msg.env.v) {
        (SUBJECT, _) => return receipt(msg).map(|one| one.into_iter().collect()),
        (BLOCKED, 1) => ("evt.roles.blocked.v1", "blocked"),
        (DONE, 2) => ("evt.roles.done.v2", "passed"),
        _ => return Err(Handled::Refused("unsupported role result".into())),
    };
    if !crate::schema::accepts(schema, &msg.body) {
        return Err(Handled::Refused("invalid role result".into()));
    }
    if !bridge(msg) {
        return Ok(Vec::new());
    }
    if msg.env.kind == BLOCKED && msg.env.role.as_deref() == Some("architect") {
        return Ok(objection(msg).unwrap_or_default());
    }
    Ok(contract_read(msg, outcome).into_iter().collect())
}

/// The comment's text, of a body that the schema accepts.
pub(super) fn text(body: &Value) -> String {
    let word = |key: &str| body[key].as_str().unwrap_or_default();
    let reviewer = &body["reviewer"];
    // A worker's role or a control seat's name, or v2's written name.
    let reviewer = [&reviewer["role"], &reviewer["name"], reviewer];
    let reviewer = reviewer.into_iter().find_map(Value::as_str);
    let mut said = format!(
        "Reviewer: {}, {}, {}",
        reviewer.unwrap_or_default(),
        word("family"),
        word("model")
    );
    if let Some(effort) = body["receipt_effort"].as_str() {
        said += &format!(", effort {effort}");
    }
    let findings = body["findings"].as_array().into_iter().flatten();
    let findings = findings.map(|f| format!("- {}", f["rule"].as_str().unwrap_or("(no rule)")));
    let disputes = body["disputes"].as_object().into_iter().flatten();
    let disputes = disputes.map(|(rule, end)| format!("- {rule}: {}", end.as_str().unwrap_or("?")));
    for (title, part) in [
        ("Evidence", word("evidence").to_owned()),
        ("Limitations", word("limitations").to_owned()),
        (
            "Rules that should have caught a finding",
            findings.collect::<Vec<_>>().join("\n"),
        ),
        ("Disputes", disputes.collect::<Vec<_>>().join("\n")),
    ] {
        if !part.trim().is_empty() {
            said += &format!("\n\n{title}:\n{}", part.trim_end());
        }
    }
    let mut head = format!(
        "Review receipt: **{}** for head {}, on main {}",
        word("verdict"),
        word("head"),
        word("main")
    );
    if let Some(base) = body["review_base"].as_str() {
        head += &format!(", without what is in {base}");
    }
    format!("{head}.\n\n{}", block(&said))
}

/// The text of others in a code block that nothing in it ends: masked, and cut if it is
/// too long, which is said below the block.
pub(super) fn block(said: &str) -> String {
    // Masked before it is cut or broken: a part of a secret has no shape.
    let said = redact(&plain(said));
    let (said, cut) = match said.char_indices().nth(SHOWN) {
        Some((end, _)) => (&said[..end], "\n\nThe rest is left out: it is too long."),
        None => (said.as_str(), ""),
    };
    format!("{}{cut}", fenced(&broken(said)))
}

fn fenced(said: &str) -> String {
    let fence = fence(said);
    format!("{fence}text\n{said}\n{fence}")
}

/// What stands before a saved comment's code block, and the block's fence.
static OPENING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:Review receipt: \*\*(?:clean|findings)\*\* for head [0-9a-f]{40}, on main [0-9a-f]{40}",
        r"(?:, without what is in [0-9a-f]{40})?|",
        r"Designer contract read: \*\*(?:blocked|passed)\*\* for head [0-9a-f]{40} at EVT [0-9]+|",
        r"Architect sign-off: \*\*withheld\*\* for head [0-9a-f]{40} at EVT [0-9]+, part [1-9][0-9]* of [1-9][0-9]*",
        r")\.\n\n(`{3,})text\n",
    ))
    .expect("opening pattern")
});

/// Closing references in generated comments count only after the code block.
/// The form alone decides, whoever wrote the comment.
pub(super) fn outside_block(comment: &str) -> &str {
    let Some(opening) = OPENING.captures(comment) else {
        return comment;
    };
    let rest = &comment[opening[0].len()..];
    // The first run as long as the fence. No shorter one can close the block.
    rest.find(&opening[1]).map_or(comment, |end| &rest[end..])
}

/// Without control characters but the line end and the tab.
fn plain(text: &str) -> String {
    let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
    text.chars().filter(keep).collect()
}

fn broken(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut width = 0;
    for word in text.split_inclusive([' ', '\n']) {
        let long = word.trim_end().chars().count();
        if width > 0 && width + long > WIDTH {
            out.push('\n');
            width = 0;
        }
        out.push_str(word);
        width = if word.ends_with('\n') {
            0
        } else {
            width + word.chars().count()
        };
    }
    out
}

/// Longer than any run of backticks in the text, so nothing there closes the block.
fn fence(text: &str) -> String {
    let runs = text.split(|c: char| c != '`').map(str::len);
    "`".repeat(runs.max().unwrap_or(0).max(2) + 1)
}

/// A designer's block and an architect's objection share a subject. Each must
/// resume from its own position, including when an older Forge saved only reads.
struct Cursor {
    missed: Missed,
    role: Option<&'static str>,
}

impl Cursor {
    fn accepts(&self, msg: &Message) -> bool {
        self.missed.kind() == msg.env.kind
            && self
                .role
                .is_none_or(|role| msg.env.role.as_deref() == Some(role))
    }
}

/// What is not settled, by document. A start finds it in the documents again.
pub(super) struct Receipts {
    pub(in crate::adaptor) figures: Source<Figures>,
    due: Due,
    cursors: [Cursor; 4],
}

impl Receipts {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.receipt.valid()),
            due: Due::new(
                "a review receipt, contract read or architect objection is not on its pull request",
            ),
            cursors: [
                Cursor {
                    missed: Missed::new(
                        SUBJECT,
                        THROUGH,
                        "a review receipt among them may not be on its pull request",
                    )
                    .starting_now(),
                    role: None,
                },
                Cursor {
                    missed: Missed::new(
                        BLOCKED,
                        "doc.forge.contract-read-blocked",
                        "a blocked contract read among them may not be on its pull request",
                    ),
                    role: Some("designer"),
                },
                Cursor {
                    missed: Missed::new(
                        DONE,
                        "doc.forge.contract-read-done",
                        "a passed contract read among them may not be on its pull request",
                    ),
                    role: Some("designer"),
                },
                Cursor {
                    missed: Missed::new(
                        BLOCKED,
                        "doc.forge.architect-objection",
                        "an architect objection among them may not be on its pull request",
                    ),
                    role: Some("architect"),
                },
            ],
        }
    }

    /// How far the read of EVT is, while one runs.
    pub fn reading(&self) -> Option<String> {
        self.cursors
            .iter()
            .find_map(|cursor| cursor.missed.reading())
    }

    pub fn check(&self) -> Check {
        let (Figures { retry_s }, wrong) = self.figures.now();
        let figures = format!("retry_s {retry_s}");
        let gone = self
            .cursors
            .iter()
            .filter_map(|cursor| cursor.missed.gone())
            .collect::<Vec<_>>();
        let told = gone
            .iter()
            .map(|gone| format!("; {gone}"))
            .collect::<String>();
        match (self.due.trouble(), wrong) {
            (None, None) if gone.is_empty() => Check::ok("receipt", figures),
            (None, None) => Check::warn(
                "receipt",
                format!("{figures}{told}"),
                "nothing waits for a receipt, contract read or architect objection; the next start clears this",
            ),
            (Some(((pr, why), more)), _) => Check::warn(
                "receipt",
                format!("{figures}; {pr} has a comment waiting: {why}; {more} more{told}"),
                "let the forge token read and write comments on pull requests",
            ),
            (None, Some(why)) => Check::warn(
                "receipt",
                format!("{figures}, as last read: {why}{told}"),
                "correct [forge.receipt] in the host file",
            ),
        }
    }
}

pub(super) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    let comments = match comments(msg) {
        Ok(comments) if comments.is_empty() => return Handled::Done,
        Ok(comments) => comments,
        Err(refused) => return refused,
    };
    let Some(cursor) = ingress
        .receipts
        .cursors
        .iter()
        .find(|cursor| cursor.accepts(msg))
    else {
        return Handled::Done;
    };
    if cursor.missed.leaves_out(&msg.place) {
        return Handled::Done;
    }
    for comment in &comments {
        if take(ingress, hub, comment, None).await.is_err() {
            return Handled::Stuck("could not save the pull request comment".into());
        }
    }
    cursor.missed.passed(hub, &msg.place).await;
    Handled::Done
}

// An event that comes again does not change its saved comment.
async fn take(
    ingress: &Ingress,
    hub: &dyn Hub,
    comment: &Comment,
    scan: Option<&mut Scan<'_>>,
) -> Result<(), HubError> {
    if ready::ours(ingress, &comment.repo).is_none() {
        return Ok(());
    }
    let key = comment.key();
    match hub.doc_get(&key).await? {
        Some(doc) if doc.value["settled"] == true => return Ok(()),
        Some(_) => (),
        None => {
            super::recovery::mark(hub, &key).await?;
            create(hub, &key, json!(comment)).await?;
        }
    }
    Scan::renew(scan, hub, &key).await?;
    ingress.receipts.due.add(key, hub.clock().now());
    Ok(())
}

/// Before the first event: what a stop left, and comments from each event kind since
/// its last saved event. The consumer does not give one that it passed before this kind was
/// among its filters (#3469).
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    catch_up(ingress, Which::All).await?;
    let hub = ingress.hub.as_ref();
    for doc in ingress.unfinished(PREFIX).await? {
        ingress.receipts.due.add(doc.name, hub.clock().now());
    }
    Ok(())
}

/// Save each event in EVT since the last one of its kind that was saved.
pub(super) async fn catch_up(ingress: &Ingress, which: Which) -> crate::Result<()> {
    let hub = &super::later::ServiceHub::startup(ingress);
    let unread = |error: hgl_ai_kit::HubError| {
        hub.failure(format!(
            "save receipts recovery progress: {}",
            hgl_ai_kit::redact::redact(&error.to_string())
        ))
    };
    for cursor in &ingress.receipts.cursors {
        let Some(mut scan) = cursor.missed.scan(ingress, which).await? else {
            continue;
        };
        while let Some(msg) = scan.next().await? {
            if !cursor.accepts(&msg) {
                continue;
            }
            if let Ok(comments) = comments(&msg) {
                for comment in &comments {
                    take(ingress, hub, comment, Some(&mut scan))
                        .await
                        .map_err(unread)?;
                }
            }
        }
        scan.finish().await.map_err(unread)?;
    }
    Ok(())
}

struct Post<'a>(&'a Ingress);

#[async_trait::async_trait]
impl Job for Post<'_> {
    fn retry_s(&self) -> u32 {
        self.0.receipts.figures.now().0.retry_s
    }

    async fn attempt(&self, key: &str) -> Result<(), Trouble> {
        attempt(self.0, key).await
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    ingress.receipts.due.work(&*clock, &Post(&ingress)).await;
}

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), Trouble> {
    const HUB: &str = "the hub could not be read or written";
    let hub = ingress.hub.as_ref();
    let failed = |_| (key.to_owned(), HUB.to_owned());
    let ticket = super::recovery::ticket(hub, key).await.map_err(failed)?;
    let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
        return Ok(());
    };
    let Ok(mut comment) = serde_json::from_value::<Comment>(doc.value) else {
        return Err((key.to_owned(), "its document is not readable".into()));
    };
    if comment.settled {
        super::recovery::clear(hub, key, ticket).await;
        return Ok(());
    }
    // The row can have left the settings since.
    if let Some((repo, writer)) = ready::ours(ingress, &comment.repo) {
        let posted = post(
            landings::By {
                hub,
                repo,
                writer,
                settle_s: ingress.writes.settle_s(),
                accepted: &ingress.comments,
            },
            &comment,
        )
        .await;
        posted.map_err(|why| (comment.name(), why))?;
        ingress.changed(&comment.repo, comment.pr);
    }
    comment.settled = true;
    comment.text.clear();
    match hub.doc_update(key, json!(comment), doc.revision).await {
        Ok(_) => {
            super::recovery::clear(hub, key, ticket).await;
            Ok(())
        }
        Err(HubError::Conflict { .. }) => Ok(()),
        Err(_) => Err((comment.name(), HUB.into())),
    }
}

// Also on one that is closed or has a new head: the comment names the head.
async fn post(by: landings::By<'_>, comment: &Comment) -> Result<(), String> {
    let repo = by.repo;
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let path = format!("{api}/pulls/{}", comment.pr);
    let pull = repo.get_opt("pull request", &path, MAX_JSON).await;
    let Some(pull) = pull.map_err(|_| "the pull request could not be read")? else {
        tracing::warn!(pr=%comment.name(), "a pull request for a saved comment is gone from the forge");
        return Ok(());
    };
    if pull["number"] != comment.pr {
        return Err("the forge answered with another pull request".into());
    }
    let marker = comment.marker();
    landings::comment_once(by, comment.pr, &comment.text, &marker, None).await
}

#[cfg(test)]
impl Receipts {
    /// Once the worker has tried all that is due by now.
    pub async fn idle(&self, now: hgl_ai_kit::Time) {
        self.due.idle(now).await;
    }
}

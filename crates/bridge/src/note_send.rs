//! The private send endpoint of one turn (hgl-ai#475): inside a bridge turn,
//! `hgl-ai note send` submits a draft to the bridge and never publishes itself. The
//! bridge stamps the headers it knows (the sender, the task's repository, issue and
//! head, and the Ready authorship), checks the Ready state (a clean tree at the pushed
//! head), signs and publishes with its own key, and answers with the sequence and the
//! stamped header for the Ready or Blocked comment.
//!
//! The endpoint is one loopback listener per turn, with a random per-turn token in the
//! turn's environment. The draft cannot name its sender; the token keeps another local
//! process from speaking for the turn.

use std::fmt::Write as _;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _};
use hgl_ai_bus::MAX_NOTE_BYTES;
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Kind, Note, NotePriority, ReadyAuthors, Seat, TaskClass};
use hgl_ai_tree::{Git, TaskFile};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::bus::BusApi;

/// The address of the turn's send endpoint (`<loopback IPv4>:<port>`).
pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
/// The per-turn token the endpoint requires.
pub const TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";

/// Longest request taken: a note's payload limit plus room for the envelope's fields.
/// JSON escaping of a body can take six bytes per input byte, so the bound leaves for it.
const MAX_REQUEST: usize = MAX_NOTE_BYTES * 7 + 64 * 1024;
/// Longest answer taken by the client; it carries the stamped note back.
const MAX_REPLY: usize = MAX_NOTE_BYTES * 7 + 128 * 1024;
/// One local exchange, including the bridge's Ready checks.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);
/// Connection handlers kept in flight at once; a turn needs one, two at most.
const MAX_IN_FLIGHT: usize = 8;

/// A note an agent asks the bridge to send. Only these fields come from the agent:
/// `to`, `kind`, `body`, `priority`, `class`, `branch` and `base`. `repo`, `issue`,
/// `head` and `from` are legacy task headers that an older caller may still pass: a task
/// turn drops them, and a turn with no task record uses the first three as its target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draft {
    pub to: Seat,
    pub kind: Kind,
    #[serde(default)]
    pub priority: NotePriority,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TaskClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Seat>,
}

/// A note the bridge sent, with the header it stamped into it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sent {
    pub seq: u64,
    pub duplicate: bool,
    pub note: Note,
    /// `HGL_STATE` `main` at send for a Ready, or the reviewed main from `task.json`
    /// for a Receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// The turn binding.
    pub family: String,
    pub model: String,
    pub runtime: String,
}

impl Sent {
    /// The header a Ready or Blocked comment uses, e.g.
    /// `hgl-ai#475 head=<sha> main=<sha> family=gpt model=<model>`.
    pub fn stamped(&self) -> String {
        let mut s = match (&self.note.repo, self.note.issue) {
            (Some(repo), issue) if issue > 0 => format!("{repo}#{issue}"),
            (Some(repo), _) => repo.clone(),
            (None, issue) if issue > 0 => format!("#{issue}"),
            (None, _) => String::new(),
        };
        if let Some(head) = &self.note.head {
            let _ = write!(s, " head={head}");
        }
        if let Some(main) = &self.main {
            let _ = write!(s, " main={main}");
        }
        let _ = write!(
            s,
            " family={} model={} runtime={}",
            self.family, self.model, self.runtime
        );
        s.trim_start().to_string()
    }
}

/// What the bridge knows about the turn whose notes it stamps: the sender and binding
/// from the seat loop, and the task record from `task.json` (`None` in an inbox turn).
pub struct TurnContext {
    pub seat: Seat,
    pub task: Option<TaskFile>,
    /// The checkout whose `HEAD` an implementor Ready reports, and whose cleanliness
    /// and pushed branch the Ready check reads: `<task dir>/src`, or the inbox.
    pub checkout: PathBuf,
    pub git: Git,
    pub family: String,
    pub model: String,
    pub runtime: String,
    pub controller: Seat,
    /// Whether the turn's seat is triage (high-priority assignments).
    pub triage: bool,
}

impl TurnContext {
    /// Stamp `draft` and publish it; the error is the refusal shown to the turn.
    pub async fn send<B: BusApi>(&self, bus: &B, draft: Draft) -> Result<Sent, String> {
        let mut note = Note::new(
            self.seat.clone(),
            draft.to.clone(),
            draft.kind,
            draft.body.clone(),
        );
        note.priority = draft.priority;
        note.class = draft.class;
        note.branch = draft.branch.clone();
        note.base = draft.base.clone();
        match &self.task {
            Some(task) => {
                // The task record is the header: an agent's claim can never replace it,
                // and a note about another issue names it in the body.
                note.repo = Some(task.repo.clone());
                note.issue = task.issue;
                if task.review {
                    // The reviewer's head is the one assigned to the review.
                    note.head = task.head.clone();
                } else {
                    match self.tree_head().await {
                        Ok(head) => {
                            note.head = Some(head.clone());
                            if draft.kind == Kind::Ready {
                                self.check_ready(task, &head).await?;
                                let mut families = task.families.clone();
                                families.sort();
                                families.dedup();
                                note.ready_authors = Some(ReadyAuthors {
                                    task: task.task(),
                                    families,
                                });
                            }
                        }
                        // A note that needs no head (a question or a blockage) still goes
                        // out when the checkout cannot name one; a head-needing note fails.
                        Err(e) if draft.kind.needs_head() => return Err(e),
                        Err(_) => {}
                    }
                }
            }
            None => {
                // A turn with no task record keeps the target it is given.
                note.repo = draft.repo.clone().filter(|repo| !repo.is_empty());
                note.issue = draft.issue.unwrap_or(0);
                note.head = draft.head.clone();
            }
        }
        if note.priority == NotePriority::High
            && (note.sender == note.recipient
                || !note.may_prioritize(&self.controller, self.triage, &note.recipient))
        {
            return Err(refusal(
                "high priority is reserved for the controller and triage assignments, never self-sent",
            ));
        }
        note.validate().map_err(refusal)?;
        let main = match draft.kind {
            Kind::Ready => self.main_at(bus, note.repo.as_deref()).await,
            Kind::Receipt => self.task.as_ref().and_then(|task| task.main.clone()),
            _ => None,
        };
        let receipt = bus
            .send_receipt(&note)
            .boxed()
            .await
            .map_err(|e| refusal(format!("the hub refused the note: {e}")))?;
        if let Some(event) = hgl_ai_proto::Event::for_note(&note) {
            bus.publish_event_best_effort(event).boxed().await;
        }
        Ok(Sent {
            seq: receipt.seq,
            duplicate: receipt.duplicate,
            note,
            main,
            family: self.family.clone(),
            model: self.model.clone(),
            runtime: self.runtime.clone(),
        })
    }

    /// The tree's `HEAD`: the implementor's head for every note of the turn.
    async fn tree_head(&self) -> Result<String, String> {
        let out = self
            .git_run(vec!["rev-parse".into(), "HEAD".into()])
            .await?;
        let head = out.trim().to_string();
        if !hgl_ai_proto::turns::is_head(&head) {
            return Err(refusal(format!(
                "the task tree's HEAD is not a full commit id: {}",
                single_line(&head, 80)
            )));
        }
        Ok(head)
    }

    /// A Ready is only sent from a clean tree at the branch's pushed head (hgl-ai#475):
    /// the bridge names both commits when they differ.
    async fn check_ready(&self, task: &TaskFile, head: &str) -> Result<(), String> {
        let status = self
            .git_run(vec!["status".into(), "--porcelain".into()])
            .await
            .map_err(|e| refusal(format!("Ready refused: cannot read the task tree: {e}")))?;
        let changed = status.lines().filter(|line| !line.is_empty()).count();
        if changed > 0 {
            return Err(refusal(format!(
                "Ready refused: the task tree has {changed} uncommitted change(s); commit and \
                 push them first"
            )));
        }
        let Some(branch) = task.branch.as_deref().filter(|branch| !branch.is_empty()) else {
            return Err(refusal(format!(
                "Ready refused: the task's branch is unknown, so tree HEAD {head} cannot be \
                 checked against origin"
            )));
        };
        let refname = format!("refs/heads/{branch}");
        let listed = self
            .git_run(vec!["ls-remote".into(), "origin".into(), refname.clone()])
            .await
            .map_err(|e| {
                refusal(format!(
                    "Ready refused: cannot read the pushed head of {branch}: {e}"
                ))
            })?;
        let pushed = listed.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name == refname && hgl_ai_proto::turns::is_head(sha)).then(|| sha.to_string())
        });
        match pushed {
            Some(pushed) if pushed == head => Ok(()),
            Some(pushed) => Err(refusal(format!(
                "Ready refused: tree HEAD {head} is not the pushed head {pushed} of {branch}; \
                 push it first"
            ))),
            None => Err(refusal(format!(
                "Ready refused: branch {branch} has no pushed head (tree HEAD {head}); push it \
                 first"
            ))),
        }
    }

    /// `HGL_STATE` `main` at send, when it names the task's repository.
    async fn main_at<B: BusApi>(&self, bus: &B, repo: Option<&str>) -> Option<String> {
        let repo = repo?;
        let text = bus.state_get("main").boxed().await.ok().flatten()?;
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if !words
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(repo))
                || words.next() != Some("main")
            {
                continue;
            }
            if let Some(sha) = words.next().filter(|sha| hgl_ai_proto::turns::is_head(sha)) {
                return Some(sha.to_string());
            }
        }
        None
    }

    async fn git_run(&self, args: Vec<String>) -> Result<String, String> {
        let git = self.git.clone();
        let cwd = self.checkout.clone();
        let joined = args.join(" ");
        let out = tokio::task::spawn_blocking(move || git.run(&cwd, args))
            .await
            .map_err(|e| refusal(format!("git {joined}: {e}")))?
            .map_err(|e| refusal(format!("git {joined}: {e}")))?;
        Ok(out)
    }
}

/// A refusal is one bounded, redacted line shown in the turn.
fn refusal(message: impl std::fmt::Display) -> String {
    single_line(&message.to_string(), 1024)
}

/// The turn's server side: stamping through a [`TurnContext`].
pub trait Handler: Sync {
    fn send<'a>(
        &'a self,
        draft: Draft,
    ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>>;
}

/// `TurnContext` plus the bridge's bus, as the endpoint's handler.
pub struct TurnHandler<'a, B: BusApi> {
    pub context: &'a TurnContext,
    pub bus: &'a B,
}

impl<B: BusApi> Handler for TurnHandler<'_, B> {
    fn send<'a>(
        &'a self,
        draft: Draft,
    ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
        Box::pin(async move { self.context.send(self.bus, draft).await })
    }
}

/// One turn's private listener.
pub struct Endpoint {
    listener: TcpListener,
    token: String,
}

impl Endpoint {
    /// Bind a loopback port and make the per-turn token. Refused when the OS cannot give
    /// entropy: the turn must not start with a predictable credential.
    pub async fn bind() -> std::io::Result<Endpoint> {
        let token = token().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("the turn needs OS randomness for its note send token: {e}"),
            )
        })?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        Ok(Endpoint { listener, token })
    }

    pub fn address(&self) -> String {
        self.listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Serve until `stop` changes. In-flight exchanges are finished first.
    pub async fn serve<H: Handler + ?Sized>(&self, mut stop: watch::Receiver<bool>, handler: &H) {
        let mut in_flight: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
            FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) if in_flight.len() < MAX_IN_FLIGHT => {
                        in_flight.push(Box::pin(self.exchange(stream, handler)));
                    }
                    Ok(_) => {
                        // More connections than a turn ever makes: refuse by closing.
                    }
                    Err(e) => {
                        tracing::warn!("note send endpoint: {e}");
                        break;
                    }
                },
                Some(()) = in_flight.next(), if !in_flight.is_empty() => {}
            }
        }
        while in_flight.next().await.is_some() {}
    }

    async fn exchange<H: Handler + ?Sized>(&self, stream: TcpStream, handler: &H) {
        let _ = tokio::time::timeout(EXCHANGE_TIMEOUT, self.exchange_inner(stream, handler)).await;
    }

    async fn exchange_inner<H: Handler + ?Sized>(&self, stream: TcpStream, handler: &H) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        let read = match reader.read_until(b'\n', &mut line).await {
            Ok(n) => n,
            Err(_) => return,
        };
        let reply = if read > MAX_REQUEST {
            Reply::error("the note request is over the size limit")
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(request) if tokens_equal(&request.token, &self.token) => {
                    match handler.send(request.draft).await {
                        Ok(sent) => Reply::ok(sent),
                        Err(message) => Reply::error(message),
                    }
                }
                Ok(_) => Reply::error("the send endpoint refused the turn token"),
                Err(e) => Reply::error(format!("not a note request: {e}")),
            }
        };
        if let Ok(mut encoded) = serde_json::to_vec(&reply) {
            encoded.push(b'\n');
            let _ = write.write_all(&encoded).await;
            let _ = write.flush().await;
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    draft: Draft,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<Sent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Reply {
    fn ok(sent: Sent) -> Reply {
        Reply {
            ok: Some(sent),
            error: None,
        }
    }

    fn error(message: impl std::fmt::Display) -> Reply {
        Reply {
            ok: None,
            error: Some(refusal(message)),
        }
    }
}

/// Submit `draft` to the turn's bridge endpoint and return what it sent.
pub async fn submit(endpoint: &str, token: &str, draft: Draft) -> Result<Sent, String> {
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|_| format!("invalid note send endpoint {endpoint:?}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("note send endpoint {endpoint} is not loopback"));
    }
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await.map_err(|e| {
            format!("cannot reach the bridge's note send endpoint at {endpoint}: {e}")
        })?;
        let request = Request {
            token: token.to_string(),
            draft,
        };
        let mut encoded = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        encoded.push(b'\n');
        stream
            .write_all(&encoded)
            .await
            .map_err(|e| format!("writing to the bridge's note send endpoint: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("writing to the bridge's note send endpoint: {e}"))?;
        let mut reader = BufReader::new(stream.take(MAX_REPLY as u64));
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| format!("reading the bridge's answer: {e}"))?;
        if read == 0 {
            return Err("the bridge's note send endpoint closed without an answer".to_string());
        }
        let reply: Reply =
            serde_json::from_slice(&line).map_err(|e| format!("not a note send answer: {e}"))?;
        match (reply.ok, reply.error) {
            (Some(sent), None) => Ok(sent),
            (None, Some(message)) => Err(message),
            _ => Err("malformed note send answer".to_string()),
        }
    };
    tokio::time::timeout(EXCHANGE_TIMEOUT, exchange)
        .await
        .map_err(|_| "the bridge's note send endpoint did not answer in time".to_string())?
}

/// Compare the per-turn token without an early exit on a mismatch.
fn tokens_equal(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    if given.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in given.iter().zip(expected) {
        diff |= a ^ b;
    }
    diff == 0
}

/// A 256-bit token from OS randomness. Without it there is no token: a turn must not
/// start with a guessable per-turn credential (hgl-ai#876 r5).
fn token() -> std::io::Result<String> {
    token_from(|bytes| {
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    })
}

/// [`token`] with its entropy source injected, so the failure path is testable.
fn token_from(
    mut entropy: impl FnMut(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    entropy(&mut bytes)?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Family, NotePriority, TaskClass};
    use hgl_ai_tree::testing::{commit, git, remote};

    use crate::fake::FakeBus;

    fn seat(name: &str) -> Seat {
        Seat::new(name).unwrap()
    }

    fn task_file(review: bool, branch: &str, head: Option<String>, start: &str) -> TaskFile {
        serde_json::from_value(serde_json::json!({
            "seat": "w1", "repo": "demo", "issue": 1, "review": review,
            "head": head, "branch": branch, "base": "origin/main",
            "main": "a".repeat(40), "start": start, "created_at": "20261203T000000Z",
            "families": ["gpt", "claude", "gpt"],
        }))
        .unwrap()
    }

    fn ready_draft() -> Draft {
        Draft {
            to: seat("controller"),
            kind: Kind::Ready,
            priority: NotePriority::Normal,
            body: "[gpt] Ready\n".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("wrong".into()),
            issue: Some(99),
            head: Some("f".repeat(40)),
            from: Some(Seat::owner()),
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        bare: PathBuf,
        git: Git,
        seed: PathBuf,
        branch: String,
        head: String,
        bus: FakeBus,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let git = git(tmp.path());
        let (bare, seed) = remote(&git, tmp.path(), "demo");
        let branch = "q1-work".to_string();
        git.run(&seed, ["checkout", "--quiet", "-b", &branch])
            .unwrap();
        let head = commit(&git, &seed, "work.txt", "work\n", "work");
        git.run(&seed, ["push", "--quiet", "origin", &branch])
            .unwrap();
        Fixture {
            _tmp: tmp,
            bare,
            git,
            seed,
            branch,
            head: head.clone(),
            bus: FakeBus::default(),
        }
    }

    fn context(f: &Fixture, task: Option<TaskFile>) -> TurnContext {
        TurnContext {
            seat: seat("w1"),
            task,
            checkout: f.seed.clone(),
            git: f.git.clone(),
            family: "gpt".into(),
            model: "gpt-6.2-sol".into(),
            runtime: "codex".into(),
            controller: seat("controller"),
            triage: false,
        }
    }

    #[tokio::test]
    async fn a_task_turn_stamps_the_task_and_drops_every_claim() {
        let f = fixture();
        f.bus
            .set_state("main", &format!("demo main {}\n", "b".repeat(40)));
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(sent.seq, 1);
        assert!(!sent.duplicate);
        assert_eq!(sent.note.sender, seat("w1"));
        assert_eq!(sent.note.recipient, seat("controller"));
        assert_eq!(sent.note.repo.as_deref(), Some("demo"));
        assert_eq!(sent.note.issue, 1);
        assert_eq!(sent.note.head.as_deref(), Some(f.head.as_str()));
        let authors = sent.note.ready_authors.as_ref().unwrap();
        assert_eq!(authors.task.issue, 1);
        assert_eq!(authors.families, [Family::Claude, Family::Gpt]);
        assert_eq!(sent.main, Some("b".repeat(40)));
        assert_eq!(sent.family, "gpt");
        assert_eq!(sent.model, "gpt-6.2-sol");
        assert_eq!(sent.runtime, "codex");
        let sent_notes = f.bus.sent();
        assert_eq!(sent_notes.len(), 1);
        assert_eq!(sent_notes[0], sent.note);
        assert_eq!(
            f.bus.events_published(),
            [hgl_ai_proto::Event::for_note(&sent.note).unwrap()]
        );
        assert!(sent.stamped().contains("demo#1 head="));
        assert!(sent.stamped().contains("main="));
    }

    #[tokio::test]
    async fn an_event_publish_failure_does_not_undo_an_acknowledged_ready() {
        let f = fixture();
        f.bus.fail_event_publishes(1);
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let sent = ctx.send(&f.bus, ready_draft()).await.unwrap();
        assert_eq!(f.bus.sent(), [sent.note]);
        assert!(f.bus.events_published().is_empty());
    }

    #[tokio::test]
    async fn a_turn_with_no_task_keeps_the_explicit_target_and_the_bridge_sender() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            controller: seat("controller"),
            triage: false,
        };
        let head = "c".repeat(40);
        let draft = Draft {
            to: seat("r1"),
            kind: Kind::Review,
            priority: NotePriority::Normal,
            body: "[claude] Review\n".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("alpha".into()),
            issue: Some(9),
            head: Some(head.clone()),
            from: Some(Seat::owner()),
        };
        let sent = ctx.send(&bus, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("controller"));
        assert_eq!(sent.note.repo.as_deref(), Some("alpha"));
        assert_eq!(sent.note.issue, 9);
        assert_eq!(sent.note.head, Some(head));
        assert!(sent.note.ready_authors.is_none());
        assert_eq!(sent.main, None);
    }

    #[tokio::test]
    async fn a_reviewer_stamps_the_assigned_head_not_the_merge_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let assigned = "d".repeat(40);
        let ctx = TurnContext {
            seat: seat("r1"),
            task: Some(task_file(
                true,
                "review/pr",
                Some(assigned.clone()),
                &assigned,
            )),
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            controller: seat("controller"),
            triage: false,
        };
        let draft = Draft {
            to: seat("controller"),
            kind: Kind::Receipt,
            priority: NotePriority::Normal,
            body: "{\"verdict\":\"clean\"}".into(),
            class: None,
            branch: None,
            base: None,
            repo: Some("wrong".into()),
            issue: Some(8),
            head: Some("e".repeat(40)),
            from: Some(Seat::owner()),
        };
        let sent = ctx.send(&bus, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("r1"));
        assert_eq!(sent.note.repo.as_deref(), Some("demo"));
        assert_eq!(sent.note.issue, 1);
        assert_eq!(sent.note.head, Some(assigned));
        assert_eq!(sent.main, Some("a".repeat(40)));
    }

    #[tokio::test]
    async fn ready_refuses_a_dirty_tree() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        std::fs::write(f.seed.join("work.txt"), "uncommitted\n").unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("Ready refused") && err.contains("uncommitted"),
            "{err}"
        );
        assert!(f.bus.sent().is_empty());
    }

    #[tokio::test]
    async fn ready_refuses_a_tree_head_that_is_not_pushed_and_names_both() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        let local = commit(&f.git, &f.seed, "work.txt", "local\n", "local");
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(err.contains("Ready refused"), "{err}");
        assert!(err.contains(&local), "the tree head must be named: {err}");
        assert!(
            err.contains(&f.head),
            "the pushed head must be named: {err}"
        );
        assert!(f.bus.sent().is_empty());
    }

    #[tokio::test]
    async fn ready_refuses_a_branch_with_no_pushed_head() {
        let f = fixture();
        let task = task_file(false, "q1-other", None, &f.head);
        let ctx = context(&f, Some(task));
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(
            err.contains("has no pushed head") && err.contains(&f.head),
            "{err}"
        );
    }

    struct OwnedHandler {
        context: TurnContext,
        bus: FakeBus,
    }

    impl Handler for OwnedHandler {
        fn send<'a>(
            &'a self,
            draft: Draft,
        ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
            Box::pin(async move { self.context.send(&self.bus, draft).await })
        }
    }

    #[tokio::test]
    async fn the_endpoint_requires_the_turn_token_and_answers_with_the_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = FakeBus::default();
        let ctx = TurnContext {
            seat: seat("controller"),
            task: None,
            checkout: tmp.path().to_path_buf(),
            git: Git::default(),
            family: "claude".into(),
            model: "claude-opus-5-5".into(),
            runtime: "claude".into(),
            controller: seat("controller"),
            triage: false,
        };
        let endpoint = Endpoint::bind().await.unwrap();
        let (address, token) = (endpoint.address(), endpoint.token().to_string());
        let (stop, stopped) = watch::channel(false);
        let handler = OwnedHandler {
            context: ctx,
            bus: bus.clone(),
        };
        let server = tokio::spawn(async move { endpoint.serve(stopped, &handler).await });
        let draft = Draft {
            to: seat("w1"),
            kind: Kind::Assign,
            priority: NotePriority::High,
            body: "take it\n".into(),
            class: Some(TaskClass::Complex),
            branch: None,
            base: None,
            repo: Some("alpha".into()),
            issue: Some(17),
            head: None,
            from: Some(Seat::owner()),
        };
        let err = submit(&address, "not-the-token", draft.clone())
            .await
            .unwrap_err();
        assert!(err.contains("token"), "{err}");
        let sent = submit(&address, &token, draft).await.unwrap();
        assert_eq!(sent.note.sender, seat("controller"));
        assert_eq!(sent.note.kind, Kind::Assign);
        assert_eq!(sent.note.class, Some(TaskClass::Complex));
        assert_eq!(sent.note.issue, 17);
        assert_eq!(sent.seq, 1);
        stop.send(true).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn submit_refuses_an_endpoint_off_loopback() {
        let draft = ready_draft();
        let err = submit("192.0.2.10:9", "token", draft).await.unwrap_err();
        assert!(err.contains("not loopback"), "{err}");
    }

    /// hgl-ai#876 r5: no token rather than a predictable one when OS randomness fails.
    #[test]
    fn a_token_is_never_made_without_os_randomness() {
        let err = token_from(|_| Err(std::io::Error::other("entropy unavailable"))).unwrap_err();
        assert!(err.to_string().contains("entropy unavailable"), "{err}");
        // The successful path still fills all 32 bytes.
        let token = token_from(|bytes| {
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = i as u8;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.starts_with("000102"));
    }
    #[tokio::test]
    async fn ready_refuses_when_origin_has_moved_ahead_and_names_both() {
        let f = fixture();
        let ctx = context(&f, Some(task_file(false, &f.branch, None, &f.head)));
        // Another writer pushes the branch while this tree stands at the old head.
        let other = f._tmp.path().join("other");
        f.git
            .run(
                f._tmp.path(),
                [
                    "clone".into(),
                    "--quiet".into(),
                    f.bare.as_os_str().to_owned(),
                    other.as_os_str().to_owned(),
                ],
            )
            .unwrap();
        f.git
            .run(&other, ["checkout", "--quiet", &f.branch])
            .unwrap();
        let pushed = commit(&f.git, &other, "work.txt", "theirs\n", "theirs");
        f.git
            .run(&other, ["push", "--quiet", "origin", &f.branch])
            .unwrap();
        let err = ctx.send(&f.bus, ready_draft()).await.unwrap_err();
        assert!(err.contains(&f.head), "the tree head must be named: {err}");
        assert!(
            err.contains(&pushed),
            "the pushed head must be named: {err}"
        );
    }
}

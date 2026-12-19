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
use std::pin::Pin;
use std::time::Duration;

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use hgl_ai_bus::MAX_NOTE_BYTES;
pub use hgl_ai_proto::build::{ImportedRecipe, PrRecipe, ReviewRecipe};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::review_thread::{Outcome as ThreadOutcome, Resolve};
use hgl_ai_proto::{Kind, Note, NotePriority, Seat, TaskClass};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

/// The address of the turn's send endpoint (`<loopback IPv4>:<port>`).
pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
/// The per-turn token the endpoint requires.
pub const TOKEN_ENV: &str = crate::proc::NOTE_TOKEN_ENV;
/// Set to "1" when the endpoint routes task Readys. Older bridges rely on CLI routing.
pub const ROUTES_READY_ENV: &str = "HGL_AI_NOTE_ROUTES_READY";

/// Longest request taken: a note's payload limit plus room for the envelope's fields.
/// JSON escaping of a body can take six bytes per input byte, so the bound leaves for it.
const MAX_REQUEST: usize = MAX_NOTE_BYTES * 7 + 64 * 1024;
/// Longest answer taken by the client; it carries the stamped note back.
const MAX_REPLY: usize = MAX_NOTE_BYTES * 7 + 128 * 1024;
/// One local exchange, including the bridge's Ready checks.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);
/// Two PR checks and a file read. An earlier commit adds two ancestry
/// checks and a main lookup per PR check. Allow nine 30s Forge reads plus
/// helper startup, hub connection, publication and acknowledgement.
const PR_REVIEW_TIMEOUT: Duration = Duration::from_secs(6 * 60);
/// Resolution checks the PR around each write and reads the conversation
/// repeatedly. Allow 30 bounded Forge requests plus hub and transport work.
const RESOLUTION_TIMEOUT: Duration = Duration::from_secs(16 * 60);
/// Connection handlers kept in flight at once; a turn needs one, two at most.
const MAX_IN_FLIGHT: usize = 8;
/// The bridge's bound on the evidence check of a stamped Land ask (hgl-ai#2275). The
/// check reads every open pull request of the repository; the serial check took 78 s
/// on 15 Dec. When the bound runs out, the ask is refused before publication.
pub const LAND_CHECK_TIMEOUT: Duration = Duration::from_secs(120);
/// A Land ask's exchange: its check, then publication and the reply. The bridge never
/// cancels a publication it has started, so a caller can tell a refusal from a send.
const LAND_ASK_TIMEOUT: Duration = Duration::from_secs(120 + 60);

/// Whether a note is a Land ask, which the bridge checks before publishing for the
/// controller. Only the controller's are checked; any sender gets the longer exchange.
pub fn is_land_ask(kind: Kind, recipient: &Seat, body: &str) -> bool {
    kind == Kind::Note && recipient.as_str() == "operator" && body.trim_start().starts_with("Land:")
}

/// A note an agent asks the bridge to send. Only these fields come from the agent:
/// `to`, `kind`, `body`, `priority`, `class`, `branch`, `base` and assignment override reasons.
/// `repo`, `issue`,
/// `head` and `from` are legacy task headers that an older caller may still pass: a task
/// turn drops them, and a turn with no task record uses the first three as its target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draft {
    pub to: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_task: Option<String>,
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
    /// A `review` request's round, earlier head and findings, which `hgl-ai note send`
    /// stamps from the pull request's history (hgl-ai#1798). Only a review request keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<hgl_ai_proto::ReviewStamp>,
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
    /// The first lines of a Ready or Blocked comment on the pull request, posted as printed
    /// (hgl-ai#1905): the note line the coordinator reads, then [`Sent::stamped`], e.g.
    /// `[codex] (w1) Ready: hgl-ai#475 at <full head> (family gpt, model <model>)`.
    /// `None` for another kind, or a Ready with no head.
    pub fn comment_head(&self) -> Option<String> {
        let action = match self.note.kind {
            Kind::Ready => "Ready",
            Kind::Blocked => "Blocked",
            _ => return None,
        };
        if self.note.kind == Kind::Ready && self.note.head.is_none() {
            return None;
        }
        let mut line = format!("[{}] ({}) {action}:", self.runtime, self.note.sender);
        let target = self.target();
        if !target.is_empty() {
            let _ = write!(line, " {target}");
        }
        if let Some(head) = &self.note.head {
            let _ = write!(line, " at {head}");
        }
        let _ = write!(line, " (family {}, model {})", self.family, self.model);
        Some(format!("{line}\n{}", self.stamped()))
    }

    /// `repo#issue`, `repo`, `#issue` or nothing.
    fn target(&self) -> String {
        match (&self.note.repo, self.note.issue) {
            (Some(repo), issue) if issue > 0 => format!("{repo}#{issue}"),
            (Some(repo), _) => repo.clone(),
            (None, issue) if issue > 0 => format!("#{issue}"),
            (None, _) => String::new(),
        }
    }

    /// The header a Ready or Blocked comment uses, e.g.
    /// `hgl-ai#475 head=<sha> main=<sha> family=gpt model=<model>`.
    pub fn stamped(&self) -> String {
        let mut s = self.target();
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

/// A refusal is one bounded, redacted line shown in the turn.
pub fn refusal(message: impl std::fmt::Display) -> String {
    single_line(&message.to_string(), 1024)
}

/// The handler for a draft sent through the turn's private endpoint.
pub trait Handler: Sync {
    fn resolve_thread(
        &self,
        _request: Resolve,
    ) -> futures::future::BoxFuture<'_, Result<ThreadOutcome, String>> {
        Box::pin(async { Ok(ThreadOutcome::Forbidden) })
    }

    fn send<'a>(
        &'a self,
        draft: Draft,
    ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>>;

    fn import_review(
        &self,
        _recipe: ReviewRecipe,
    ) -> Pin<Box<dyn Future<Output = Result<ImportedRecipe, String>> + Send + '_>> {
        Box::pin(async { Err("review recipe imports are unavailable in this turn".into()) })
    }

    fn import_pr_review(
        &self,
        _request: PrRecipe,
    ) -> futures::future::BoxFuture<'_, Result<u64, String>> {
        Box::pin(async { Err("PR review imports are unavailable in this turn".into()) })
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
                        in_flight.push(Box::pin(self.serve_exchange(stream, handler, stop.clone())));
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

    async fn serve_exchange<H: Handler + ?Sized>(
        &self,
        stream: TcpStream,
        handler: &H,
        mut stop: watch::Receiver<bool>,
    ) {
        // Keep the exchange deadline and the turn's drain grace for all
        // cancellable work, including a peer that never completes a request.
        let mut deadline = Instant::now() + EXCHANGE_TIMEOUT;
        // A finished Land ask's answer is written within its own bound, whatever
        // the turn's drain grace (hgl-ai#2275).
        let mut answer_bound = None;
        let drain = async {
            let _ = stop.changed().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        tokio::pin!(drain);
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        let read = tokio::select! {
            _ = timeout_at(deadline, &mut drain) => return,
            result = reader.read_until(b'\n', &mut line) => match result {
                Ok(n) => n,
                Err(_) => return,
            }
        };
        let reply = if read > MAX_REQUEST {
            encode_reply::<()>(Err("the turn request is over the size limit".into()))
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(request) if tokens_equal(&request.token, &self.token) => match request.command {
                    Command::Resolve { resolve_thread } => {
                        deadline = Instant::now() + RESOLUTION_TIMEOUT;
                        tokio::select! {
                            _ = timeout_at(deadline, &mut drain) => return,
                            result = handler.resolve_thread(resolve_thread) => encode_reply(result),
                        }
                    }
                    // A caller timeout cannot revoke an in-flight assignment.
                    // Finish the broker acknowledgement before dropping its lease.
                    Command::Note { draft } if draft.kind == Kind::Assign => {
                        encode_reply(handler.send(*draft).await)
                    }
                    // The handler bounds the Land check itself. Once publication starts,
                    // finish it and send the answer, including after a stop.
                    Command::Note { draft } if is_land_ask(draft.kind, &draft.to, &draft.body) => {
                        let reply = encode_reply(handler.send(*draft).await);
                        answer_bound = Some(EXCHANGE_TIMEOUT);
                        reply
                    }
                    Command::Note { draft } => tokio::select! {
                        _ = timeout_at(deadline, &mut drain) => return,
                        result = handler.send(*draft) => encode_reply(result),
                    },
                    Command::Recipe { review_recipe } => tokio::select! {
                        _ = timeout_at(deadline, &mut drain) => return,
                        result = handler.import_review(review_recipe) => encode_reply(result),
                    },
                    Command::PrReview { pr_review } => {
                        // Only a complete authenticated request gets the longer budget.
                        deadline = Instant::now() + PR_REVIEW_TIMEOUT;
                        tokio::select! {
                            _ = timeout_at(deadline, &mut drain) => return,
                            result = handler.import_pr_review(pr_review) => encode_reply(result),
                        }
                    }
                },
                Ok(_) => encode_reply::<()>(Err("the send endpoint refused the turn token".into())),
                Err(e) => encode_reply::<()>(Err(format!("not a turn request: {e}"))),
            }
        };
        if let Ok(mut encoded) = reply {
            encoded.push(b'\n');
            match answer_bound {
                Some(bound) => {
                    let _ = tokio::time::timeout(bound, write.write_all(&encoded)).await;
                }
                None => tokio::select! {
                    _ = timeout_at(deadline, &mut drain) => {},
                    _ = write.write_all(&encoded) => {},
                },
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    #[serde(flatten)]
    command: Command,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Command {
    Resolve { resolve_thread: Resolve },
    Note { draft: Box<Draft> },
    Recipe { review_recipe: ReviewRecipe },
    PrReview { pr_review: PrRecipe },
}

#[derive(Serialize, Deserialize)]
struct Reply<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn encode_reply<T: Serialize>(result: Result<T, String>) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&match result {
        Ok(value) => Reply {
            ok: Some(value),
            error: None,
        },
        Err(message) => Reply {
            ok: None,
            error: Some(refusal(message)),
        },
    })
}

/// A note was submitted, but its answer or the hub's acknowledgement was lost: it may
/// have been published. A retry is a new note with its own creation time, so the hub
/// may store another copy (an identical one stamped in the same second shares its
/// message ID and is dropped); only the open Land queue folds a same-head ask into the first.
pub fn indeterminate_note(land_ask: bool, reason: impl std::fmt::Display) -> String {
    let check = if land_ask {
        "Check `hgl-ai land pending` for the head before retrying. A retry is checked again and may publish another copy; the open queue keeps one ask per head at its first sequence."
    } else {
        "Check that it arrived before retrying: a retry may publish another copy."
    };
    format!("Note publication outcome unknown; it may have been published. {check} {reason}")
}

/// Submit `draft` to the turn's bridge endpoint and return what it sent.
pub async fn submit(endpoint: &str, token: &str, draft: Draft) -> Result<Sent, String> {
    exchange(
        endpoint,
        token,
        Command::Note {
            draft: Box::new(draft),
        },
        None,
    )
    .await
}

pub async fn submit_review(
    endpoint: &str,
    token: &str,
    review_recipe: ReviewRecipe,
) -> Result<ImportedRecipe, String> {
    exchange(endpoint, token, Command::Recipe { review_recipe }, None).await
}

pub async fn submit_resolution(
    endpoint: &str,
    token: &str,
    resolve_thread: Resolve,
) -> Result<ThreadOutcome, String> {
    exchange(
        endpoint,
        token,
        Command::Resolve { resolve_thread },
        Some(ThreadOutcome::Indeterminate {
            reply_acknowledged: false,
        }),
    )
    .await
}

pub async fn submit_pr_review(
    endpoint: &str,
    token: &str,
    pr_review: PrRecipe,
) -> Result<u64, String> {
    match exchange(endpoint, token, Command::PrReview { pr_review }, None).await {
        Ok(0) => Err(indeterminate_review("invalid revision")),
        result => result,
    }
}

/// A lost acknowledgement is not proof the helper failed to publish.
pub fn indeterminate_review(reason: impl std::fmt::Display) -> String {
    format!(
        "Review staging outcome indeterminate. A revision may already exist. \
         Check the importing seat, target, source PR and full head before retrying. {reason}"
    )
}

async fn exchange<T: serde::de::DeserializeOwned>(
    endpoint: &str,
    token: &str,
    command: Command,
    lost_ack: Option<T>,
) -> Result<T, String> {
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|_| format!("invalid note send endpoint {endpoint:?}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("note send endpoint {endpoint} is not loopback"));
    }
    let staging = matches!(command, Command::PrReview { .. });
    let note = match &command {
        Command::Note { draft } => Some(is_land_ask(draft.kind, &draft.to, &draft.body)),
        _ => None,
    };
    // Allow the bridge its full operation budget in addition to transport.
    let budget = EXCHANGE_TIMEOUT
        + match &command {
            Command::PrReview { .. } => PR_REVIEW_TIMEOUT,
            Command::Resolve { .. } => RESOLUTION_TIMEOUT,
            Command::Note { .. } if note == Some(true) => LAND_ASK_TIMEOUT,
            _ => Duration::ZERO,
        };
    let mut submitted = false;
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await.map_err(|e| {
            format!("cannot reach the bridge's note send endpoint at {endpoint}: {e}")
        })?;
        let request = Request {
            token: token.to_string(),
            command,
        };
        let mut encoded = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        encoded.push(b'\n');
        submitted = true;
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
        let reply: Reply<T> =
            serde_json::from_slice(&line).map_err(|e| format!("not a note send answer: {e}"))?;
        match (reply.ok, reply.error) {
            (Some(sent), None) => Ok(sent),
            (None, Some(message)) => {
                // A complete refusal (including a helper's own ambiguity
                // diagnostic) can be relayed verbatim.
                submitted = false;
                Err(message)
            }
            _ => Err("malformed note send answer".to_string()),
        }
    };
    let result = tokio::time::timeout(budget, exchange)
        .await
        .unwrap_or_else(|_| Err("the bridge's note send endpoint did not answer in time".into()));
    match result {
        Err(reason) if submitted && staging => Err(indeterminate_review(reason)),
        Err(reason) if submitted && let Some(land_ask) = note => {
            Err(indeterminate_note(land_ask, reason))
        }
        Err(reason) if submitted => lost_ack.ok_or(reason),
        result => result,
    }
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
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Staging {
        started: Notify,
        publish: Notify,
        committed: Notify,
        acknowledge: Notify,
    }

    impl Handler for Staging {
        fn send(&self, _: Draft) -> futures::future::BoxFuture<'_, Result<Sent, String>> {
            unreachable!()
        }

        fn resolve_thread(
            &self,
            _: Resolve,
        ) -> futures::future::BoxFuture<'_, Result<ThreadOutcome, String>> {
            Box::pin(async {
                self.committed.notify_one();
                self.acknowledge.notified().await;
                Ok(ThreadOutcome::Resolved)
            })
        }

        fn import_pr_review(
            &self,
            request: PrRecipe,
        ) -> futures::future::BoxFuture<'_, Result<u64, String>> {
            Box::pin(async move {
                assert_eq!(request, review_request());
                self.started.notify_one();
                self.publish.notified().await;
                self.committed.notify_one();
                self.acknowledge.notified().await;
                Ok(42)
            })
        }
    }

    fn review_request() -> PrRecipe {
        PrRecipe {
            repo: "target".into(),
            source_repo: Some("source".into()),
            pr: 7,
            head: "a".repeat(40),
        }
    }

    #[tokio::test]
    async fn resolution_has_its_own_budget_and_lost_acknowledgements_are_indeterminate() {
        for case in ["slow", "lost", "expired"] {
            let endpoint = Endpoint::bind().await.unwrap();
            let handler = Staging::default();
            let (_stop, rx) = watch::channel(false);
            let mut server = Box::pin(endpoint.serve(rx, &handler));
            let address = endpoint.address();
            let draft = Resolve {
                repo: "demo".into(),
                pr: 7,
                head: "a".repeat(40),
                thread: 42,
                reply: "fixed".into(),
            };
            let request = submit_resolution(&address, endpoint.token(), draft);
            tokio::pin!(request);
            tokio::select! {
                _ = handler.committed.notified() => {}
                result = &mut request => panic!("premature response: {result:?}"),
                () = &mut server => panic!("endpoint stopped before the write"),
            }
            let unknown = ThreadOutcome::Indeterminate {
                reply_acknowledged: false,
            };
            if case == "lost" {
                drop(server);
                assert_eq!(request.await.unwrap(), unknown);
                continue;
            }
            tokio::time::pause();
            let expired = case == "expired";
            let elapsed = if expired {
                RESOLUTION_TIMEOUT + EXCHANGE_TIMEOUT
            } else {
                EXCHANGE_TIMEOUT * 3
            };
            tokio::time::advance(elapsed).await;
            tokio::time::resume();
            if !expired {
                handler.acknowledge.notify_one();
            }
            let answer = tokio::select! {
                result = &mut request => result.unwrap(),
                () = &mut server => panic!("endpoint stopped"),
            };
            assert_eq!(
                answer,
                if expired {
                    unknown
                } else {
                    ThreadOutcome::Resolved
                }
            );
        }
    }

    #[tokio::test]
    async fn slow_pr_staging_has_time_for_both_ancestry_checks_and_the_reply() {
        let endpoint = Endpoint::bind().await.unwrap();
        let handler = Staging::default();
        let (stop, rx) = watch::channel(false);
        let client = async {
            let address = endpoint.address();
            let request = submit_pr_review(&address, endpoint.token(), review_request());
            tokio::pin!(request);
            tokio::select! {
                _ = handler.started.notified() => {}
                result = &mut request => panic!("premature response: {result:?}"),
            }
            // Advance only after the loopback connection and authentication.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(9 * 29)).await;
            handler.publish.notify_one();
            tokio::select! {
                _ = handler.committed.notified() => {}
                result = &mut request => panic!("expired during Forge reads: {result:?}"),
            }
            tokio::time::resume();
            handler.acknowledge.notify_one();
            assert_eq!(request.await.unwrap(), 42);
            stop.send(true).unwrap();
        };
        tokio::join!(endpoint.serve(rx, &handler), client);
    }

    #[tokio::test]
    async fn losing_the_endpoint_after_a_review_commit_warns_against_retrying() {
        let endpoint = Endpoint::bind().await.unwrap();
        let handler = Staging::default();
        let (_stop, rx) = watch::channel(false);
        let mut server = Box::pin(endpoint.serve(rx, &handler));
        let address = endpoint.address();
        let request = submit_pr_review(&address, endpoint.token(), review_request());
        tokio::pin!(request);
        handler.publish.notify_one();
        tokio::select! {
            _ = handler.committed.notified() => {}
            result = &mut request => panic!("premature response: {result:?}"),
            () = &mut server => panic!("endpoint stopped before the write"),
        }
        // Simulate the bridge disappearing between publication and receipt.
        drop(server);
        let error = request.await.unwrap_err();
        assert!(error.contains("indeterminate"), "{error}");
        assert!(error.contains("before retrying"), "{error}");
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn assignment_finishes_after_the_client_exchange_expires() {
        use futures::FutureExt;
        struct Publisher {
            started: Notify,
            resume: Notify,
            finished: Notify,
        }
        impl Handler for Publisher {
            fn send<'a>(
                &'a self,
                _: Draft,
            ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
                Box::pin(async {
                    self.started.notify_one();
                    self.resume.notified().await;
                    self.finished.notify_one();
                    Err("publish failed".into())
                })
            }
        }
        let handler = Publisher {
            started: Notify::new(),
            resume: Notify::new(),
            finished: Notify::new(),
        };
        let endpoint = Endpoint::bind().await.unwrap();
        let (stop, rx) = watch::channel(false);
        let client = async {
            let draft = serde_json::from_value(serde_json::json!({
                "kind": "assign", "to": "w1", "body": "work"
            }))
            .unwrap();
            let address = endpoint.address();
            let request = submit(&address, endpoint.token(), draft);
            tokio::pin!(request);
            tokio::select! {
                _ = handler.started.notified() => {}
                result = &mut request => panic!("premature response: {result:?}"),
            }
            tokio::time::pause();
            stop.send(true).unwrap();
            tokio::time::advance(EXCHANGE_TIMEOUT + Duration::from_secs(1)).await;
            assert!(
                request
                    .await
                    .unwrap_err()
                    .contains("did not answer in time")
            );
            handler.resume.notify_one();
        };
        tokio::join!(endpoint.serve(rx, &handler), client);
        assert!(handler.finished.notified().now_or_never().is_some());
    }

    /// A Land ask handler: it starts, waits to be released, then answers `answer`.
    struct LandAsk {
        started: Notify,
        release: Notify,
        answer: Result<(), String>,
    }

    impl Handler for LandAsk {
        fn send<'a>(
            &'a self,
            draft: Draft,
        ) -> Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + 'a>> {
            Box::pin(async move {
                assert!(is_land_ask(draft.kind, &draft.to, &draft.body));
                self.started.notify_one();
                self.release.notified().await;
                self.answer.clone().map(|()| sent(Kind::Note, None))
            })
        }
    }

    fn land_ask(answer: Result<(), String>) -> (LandAsk, Draft) {
        let handler = LandAsk {
            started: Notify::new(),
            release: Notify::new(),
            answer,
        };
        let draft = serde_json::from_value(serde_json::json!({
            "kind": "note", "to": "operator",
            "body": format!("Land: demo#7 head {}\nBuilds: 2333a1", "f".repeat(40)),
        }))
        .unwrap();
        (handler, draft)
    }

    /// hgl-ai#2275: a Land ask's check took 64 to 78 s against the 60 s exchange. The
    /// exchange now waits for the bridge's own bounded check and finishes a started
    /// publication even when the turn stops.
    #[tokio::test]
    async fn a_land_ask_outlasts_a_slow_check_and_a_stop() {
        let (handler, draft) = land_ask(Ok(()));
        let endpoint = Endpoint::bind().await.unwrap();
        let (stop, rx) = watch::channel(false);
        let mut server = Box::pin(endpoint.serve(rx, &handler));
        let address = endpoint.address();
        let request = submit(&address, endpoint.token(), draft);
        tokio::pin!(request);
        tokio::select! {
            _ = handler.started.notified() => {}
            result = &mut request => panic!("premature response: {result:?}"),
            () = &mut server => panic!("endpoint stopped before the check"),
        }
        tokio::time::pause();
        stop.send(true).unwrap();
        tokio::time::advance(LAND_CHECK_TIMEOUT).await;
        tokio::time::resume();
        // The endpoint sees the expired exchange deadline and the stop first.
        tokio::select! {
            biased;
            () = &mut server => panic!("the endpoint dropped the Land check"),
            result = &mut request => panic!("answered during the check: {result:?}"),
            () = std::future::ready(()) => {}
        }
        handler.release.notify_one();
        let (answer, ()) = tokio::join!(request, server);
        assert_eq!(answer.unwrap().note.kind, Kind::Note);
    }

    /// hgl-ai#2275: a complete refusal is relayed as it is. An answer lost after the
    /// ask was submitted says the outcome is unknown and how to check it.
    #[tokio::test]
    async fn a_lost_land_ask_answer_is_unknown_and_a_refusal_is_not() {
        let (handler, draft) = land_ask(Err("refused: stale build 2333a1".into()));
        let endpoint = Endpoint::bind().await.unwrap();
        let (stop, rx) = watch::channel(false);
        let client = async {
            handler.release.notify_one();
            let error = submit(&endpoint.address(), endpoint.token(), draft.clone())
                .await
                .unwrap_err();
            assert_eq!(error, "refused: stale build 2333a1");
            stop.send(true).unwrap();
        };
        tokio::join!(endpoint.serve(rx, &handler), client);

        let (handler, draft) = land_ask(Ok(()));
        let endpoint = Endpoint::bind().await.unwrap();
        let (_stop, rx) = watch::channel(false);
        let mut server = Box::pin(endpoint.serve(rx, &handler));
        let address = endpoint.address();
        let request = submit(&address, endpoint.token(), draft);
        tokio::pin!(request);
        tokio::select! {
            _ = handler.started.notified() => {}
            result = &mut request => panic!("premature response: {result:?}"),
            () = &mut server => panic!("endpoint stopped before the check"),
        }
        // The bridge disappears while the ask may be publishing.
        drop(server);
        let error = request.await.unwrap_err();
        assert!(error.contains("outcome unknown"), "{error}");
        assert!(error.contains("hgl-ai land pending"), "{error}");
    }

    fn sent(kind: Kind, head: Option<&str>) -> Sent {
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("controller").unwrap(),
            kind,
            "[codex] Ready",
        );
        note.repo = Some("demo".into());
        note.issue = 7;
        note.head = head.map(str::to_string);
        Sent {
            seq: 1,
            duplicate: false,
            note,
            main: Some("b".repeat(40)),
            family: "gpt".into(),
            model: "gpt-6.2-sol".into(),
            runtime: "codex".into(),
        }
    }

    /// hgl-ai#1905: the comment head is the note line at the full head, then the stamped
    /// header; only Ready and Blocked have one, and a Ready only with its head.
    #[test]
    fn a_ready_comment_head_is_the_note_line_then_the_stamped_header() {
        let head = "a".repeat(40);
        let ready = sent(Kind::Ready, Some(&head));
        assert_eq!(
            ready.comment_head().unwrap(),
            format!(
                "[codex] (w1) Ready: demo#7 at {head} (family gpt, model gpt-6.2-sol)\n{}",
                ready.stamped()
            )
        );
        assert!(
            ready
                .stamped()
                .starts_with(&format!("demo#7 head={head} main="))
        );
        let blocked = sent(Kind::Blocked, None).comment_head().unwrap();
        assert!(
            blocked.starts_with("[codex] (w1) Blocked: demo#7 (family gpt"),
            "{blocked}"
        );
        assert_eq!(sent(Kind::Ready, None).comment_head(), None);
        assert_eq!(sent(Kind::Done, Some(&head)).comment_head(), None);
    }

    #[test]
    fn resolution_identity_and_revision_cannot_come_from_the_turn() {
        let request = serde_json::json!({
            "token": "fixture",
            "resolve_thread": {"repo":"demo","pr":7,"head":"a".repeat(40),"thread":42,"reply":"fixed"}
        });
        assert!(serde_json::from_value::<Request>(request.clone()).is_ok());
        for key in ["seat", "asker", "from", "credential", "seen", "revision"] {
            let mut forged = request.clone();
            forged["resolve_thread"][key] = "forged".into();
            assert!(serde_json::from_value::<Request>(forged).is_err(), "{key}");
        }
    }

    #[test]
    fn a_review_request_has_no_active_import_variant() {
        let review = serde_json::json!({
            "token": "fixture", "review_recipe": {"head": "a".repeat(40), "digest": "b".repeat(64)}
        });
        let request: Request = serde_json::from_value(review.clone()).unwrap();
        assert!(matches!(request.command, Command::Recipe { .. }));
        let mut invalid = review;
        invalid["active"] = true.into();
        assert!(serde_json::from_value::<Request>(invalid).is_err());

        let pr = serde_json::json!({
            "token": "fixture", "pr_review": {"repo": "demo", "head": "b".repeat(40), "pr": 7}
        });
        let request: Request = serde_json::from_value(pr.clone()).unwrap();
        assert!(matches!(request.command, Command::PrReview { .. }));
        for field in ["active", "seat", "imported_by", "lander_user", "file"] {
            let mut invalid = pr.clone();
            invalid["pr_review"][field] = "forged".into();
            assert!(
                serde_json::from_value::<Request>(invalid).is_err(),
                "{field}"
            );
        }
    }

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
}

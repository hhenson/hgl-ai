//! The private send endpoint from v2's bridge. The role checks and queues a
//! draft before answering. Publication belongs to the bridge after the turn.
//! What a run reads and requests through its relay goes to the bridge at once ([`relay`]).
use crate::{
    ask::Words,
    merge_again::Again,
    note_send::{Draft, TurnHandler},
    open::Wanted,
    prepared::Bridge,
    relay, run_build, test_writer, texts,
};
use futures::FutureExt as _;
use hgl_ai_kit::command::MAX_REQUEST_BYTES as MAX_NOTE_BYTES;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
pub const TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";
const MAX_REQUEST: usize = MAX_NOTE_BYTES * 7 + 64 * 1024;
const MAX_REPLY: usize = MAX_NOTE_BYTES * 7 + 128 * 1024;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);
/// For a command that waits while Git merges or checks the merges of a Ready, or looks up a link of the deputy on the forge,
/// or for the rules that an act of the deputy would change.
/// Once it is gone, no merge begins for it and no message is sent.
const GIT_TIMEOUT: Duration = Duration::from_secs(600);
/// For a command that waits for the forge. The role answers first, by `record_answer`: this is
/// over the longest of it with the waits that end its Git.
const RECORD_TIMEOUT: Duration = Duration::from_secs(780);

#[derive(Deserialize)]
struct Request {
    token: String,
    #[serde(flatten)]
    asked: Map<String, Value>,
}
/// `draft` is `note send`'s, `ask` is `ask`'s, `act` is `act`'s, `merge_again` is
/// `roles merge-again`'s, `run_tests` is `roles run-tests`'s, `run_build` is
/// `roles run-build`'s, `record` is `record`'s and `text` is `roles text`'s. The others are the bridge's.
const OPERATIONS: [&str; 15] = [
    "draft",
    "ask",
    "act",
    "merge_again",
    "run_tests",
    "run_build",
    "record",
    "text",
    "read",
    "list",
    "send",
    "prepared",
    "resolve_thread",
    "review_recipe",
    "pr_review",
];

/// The one operation of a request line. A line with two has no effect.
fn operation(asked: Map<String, Value>) -> Option<(String, Value)> {
    let mut asked = asked
        .into_iter()
        .filter(|(name, _)| OPERATIONS.contains(&name.as_str()));
    let one = asked.next()?;
    asked.next().is_none().then_some(one)
}

/// A member that this program does not know is left out of account: the client can be of a later
/// one (hgl-ai#8575).
fn given<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|_| NO_REQUEST.into())
}

const NO_REQUEST: &str = "not a turn request";
#[derive(Serialize, Deserialize)]
struct Reply {
    ok: Option<Value>,
    error: Option<String>,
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

    /// `bridge` is the turn's, where it has one.
    pub async fn serve(
        &self,
        handler: &TurnHandler<'_>,
        bridge: Option<&Bridge>,
    ) -> std::io::Result<()> {
        let mut exchanges = futures::stream::FuturesUnordered::new();
        use futures::StreamExt;
        loop {
            tokio::select! {
                accepted=self.listener.accept()=> {
                    let (stream,_)=accepted?;
                    if exchanges.len()<8 {
                        exchanges.push(self.serve_exchange(stream,handler,bridge));
                    }
                }
                Some(_)=exchanges.next(),if !exchanges.is_empty()=>{}
            }
        }
    }

    async fn serve_exchange(
        &self,
        stream: TcpStream,
        handler: &TurnHandler<'_>,
        bridge: Option<&Bridge>,
    ) -> anyhow::Result<()> {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        // The wait for the bridge is not in these: it has a setting of its own.
        timeout(EXCHANGE_TIMEOUT, reader.read_until(b'\n', &mut line)).await??;
        // A command sends one line, and keeps the connection until it has its answer.
        let gone = async {
            let mut more = [0];
            while reader.read(&mut more).await.is_ok_and(|n| n > 0) {}
        };
        tokio::pin!(gone);
        let mut read = None;
        let answer = self.answer(&line, handler, bridge, gone.as_mut(), &mut read);
        let reply = match answer.await {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(msg) => line_of(&Reply {
                ok: None,
                error: Some(crate::redact::single_line(&msg, 1024)),
            })?,
        };
        // What the run did not get, it has not read. Only a read leaves `gone` unasked.
        let read = read.filter(|_| gone.now_or_never().is_none());
        timeout(EXCHANGE_TIMEOUT, write.write_all(&reply)).await??;
        if let Some((name, value)) = read {
            handler.job.reads.reply(handler.job, &name, &value, &reply);
            let (found, searched) = crate::deputy::found(handler.job, &value, &reply);
            let mut out = handler.out.borrow_mut();
            out.found.extend(found);
            out.searched.extend(searched);
        }
        Ok(())
    }

    /// The line to give back, or none where the connection just closes. `read` takes the
    /// operation whose answer counts as read by the deputy once the run has it.
    async fn answer(
        &self,
        line: &[u8],
        handler: &TurnHandler<'_>,
        bridge: Option<&Bridge>,
        gone: impl Future<Output = ()>,
        read: &mut Option<(String, Value)>,
    ) -> Result<Option<Vec<u8>>, String> {
        if line.len() > MAX_REQUEST {
            return Err("the turn request is over the size limit".into());
        }
        let request: Request = serde_json::from_slice(line).map_err(|_| NO_REQUEST)?;
        if !tokens_equal(&request.token, &self.token) {
            return Err("the send endpoint refused the turn token".into());
        }
        let (name, value) = operation(request.asked).ok_or(NO_REQUEST)?;
        let sent = match name.as_str() {
            "draft" => handler.send(given::<Draft>(value)?, gone).await?,
            "ask" => {
                let words = given::<Words>(value)?;
                crate::deputy::look(bridge, handler.job, &handler.out, words.thread()).await?;
                handler.ask(words, gone).await?
            }
            "act" => handler.act(value, bridge, gone).await?,
            "merge_again" => handler.merge_again(given::<Again>(value)?, gone).await?,
            "run_tests" => handler.run_tests(given::<test_writer::Wanted>(value)?)?,
            "run_build" => {
                handler
                    .run_build(given::<run_build::Wanted>(value)?)
                    .await?
            }
            "record" => handler.record(given::<Wanted>(value)?, gone).await?,
            "text" => handler.text(&given::<texts::Wanted>(value)?)?,
            "read" | "list" | "send" => {
                let line = relay::pass(bridge, handler.job, &name, &value).await?;
                if let Some(ref reply) = line
                    && handler.job.triage.is_some()
                    && name == "send"
                    && value["kind"] == relay::WRITE
                {
                    crate::triage::record_model_write(handler.job, &value["body"], reply);
                }
                if line.is_some() && handler.job.deputy() {
                    *read = Some((name, value));
                }
                return Ok(line);
            }
            _ => return Err(NO_REQUEST.into()),
        };
        let reply = Reply {
            ok: Some(sent),
            error: None,
        };
        line_of(&reply).map(Some).map_err(|e| e.to_string())
    }
}

fn line_of(reply: &Reply) -> serde_json::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    Ok(line)
}

pub async fn submit(
    endpoint: &str,
    token: &str,
    name: &str,
    asked: &impl Serialize,
) -> anyhow::Result<Value> {
    let addr: SocketAddr = endpoint.parse()?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "note send endpoint is not loopback"
    );
    let request = serde_json::json!({"token":token,name:asked});
    let longest = longest(name, &request[name]);
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await?;
        let mut encoded = serde_json::to_vec(&request)?;
        encoded.push(b'\n');
        stream.write_all(&encoded).await?;
        stream.flush().await?;
        let mut reader = BufReader::new(stream.take(MAX_REPLY as u64));
        let mut line = Vec::new();
        anyhow::ensure!(
            reader.read_until(b'\n', &mut line).await? > 0,
            "note outcome unknown, endpoint closed without an answer"
        );
        let reply: Reply = serde_json::from_slice(&line)?;
        match (reply.ok, reply.error) {
            (Some(sent), None) => Ok(sent),
            (None, Some(message)) => anyhow::bail!("{message}"),
            _ => anyhow::bail!("malformed note send answer"),
        }
    };
    timeout(longest, exchange).await?
}

/// How long a command waits for its answer. Of the drafts only a Ready waits for Git.
fn longest(name: &str, asked: &Value) -> Duration {
    match name {
        "merge_again" | "ask" | "act" => GIT_TIMEOUT,
        "draft" if asked["kind"] == "ready" => GIT_TIMEOUT,
        "record" => RECORD_TIMEOUT,
        _ => EXCHANGE_TIMEOUT,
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
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_line_has_exactly_one_operation() {
        let one = |line: &str| operation(serde_json::from_str(line).unwrap()).map(|(name, _)| name);
        assert_eq!(one(r#"{"read":{},"new":1}"#).as_deref(), Some("read"));
        assert_eq!(one(r#"{"list":null}"#).as_deref(), Some("list"));
        for bad in [
            "{}",
            r#"{"new":1}"#,
            r#"{"read":{},"send":{}}"#,
            r#"{"draft":{},"list":null}"#,
            r#"{"prepared":null,"read":{}}"#,
        ] {
            assert_eq!(one(bad), None, "{bad}");
        }
    }
    #[test]
    fn a_request_of_a_later_client_needs_only_the_members_known_here() {
        let draft = serde_json::json!({"kind":"ready","body":"done","later":null,"more":[1]});
        assert_eq!(given::<Draft>(draft).unwrap().kind, "ready");
        let ask = serde_json::json!({"thread":"t","body":{},"later":1});
        assert_eq!(given::<Words>(ask).unwrap().thread(), Some("t"));
        let build = serde_json::json!({"tests":["unit"],"times":null,"custom":false,"later":1});
        let build = given::<run_build::Wanted>(build).unwrap();
        assert_eq!(build.tests, ["unit"]);
        let act = serde_json::json!({"thread":"t","sentence":"s","replaces":null,"later":1,
            "what":{"build":{"id":"b","later":null}}});
        given::<crate::act::Act>(act).unwrap();
        let record = serde_json::json!({"repo":"demo","path":"a.md","find":null,
            "lines":{"start":1,"end":2,"later":true},"later":1});
        given::<Wanted>(record).unwrap();
        // One that it needs is still needed.
        let lacks = given::<Draft>(serde_json::json!({"kind":"ready","text":"done"}));
        assert_eq!(lacks.err().unwrap(), NO_REQUEST);
    }
    #[test]
    fn only_a_ready_among_the_drafts_waits_for_git() {
        let draft = |kind: &str| longest("draft", &serde_json::json!({"kind":kind}));
        assert_eq!(draft("ready"), GIT_TIMEOUT);
        for kind in ["receipt", "signoff", "blocked", "done", "report"] {
            assert_eq!(draft(kind), EXCHANGE_TIMEOUT, "{kind}");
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

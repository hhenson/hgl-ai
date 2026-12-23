//! The private send endpoint from v2's bridge. The role checks and queues a
//! draft before answering. Publication belongs to the bridge after the turn.
use crate::{
    ask::Words,
    note_send::{Draft, TurnHandler},
};
use hgl_ai_kit::command::MAX_REQUEST_BYTES as MAX_NOTE_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

#[derive(Deserialize)]
struct Request {
    token: String,
    #[serde(flatten)]
    asked: Asked,
}
/// What a command of the turn gives, under its name.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Asked {
    /// `note send`
    Draft(Draft),
    /// `ask`
    Ask(Words),
}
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

    pub async fn serve(&self, handler: &TurnHandler<'_>) -> std::io::Result<()> {
        let mut exchanges = futures::stream::FuturesUnordered::new();
        use futures::StreamExt;
        loop {
            tokio::select! {
                accepted=self.listener.accept()=> {
                    let (stream,_)=accepted?;
                    if exchanges.len()<8 {
                        exchanges.push(timeout(EXCHANGE_TIMEOUT,self.serve_exchange(stream,handler)));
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
    ) -> anyhow::Result<()> {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        let result = if reader.read_until(b'\n', &mut line).await? > MAX_REQUEST {
            Err("the turn request is over the size limit".into())
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(req) if tokens_equal(&req.token, &self.token) => match req.asked {
                    Asked::Draft(draft) => handler.send(draft),
                    Asked::Ask(words) => handler.ask(words),
                },
                Ok(_) => Err("the send endpoint refused the turn token".into()),
                Err(_) => Err("not a turn request".into()),
            }
        };
        let reply = match result {
            Ok(sent) => Reply {
                ok: Some(sent),
                error: None,
            },
            Err(msg) => Reply {
                ok: None,
                error: Some(crate::redact::single_line(&msg, 1024)),
            },
        };
        let mut encoded = serde_json::to_vec(&reply)?;
        encoded.push(b'\n');
        write.write_all(&encoded).await?;
        Ok(())
    }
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
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await?;
        let request = serde_json::json!({"token":token,name:asked});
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
    timeout(EXCHANGE_TIMEOUT, exchange).await?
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

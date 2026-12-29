//! A played relay: the turn's endpoint of `cmd.bridge.relay.v2` in front of a hub in
//! memory, so that a unit can test its commands as they run in a control seat's turn.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use crate::hub::relay::{Connection, NOTE_TOKEN_ENV, RELAY_ENV, read_line};
use crate::hub::{About, Answer, Draft, Hub, HubError, Revision, new_id};

/// The token of a played turn.
pub const TOKEN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// How long a played bridge waits for a reply, on its hub's clock: as the bridge does.
const WAIT: chrono::Duration = chrono::Duration::seconds(60);

/// The longest `error` of a reply line.
const MAX_ERROR: usize = 1024;

/// Serves until it is dropped, which closes the connections that wait.
pub struct PlayedRelay {
    address: SocketAddr,
    exchanges: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

struct Turn {
    hub: Arc<dyn Hub>,
    seat: String,
    role: String,
    sends: Vec<(String, u32)>,
    exchanges: Arc<Mutex<Vec<Value>>>,
}

impl PlayedRelay {
    /// Serve a turn of the control seat `seat` in `role` on the current runtime. `hub` is
    /// the bridge's connection, such as `MemoryHub::connect("bridge.host-a")`, and `sends`
    /// has each request that the role may send with the version that the bridge gives it.
    pub async fn serve(
        hub: Arc<dyn Hub>,
        seat: &str,
        role: &str,
        sends: &[(&str, u32)],
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let taken = futures::stream::unfold(listener, |listener| async {
            let (stream, _) = listener.accept().await.ok()?;
            Some((stream, listener))
        });
        Ok(Self::play(address, taken, hub, seat, role, sends))
    }

    /// As [`Self::serve`], on the connections that `taken` gives.
    pub(crate) fn play<C: Connection + 'static>(
        address: SocketAddr,
        taken: impl Stream<Item = C> + Send + 'static,
        hub: Arc<dyn Hub>,
        seat: &str,
        role: &str,
        sends: &[(&str, u32)],
    ) -> Self {
        let exchanges = Arc::default();
        let turn = Arc::new(Turn {
            hub,
            seat: seat.to_owned(),
            role: role.to_owned(),
            sends: sends.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect(),
            exchanges: Arc::clone(&exchanges),
        });
        let task = tokio::spawn(async move {
            let mut open = JoinSet::new();
            let mut taken = std::pin::pin!(taken);
            while let Some(stream) = taken.next().await {
                open.spawn(serve(stream, turn.clone()));
            }
        });
        Self {
            address,
            exchanges,
            task,
        }
    }

    /// What roles sets in the turn for a command: give it as [`crate::command::Ctx::env`].
    pub fn env(&self) -> BTreeMap<OsString, OsString> {
        BTreeMap::from([
            (RELAY_ENV.into(), self.address.to_string().into()),
            (NOTE_TOKEN_ENV.into(), TOKEN.into()),
        ])
    }

    /// Each answered line, `{"request": ..., "reply": ...}`, as the contract has it.
    pub fn exchanges(&self) -> Vec<Value> {
        self.exchanges.lock().expect("no test panicked").clone()
    }
}

impl Drop for PlayedRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A listener in memory: each dial gives it a connection. Once it is dropped, a dial is
/// refused.
#[cfg(test)]
pub(crate) fn in_memory() -> (
    crate::hub::relay::Dial,
    futures::channel::mpsc::UnboundedReceiver<tokio::io::DuplexStream>,
) {
    let (give, taken) = futures::channel::mpsc::unbounded();
    let dial = move || -> futures::future::BoxFuture<'static, _> {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let given = give.unbounded_send(theirs);
        Box::pin(async move {
            given.map_err(|_| std::io::ErrorKind::ConnectionRefused)?;
            Ok(Box::new(ours) as Box<dyn Connection>)
        })
    };
    (Arc::new(dial), taken)
}

async fn serve(stream: impl Connection, turn: Arc<Turn>) {
    let (read, mut write) = tokio::io::split(stream);
    let request = match read_line(read).await {
        Ok(line) => serde_json::from_slice(&line).unwrap_or(Value::Null),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Value::Null,
        Err(_) => return,
    };
    let reply = turn.reply(&request).await;
    let line = format!("{reply}\n");
    let exchange = json!({ "request": request, "reply": reply });
    turn.exchanges
        .lock()
        .expect("no test panicked")
        .push(exchange);
    drop(write.write_all(line.as_bytes()).await);
}

fn error(why: impl std::fmt::Display) -> Value {
    json!({ "error": why.to_string().chars().take(MAX_ERROR).collect::<String>() })
}

impl Turn {
    async fn reply(&self, request: &Value) -> Value {
        if request["token"] != TOKEN {
            return error("invalid turn request");
        }
        let one = |name: &str| {
            let fields = request.as_object().map_or(0, serde_json::Map::len);
            request.get(name).filter(|_| fields == 2)
        };
        let done = if let Some(read) = one("read") {
            self.read(read).await
        } else if let Some(list) = one("list") {
            self.list(list).await
        } else if let Some(send) = one("send") {
            return self.send(send).await;
        } else {
            return error("not one operation of a control seat");
        };
        done.map_or_else(error, |ok| json!({ "ok": ok }))
    }

    async fn read(&self, read: &Value) -> Result<Value, HubError> {
        let name = read["doc"].as_str().unwrap_or_default();
        let doc = match read["revision"].as_u64() {
            Some(at) => self.hub.doc_get_at(name, Revision(at)).await?,
            None => self.hub.doc_get(name).await?,
        };
        Ok(match doc {
            Some(doc) => json!({ "value": doc.value, "revision": doc.revision }),
            None => json!({ "missing": true }),
        })
    }

    async fn list(&self, list: &Value) -> Result<Value, HubError> {
        let prefix = list["prefix"].as_str().unwrap_or_default();
        if !prefix.ends_with('.') {
            return Err(HubError::Invalid("a prefix ends with a dot".into()));
        }
        Ok(json!({ "names": self.hub.doc_keys(prefix).await? }))
    }

    async fn send(&self, send: &Value) -> Value {
        let kind = send["kind"].as_str().unwrap_or_default();
        let Some((_, v)) = self.sends.iter().find(|(k, _)| k == kind) else {
            return error(format!("the role {} may not send {kind}", self.role));
        };
        let id = new_id();
        let mut draft = Draft::new(kind, send["body"].clone())
            .id(&id)
            .v(*v)
            .from_seat(&self.seat, &self.role);
        if let Some(about) = send.get("about") {
            match serde_json::from_value::<About>(about.clone()) {
                Ok(about) => draft = draft.about(about),
                Err(e) => return error(e),
            }
        }
        let until = self.hub.clock().now() + WAIT;
        match self.hub.request(draft, until).await {
            Ok(Answer::Reply(m)) => json!({ "ok": m.body }),
            Err(e @ (HubError::Denied { .. } | HubError::NoRoute(_) | HubError::Invalid(_))) => {
                error(e)
            }
            Ok(Answer::NoAnswer { .. }) | Err(_) => {
                let mut reply = error(format!("no answer to {kind} in time"));
                reply["unknown"] = json!(id);
                reply
            }
        }
    }
}

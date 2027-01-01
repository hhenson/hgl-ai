//! The hub of a command that runs in a control seat's turn: the relay of its bridge
//! (`contracts/bridge/cmd.bridge.relay.v2`, hgl-ai#3654). One JSON line to a loopback
//! address and one back, over a connection for each call.
//!
//! It reads and lists documents and sends requests, and refuses every other call. A
//! command gets it from [`crate::command::hub`]; a service never uses it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::nats::{REPLIES, check_doc, check_prefix};
use super::{
    Answer, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Result, Revision, Revisions,
    Seat, SendReceipt, check_name, is_id, reply_kind, token, unit_of,
};
use crate::clock::{Clock, Time, whole_second_up};
use crate::way::{Reply, State};

/// Set by roles in a control seat's turn: the address of the turn's relay.
pub const RELAY_ENV: &str = "HGL_AI_RELAY";

/// Seconds for one read or list, including connection setup.
const READ_WAIT_ENV: &str = "HGL_AI_RELAY_READ_WAIT_S";

/// Environment variable for the per-turn bridge note credential.
pub const NOTE_TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";

/// [`Hub::identity`] here. The bridge publishes as itself, and does not say its name.
pub const IDENTITY: &str = "relay";

/// The bridge's MAX_REQUEST, including the newline. Allow the same room for a
/// reply, including a list of keys or a full document and its wrapper.
const MAX_LINE: usize = 7 * (1 << 20) + 64 * 1024;

pub(crate) async fn read_line(read: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(read.take(MAX_LINE as u64 + 1))
        .read_until(b'\n', &mut line)
        .await?;
    if line.len() > MAX_LINE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "relay line too long",
        ));
    }
    Ok(line)
}

/// One connection to a relay.
pub(crate) trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

/// Opens a connection to the relay: over TCP, and in the kit's unit tests in memory.
pub(crate) type Dial =
    Arc<dyn Fn() -> BoxFuture<'static, std::io::Result<Box<dyn Connection>>> + Send + Sync>;

fn over_tcp(address: SocketAddr) -> Dial {
    Arc::new(move || {
        Box::pin(async move {
            let stream = TcpStream::connect(address).await?;
            Ok(Box::new(stream) as Box<dyn Connection>)
        })
    })
}

/// The relay of one turn. No `Debug`, since it holds the turn's token.
pub struct RelayHub {
    address: SocketAddr,
    dial: Dial,
    read_wait_s: u32,
    token: String,
    clock: Arc<dyn Clock>,
}

/// One reply line.
enum Line {
    Ok(Value),
    /// The refusal, and the id of a request that was sent and has no answer.
    Error(String, Option<String>),
}

impl RelayHub {
    /// The relay that `env` names, and `None` without [`RELAY_ENV`]. One that is named and
    /// cannot be used is an error, never `None`: the caller must not go to the hub.
    pub fn of(env: &BTreeMap<OsString, OsString>, clock: Arc<dyn Clock>) -> Result<Option<Self>> {
        let Some(address) = env.get(&OsString::from(RELAY_ENV)) else {
            return Ok(None);
        };
        let address = address
            .to_str()
            .and_then(|a| a.parse::<SocketAddr>().ok())
            .filter(|a| a.ip().is_loopback())
            .ok_or_else(|| {
                HubError::Invalid(format!("{RELAY_ENV} is {address:?}, no loopback address"))
            })?;
        let token = env
            .get(&OsString::from(NOTE_TOKEN_ENV))
            .and_then(|t| t.to_str())
            .filter(|t| token(t, 64, |c, _| c.is_ascii_alphanumeric() || "_-".contains(c)))
            .ok_or_else(|| {
                HubError::Invalid(format!(
                    "{RELAY_ENV} is set and {NOTE_TOKEN_ENV} holds no token of a turn"
                ))
            })?;
        let read_wait_s = match env.get(&OsString::from(READ_WAIT_ENV)) {
            None => 30,
            Some(value) => value
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    HubError::Invalid(format!("{READ_WAIT_ENV} must be positive whole seconds"))
                })?,
        };
        Ok(Some(Self {
            address,
            read_wait_s,
            dial: over_tcp(address),
            token: token.to_owned(),
            clock,
        }))
    }

    fn unreachable(&self, reason: impl Into<String>) -> HubError {
        HubError::Unreachable {
            url: self.address.to_string(),
            reason: reason.into(),
        }
    }

    /// Until it returns, the relay has read nothing.
    async fn connect(&self) -> Result<Box<dyn Connection>> {
        (self.dial)()
            .await
            .map_err(|e| self.unreachable(e.to_string()))
    }

    fn operation(&self, operation: &str, value: Value) -> String {
        let request = json!({ "token": self.token, operation: value });
        format!("{request}\n")
    }

    /// Give one operation and read its line. An `Err` says why there is none; the relay
    /// may have acted all the same.
    async fn exchange(&self, stream: impl Connection, request: &str) -> Result<Line, String> {
        let (read, mut write) = tokio::io::split(stream);
        // A relay that refuses early may close before it has read all: what it wrote counts.
        let written = write.write_all(request.as_bytes()).await;
        let line = read_line(read)
            .await
            .map_err(|e| format!("reading the relay's answer: {e}"))?;
        if line.is_empty() {
            return Err(match written {
                Err(e) => format!("the relay closed without an answer: {e}"),
                Ok(_) => "the relay closed without an answer".into(),
            });
        }
        line_of(&line).ok_or_else(|| "the relay's answer cannot be read".into())
    }

    /// An operation with no effect: without an answer nothing was done.
    async fn ask(&self, operation: &str, value: Value, what: &str) -> Result<Value> {
        let seconds = self.read_wait_s;
        let until = self.clock.now() + chrono::Duration::seconds(seconds.into());
        let call = async {
            let stream = self.connect().await?;
            self.exchange(stream, &self.operation(operation, value))
                .await
                .map_err(|why| self.unreachable(why))
        };
        let line = tokio::select! {
            biased;
            () = self.clock.until(until) => return Err(self.unreachable(
                format!("{operation} {what}: no answer in {seconds}s")
            )),
            result = call => result?,
        };
        match line {
            Line::Ok(ok) => Ok(ok),
            Line::Error(why, _) => Err(refused(what, &why)),
        }
    }

    async fn read(&self, name: &str, revision: Option<Revision>) -> Result<Option<Doc>> {
        check_doc(name)?;
        let mut asked = json!({ "doc": name });
        if let Some(r) = revision {
            asked["revision"] = json!(r.0);
        }
        let ok = self.ask("read", asked, name).await?;
        if ok["missing"] == true && ok.get("value").is_none() && ok.get("revision").is_none() {
            return Ok(None);
        }
        let given = ok["revision"].as_u64().filter(|r| *r > 0).map(Revision);
        match (ok.get("value"), given) {
            (Some(value), Some(given))
                if ok.get("missing").is_none() && revision.is_none_or(|r| r == given) =>
            {
                Ok(Some(Doc {
                    name: name.to_owned(),
                    value: value.clone(),
                    revision: given,
                    created: Time::UNIX_EPOCH,
                }))
            }
            _ => Err(unread(name)),
        }
    }
}

/// `{"ok": ...}`, or `{"error": ...}` with or without `unknown`; a null field is absent.
fn line_of(line: &[u8]) -> Option<Line> {
    let mut line: Map<String, Value> = serde_json::from_slice(line).ok()?;
    let mut take = |field: &str| line.remove(field).filter(|v| !v.is_null());
    match (take("ok"), take("error"), take("unknown")) {
        (Some(ok), None, None) => Some(Line::Ok(ok)),
        (None, Some(Value::String(why)), None) => Some(Line::Error(why, None)),
        (None, Some(Value::String(why)), Some(Value::String(id))) if is_id(&id) => {
            Some(Line::Error(why, Some(id)))
        }
        _ => None,
    }
}

fn refused(what: &str, why: &str) -> HubError {
    HubError::Invalid(format!("the turn's relay refused {what}: {why}"))
}

fn unread(what: &str) -> HubError {
    HubError::Invalid(format!(
        "the answer of the turn's relay on {what} cannot be read"
    ))
}

/// A request that may be with its unit, under an id that nobody told us.
fn perhaps_sent(kind: &str, why: &str) -> HubError {
    HubError::Invalid(format!(
        "{kind} may have been sent, and its id is not known ({why}): look whether it was \
         done before you send it again"
    ))
}

fn not_here<T>(call: &str) -> Result<T> {
    Err(HubError::Invalid(format!(
        "a command in a turn cannot {call}: its relay reads documents and sends requests"
    )))
}

#[async_trait]
impl Hub for RelayHub {
    fn identity(&self) -> &str {
        IDENTITY
    }

    fn host(&self) -> Option<&str> {
        None
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    async fn publish(&self, _: Draft) -> Result<SendReceipt> {
        not_here("publish an event")
    }

    async fn send_note(&self, _: &str, _: Draft) -> Result<SendReceipt> {
        not_here("send a note")
    }

    async fn send_note_to(&self, _: &Seat, _: Draft) -> Result<SendReceipt> {
        not_here("send a note")
    }

    /// The bridge gives the id and the version and stamps the seat, so those of the draft
    /// are not sent: a draft with the id of an earlier request is a new request here.
    ///
    /// The relay gives the reply's body alone. Its envelope is made here, with an id that
    /// the hub does not hold, and its place is zero.
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        let kind = request.kind;
        check_name("req", &kind)?;
        if let Some(host) = request.host {
            return Err(HubError::Invalid(format!(
                "a command in a turn cannot send {kind} to the host {host}: its relay takes no host"
            )));
        }
        let mut send = json!({ "kind": kind, "body": request.body });
        if let Some(about) = request.about {
            about.check().map_err(HubError::Invalid)?;
            send["about"] = json!(about);
        }
        // The bridge sets a fresh deadline. Finish encoding before the last check
        // here, since even a ready loopback write may dispatch the request.
        let until = whole_second_up(until);
        let expired = || self.unreachable("no connection in the request's time");
        if self.clock.now() >= until {
            return Err(expired());
        }
        let send = self.operation("send", send);
        let late = self.clock.until(until);
        tokio::pin!(late);
        let stream = tokio::select! {
            biased;
            () = &mut late => return Err(expired()),
            stream = self.connect() => stream?,
        };
        if self.clock.now() >= until {
            return Err(expired());
        }
        let line = tokio::select! {
            biased;
            () = &mut late => Err("no answer in the request's time".into()),
            line = self.exchange(stream, &send) => line,
        };
        let body = match line {
            Ok(Line::Ok(body)) => body,
            Ok(Line::Error(_, Some(id))) => return Ok(Answer::NoAnswer { id }),
            Ok(Line::Error(why, None)) => return Err(refused(&kind, &why)),
            Err(why) => return Err(perhaps_sent(&kind, &why)),
        };
        let good = Reply::of(&body).is_some_and(|(id, reply)| {
            is_id(&id) && (reply.state != State::Refused || reply.reason.is_some())
        });
        if !good {
            return Err(perhaps_sent(&kind, "the relay's answer is no reply"));
        }
        let unit = unit_of(&kind).unwrap_or_default();
        let (env, body) = Draft::new(reply_kind(&kind), body).stamp(unit, &*self.clock);
        Ok(Answer::Reply(Box::new(Message {
            env,
            body,
            place: Place::new(REPLIES, 0),
        })))
    }

    async fn requests(&self, _: &str) -> Result<Deliveries> {
        not_here("take requests")
    }

    async fn pass(&self, _: &Message, _: &str) -> Result<SendReceipt> {
        not_here("pass a request")
    }

    async fn answer(&self, _: &Message, _: Value) -> Result<()> {
        not_here("answer a request")
    }

    async fn consume(&self, _: &str, _: &[String]) -> Result<Deliveries> {
        not_here("consume messages")
    }

    async fn fetch(&self, _: &str) -> Result<Option<Message>> {
        not_here("fetch a message")
    }

    async fn settled(&self, _: &str, _: &str, _: &Place) -> Result<bool> {
        not_here("ask for a delivery")
    }

    /// [`Doc::created`] is the Unix epoch: the relay does not give the time.
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.read(name, None).await
    }

    /// As [`Self::doc_get`].
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        check_doc(name)?;
        // No document has it, and the relay takes none under 1.
        if revision == Revision(0) {
            return Ok(None);
        }
        self.read(name, Some(revision)).await
    }

    async fn doc_create(&self, _: &str, _: Value) -> Result<Revision> {
        not_here("write a document")
    }

    async fn doc_update(&self, _: &str, _: Value, _: Revision) -> Result<Revision> {
        not_here("write a document")
    }

    async fn doc_delete(&self, _: &str, _: Revision) -> Result<()> {
        not_here("delete a document")
    }

    async fn doc_watch(&self, _: &str) -> Result<Revisions> {
        not_here("watch a document")
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        check_prefix(prefix)?;
        // The relay lists under whole tokens only, as the hub on NATS does.
        let under = &prefix[..=prefix.rfind('.').unwrap_or_default()];
        let what = format!("the list of {under}");
        let ok = self.ask("list", json!({ "prefix": under }), &what).await?;
        let names: Option<Vec<String>> = serde_json::from_value(ok["names"].clone()).ok();
        let mut names = names
            .filter(|names| names.iter().all(|n| n.starts_with(under)))
            .ok_or_else(|| unread(&what))?;
        names.retain(|n| n.starts_with(prefix));
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt;
    use tokio::net::TcpSocket;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::ScriptedClock;
    use crate::command::{EXIT_FAIL, EXIT_UNREACHABLE, exit_code_for};
    use crate::hub::About;
    use crate::hub::memory::MemoryHub;
    use crate::testing::data;
    use crate::testing::player::Contracts;
    use crate::testing::relay::{PlayedRelay, TOKEN, in_memory};

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        let pairs = pairs.iter();
        pairs.map(|(k, v)| (k.into(), v.into())).collect()
    }

    /// What a case connects over. The default tests open no socket.
    #[derive(Clone, Copy)]
    enum Over {
        Memory,
        #[cfg(feature = "integration")]
        Tcp,
    }

    /// Runs each case in memory, and in the integration tier also over TCP, with the same
    /// assertions.
    macro_rules! over_each {
        ($($case:ident),* $(,)?) => {
            mod memory {
                $(#[tokio::test]
                async fn $case() {
                    super::$case(super::Over::Memory).await;
                })*
            }

            #[cfg(feature = "integration")]
            mod tcp {
                $(#[tokio::test]
                async fn $case() {
                    super::$case(super::Over::Tcp).await;
                })*
            }
        };
    }

    over_each!(
        it_reads_and_lists_documents,
        a_request_is_the_bridges_and_its_reply_comes_back,
        a_refusal_of_the_relay_sends_nothing,
        a_request_with_no_answer_gives_the_bridges_id,
        a_request_with_no_line_may_have_been_sent,
        an_endpoint_that_is_not_there_is_unreachable,
        an_answer_that_is_not_the_contracts_is_no_answer,
        the_played_relay_refuses_what_the_bridge_refuses,
    );

    /// The address that a relay in memory goes by. Nothing connects to it.
    const NOWHERE: &str = "127.0.0.1:9";

    /// An address, and how to reach it if not over TCP.
    type Endpoint = (String, Option<Dial>);

    fn relay_at((address, dial): &Endpoint, clock: &ScriptedClock) -> RelayHub {
        let env = env(&[(RELAY_ENV, address), (NOTE_TOKEN_ENV, TOKEN)]);
        let mut relay = RelayHub::of(&env, Arc::new(clock.clone()))
            .unwrap()
            .unwrap();
        if let Some(dial) = dial {
            relay.dial = dial.clone();
        }
        relay
    }

    fn minutes(clock: &ScriptedClock, n: i64) -> Time {
        clock.now() + chrono::Duration::minutes(n)
    }

    /// A hub with rules that takes `req.rules.set` from a controller's bridge, a played
    /// turn of the controller, and its relay.
    async fn turn(over: Over) -> (MemoryHub, ScriptedClock, PlayedRelay, RelayHub) {
        let (hub, clock) = MemoryHub::scripted();
        hub.unit("bridge", "bridge", true);
        hub.rights(&json!({ "unit": "rules", "identity": "rules",
            "request": [{ "name": "req.rules.set", "senders": ["bridge"],
                          "roles": ["controller"] }] }));
        let bridge = Arc::new(hub.connect("bridge.host-a"));
        let sends = [("req.rules.set", 3)];
        let (played, dial) = match over {
            Over::Memory => {
                let (dial, taken) = in_memory();
                let address = NOWHERE.parse().unwrap();
                let played =
                    PlayedRelay::play(address, taken, bridge, "desk", "controller", &sends);
                (played, Some(dial))
            }
            #[cfg(feature = "integration")]
            Over::Tcp => {
                let played = PlayedRelay::serve(bridge, "desk", "controller", &sends).await;
                (played.unwrap(), None)
            }
        };
        let address = played.env()[&OsString::from(RELAY_ENV)].clone();
        let relay = relay_at(&(address.into_string().unwrap(), dial), &clock);
        (hub, clock, played, relay)
    }

    /// Each line of the played relay is one of the contract.
    fn assert_by_contract(played: &PlayedRelay, lines: usize) {
        let mut contracts = Contracts::open(&[data::contracts()]).unwrap();
        let exchanges = played.exchanges();
        assert_eq!(exchanges.len(), lines);
        assert!(
            !contracts
                .check("cmd.bridge.relay.v2", &json!({}))
                .is_empty()
        );
        for exchange in exchanges {
            let found = contracts.check("cmd.bridge.relay.v2", &exchange);
            assert!(found.is_empty(), "{exchange}: {found:?}");
        }
    }

    /// An endpoint that takes one line, answers `reply` as it is and closes.
    async fn answers(over: Over, reply: &str) -> (Endpoint, JoinHandle<Value>) {
        match over {
            Over::Memory => {
                let (dial, mut taken) = in_memory();
                let stream = async move { taken.next().await.unwrap() };
                let endpoint = (NOWHERE.to_owned(), Some(dial));
                (endpoint, tokio::spawn(answer(stream, reply.to_owned())))
            }
            #[cfg(feature = "integration")]
            Over::Tcp => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = (listener.local_addr().unwrap().to_string(), None);
                let stream = async move { listener.accept().await.unwrap().0 };
                (endpoint, tokio::spawn(answer(stream, reply.to_owned())))
            }
        }
    }

    async fn answer<C: Connection>(stream: impl Future<Output = C>, reply: String) -> Value {
        let mut stream = BufReader::new(stream.await);
        let mut line = Vec::new();
        stream.read_until(b'\n', &mut line).await.unwrap();
        stream.write_all(reply.as_bytes()).await.unwrap();
        serde_json::from_slice(&line).unwrap()
    }

    /// An endpoint where nobody listens, for as long as the socket is held.
    fn absent(over: Over) -> (Endpoint, Option<TcpSocket>) {
        match over {
            Over::Memory => ((NOWHERE.to_owned(), Some(in_memory().0)), None),
            #[cfg(feature = "integration")]
            Over::Tcp => {
                // Bound, so that nobody else gets the port, and not listening.
                let socket = TcpSocket::new_v4().unwrap();
                socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let address = socket.local_addr().unwrap().to_string();
                ((address, None), Some(socket))
            }
        }
    }

    #[test]
    fn only_its_own_variable_names_the_relay() {
        let of =
            |pairs: &[(&str, &str)]| RelayHub::of(&env(pairs), Arc::new(ScriptedClock::at_epoch()));
        // What every turn of v2 has.
        let v2 = [
            ("HGL_AI_NOTE_ENDPOINT", "127.0.0.1:9"),
            (NOTE_TOKEN_ENV, TOKEN),
            ("HGL_AI_TURN", "t"),
        ];
        assert!(of(&v2).unwrap().is_none());
        for address in ["127.0.0.1:9", "[::1]:9"] {
            let relay = of(&[(RELAY_ENV, address), ("HGL_AI_NOTE_TOKEN", "a_-9")]).unwrap();
            assert_eq!(relay.unwrap().address.to_string(), address);
        }
        for address in ["", "127.0.0.1", "localhost:9", "10.0.0.1:9", "0.0.0.0:9"] {
            let bad = of(&[(RELAY_ENV, address), (NOTE_TOKEN_ENV, TOKEN)]).err();
            assert!(
                matches!(bad, Some(HubError::Invalid(_))),
                "{address}: {bad:?}"
            );
        }
        for token in [None, Some(""), Some("secret one"), Some(&*"a".repeat(65))] {
            let mut pairs = vec![(RELAY_ENV, "127.0.0.1:9")];
            pairs.extend(token.map(|t| (NOTE_TOKEN_ENV, t)));
            let Some(HubError::Invalid(why)) = of(&pairs).err() else {
                panic!("{token:?} is taken");
            };
            assert!(!why.contains("secret"), "{why}");
        }
    }

    async fn it_reads_and_lists_documents(over: Over) {
        let (hub, _clock, played, relay) = turn(over).await;
        let rules = hub.connect("rules");
        let first = rules.doc_create("doc.rules.a.x", json!(1)).await.unwrap();
        let second = rules
            .doc_update("doc.rules.a.x", Value::Null, first)
            .await
            .unwrap();
        rules.doc_create("doc.rules.ab", json!(3)).await.unwrap();

        let doc = relay.doc_get("doc.rules.a.x").await.unwrap().unwrap();
        assert_eq!((doc.value, doc.revision), (Value::Null, second));
        assert_eq!(
            (&*doc.name, doc.created),
            ("doc.rules.a.x", Time::UNIX_EPOCH)
        );
        let old = relay.doc_get_at("doc.rules.a.x", first).await.unwrap();
        assert_eq!(old.unwrap().value, 1);
        let never = relay.doc_get_at("doc.rules.a.x", Revision(99)).await;
        assert_eq!(never, Ok(None));
        assert_eq!(relay.doc_get("doc.rules.b").await, Ok(None));

        let all = ["doc.rules.a.x", "doc.rules.ab"];
        assert_eq!(relay.doc_keys("doc.rules.").await.unwrap(), all);
        assert_eq!(relay.doc_keys("doc.rules.a").await.unwrap(), all);
        assert_eq!(relay.doc_keys("doc.rules.a.").await.unwrap(), all[..1]);
        assert!(relay.doc_keys("doc.rules.c.").await.unwrap().is_empty());
        assert_by_contract(&played, 8);

        // Asked of nobody.
        let zero = relay.doc_get_at("doc.rules.a.x", Revision(0)).await;
        assert_eq!(zero, Ok(None));
        assert!(relay.doc_get("doc.rules").await.is_err());
        assert!(relay.doc_keys("doc.rules").await.is_err());
        assert_eq!(played.exchanges().len(), 8);
    }

    async fn a_request_is_the_bridges_and_its_reply_comes_back(over: Over) {
        let (hub, clock, played, relay) = turn(over).await;
        let rules = hub.connect("rules");
        let mut requests = rules.requests("rules").await.unwrap();
        let about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..About::default()
        };
        for state in ["done", "refused"] {
            let draft = Draft::new("req.rules.set", json!({ "key": "k" }))
                .id("own")
                .v(9)
                .about(about.clone())
                .from_seat("other", "operator");
            let unit = async {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                let body = json!({ "id": m.env.id, "state": state, "reason": "r" });
                rules.answer(&m, body).await.unwrap();
                d.ack().await.unwrap();
                m
            };
            let (answer, asked) = tokio::join!(relay.request(draft, minutes(&clock, 5)), unit);
            assert_ne!(asked.env.id, "own");
            assert_eq!((asked.env.v, &*asked.env.sender), (3, "bridge.host-a"));
            assert_eq!(asked.env.seat.as_deref(), Some("desk"));
            assert_eq!(asked.env.role.as_deref(), Some("controller"));
            assert_eq!(asked.env.about.as_ref(), Some(&about));
            assert_eq!(asked.body, json!({ "key": "k" }));
            let Ok(Answer::Reply(m)) = answer else {
                panic!("{answer:?}");
            };
            assert_eq!(m.env.kind, "reply.rules.set");
            assert_eq!(m.env.check(), Ok(()));
            assert_eq!(m.body["id"], json!(asked.env.id));
            assert_eq!(m.body["state"], state);
        }
        assert_by_contract(&played, 2);
    }

    async fn a_refusal_of_the_relay_sends_nothing(over: Over) {
        let (hub, clock, played, relay) = turn(over).await;
        let draft = Draft::new("req.rules.override", json!({}));
        let refused = relay.request(draft, minutes(&clock, 5)).await.unwrap_err();
        assert!(
            refused.to_string().ends_with(
                "refused req.rules.override: \
                 the role controller may not send req.rules.override"
            ),
            "{refused}"
        );
        assert_eq!(exit_code_for(&refused.into()), EXIT_FAIL);
        assert!(hub.stored().is_empty());
        assert_by_contract(&played, 1);
    }

    async fn a_request_with_no_answer_gives_the_bridges_id(over: Over) {
        let (hub, clock, played, relay) = turn(over).await;
        let draft = Draft::new("req.rules.set", json!({})).id("own");
        let later = async {
            hub.until(|h| !h.stored().is_empty()).await;
            clock.advance(chrono::Duration::seconds(61));
        };
        let (answer, ()) = tokio::join!(relay.request(draft, minutes(&clock, 5)), later);
        let sent = hub.stored()[0].decode().unwrap().env.id;
        assert_eq!(answer, Ok(Answer::NoAnswer { id: sent }));
        assert_by_contract(&played, 1);
    }

    /// The bridge has the request and stops, or outlasts the wait of the command: neither
    /// an id to ask again under nor a promise that nothing was sent.
    async fn a_request_with_no_line_may_have_been_sent(over: Over) {
        for closes in [true, false] {
            let (hub, clock, played, relay) = turn(over).await;
            let mut played = Some(played);
            let draft = Draft::new("req.rules.set", json!({}));
            let end = async {
                hub.until(|h| !h.stored().is_empty()).await;
                if closes {
                    played.take();
                } else {
                    clock.advance(chrono::Duration::seconds(30));
                }
            };
            let until = clock.now() + chrono::Duration::milliseconds(29_500);
            let (answer, ()) = tokio::join!(relay.request(draft, until), end);
            let e = answer.unwrap_err();
            let HubError::Invalid(why) = &e else {
                panic!("{e:?}");
            };
            assert!(
                why.starts_with("req.rules.set may have been sent, and its id is not known"),
                "{why}"
            );
            assert_eq!(exit_code_for(&e.into()), EXIT_FAIL);
        }
    }

    #[tokio::test]
    async fn the_read_limit_includes_connecting() {
        let clock = ScriptedClock::at_epoch();
        let mut vars = env(&[
            (RELAY_ENV, NOWHERE),
            (NOTE_TOKEN_ENV, TOKEN),
            (READ_WAIT_ENV, "0"),
        ]);
        let open =
            |vars: &BTreeMap<OsString, OsString>| RelayHub::of(vars, Arc::new(clock.clone()));
        assert!(matches!(open(&vars), Err(HubError::Invalid(_))));
        vars.insert(READ_WAIT_ENV.into(), "7".into());
        let mut relay = open(&vars).unwrap().unwrap();
        relay.dial = Arc::new(|| Box::pin(std::future::pending()));
        let call = relay.doc_get("doc.rules.a");
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());
        clock.advance(chrono::Duration::seconds(7));
        assert!(matches!(futures::poll!(&mut call),
            std::task::Poll::Ready(Err(HubError::Unreachable { reason, .. }))
            if reason.contains("read") && reason.contains("7s")));
    }

    #[tokio::test]
    async fn a_read_ends_even_if_the_relay_keeps_the_line_open() {
        stalled_line("read").await;
    }

    #[tokio::test]
    async fn a_list_ends_even_if_the_relay_keeps_the_line_open() {
        stalled_line("list").await;
    }

    async fn stalled_line(operation: &str) {
        let clock = ScriptedClock::at_epoch();
        let (dial, mut taken) = in_memory();
        let relay = relay_at(&(NOWHERE.to_owned(), Some(dial)), &clock);
        let call = async {
            match operation {
                "read" => relay.doc_get("doc.rules.a").await.map(drop),
                _ => relay.doc_keys("doc.rules.").await.map(drop),
            }
        };
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());
        let mut peer = taken.next().await.unwrap();
        let line = read_line(&mut peer).await.unwrap();
        assert!(
            serde_json::from_slice::<Value>(&line)
                .unwrap()
                .get(operation)
                .is_some()
        );
        peer.write_all(b"{").await.unwrap();
        assert!(futures::poll!(&mut call).is_pending());
        clock.advance(chrono::Duration::minutes(5));
        let result = futures::poll!(&mut call);
        assert!(
            matches!(&result, std::task::Poll::Ready(Err(HubError::Unreachable { reason, .. }))
                if reason.contains(operation)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_relay_line_is_bounded_even_without_a_newline() {
        let bytes = vec![b' '; MAX_LINE + 1];
        assert_eq!(read_line(&bytes[..MAX_LINE]).await.unwrap().len(), MAX_LINE);
        let err = read_line(&bytes[..]).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn an_expired_request_never_connects() {
        use futures::FutureExt;

        // No Tokio reactor: even starting a connection would fail this test.
        let clock = ScriptedClock::at_epoch();
        let relay = relay_at(&("127.0.0.1:1".to_owned(), None), &clock);
        let draft = Draft::new("req.rules.set", json!({}));
        let result = relay.request(draft, clock.now()).now_or_never();
        assert!(matches!(result, Some(Err(HubError::Unreachable { .. }))));
    }

    async fn an_endpoint_that_is_not_there_is_unreachable(over: Over) {
        let (endpoint, _held) = absent(over);
        let clock = ScriptedClock::at_epoch();
        let relay = relay_at(&endpoint, &clock);
        let draft = Draft::new("req.rules.set", json!({}));
        for e in [
            relay.doc_get("doc.rules.a").await.unwrap_err(),
            relay.doc_keys("doc.rules.").await.unwrap_err(),
            relay.request(draft, minutes(&clock, 5)).await.unwrap_err(),
        ] {
            assert!(
                matches!(&e, HubError::Unreachable { url, .. } if *url == endpoint.0),
                "{e:?}"
            );
            assert_eq!(exit_code_for(&e.into()), EXIT_UNREACHABLE);
        }
        // A read that is cut short did nothing.
        let (endpoint, taken) = answers(over, "").await;
        let e = relay_at(&endpoint, &clock).doc_get("doc.rules.a").await;
        assert!(matches!(e, Err(HubError::Unreachable { .. })), "{e:?}");
        taken.await.unwrap();
    }

    async fn an_answer_that_is_not_the_contracts_is_no_answer(over: Over) {
        let clock = ScriptedClock::at_epoch();
        for reply in [
            r#"{"ok":{"value":1}}"#,
            r#"{"ok":{"value":1,"revision":0}}"#,
            r#"{"ok":{"value":1,"revision":4,"missing":true}}"#,
            r#"{"ok":{"value":1,"revision":5}}"#,
            r#"{"ok":{"missing":false}}"#,
            r#"{"ok":{"missing":true},"error":"both"}"#,
            r#"{"ok":{"val"#,
        ] {
            let (endpoint, taken) = answers(over, reply).await;
            let relay = relay_at(&endpoint, &clock);
            let read = relay.doc_get_at("doc.rules.a", Revision(4)).await;
            assert!(read.is_err(), "{reply}: {read:?}");
            let asked = taken.await.unwrap();
            let read = json!({ "doc": "doc.rules.a", "revision": 4 });
            assert_eq!(asked, json!({ "token": TOKEN, "read": read }));
        }
        for reply in [
            r#"{"ok":{}}"#,
            r#"{"ok":{"names":["doc.rules.a.b","doc.rules.ab"]}}"#,
        ] {
            let (endpoint, _taken) = answers(over, reply).await;
            let list = relay_at(&endpoint, &clock).doc_keys("doc.rules.a.").await;
            assert!(matches!(list, Err(HubError::Invalid(_))), "{list:?}");
        }
        for reply in [
            "null\n",
            r#"{"ok":{"id":"r"}}"#,
            r#"{"ok":{"id":"r","state":"refused"}}"#,
            r#"{"ok":{"id":"r r","state":"done"}}"#,
            r#"{"ok":{"id":"r","state":"done"},"unknown":"r"}"#,
            r#"{"error":"no answer","unknown":"r r"}"#,
        ] {
            let (endpoint, _taken) = answers(over, reply).await;
            let relay = relay_at(&endpoint, &clock);
            let draft = Draft::new("req.rules.set", json!({}));
            let e = relay.request(draft, minutes(&clock, 5)).await.unwrap_err();
            assert!(e.to_string().contains("may have been sent"), "{reply}: {e}");
        }
    }

    #[tokio::test]
    async fn every_other_call_is_refused_here() {
        let (hub, clock, played, relay) = turn(Over::Memory).await;
        let until = minutes(&clock, 5);
        let draft = || Draft::new("req.rules.set", json!({}));
        let (env, body) = draft().stamp("rules", &clock);
        let place = Place::new(crate::hub::EVENTS, 1);
        let m = Message {
            env,
            body,
            place: place.clone(),
        };
        let seat = Seat::Control {
            name: "desk".into(),
        };
        let one = Revision(1);
        let refused = [
            relay.request(draft().host("a"), until).await.err(),
            relay
                .request(Draft::new("evt.rules.x", json!({})), until)
                .await
                .err(),
            relay
                .publish(Draft::new("evt.rules.x", json!({})))
                .await
                .err(),
            relay
                .send_note("desk", Draft::new("note.x", json!({})))
                .await
                .err(),
            relay
                .send_note_to(&seat, Draft::new("note.x", json!({})))
                .await
                .err(),
            relay.requests("rules").await.err(),
            relay.pass(&m, "a").await.err(),
            relay.answer(&m, json!({})).await.err(),
            relay.consume("d", &["evt.>".into()]).await.err(),
            relay.note_inbox("d", &seat).await.err(),
            relay.control_inbox("d", "desk").await.err(),
            relay.fetch("a").await.err(),
            relay.read_at(&place).await.err(),
            relay.events_tail().await.err(),
            relay.stream_state("evt.>").await.err(),
            relay.event_next(&[], &place, &place).await.err(),
            relay.settled("a", "d", &place).await.err(),
            relay.doc_create("doc.rules.a", json!(1)).await.err(),
            relay.doc_update("doc.rules.a", json!(1), one).await.err(),
            relay.doc_delete("doc.rules.a", one).await.err(),
            relay.doc_watch("doc.rules.a").await.err(),
        ];
        for (i, e) in refused.iter().enumerate() {
            assert!(matches!(e, Some(HubError::Invalid(_))), "{i}: {e:?}");
        }
        assert!(hub.stored().is_empty() && hub.writes().is_empty());
        assert!(played.exchanges().is_empty());
    }

    /// The played relay takes the turn's own token and one operation in a line.
    async fn the_played_relay_refuses_what_the_bridge_refuses(over: Over) {
        let (_hub, _clock, _played, relay) = turn(over).await;
        let read = json!({ "doc": "doc.rules.a" });
        for line in [
            json!({ "token": "foreign", "read": read }),
            json!({ "token": TOKEN }),
            json!({ "token": TOKEN, "read": read, "list": { "prefix": "doc.rules." } }),
            json!({ "token": TOKEN, "list": { "prefix": "doc.rules.a" } }),
        ] {
            let mut stream = relay.connect().await.unwrap();
            let sent = format!("{line}\n");
            stream.write_all(sent.as_bytes()).await.unwrap();
            let mut reply = String::new();
            let mut stream = BufReader::new(stream);
            let read = tokio::time::timeout(Duration::from_secs(60), stream.read_line(&mut reply));
            read.await.expect("the played relay hangs").unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert!(reply["error"].is_string(), "{line}: {reply}");
        }
    }
}

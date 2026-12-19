//! v2 per-turn endpoint. The checked messages from roles and the relay go
//! through the same authorization, stamping and ask journal.
use super::*;
use futures::stream::FuturesUnordered;
use std::{future::Future, pin::Pin};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
};

pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
pub const TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";
const MAX_REQUEST: usize = 7 * (1 << 20) + 64 * 1024;
const MAX_IN_FLIGHT: usize = 8;

pub(super) struct Handler {
    pub bus: Bus,
    cfg: SeatConfig,
    doc: Document,
    turn: String,
    warning: Arc<Mutex<Option<String>>>,
}

// A control seat cannot send a worker's report, distillation, Ready or
// receipt. In particular no role can send an override or a coordinator note.
fn version(role: &str, kind: &str) -> Option<u32> {
    match kind {
        "evt.roles.signoff" if role == "architect" => Some(2),
        "evt.roles.escaped" if role == "triage" => Some(1),
        "evt.roles.done" | "evt.roles.run" => Some(2),
        "req.rules.set"
        | "req.bridge.run"
        | "req.builder.again"
        | "req.tester.again"
        | "req.scheduler.trigger"
            if role == "controller" =>
        {
            Some(1)
        }
        "req.builder.run" | "req.tester.run" | "req.builder.log" | "req.tester.log"
        | "req.forge.write" | "evt.roles.blocked" | "evt.roles.asked" | "evt.roles.question" => {
            Some(1)
        }
        _ => None,
    }
}

impl Handler {
    pub fn new(
        bus: Bus,
        cfg: SeatConfig,
        doc: Document,
        turn: String,
        warning: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            bus,
            cfg,
            doc,
            turn,
            warning,
        }
    }

    async fn read(&self, request: &Value) -> Result<Value> {
        let name = request["doc"].as_str().context("no document")?;
        let name = if name == "doc.rules" { RULES } else { name };
        ensure!(
            name == RULES
                || [
                    "doc.state.",
                    "doc.owner.thread.",
                    "doc.builder.build.",
                    "doc.tester.run."
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix)),
            "document is private"
        );
        let hub = &self.bus.hub;
        let doc = if let Some(at) = request["revision"].as_u64() {
            hub.doc_get_at(name, Revision(at)).await?
        } else {
            hub.doc_get(name).await?
        }
        .context("no document")?;
        Ok(json!({"revision":doc.revision.0,"value":doc.value}))
    }

    async fn handle(&self, request: &Value) -> Result<Value> {
        self.bus.check(
            "cmd.bridge.relay.v2",
            &json!({"request":request,"reply":{"error":"refused"}}),
        )?;
        if let Some(read) = request.get("read") {
            return self.read(read).await;
        }
        if let Some(send) = request.get("send") {
            return self.send(send).await;
        }
        // Legacy drafts carry role notes (report/distil), which require a
        // worker. Review and resolution commands require a review seat.
        anyhow::bail!("command unavailable to a control seat")
    }

    pub async fn warning(&self, warning: &Value) -> Result<()> {
        let id = warning["id"].as_str().context("missing warning id")?;
        ensure!(
            id.starts_with("soft-limit-")
                && kit::hub::is_id(id)
                && warning["kind"] == "evt.roles.limit"
                && warning["body"]["turn"] == self.turn,
            "foreign warning"
        );
        self.bus.check("evt.roles.limit.v2", &warning["body"])?;
        *self.warning.lock().unwrap() = Some(id.into());
        let mut draft = Draft::new("evt.roles.limit", warning["body"].clone())
            .id(id)
            .v(2)
            .from_seat(&self.cfg.name, &self.cfg.role);
        if let Some(a) = warning.get("about") {
            draft = draft.about(serde_json::from_value(a.clone())?);
        }
        self.bus.hub.publish(draft).await?;
        Ok(())
    }

    async fn record_ask(&self, id: &str, ask: Option<Value>) -> Result<()> {
        let mut doc = self.doc.lock().await;
        ensure!(doc.value["turn"]["id"] == self.turn, "turn ended");
        let mut next = doc.value.clone();
        let asks = next
            .as_object_mut()
            .unwrap()
            .entry("asks")
            .or_insert(json!([]))
            .as_array_mut()
            .unwrap();
        if let Some(ask) = ask {
            ensure!(!asks.iter().any(|a| a["id"] == id), "duplicate ask");
            asks.push(ask);
        } else {
            asks.retain(|a| a["id"] != id);
        }
        doc.save(&self.bus, next).await
    }

    pub async fn send(&self, message: &Value) -> Result<Value> {
        let kind = message["kind"].as_str().context("no kind")?;
        let v = version(&self.cfg.role, kind).context("role may not send this kind")?;
        ensure!(
            message.get("tree").is_none() && message.get("to").is_none(),
            "no tree or addressee"
        );
        let mut body = message.get("body").context("no body")?.clone();
        let mut about: kit::About = message
            .get("about")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        about.check().map_err(anyhow::Error::msg)?;
        if kind == "evt.roles.done" {
            ensure!(
                body.get("for").is_none() && body.get("ask").is_none(),
                "worker completion"
            );
        }
        if kind == "evt.roles.run" {
            ensure!(
                body.is_object() && body.get("binding").is_none(),
                "worker usage"
            );
            body["seat"] = self.cfg.seat();
            for key in ["runtime", "host", "family", "model"] {
                body[key] = self.cfg.binding[key].clone();
            }
        }
        let id = new_id();
        let ask = match kind {
            "req.builder.run" | "req.tester.run" => {
                ensure!(
                    body.is_object() && body.get("tree").is_none(),
                    "foreign tree"
                );
                let repo = about.repo.as_deref().context("missing repository")?;
                let issue = about.issue.context("missing task")?;
                ensure!(issue > 0 && body["repo"] == repo, "wrong task");
                if kind == "req.builder.run" {
                    ensure!(
                        body["issue"] == issue
                            && matches!(
                                body["purpose"].as_str(),
                                Some("iterate" | "ready" | "custom")
                            ),
                        "invalid role build"
                    );
                } else {
                    ensure!(body["kind"] == "custom", "invalid role test");
                }
                body["notify"] = json!(self.cfg.name);
                Some(if kind == "req.builder.run" {
                    "build"
                } else {
                    "test"
                })
            }
            "evt.roles.question" if body["type"] == "ask" => Some("question"),
            "evt.roles.asked" => body["ask"].as_str(),
            _ => None,
        };
        self.bus.check(&format!("{kind}.v{v}"), &body)?;
        if let Some(ask) = ask {
            let key = if ask == "question" {
                let thread = about.ask.as_deref().context("missing thread")?;
                ensure!(
                    thread
                        .strip_prefix("q-")
                        .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())),
                    "invalid thread"
                );
                thread
            } else {
                &id
            };
            let mut row = json!({"id":key,"kind":ask,"turn":self.turn});
            if let (Some(repo), Some(issue)) = (&about.repo, about.issue) {
                row["task"] = json!({"repo":repo,"issue":issue});
            } else if body["repo"].is_string() && body["issue"].is_u64() {
                row["task"] = json!({"repo":body["repo"],"issue":body["issue"]});
            }
            if let Some(reference) = body.get("id") {
                row["ref"] = reference.clone();
            }
            self.record_ask(key, Some(row)).await?;
            about.ask = Some(key.to_owned());
        }
        let mut draft = Draft::new(kind, body.clone())
            .id(&id)
            .v(v)
            .from_seat(&self.cfg.name, &self.cfg.role);
        if about != kit::About::default() {
            draft = draft.about(about);
        }
        if kind.starts_with("req.") {
            let until = self.bus.hub.clock().now() + chrono::Duration::seconds(60);
            let answer = self.bus.hub.request(draft, until).await;
            match answer {
                Ok(kit::Answer::Reply(m)) => {
                    let (to, reply) = Reply::of(&m.body).context("invalid reply")?;
                    ensure!(to == id, "foreign reply");
                    if ask.is_some() && reply.state == kit::State::Refused {
                        self.record_ask(&id, None).await?;
                    }
                    Ok(m.body)
                }
                other => {
                    if ask.is_some()
                        && matches!(
                            other,
                            Err(kit::HubError::NoRoute(_)
                                | kit::HubError::Denied { .. }
                                | kit::HubError::Invalid(_))
                        )
                    {
                        self.record_ask(&id, None).await?;
                    }
                    anyhow::bail!("request unanswered")
                }
            }
        } else {
            self.bus.hub.publish(draft).await?;
            Ok(json!({"id":id}))
        }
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
    pub async fn serve(&self, mut stop: watch::Receiver<bool>, handler: &Handler) {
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

    async fn serve_exchange(
        &self,
        stream: TcpStream,
        handler: &Handler,
        mut stop: watch::Receiver<bool>,
    ) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        tokio::select! {
            _=stop.changed()=>return,
            result=reader.read_until(b'\n',&mut line)=>if result.is_err(){return},
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(request)
                if line.len() <= MAX_REQUEST
                    && tokens_equal(request["token"].as_str().unwrap_or_default(), &self.token) =>
            {
                match handler.handle(&request).await {
                    Ok(ok) => json!({"ok":ok}),
                    Err(_) => json!({"error":"command refused for this turn"}),
                }
            }
            _ => json!({"error":"invalid turn request"}),
        };
        let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
    }
}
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

#[cfg(test)]
mod relay_tests {
    use super::*;
    use kit::testing::player::{Player, UnitToml};
    use std::path::Path;

    async fn exchange(endpoint: &Endpoint, request: Value) -> Value {
        let mut socket = TcpStream::connect(endpoint.address()).await.unwrap();
        socket
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn a_role_cannot_impersonate_another_role() {
        for kind in [
            "req.rules.set",
            "req.scheduler.trigger",
            "req.bridge.run",
            "req.builder.again",
            "req.tester.again",
        ] {
            assert!(version("controller", kind).is_some());
            assert!(version("architect", kind).is_none());
        }
        for kind in [
            "req.bridge.override",
            "req.bridge.bind",
            "evt.roles.receipt",
            "note.said",
            "evt.roles.ready",
        ] {
            assert!(version("controller", kind).is_none());
        }
        assert_eq!(version("architect", "evt.roles.signoff"), Some(2));
        assert_eq!(version("designer", "evt.roles.signoff"), None);
        assert_eq!(version("triage", "evt.roles.escaped"), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_authenticates_stamps_and_records_a_test_before_sending() {
        let paths = [PathBuf::from("../../contracts")];
        let mut p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
        };
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({}),
            text: String::new(),
        };
        let turn = "20261219T120000Z-host-a-desk-1";
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: "doc.bridge.seat.control.desk".into(),
            revision: None,
            value: json!({"seat":cfg.seat(),"turn":{"id":turn,"end_id":"end","notes":["one"],"started_at":"20261219T120000Z"}}),
        }));
        let handler = Handler::new(
            bus,
            cfg,
            doc.clone(),
            turn.into(),
            Arc::new(Mutex::new(None)),
        );
        // Both are valid tester requests, but neither is a role's custom run.
        p.hub.answered_by(&[]);
        let (examples, _) = p.contracts.examples("req.tester.run.v1").unwrap();
        for kind in ["release", "rehearsal"] {
            let mut body = examples
                .iter()
                .find(|e| e.value["body"]["kind"] == kind)
                .unwrap()
                .value["body"]
                .clone();
            body["repo"] = json!("demo");
            handler.bus.check("req.tester.run.v1", &body).unwrap();
            let message =
                json!({"kind":"req.tester.run","about":{"repo":"demo","issue":7},"body":body});
            assert!(handler.send(&message).await.is_err());
            assert!(doc.lock().await.revision.is_none());
            assert!(p.hub.unrouted().is_empty());
        }
        p.hub.answered_by(&["tester".into()]);
        let endpoint = Endpoint::bind().await.unwrap();
        let token = endpoint.token();
        let (stop, rx) = watch::channel(false);
        let tester = p.connect(&p.identity("tester"));
        let mut requests = tester.requests("tester").await.unwrap();
        p.connect("rules")
            .doc_create(RULES, json!({}))
            .await
            .unwrap();
        let client = async {
            let send = json!({"kind":"evt.roles.blocked","body":{"text":"build unavailable"},"seat":"fake","role":"controller"});
            for request in [
                json!({"token":"wrong","send":send}),
                json!({"token":token,"send":{"kind":"req.rules.set","body":{}}}),
                json!({"token":token,"read":{"doc":"doc.bridge.seat.control.desk"}}),
                json!({"token":token,"read":{"doc":RULES},"send":send}),
                json!({"token":token,"send":{"kind":"evt.roles.done","body":{"for":"debug","ask":"someone"}}}),
            ] {
                assert!(exchange(&endpoint, request).await["error"].is_string());
            }
            let read = json!({"token":token,"read":{"doc":RULES}});
            assert_eq!(exchange(&endpoint, read).await["ok"]["value"], json!({}));
            let reply = exchange(&endpoint, json!({"token":token,"send":send})).await;
            let msg = handler
                .bus
                .hub
                .fetch(reply["ok"]["id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(msg.env.sender, p.identity("bridge"));
            assert_eq!(msg.env.seat.as_deref(), Some("desk"));
            assert_eq!(msg.env.role.as_deref(), Some("designer"));
            let request = json!({"token":token,"send":{"kind":"req.tester.run","about":{"repo":"demo","issue":7},
                "body":{"repo":"demo","id":"20261218-181500-6e7f80","kind":"custom","build":"20261127-083000-3fa9c1","steps":["unit"]}}});
            let answer = async {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["notify"], "desk");
                let value = doc.lock().await.value.clone();
                assert_eq!(value["asks"][0]["id"], m.env.id);
                assert_eq!(value["asks"][0]["kind"], "test");
                tester
                    .answer(m, Reply::refused("no test").body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
            };
            let (reply, ()) = tokio::join!(exchange(&endpoint, request), answer);
            assert_eq!(reply["ok"]["state"], "refused");
            assert_eq!(doc.lock().await.value["asks"], json!([]));
            stop.send_replace(true);
        };
        tokio::join!(client, endpoint.serve(rx, &handler));
        let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
        assert!(errors.is_empty(), "{errors:?}");
    }
}

//! `cmd.bridge.prepared.v1`: tell the bridge what a turn may write and where it starts,
//! and act only on its `accepted` (hgl-ai#2965). The bridge's endpoint and token stay in
//! this process: a run gets the role's own.
use crate::{
    Env,
    endpoint::{ENDPOINT_ENV, TOKEN_ENV},
    job::id,
    limits::{BRIDGE_ANSWER, Limits},
    redact::single_line,
};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{ffi::OsStr, io, net::SocketAddr};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
    time::timeout,
};

pub const FLAG: &str = "--prepared-v1";
const MAX_REPLY: u64 = 64 * 1024;
const CODES: [&str; 4] = ["not-running", "displaced", "binding", "shape"];

/// What the reply lets the turn do.
#[derive(Debug, PartialEq)]
pub enum Answer {
    Accepted,
    /// The bridge kept nothing of the turn.
    Refused(String),
    /// Neither leave to act nor proof of a refusal.
    Unknown(String),
}

impl Answer {
    /// Why the turn does not act.
    pub fn denied(self) -> Option<String> {
        match self {
            Self::Accepted => None,
            Self::Refused(why) => Some(format!("the bridge refused the turn: {why}")),
            Self::Unknown(why) => Some(format!(
                "nothing ran, as no answer of the bridge to `prepared` counts: {why}"
            )),
        }
    }
}

/// The turn's private endpoint of the bridge.
#[derive(Clone)]
pub struct Bridge {
    pub address: SocketAddr,
    pub token: String,
    pub env: Env,
}

impl Bridge {
    pub fn new(env: &Env) -> Result<Self> {
        let get = |key: &str| env.get(OsStr::new(key)).and_then(|v| v.to_str());
        let address: SocketAddr = get(ENDPOINT_ENV)
            .and_then(|a| a.parse().ok())
            .context("the turn needs the bridge's endpoint")?;
        let token = get(TOKEN_ENV).unwrap_or_default();
        ensure!(
            address.ip().is_loopback(),
            "the bridge's endpoint is not loopback"
        );
        ensure!(!token.is_empty(), "the turn needs its token");
        Ok(Self {
            address,
            token: token.into(),
            env: env.clone(),
        })
    }

    /// One request, and never a second one: what became of a lost one is not known.
    pub async fn ask(&self, prepared: &Value) -> Answer {
        let limits = Limits::read(&self.env);
        let exchange = async {
            let stream = TcpStream::connect(self.address).await?;
            let asked = ("prepared", prepared);
            exchange(stream, &self.token, asked, MAX_REPLY, &mut false).await
        };
        match timeout(limits.get(&BRIDGE_ANSWER), exchange).await {
            Ok(Ok(line)) => answer(prepared, &line),
            Ok(Err(e)) => Answer::Unknown(single_line(&e.to_string(), 200)),
            Err(_) => Answer::Unknown(format!("none came: {}", limits.shown(&BRIDGE_ANSWER))),
        }
    }
}

/// Write one operation's line and read the answer's, of at most `most` bytes. `written`
/// says whether the bridge can have the request.
pub async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    token: &str,
    (operation, value): (&str, &Value),
    most: u64,
    written: &mut bool,
) -> io::Result<Vec<u8>> {
    let mut stream = tokio::io::BufReader::new(stream);
    let request = json!({"token":token,operation:value});
    stream.write_all(request.to_string().as_bytes()).await?;
    // The bridge can dispatch a complete JSON object at EOF.
    *written = true;
    stream.write_all(b"\n").await?;
    stream.flush().await?;
    let mut line = Vec::new();
    stream.take(most).read_until(b'\n', &mut line).await?;
    Ok(line)
}

/// What one turn says of itself; a recovered debt adds its `checkpoint`.
pub fn request(
    (turn_id, binding): (&str, u64),
    writes: bool,
    start_head: Option<&str>,
    session: &str,
) -> Value {
    json!({"turn_id":turn_id,"binding":binding,"writes":writes,
        "start_head":start_head,"session":session})
}

fn answer(asked: &Value, line: &[u8]) -> Answer {
    let unknown = |why: &str| Answer::Unknown(why.into());
    if line.is_empty() {
        return unknown("the endpoint closed without one");
    }
    let Some(reply) = line
        .strip_suffix(b"\n")
        .and_then(|line| serde_json::from_slice::<Value>(line).ok())
    else {
        return unknown("it is not one JSON line");
    };
    let mut kinds = ["accepted", "refused", "error"]
        .into_iter()
        .filter(|key| reply.get(key).is_some());
    let (Some(kind), None) = (kinds.next(), kinds.next()) else {
        return unknown("it is not exactly one of accepted, refused and error");
    };
    let body = &reply[kind];
    let echoes = |keys: &[&str]| keys.iter().all(|k| body.get(k) == asked.get(k));
    let text = |key: &str| body[key].as_str().unwrap_or_default();
    match kind {
        "accepted"
            if echoes(&["turn_id", "binding", "writes", "start_head", "session"])
                && id(text("start"))
                && body["repeat"].is_boolean() =>
        {
            Answer::Accepted
        }
        // The contract's reason is one line. Another one is no proof, so the writer stays.
        "refused" if text("reason").contains(char::is_control) => {
            unknown("the reason of its `refused` is not one line")
        }
        "refused"
            if echoes(&["turn_id", "binding"])
                && body["recorded"] == false
                && CODES.contains(&text("code"))
                && (1..=256).contains(&text("reason").chars().count()) =>
        {
            Answer::Refused(single_line(
                &format!("{}: {}", text("code"), text("reason")),
                300,
            ))
        }
        "error" => Answer::Unknown(single_line(body.as_str().unwrap_or("error"), 300)),
        _ => unknown(&format!("its `{kind}` is not for this request")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(part: &str) -> Vec<(String, Value)> {
        let dir = format!("bridge/cmd.bridge.prepared.v1.examples/{part}/");
        crate::inputs::CONTRACTS
            .iter()
            .filter_map(|(name, text)| {
                let name = name.strip_prefix(&dir)?.strip_suffix(".json")?;
                Some((name.to_owned(), serde_json::from_str(text).unwrap()))
            })
            .collect()
    }

    fn read(asked: &Value, reply: &Value) -> Answer {
        answer(asked, format!("{reply}\n").as_bytes())
    }

    #[test]
    fn every_example_reply_is_read_as_its_contract_says() {
        for (name, v) in contract("ok") {
            let got = read(&v["request"]["prepared"], &v["reply"]);
            let fits = match &got {
                Answer::Accepted => v["reply"]["accepted"].is_object(),
                Answer::Refused(_) => v["reply"]["refused"].is_object(),
                Answer::Unknown(_) => v["reply"]["error"].is_string(),
            };
            assert!(fits, "{name}: {got:?}");
        }
        for (name, v) in contract("bad") {
            // The others are bad requests, with a reply that fits.
            if !["accepted-", "refused-", "empty-"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                continue;
            }
            let got = read(&v["request"]["prepared"], &v["reply"]);
            assert!(matches!(got, Answer::Unknown(_)), "{name}: {got:?}");
        }
    }

    #[test]
    fn a_refusal_whose_reason_is_not_one_line_is_unknown() {
        let v = crate::job::contract(
            "bridge/cmd.bridge.prepared.v1.examples/reader-bad/refused-multiline-reason.json",
        );
        let asked = &v["request"]["prepared"];
        let got = read(asked, &v["reply"]);
        assert!(matches!(got, Answer::Unknown(_)), "{got:?}");
        for (reason, one_line) in [
            ("binding 8 took over", true),
            ("binding 8 took over: “é”", true),
            ("binding 8\ntook over", false),
            ("binding 8 took over\n", false),
            ("binding 8\rtook over", false),
            ("binding 8\ttook over", false),
            ("binding 8\0", false),
            ("\u{1b}[31mbinding 8", false),
            ("binding 8\u{85}took over", false),
        ] {
            let mut reply = v["reply"].clone();
            reply["refused"]["reason"] = json!(reason);
            let got = read(asked, &reply);
            assert_eq!(matches!(got, Answer::Refused(_)), one_line, "{got:?}");
            assert_eq!(matches!(got, Answer::Unknown(_)), !one_line, "{got:?}");
        }
    }

    #[test]
    fn a_reply_to_another_request_or_a_broken_one_is_neither_yes_nor_no() {
        let all = contract("ok");
        let of = |name: &str| all.iter().find(|(n, _)| n == name).unwrap().1.clone();
        for (name, part, keys) in [
            (
                "implementor-resume",
                "accepted",
                &["turn_id", "binding", "writes", "start_head", "session"][..],
            ),
            (
                "refused-displaced-before-save",
                "refused",
                &["turn_id", "binding"],
            ),
        ] {
            let v = of(name);
            let asked = &v["request"]["prepared"];
            for key in keys {
                let mut reply = v["reply"].clone();
                reply[part][key] = json!("other");
                let got = read(asked, &reply);
                assert!(matches!(got, Answer::Unknown(_)), "{key}: {got:?}");
            }
            let mut mixed = v["reply"].clone();
            mixed["error"] = Value::Null;
            assert!(matches!(read(asked, &mixed), Answer::Unknown(_)));
            let whole = v["reply"].to_string();
            for line in ["", "\n", "[]\n", "null\n", &whole, &whole[..40]] {
                let got = answer(asked, line.as_bytes());
                assert!(matches!(got, Answer::Unknown(_)), "{line}: {got:?}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_line_goes_out_and_the_wait_for_the_reply_can_end() {
        let (mut bridge, ours) = tokio::io::duplex(4096);
        let asked = json!({"turn_id":"t"});
        let wait = std::time::Duration::from_secs(60);
        let mut written = false;
        let sent = exchange(ours, "secret", ("prepared", &asked), 64, &mut written);
        assert!(timeout(wait, sent).await.is_err());
        assert!(written);
        let mut line = String::new();
        bridge.read_to_string(&mut line).await.unwrap();
        assert_eq!(
            line,
            format!("{}\n", json!({"token":"secret","prepared":asked}))
        );
    }

    #[test]
    fn the_flag_needs_a_loopback_endpoint_and_a_token() {
        let env = |address: &str, token: &str| {
            Env::from([
                (ENDPOINT_ENV.into(), address.into()),
                (TOKEN_ENV.into(), token.into()),
            ])
        };
        assert!(Bridge::new(&env("127.0.0.1:9", "t")).is_ok());
        for (address, token) in [("127.0.0.1:9", ""), ("192.0.2.1:9", "t"), ("", "t")] {
            assert!(Bridge::new(&env(address, token)).is_err(), "{address}");
        }
        assert!(Bridge::new(&Env::new()).is_err());
    }
}

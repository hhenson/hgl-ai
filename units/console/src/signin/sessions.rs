//! `hgl-ai console sessions [--all]` and `hgl-ai console sessions revoke ID`: the sign-ins
//! that the hub has, and the end of one. An ID is the last part of the document's name
//! ([`Session::name`]), which opens nothing. What was typed as an ID is never repeated, since
//! it can be a cookie by mistake.

use anyhow::{Context as _, Result, anyhow};
use hgl_ai_kit::{
    Hub, HubError, Time,
    clock::utc_stamp,
    command::{Done, Usage},
    redact::single_line,
};
use serde::Serialize;

use super::{
    auth::{SESSIONS, Session},
    store,
};
use crate::settings::Live;

const TEXT: &str = "usage: hgl-ai console sessions [--all] | sessions revoke ID";
/// The most bytes of a document's text that are shown.
const SHOWN: usize = 200;

/// The arguments after `sessions`, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// The sessions that go on, or `all`.
    List {
        all: bool,
    },
    Revoke(String),
}

/// A session as the command shows it.
#[derive(Debug, Serialize)]
struct Row {
    id: String,
    user: String,
    via: String,
    passkey: String,
    began_at: String,
    expires_at: String,
    state: &'static str,
}

fn usage(why: &str) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// A SHA-256 as `session_key` writes it.
fn is_session(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Read the arguments after `sessions`.
pub fn parse(args: &[&str]) -> Result<Ask> {
    match args {
        [] => Ok(Ask::List { all: false }),
        ["--all"] => Ok(Ask::List { all: true }),
        ["revoke", id] if is_session(id) => Ok(Ask::Revoke((*id).to_owned())),
        ["revoke", _] => Err(usage("that is not the ID of a session")),
        ["revoke"] => Err(usage("revoke needs the ID of a session")),
        _ => Err(usage("unexpected arguments")),
    }
}

fn stamp(at: i64) -> String {
    Time::from_timestamp(at, 0).map_or_else(|| at.to_string(), utc_stamp)
}

fn row(id: &str, s: &Session, state: &'static str) -> Row {
    let shown = |text: &str| single_line(text, SHOWN);
    Row {
        id: id.to_owned(),
        user: shown(&s.user),
        via: shown(&s.via),
        passkey: shown(&s.passkey),
        began_at: stamp(s.began_at),
        expires_at: stamp(s.expires_at),
        state,
    }
}

fn table(rows: &[Row]) -> String {
    let head = [
        "id",
        "user",
        "via",
        "passkey",
        "began_at",
        "expires_at",
        "state",
    ];
    let mut lines = vec![head];
    lines.extend(rows.iter().map(|r| -> [&str; 7] {
        let passkey = if r.passkey.is_empty() {
            "-"
        } else {
            &r.passkey
        };
        [
            &r.id,
            &r.user,
            &r.via,
            passkey,
            &r.began_at,
            &r.expires_at,
            r.state,
        ]
    }));
    let width = |column: usize| lines.iter().map(|l| l[column].chars().count()).max();
    let widths: Vec<usize> = (0..head.len()).filter_map(width).collect();
    let line = |cells: &[&str; 7]| {
        let cells = cells.iter().zip(&widths);
        let padded: Vec<String> = cells.map(|(c, &w)| format!("{c:<w$}")).collect();
        padded.join("  ").trim_end().to_owned() + "\n"
    };
    lines.iter().map(line).collect()
}

impl Ask {
    /// Do it on `hub`, as the console's own identity there.
    pub async fn run(&self, hub: &dyn Hub, live: &Live) -> Result<Done> {
        match self {
            Self::List { all } => list(hub, *all).await,
            Self::Revoke(id) => revoke(hub, live, id).await,
        }
    }
}

async fn list(hub: &dyn Hub, all: bool) -> Result<Done> {
    let now = hub.clock().now().timestamp();
    let mut rows = Vec::new();
    for name in hub.doc_keys(SESSIONS).await? {
        let id = name.strip_prefix(SESSIONS).unwrap_or_default();
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        // The parser's error can quote the document, so it is not shown.
        let session = serde_json::from_value::<Session>(doc.value).ok();
        let Some(session) = session.filter(|_| is_session(id)) else {
            tracing::warn!("{name} is not a session");
            continue;
        };
        let over = session.expires_at <= now;
        if all || !over {
            let state = if over { "expired" } else { "active" };
            rows.push(row(id, &session, state));
        }
    }
    let text = if rows.is_empty() {
        "no sessions\n".to_owned()
    } else {
        table(&rows)
    };
    Ok(Done::new(serde_json::to_value(&rows)?, text))
}

async fn revoke(hub: &dyn Hub, live: &Live, id: &str) -> Result<Done> {
    let name = format!("{SESSIONS}{id}");
    let mut found = hub.doc_get(&name).await?;
    let value = (found.as_ref().map(|doc| doc.value.clone()))
        .context("no such session; `hgl-ai console sessions --all` lists them")?;
    let session: Session =
        serde_json::from_value(value).map_err(|_| anyhow!("the document is not a session"))?;
    let dir = live.now().sign_in.dir;
    // First, as in `Auth::sign_out`: a console that runs has the session in memory, and one
    // that failed here is still on the hub to be revoked again.
    match &dir {
        Some(dir) => {
            let now = hub.clock().now().timestamp();
            store::sign_out(dir, &name, session.expires_at, now)?;
        }
        // Where others can change the file its `dir` was not taken: that is no success.
        None => live.guarded()?,
    }
    // The console may delete it at the same moment, once it sees the sign-out.
    while let Some(doc) = found {
        found = match hub.doc_delete(&name, doc.revision).await {
            Ok(()) => None,
            Err(HubError::Conflict { .. }) => hub.doc_get(&name).await?,
            Err(e) => return Err(e.into()),
        };
    }
    let row = row(id, &session, "revoked");
    let mut text = format!("revoked {}  {}  {}\n", row.id, row.user, row.via);
    if dir.is_none() {
        text += "only on the hub: [console.sign_in] has no dir to keep the sign-out in\n";
    }
    let mut value = serde_json::to_value(&row)?;
    value["signed_out"] = dir.is_some().into();
    Ok(Done::new(value, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        settings::Settings,
        signin::{auth::session_key, settings::SignIn},
    };
    use chrono::Duration;
    use hgl_ai_kit::hub::memory::MemoryHub;

    fn session(id: &str, user: &str, now: Time) -> Session {
        Session {
            id: id.into(),
            user: user.into(),
            via: "github:owner".into(),
            passkey: String::new(),
            began_at: now.timestamp(),
            expires_at: (now + Duration::days(1)).timestamp(),
        }
    }

    async fn keep(hub: &dyn Hub, s: &Session) {
        let doc = serde_json::to_value(s).unwrap();
        hub.doc_create(&session_key(&s.id), doc).await.unwrap();
    }

    #[test]
    fn arguments_are_checked_and_an_id_is_not_repeated() {
        let id = "0a".repeat(32);
        assert_eq!(parse(&[]).unwrap(), Ask::List { all: false });
        assert_eq!(parse(&["--all"]).unwrap(), Ask::List { all: true });
        assert_eq!(parse(&["revoke", &id]).unwrap(), Ask::Revoke(id.clone()));
        let cookie = format!("{id}.{}", "0b".repeat(16));
        for args in [
            &["revoke"][..],
            &["revoke", ""],
            &["revoke", "*"],
            &["revoke", &id[1..]],
            &["revoke", &id.to_uppercase()],
            &["revoke", &cookie],
            &["revoke", &id, "--all"],
            &["remove", &id],
        ] {
            let e = parse(args).unwrap_err();
            assert!(e.is::<Usage>(), "{args:?}");
            assert!(!e.to_string().contains(&id), "{e}");
        }
    }

    #[tokio::test]
    async fn the_list_leaves_out_what_is_over_and_escapes_the_rest() {
        let (hub, clock) = MemoryHub::scripted();
        let hub = hub.connect("console");
        let live = Live::fixed(Settings::default());
        let ask = async |all| Ask::List { all }.run(&hub, &live).await.unwrap();
        assert_eq!(ask(true).await.text, "no sessions\n");

        let old = session("first", "old@example.com", hub.clock().now());
        keep(&hub, &old).await;
        clock.advance(Duration::days(1));
        let new = session("second", "a\u{1b}[2J\nb", hub.clock().now());
        keep(&hub, &new).await;
        let odd = format!("{SESSIONS}odd");
        hub.doc_create(&odd, serde_json::json!({})).await.unwrap();

        let now = ask(false).await;
        let rows = now.value.as_array().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["id"], new.name());
        assert_eq!(rows[0]["state"], "active");
        assert_eq!(rows[0]["began_at"], "20261219T000000Z");
        assert_eq!(now.text.lines().count(), 2, "{}", now.text);
        assert!(!now.text.contains('\u{1b}'));

        let all = ask(true).await;
        let states = all.value.as_array().unwrap().iter();
        let mut states: Vec<_> = states.map(|r| (&r["id"], &r["state"])).collect();
        states.sort_by_key(|(_, state)| state.as_str());
        let (new, old) = (new.name(), old.name());
        assert_eq!(states.len(), 2);
        assert!(states[0].0 == &new && states[0].1 == "active");
        assert!(states[1].0 == &old && states[1].1 == "expired");
    }

    #[tokio::test]
    async fn a_revoked_session_is_gone_from_the_hub() {
        let hub = MemoryHub::scripted().0.connect("console");
        let s = session("one", "owner@example.com", hub.clock().now());
        keep(&hub, &s).await;
        let name = session_key(&s.id);
        let ask = parse(&["revoke", &s.name()]).unwrap();

        // A sign-out that cannot be kept leaves the session to be revoked again.
        let none = tempfile::tempdir().unwrap().path().join("none");
        let sign_in = SignIn {
            dir: Some(none.clone()),
            ..SignIn::default()
        };
        let live = Live::fixed(Settings {
            sign_in,
            ..Settings::default()
        });
        assert!(ask.run(&hub, &live).await.is_err());
        assert!(!none.exists());
        assert!(hub.doc_get(&name).await.unwrap().is_some());

        // Without a `dir` it ends on the hub alone, and the answer says so.
        let live = Live::fixed(Settings::default());
        let done = ask.run(&hub, &live).await.unwrap();
        assert_eq!(done.value["state"], "revoked");
        assert_eq!(done.value["signed_out"], false);
        assert!(done.text.contains("only on the hub"), "{}", done.text);
        assert_eq!(hub.doc_get(&name).await.unwrap(), None);

        let e = ask.run(&hub, &live).await.unwrap_err().to_string();
        assert!(e.contains("no such session"), "{e}");
    }
}

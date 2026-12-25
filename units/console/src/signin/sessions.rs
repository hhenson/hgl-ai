//! `hgl-ai console sessions [--all]` and
//! `hgl-ai console sessions revoke <ID | --user USER | --all>`: the sign-ins that the hub has,
//! and the end of one or more. An ID is the last part of the document's name
//! ([`Session::name`]), which opens nothing. What was typed as an ID is never repeated, since
//! it can be a cookie by mistake.

use std::{fmt::Write as _, path::Path};

use anyhow::{Context as _, Result, anyhow};
use hgl_ai_kit::{
    Doc, Hub, HubError, Time,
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

const TEXT: &str =
    "usage: hgl-ai console sessions [--all] | sessions revoke <ID | --user USER | --all>";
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
    RevokeUser(String),
    RevokeAll,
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

/// The JSON result of a bulk revocation (`--user` or `--all`).
#[derive(Debug, Serialize)]
struct BulkRevoked {
    revoked: usize,
    signed_out: bool,
    sessions: Vec<Row>,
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
        ["revoke", rest @ ..] => parse_revoke(rest),
        _ => Err(usage("unexpected arguments")),
    }
}

fn parse_revoke(args: &[&str]) -> Result<Ask> {
    let mut id: Option<&str> = None;
    let mut user: Option<&str> = None;
    let mut all = false;
    let mut rest = args;
    while let [arg, tail @ ..] = rest {
        if *arg == "--all" {
            if all {
                return Err(usage("--all is given twice"));
            }
            all = true;
            rest = tail;
        } else if *arg == "--user" {
            if user.is_some() {
                return Err(usage("--user is given twice"));
            }
            let [value, tail @ ..] = tail else {
                return Err(usage("--user needs a user"));
            };
            if value.trim().is_empty() || value.starts_with("--") {
                return Err(usage("--user needs a user"));
            }
            user = Some(*value);
            rest = tail;
        } else if let Some(value) = arg.strip_prefix("--user=") {
            if user.is_some() {
                return Err(usage("--user is given twice"));
            }
            if value.trim().is_empty() {
                return Err(usage("--user needs a user"));
            }
            user = Some(value);
            rest = tail;
        } else if arg.starts_with("--") {
            return Err(usage("unexpected arguments"));
        } else {
            if id.is_some() {
                return Err(usage("unexpected arguments"));
            }
            id = Some(*arg);
            rest = tail;
        }
    }
    match (id, user, all) {
        (Some(id), None, false) if is_session(id) => Ok(Ask::Revoke(id.to_owned())),
        (Some(_), None, false) => Err(usage("that is not the ID of a session")),
        (None, Some(user), false) => Ok(Ask::RevokeUser(user.trim().to_owned())),
        (None, None, true) => Ok(Ask::RevokeAll),
        (None, None, false) => Err(usage("revoke needs an ID, --user USER, or --all")),
        _ => Err(usage("revoke takes one of ID, --user USER, or --all")),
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
            Self::RevokeUser(user) => revoke_many(hub, live, Some(user)).await,
            Self::RevokeAll => revoke_many(hub, live, None).await,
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
    let doc = hub
        .doc_get(&name)
        .await?
        .context("no such session; `hgl-ai console sessions --all` lists them")?;
    let value = doc.value.clone();
    let mut session: Session =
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
    let mut found = Some(doc);
    while let Some(doc) = found {
        found = match hub.doc_delete(&name, doc.revision).await {
            Ok(()) => None,
            Err(HubError::Conflict { .. }) => match hub.doc_get(&name).await? {
                None => None,
                Some(next) => {
                    let value = next.value.clone();
                    let next_session: Session = serde_json::from_value(value)
                        .map_err(|_| anyhow!("the document is not a session"))?;
                    if let Some(dir) = dir.as_deref()
                        && next_session.expires_at > session.expires_at
                    {
                        let now = hub.clock().now().timestamp();
                        store::sign_out(dir, &name, next_session.expires_at, now)?;
                    }
                    session = next_session;
                    Some(next)
                }
            },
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

/// Selector for a bulk revocation: optional lower-cased user and optional generation cutoff.
struct Scope<'a> {
    user: Option<&'a str>,
    cutoff: Option<i64>,
}

impl Scope<'_> {
    fn matches(&self, session: &Session) -> bool {
        if let Some(user) = self.user
            && session.user.to_lowercase() != user
        {
            return false;
        }
        if let Some(cutoff) = self.cutoff
            && session.rev_gen >= cutoff
        {
            return false;
        }
        true
    }
}

/// Delete `doc` for bulk revocation, re-validating any replacement revision after a conflict
/// against `scope` before deleting it. Returns `None` if a replacement no longer matches.
async fn revoke_matching(
    hub: &dyn Hub,
    dir: Option<&Path>,
    id: &str,
    doc: Doc,
    mut session: Session,
    scope: &Scope<'_>,
) -> Result<Option<Row>> {
    let name = doc.name.clone();
    let mut found = Some(doc);
    while let Some(doc) = found {
        found = match hub.doc_delete(&name, doc.revision).await {
            Ok(()) => None,
            Err(HubError::Conflict { .. }) => match hub.doc_get(&name).await? {
                None => None,
                Some(next) => {
                    let value = next.value.clone();
                    let Ok(next_session) = serde_json::from_value::<Session>(value) else {
                        tracing::warn!("{name} is no longer a session");
                        return Ok(None);
                    };
                    if !scope.matches(&next_session) {
                        return Ok(None);
                    }
                    session = next_session;
                    Some(next)
                }
            },
            Err(e) => return Err(e.into()),
        };
    }
    if let Some(dir) = dir {
        let now = hub.clock().now().timestamp();
        store::sign_out(dir, &name, session.expires_at, now)?;
    }
    Ok(Some(row(id, &session, "revoked")))
}

async fn revoke_many(hub: &dyn Hub, live: &Live, user: Option<&str>) -> Result<Done> {
    let dir = live.now().sign_in.dir;
    // First, record a scope cutoff in `dir` so a running console rejects matching in-memory
    // sessions immediately even before their hub writes complete.
    let cutoff = match &dir {
        Some(dir) => {
            let now = hub.clock().now().timestamp();
            Some(store::sign_out_scope(dir, user, now)?)
        }
        // Where others can change the file its `dir` was not taken: that is no success.
        None => {
            live.guarded()?;
            None
        }
    };
    let target = user.map(str::to_lowercase);
    let scope = Scope {
        user: target.as_deref(),
        cutoff,
    };
    let mut keys = hub.doc_keys(SESSIONS).await?;
    keys.sort();
    let mut rows = Vec::new();
    for name in keys {
        let id = name.strip_prefix(SESSIONS).unwrap_or_default();
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        // The parser's error can quote the document, so it is not shown.
        let session = serde_json::from_value::<Session>(doc.value.clone()).ok();
        let Some(session) = session.filter(|_| is_session(id)) else {
            tracing::warn!("{name} is not a session");
            continue;
        };
        if !scope.matches(&session) {
            continue;
        }
        let revoked = revoke_matching(hub, dir.as_deref(), id, doc, session, &scope).await?;
        rows.extend(revoked);
    }
    let mut text = String::new();
    for r in &rows {
        let _ = writeln!(text, "revoked {}  {}  {}", r.id, r.user, r.via);
    }
    let count = rows.len();
    let unit = if count == 1 {
        "stored session"
    } else {
        "stored sessions"
    };
    let _ = writeln!(text, "revoked {count} {unit}");
    if dir.is_some() {
        text += "sign-out cutoff recorded in dir: matching in-memory sessions not yet on the hub \
            are rejected too\n";
    } else if !rows.is_empty() {
        text += "only on the hub: [console.sign_in] has no dir to keep the sign-out in\n";
    }
    let value = serde_json::to_value(BulkRevoked {
        revoked: count,
        signed_out: dir.is_some(),
        sessions: rows,
    })?;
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
    use hgl_ai_kit::{
        command::{EXIT_USAGE, exit_code_for},
        hub::memory::MemoryHub,
    };

    fn session(id: &str, user: &str, now: Time) -> Session {
        Session {
            id: id.into(),
            user: user.into(),
            via: "github:owner".into(),
            passkey: String::new(),
            began_at: now.timestamp(),
            expires_at: (now + Duration::days(1)).timestamp(),
            rev_gen: 0,
        }
    }

    async fn keep(hub: &dyn Hub, s: &Session) {
        let doc = serde_json::to_value(s).unwrap();
        hub.doc_create(&session_key(&s.id), doc).await.unwrap();
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(dir.path(), mode).unwrap();
        }
        dir
    }

    fn signed_out_keys(dir: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join("signed-out.json")).unwrap();
        let map: std::collections::BTreeMap<String, i64> = serde_json::from_str(&text).unwrap();
        map.into_keys().collect()
    }

    #[test]
    fn arguments_are_checked_and_an_id_is_not_repeated() {
        let id = "0a".repeat(32);
        assert_eq!(parse(&[]).unwrap(), Ask::List { all: false });
        assert_eq!(parse(&["--all"]).unwrap(), Ask::List { all: true });
        assert_eq!(parse(&["revoke", &id]).unwrap(), Ask::Revoke(id.clone()));
        assert_eq!(parse(&["revoke", "--all"]).unwrap(), Ask::RevokeAll);
        assert_eq!(
            parse(&["revoke", "--user", "owner@example.com"]).unwrap(),
            Ask::RevokeUser("owner@example.com".into())
        );
        assert_eq!(
            parse(&["revoke", "--user=owner@example.com"]).unwrap(),
            Ask::RevokeUser("owner@example.com".into())
        );
        let cookie = format!("{id}.{}", "0b".repeat(16));
        for args in [
            &["revoke"][..],
            &["revoke", ""],
            &["revoke", "*"],
            &["revoke", &id[1..]],
            &["revoke", &id.to_uppercase()],
            &["revoke", &cookie],
            &["revoke", &id, "--all"],
            &["revoke", "--all", &id],
            &["revoke", &id, "--user", "owner@example.com"],
            &["revoke", "--user", "owner@example.com", &id],
            &["revoke", &id, "--user=owner@example.com"],
            &["revoke", "--all", "--user", "owner@example.com"],
            &["revoke", "--user", "owner@example.com", "--all"],
            &["revoke", "--all", "--all"],
            &[
                "revoke",
                "--user",
                "a@example.com",
                "--user",
                "b@example.com",
            ],
            &["revoke", "--user=a@example.com", "--user=b@example.com"],
            &["revoke", "--user", "a@example.com", "--user=b@example.com"],
            &["revoke", "--user"],
            &["revoke", "--user", ""],
            &["revoke", "--user", "   "],
            &["revoke", "--user="],
            &["revoke", "--user=   "],
            &["revoke", "--user", "--all"],
            &["revoke", "--all=true"],
            &["revoke", "--unknown"],
            &["revoke", &id, &id],
            &["remove", &id],
        ] {
            let e = parse(args).unwrap_err();
            assert!(e.is::<Usage>(), "{args:?}");
            assert_eq!(exit_code_for(&e), EXIT_USAGE, "{args:?}");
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

    #[tokio::test]
    async fn revoke_by_user_only_revokes_matching_sessions() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = memory.connect("console");
        let dir = private_dir();
        let live = Live::fixed(Settings {
            sign_in: SignIn {
                dir: Some(dir.path().to_owned()),
                ..SignIn::default()
            },
            ..Settings::default()
        });

        let alice_old = session("alice-old", "alice@example.com", hub.clock().now());
        keep(&hub, &alice_old).await;
        clock.advance(Duration::days(1));
        let alice_a = session("alice-a", "alice@example.com", hub.clock().now());
        let alice_b = session("alice-b", "alice@example.com", hub.clock().now());
        let bob = session("bob-1", "bob@example.com", hub.clock().now());
        for s in [&alice_a, &alice_b, &bob] {
            keep(&hub, s).await;
        }
        let odd = format!("{SESSIONS}odd");
        hub.doc_create(&odd, serde_json::json!({})).await.unwrap();

        let ask = parse(&["revoke", "--user", "Alice@Example.com"]).unwrap();
        let done = ask.run(&hub, &live).await.unwrap();
        assert_eq!(done.value["revoked"], 3);
        assert_eq!(done.value["signed_out"], true);
        let rows = done.value["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().all(|r| r["state"] == "revoked"));
        assert!(rows.iter().all(|r| r["user"] == "alice@example.com"));
        assert!(
            done.text.contains("revoked 3 stored sessions\n"),
            "{}",
            done.text
        );
        assert!(
            done.text.contains("sign-out cutoff recorded in dir"),
            "{}",
            done.text
        );
        assert!(!done.text.contains("only on the hub"), "{}", done.text);
        assert!(!done.text.contains(&bob.name()), "{}", done.text);

        for s in [&alice_old, &alice_a, &alice_b] {
            assert_eq!(hub.doc_get(&session_key(&s.id)).await.unwrap(), None);
        }
        assert!(hub.doc_get(&session_key(&bob.id)).await.unwrap().is_some());
        assert!(hub.doc_get(&odd).await.unwrap().is_some());

        let out = signed_out_keys(dir.path());
        assert!(out.contains(&"gen".to_owned()), "{out:?}");
        assert!(
            out.contains(&"user:alice@example.com".to_owned()),
            "{out:?}"
        );
        assert!(out.contains(&session_key(&alice_a.id)), "{out:?}");
        assert!(out.contains(&session_key(&alice_b.id)), "{out:?}");
        assert!(!out.contains(&session_key(&bob.id)), "{out:?}");

        // Zero-match succeeds with count 0 and empty rows.
        let ask = parse(&["revoke", "--user", "nobody@example.com"]).unwrap();
        let empty = ask.run(&hub, &live).await.unwrap();
        assert_eq!(
            empty.value,
            serde_json::json!({"revoked": 0, "signed_out": true, "sessions": []})
        );
        assert!(
            empty.text.starts_with("revoked 0 stored sessions\n"),
            "{}",
            empty.text
        );
        assert!(
            empty.text.contains("sign-out cutoff recorded in dir"),
            "{}",
            empty.text
        );
    }

    #[tokio::test]
    async fn revoke_all_revokes_every_stored_session_and_handles_zero_match() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = memory.connect("console");
        let no_dir = Live::fixed(Settings::default());

        let empty = Ask::RevokeAll.run(&hub, &no_dir).await.unwrap();
        assert_eq!(
            empty.value,
            serde_json::json!({"revoked": 0, "signed_out": false, "sessions": []})
        );
        assert_eq!(empty.text, "revoked 0 stored sessions\n");

        let old = session("old", "alice@example.com", hub.clock().now());
        keep(&hub, &old).await;
        clock.advance(Duration::days(1));
        let active = session("active", "bob@example.com", hub.clock().now());
        keep(&hub, &active).await;
        let odd = format!("{SESSIONS}odd");
        hub.doc_create(&odd, serde_json::json!({})).await.unwrap();

        // A missing dir fails before deleting sessions on the hub.
        let missing = tempfile::tempdir().unwrap().path().join("none");
        let broken = Live::fixed(Settings {
            sign_in: SignIn {
                dir: Some(missing.clone()),
                ..SignIn::default()
            },
            ..Settings::default()
        });
        assert!(Ask::RevokeAll.run(&hub, &broken).await.is_err());
        assert!(!missing.exists());
        assert!(hub.doc_get(&session_key(&old.id)).await.unwrap().is_some());
        assert!(
            hub.doc_get(&session_key(&active.id))
                .await
                .unwrap()
                .is_some()
        );

        let done = Ask::RevokeAll.run(&hub, &no_dir).await.unwrap();
        assert_eq!(done.value["revoked"], 2);
        assert_eq!(done.value["signed_out"], false);
        assert_eq!(done.value["sessions"].as_array().unwrap().len(), 2);
        assert!(done.text.contains(&old.name()), "{}", done.text);
        assert!(done.text.contains(&active.name()), "{}", done.text);
        assert!(
            done.text.contains("revoked 2 stored sessions\n"),
            "{}",
            done.text
        );
        assert!(done.text.contains("only on the hub"), "{}", done.text);
        assert_eq!(hub.doc_get(&session_key(&old.id)).await.unwrap(), None);
        assert_eq!(hub.doc_get(&session_key(&active.id)).await.unwrap(), None);
        assert!(hub.doc_get(&odd).await.unwrap().is_some());

        // Single-session bulk output uses singular phrasing and writes sign-outs with a dir.
        let dir = private_dir();
        let with_dir = Live::fixed(Settings {
            sign_in: SignIn {
                dir: Some(dir.path().to_owned()),
                ..SignIn::default()
            },
            ..Settings::default()
        });
        let single = session("solo", "carol@example.com", hub.clock().now());
        keep(&hub, &single).await;
        let one = Ask::RevokeAll.run(&hub, &with_dir).await.unwrap();
        assert_eq!(one.value["revoked"], 1);
        assert_eq!(one.value["signed_out"], true);
        assert!(
            one.text.contains("revoked 1 stored session\n"),
            "{}",
            one.text
        );
        assert!(
            one.text.contains("sign-out cutoff recorded in dir"),
            "{}",
            one.text
        );
        assert!(!one.text.contains("only on the hub"), "{}", one.text);
        let out = signed_out_keys(dir.path());
        assert!(out.contains(&"gen".to_owned()), "{out:?}");
        assert!(out.contains(&"all".to_owned()), "{out:?}");
        assert!(out.contains(&session_key(&single.id)), "{out:?}");
    }

    #[tokio::test]
    async fn bulk_revoke_handles_concurrent_delete_and_update_races() {
        let memory = MemoryHub::scripted().0;
        let hub = memory.connect("console");
        let peer = memory.connect("console");
        let dir = private_dir();
        let live = Live::fixed(Settings {
            sign_in: SignIn {
                dir: Some(dir.path().to_owned()),
                ..SignIn::default()
            },
            ..Settings::default()
        });

        let raced_del = session("raced-del", "bob@example.com", hub.clock().now());
        let raced_same = session("raced-same", "bob@example.com", hub.clock().now());
        let raced_other = session("raced-other", "bob@example.com", hub.clock().now());
        let raced_bad = session("raced-bad", "bob@example.com", hub.clock().now());
        for s in [&raced_del, &raced_same, &raced_other, &raced_bad] {
            keep(&hub, s).await;
        }
        let del_key = session_key(&raced_del.id);
        let same_key = session_key(&raced_same.id);
        let other_key = session_key(&raced_other.id);
        let bad_key = session_key(&raced_bad.id);
        let del_rev = hub.doc_get(&del_key).await.unwrap().unwrap().revision;
        let same_rev = hub.doc_get(&same_key).await.unwrap().unwrap().revision;
        let other_rev = hub.doc_get(&other_key).await.unwrap().unwrap().revision;
        let bad_rev = hub.doc_get(&bad_key).await.unwrap().unwrap().revision;

        let mut same_next = raced_same.clone();
        same_next.via = "passkey".into();
        let same_next_val = serde_json::to_value(&same_next).unwrap();
        let mut other_next = raced_other.clone();
        other_next.user = "alice@example.com".into();
        let other_next_val = serde_json::to_value(&other_next).unwrap();

        let del_gate = memory.gate(&format!("get:{del_key}"));
        let same_gate = memory.gate(&format!("get:{same_key}"));
        let other_gate = memory.gate(&format!("get:{other_key}"));
        let bad_gate = memory.gate(&format!("get:{bad_key}"));

        let delete = async {
            del_gate.reached().await;
            peer.doc_delete(&del_key, del_rev).await.unwrap();
            del_gate.open();
        };
        let update_same = async {
            same_gate.reached().await;
            peer.doc_update(&same_key, same_next_val, same_rev)
                .await
                .unwrap();
            same_gate.open();
        };
        let update_other = async {
            other_gate.reached().await;
            peer.doc_update(&other_key, other_next_val, other_rev)
                .await
                .unwrap();
            other_gate.open();
        };
        let update_bad = async {
            bad_gate.reached().await;
            peer.doc_update(&bad_key, serde_json::json!({}), bad_rev)
                .await
                .unwrap();
            bad_gate.open();
        };
        let ask = Ask::RevokeUser("bob@example.com".into());
        let (done, (), (), (), ()) = tokio::join!(
            ask.run(&hub, &live),
            delete,
            update_same,
            update_other,
            update_bad
        );

        let done = done.unwrap();
        assert_eq!(done.value["revoked"], 2);
        let rows = done.value["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let same_id = raced_same.name();
        let updated = rows.iter().find(|r| r["id"] == same_id).unwrap();
        assert_eq!(updated["via"], "passkey");
        assert!(!rows.iter().any(|r| r["id"] == raced_other.name()));
        assert!(!rows.iter().any(|r| r["id"] == raced_bad.name()));

        // Bob's deleted and matching-updated sessions are gone; Alice's replacement and the
        // non-session replacement stay intact on the hub and out of `signed-out.json`.
        assert_eq!(hub.doc_get(&del_key).await.unwrap(), None);
        assert_eq!(hub.doc_get(&same_key).await.unwrap(), None);
        let kept = hub.doc_get(&other_key).await.unwrap().unwrap();
        assert_eq!(kept.value["user"], "alice@example.com");
        assert!(hub.doc_get(&bad_key).await.unwrap().is_some());

        let out = signed_out_keys(dir.path());
        assert!(out.contains(&"user:bob@example.com".to_owned()), "{out:?}");
        assert!(out.contains(&del_key), "{out:?}");
        assert!(out.contains(&same_key), "{out:?}");
        assert!(!out.contains(&other_key), "{out:?}");
        assert!(!out.contains(&bad_key), "{out:?}");
    }

    #[tokio::test]
    async fn bulk_revoke_skips_sessions_stamped_at_or_after_its_cutoff() {
        let memory = MemoryHub::scripted().0;
        let hub = memory.connect("console");
        let peer = memory.connect("console");
        let dir = private_dir();
        let live = Live::fixed(Settings {
            sign_in: SignIn {
                dir: Some(dir.path().to_owned()),
                ..SignIn::default()
            },
            ..Settings::default()
        });

        // The first bulk revoke records cutoff generation 1.
        let old = session("bob-old", "bob@example.com", hub.clock().now());
        let mut post_initial = session("bob-post-init", "bob@example.com", hub.clock().now());
        post_initial.rev_gen = 1;
        let raced_to_fresh = session("bob-raced-fresh", "bob@example.com", hub.clock().now());
        for s in [&old, &post_initial, &raced_to_fresh] {
            keep(&hub, s).await;
        }
        let old_key = session_key(&old.id);
        let post_key = session_key(&post_initial.id);
        let raced_key = session_key(&raced_to_fresh.id);
        let raced_rev = hub.doc_get(&raced_key).await.unwrap().unwrap().revision;

        let mut replacement = raced_to_fresh.clone();
        replacement.rev_gen = 1;
        let replacement_val = serde_json::to_value(&replacement).unwrap();
        let raced_gate = memory.gate(&format!("get:{raced_key}"));
        let replace = async {
            raced_gate.reached().await;
            peer.doc_update(&raced_key, replacement_val, raced_rev)
                .await
                .unwrap();
            raced_gate.open();
        };
        let ask = Ask::RevokeUser("bob@example.com".into());
        let (done, ()) = tokio::join!(ask.run(&hub, &live), replace);
        let done = done.unwrap();
        assert_eq!(done.value["revoked"], 1);
        assert_eq!(hub.doc_get(&old_key).await.unwrap(), None);
        assert!(hub.doc_get(&post_key).await.unwrap().is_some());
        assert!(hub.doc_get(&raced_key).await.unwrap().is_some());

        let out = signed_out_keys(dir.path());
        assert!(out.contains(&old_key), "{out:?}");
        assert!(!out.contains(&post_key), "{out:?}");
        assert!(!out.contains(&raced_key), "{out:?}");
    }
}

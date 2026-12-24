//! The owner's answer, and a change of a way of working: who may send one, what is sent of it,
//! and what the page is told; and a reader's search. The console's router is called in this
//! process, on the hub's scripted clock: no socket.

use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, Response},
};
use futures::StreamExt;
use hgl_ai_console::{
    feed::Feed,
    schema,
    settings::Live,
    signin::{Auth, PAGE_KEY_HEADER},
    web::{self, App},
};
use hgl_ai_kit::{
    Hub, Message, ScriptedClock,
    hub::{
        Deliveries,
        memory::{MemoryClient, MemoryHub},
    },
};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use webauthn_authenticator_rs::{WebauthnAuthenticator as _, softpasskey::SoftPasskey};
use webauthn_rs::prelude::{Url, Uuid, WebauthnBuilder};

const ORIGIN: &str = "https://console.example.com:8444";
const ADDRESS: &str = "127.0.0.1:1";
const PATH: &str = "/api/threads/q-0123abcd/answer";
/// The two users: the first has the handle `This Dude`, the second none.
const USERS: [(&str, Uuid); 2] = [
    ("owner@example.com", Uuid::from_u128(1)),
    ("second@example.com", Uuid::from_u128(2)),
];
const FIRST: &str = "console:00000000-0000-0000-0000-000000000001";
const SECOND: &str = "console:00000000-0000-0000-0000-000000000002";

fn write(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The host file, with what `users` says of each user's handle.
fn host_file(dir: &Path, handles: [&str; 2]) {
    let [(first, _), (second, _)] = USERS;
    let text = format!(
        "[console]\nport = 0\nurl = {ORIGIN:?}\n[console.sign_in]\ndir = {:?}\nusers = [\n\
         {{ email = {first:?}{} }},\n{{ email = {second:?}{} }},\n]\n",
        dir.join("own"),
        handles[0],
        handles[1],
    );
    write(&dir.join("host.toml"), &text);
}

/// What a browser sends of a sign-in.
#[derive(Clone, Default)]
struct Reader {
    cookie: Option<String>,
    key: Option<String>,
}

impl Reader {
    /// A post of `said` from the console's own page.
    fn post(&self, path: &str, said: &Value) -> Request<Body> {
        let mut request = Request::post(path)
            .header("host", ADDRESS)
            .header("origin", ORIGIN)
            .header("content-type", "application/json");
        if let Some(cookie) = &self.cookie {
            request = request.header("cookie", cookie);
        }
        if let Some(key) = &self.key {
            request = request.header(PAGE_KEY_HEADER, key);
        }
        request.body(Body::from(said.to_string())).unwrap()
    }
}

/// The console on a hub in memory, with the test in the place of unit owner.
struct Desk {
    dir: tempfile::TempDir,
    live: Arc<Live>,
    router: Router,
    hub: MemoryHub,
    owner: MemoryClient,
    asked: Deliveries,
    clock: ScriptedClock,
    /// The [`USERS`], each signed in with a passkey.
    readers: [Reader; 2],
}

impl Desk {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("own");
        fs::create_dir(&own).unwrap();
        for private in [dir.path(), &own] {
            fs::set_permissions(private, fs::Permissions::from_mode(0o700)).unwrap();
        }
        host_file(dir.path(), [", handle = \"This Dude\"", ""]);
        let origin = Url::parse(ORIGIN).unwrap();
        let passkeys = WebauthnBuilder::new("console.example.com", &origin)
            .unwrap()
            .build()
            .unwrap();
        let mut stored = Vec::new();
        let mut devices = USERS.map(|(email, id)| {
            let mut device = SoftPasskey::new(true);
            let (asks, started) = passkeys
                .start_passkey_registration(id, email, email, None)
                .unwrap();
            let made = device.do_registration(origin.clone(), asks).unwrap();
            let passkey = passkeys
                .finish_passkey_registration(&made, &started)
                .unwrap();
            stored.push(json!({ "user": email, "uuid": id,
                "passkeys": [{ "passkey": passkey, "added_at": "20261218T000000Z" }] }));
            device
        });
        let stored = json!({ "users": stored }).to_string();
        write(&own.join("passkeys.json"), &stored);

        let (hub, clock) = MemoryHub::scripted();
        let top = dir.path().canonicalize().unwrap();
        let live = Arc::new(Live::below(&top, top.join("host.toml")));
        let auth = Arc::new(Auth::new(live.clone(), Arc::new(clock.clone())).unwrap());
        let readers = devices.each_mut().map(|device| {
            let (asks, login) = auth.login_start().unwrap();
            let proof = device.do_authentication(origin.clone(), asks).unwrap();
            let session = auth.login_finish(&login, &proof).unwrap();
            let cookie = auth.session_cookie(&session).unwrap();
            Reader {
                cookie: Some(cookie.split(';').next().unwrap().to_owned()),
                key: Some(auth.page_key(&session).unwrap()),
            }
        });
        let router = web::router(Arc::new(App {
            address: ADDRESS.parse().unwrap(),
            feed: Arc::new(Feed::default()),
            hub: Arc::new(hub.connect("console")) as Arc<dyn Hub>,
            live: live.clone(),
            auth,
            past: Default::default(),
        }));
        let owner = hub.connect("owner");
        Self {
            asked: owner.requests("owner").await.unwrap(),
            dir,
            live,
            router,
            hub,
            owner,
            clock,
            readers,
        }
    }

    /// The status of the console's answer to `request`, and its JSON.
    fn told_whole(&self, request: Request<Body>) -> impl Future<Output = (u16, Value)> + use<> {
        let router = self.router.clone();
        async move {
            let response: Response<Body> = router.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let error = body["error"].as_str().unwrap_or_default();
            // The page shows it as it is, and an apostrophe would come escaped.
            assert!(!error.contains('\\'), "{error}");
            (status, body)
        }
    }

    /// The status of the console's answer to `request`, and the error that it tells.
    async fn told(&self, request: Request<Body>) -> (u16, String) {
        let (status, body) = self.told_whole(request).await;
        (status, error(&body))
    }

    /// `request` as far as unit owner's own, which `reply` answers; without one, none comes.
    /// What the page is told in the end, and what unit owner was asked.
    async fn asks(
        &mut self,
        request: Request<Body>,
        reply: Option<Value>,
    ) -> (u16, String, Message) {
        let (status, body, ask) = self.asks_whole(request, reply).await;
        (status, error(&body), ask)
    }

    /// The same, with the whole JSON that the page is told.
    async fn asks_whole(
        &mut self,
        request: Request<Body>,
        reply: Option<Value>,
    ) -> (u16, Value, Message) {
        let mut told = std::pin::pin!(self.told_whole(request));
        let ask = tokio::select! {
            told = &mut told => panic!("nothing was asked: {told:?}"),
            given = self.asked.next() => {
                let given = given.unwrap().unwrap();
                given.ack().await.unwrap();
                given.message.as_ref().unwrap().clone()
            }
        };
        match reply {
            Some(mut reply) => {
                reply["id"] = json!(ask.env.id);
                self.owner.answer(&ask, reply).await.unwrap();
            }
            // The wait ends by the hub's clock.
            None => self.clock.advance(chrono::Duration::seconds(16)),
        }
        let (status, body) = told.await;
        (status, body, ask)
    }

    /// What the page is told where `reply` answers all that unit owner is asked, and how many
    /// requests that were.
    async fn served(
        &mut self,
        request: Request<Body>,
        reply: impl Fn(&Value) -> Value,
    ) -> (u16, Value, usize) {
        let mut told = std::pin::pin!(self.told_whole(request));
        let mut count = 0;
        loop {
            let ask = tokio::select! {
                (status, body) = &mut told => return (status, body, count),
                given = self.asked.next() => {
                    let given = given.unwrap().unwrap();
                    given.ack().await.unwrap();
                    given.message.as_ref().unwrap().clone()
                }
            };
            count += 1;
            let mut reply = reply(&ask.body);
            reply["id"] = json!(ask.env.id);
            self.owner.answer(&ask, reply).await.unwrap();
        }
    }
}

fn error(body: &Value) -> String {
    body["error"].as_str().unwrap_or_default().to_owned()
}

fn done() -> Option<Value> {
    Some(json!({ "state": "done", "value": { "id": "q-0123abcd" } }))
}

#[tokio::test]
async fn only_a_signed_in_owner_on_our_own_page_answers() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let owner = desk.readers[0].clone();
    let said = json!({ "choice": "option", "option": "a" });

    let nobody = Reader::default();
    assert_eq!(desk.told(nobody.post(PATH, &said)).await.0, 401);
    // A proxy of the network names a login in a header. It is nobody here.
    let mut named = nobody.post(PATH, &said);
    let login = "owner@example.com".parse().unwrap();
    named.headers_mut().insert("tailscale-user-login", login);
    assert_eq!(desk.told(named).await.0, 401);
    let mut other = owner.post(PATH, &said);
    let site = "https://other.example".parse().unwrap();
    other.headers_mut().insert("origin", site);
    assert_eq!(desk.told(other).await.0, 403);
    let cookie_alone = Reader {
        key: None,
        ..owner.clone()
    };
    let (status, _) = desk.told(cookie_alone.post(PATH, &said)).await;
    assert_eq!(status, 401, "a cookie goes to every port of the name");
    // The record would have no name to show but the email.
    let (status, why) = desk.told(desk.readers[1].post(PATH, &said)).await;
    assert_eq!((status, why.contains("no handle")), (403, true), "{why}");

    // The first request that unit owner gets is the one that was let through.
    let good = json!({ "choice": "option", "option": "e", "note": "but slowly", "text": " " });
    let (status, why, ask) = desk.asks(owner.post(PATH, &good), done()).await;
    assert_eq!((status, why.as_str()), (200, ""));
    assert_eq!((ask.env.kind.as_str(), ask.env.v), ("req.owner.answer", 1));
    // Never the email, since the record is read without a sign-in.
    assert_eq!(
        ask.body,
        json!({ "type": "answer", "id": "q-0123abcd", "choice": "option", "option": "e",
            "note": "but slowly", "user": FIRST, "handle": "This Dude" })
    );
    assert!(schema::accepts("req.owner.answer.v1", &ask.body));
}

#[tokio::test]
async fn what_is_no_answer_is_not_sent() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let owner = desk.readers[0].clone();
    let good = json!({ "choice": "reject" });
    let long = |bytes: usize| json!({ "choice": "other", "text": "x".repeat(bytes) });
    for (path, said, status) in [
        (PATH, json!({ "choice": "maybe" }), 400),
        // Only the operator's command line says that it relays.
        (PATH, json!({ "choice": "reject", "relayed": true }), 422),
        (PATH, json!({ "choice": "reject", "handle": "Two" }), 422),
        // A conversation, and no id at all.
        ("/api/threads/c-0123abcd/answer", good.clone(), 400),
        ("/api/threads/q-1/answer", good.clone(), 400),
        // More than the hub takes, and more than the console reads.
        (PATH, long(1 << 20), 413),
        (PATH, long(3 << 20), 413),
    ] {
        let (got, why) = desk.told(owner.post(path, &said)).await;
        assert_eq!(
            (got, why.contains("not sent")),
            (status, true),
            "{path}: {why}"
        );
    }
    let (status, _, ask) = desk.asks(owner.post(PATH, &good), done()).await;
    assert_eq!((status, &ask.body["choice"]), (200, &json!("reject")));
}

#[tokio::test]
async fn the_record_tells_two_users_of_one_handle_apart() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let [first, second] = desk.readers.clone();
    let said = json!({ "choice": "reject" });
    let (_, _, before) = desk.asks(first.post(PATH, &said), done()).await;

    let handles = [", handle = \"Old Hand\"", ", handle = \"This Dude\""];
    host_file(desk.dir.path(), handles);
    desk.live.refresh();
    let (_, _, renamed) = desk.asks(first.post(PATH, &said), done()).await;
    let (_, _, heir) = desk.asks(second.post(PATH, &said), done()).await;
    let who = |ask: &Message| [ask.body["user"].clone(), ask.body["handle"].clone()];
    assert_eq!(who(&before), [FIRST, "This Dude"]);
    assert_eq!(who(&renamed), [FIRST, "Old Hand"]);
    assert_eq!(who(&heir), [SECOND, "This Dude"]);
}

#[tokio::test]
async fn the_page_is_told_when_an_answer_is_not_recorded() {
    let mut desk = Desk::new().await;
    let owner = desk.readers[0].clone();
    let post = || owner.post(PATH, &json!({ "choice": "reject" }));

    // Until its key has the right (units/install), nothing goes out.
    let (status, why) = desk.told(post()).await;
    assert_eq!((status, why.contains("not sent")), (502, true), "{why}");
    desk.hub.only("req.owner.answer", &["console"]);

    let refusal = json!({ "state": "refused", "reason": "only an open question is answered" });
    let (status, why, first) = desk.asks(post(), Some(refusal)).await;
    assert_eq!((status, why.contains("only an open")), (409, true), "{why}");

    // Unit owner has it, and can still refuse it.
    let taken = json!({ "state": "accepted" });
    let (status, why, _) = desk.asks(post(), Some(taken)).await;
    assert_eq!((status, why.contains("not recorded")), (202, true), "{why}");

    let odd = json!({ "state": "perhaps" });
    let (status, why, _) = desk.asks(post(), Some(odd)).await;
    assert_eq!((status, why.contains("not known")), (502, true), "{why}");

    let (status, why, second) = desk.asks(post(), None).await;
    assert_eq!((status, why.contains("not known")), (504, true), "{why}");
    // The same words again are another try.
    assert_ne!(first.env.id, second.env.id);
}

const LINE_PATH: &str = "/api/ways/short";

fn way(text: &str) -> Value {
    json!({ "text": text, "roles": ["deputy"], "thread": "c-39830001", "at": "20261223T160000Z" })
}

impl Desk {
    /// The rules with these lines, as unit rules writes them.
    async fn rules(&self, ways: Value) -> hgl_ai_kit::Revision {
        let rules = self.hub.connect("rules");
        let name = "doc.rules.rules";
        let value = json!({ "ways": ways });
        match rules.doc_get(name).await.unwrap() {
            None => rules.doc_create(name, value).await.unwrap(),
            Some(old) => rules.doc_update(name, value, old.revision).await.unwrap(),
        }
    }

    /// The versions of each line that the page is given.
    async fn past(&self) -> Value {
        let request = Request::get("/api/ways").header("host", ADDRESS);
        let request = request.body(Body::empty()).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()["lines"].take()
    }
}

#[tokio::test]
async fn a_change_of_a_line_goes_to_unit_owner_as_a_plain_act() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let owner = desk.readers[0].clone();
    let old = way("Short.");
    let at = desk.rules(json!({ "short": old })).await;

    let new = json!({ "text": "Shorter.", "roles": ["all"], "thread": "c-39830001" });
    let said = json!({ "shown": old, "line": new });
    let nobody = Reader::default();
    assert_eq!(desk.told(nobody.post(LINE_PATH, &said)).await.0, 401);
    let (status, why, ask) = desk.asks(owner.post(LINE_PATH, &said), done()).await;
    assert_eq!((status, why.as_str()), (200, ""));
    assert_eq!((ask.env.kind.as_str(), ask.env.v), ("req.owner.answer", 2));
    assert!(schema::accepts("req.owner.answer.v2", &ask.body));
    let request = &ask.body["request"];
    assert_eq!(request["kind"], "req.rules.set");
    let asked = &request["body"];
    assert_eq!(asked["key"], "ways.short");
    // Only at the revision that was looked at, so nobody else's change is lost.
    assert_eq!(asked["if_revision"], json!(at));
    // It is said now.
    let mut value = asked["value"].clone();
    let now = value.as_object_mut().unwrap().remove("at").unwrap();
    assert_eq!(value, new);
    assert_ne!(now, old["at"]);
    // Unit owner says that it was tapped, not the page.
    assert!(asked.get("tapped").is_none());
    assert_eq!(
        [&ask.body["act"], &ask.body["user"], &ask.body["handle"]],
        ["way", FIRST, "This Dude"]
    );
    // The session by its hash, which opens nothing.
    let session = ask.body["session"].as_str().unwrap();
    assert_eq!(session.len(), 64);
    assert!(!owner.cookie.as_ref().unwrap().contains(session));
    assert_ne!(owner.key.as_deref(), Some(session));

    // One is taken out by a null, and put back as it was, with its own time.
    let out = json!({ "shown": old, "line": null });
    let (_, _, ask) = desk.asks(owner.post(LINE_PATH, &out), done()).await;
    assert_eq!(ask.body["request"]["body"]["value"], Value::Null);
    desk.rules(json!({})).await;
    let back = json!({ "shown": null, "line": old });
    let (_, _, ask) = desk.asks(owner.post(LINE_PATH, &back), done()).await;
    assert_eq!(ask.body["request"]["body"]["value"], old);
}

#[tokio::test]
async fn a_line_that_changed_meanwhile_or_is_none_is_not_sent() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let owner = desk.readers[0].clone();
    let (old, now) = (way("Short."), way("Somebody else was here."));
    desk.rules(json!({ "short": now })).await;
    for shown in [&old, &Value::Null] {
        let said = json!({ "shown": shown, "line": way("Mine.") });
        let (status, why) = desk.told(owner.post(LINE_PATH, &said)).await;
        assert_eq!((status, why.contains("meanwhile")), (409, true), "{why}");
    }
    let line = |line: Value| json!({ "shown": now, "line": line });
    for (path, said, status) in [
        (LINE_PATH, line(way(&"x".repeat(201))), 400),
        (LINE_PATH, line(way("two\nlines")), 400),
        (LINE_PATH, line(json!({ "text": "x", "roles": [] })), 400),
        (
            LINE_PATH,
            line(json!({ "text": "x", "roles": ["janitor"] })),
            400,
        ),
        // What the page has masked would be lost.
        (LINE_PATH, line(way("Use [redacted].")), 400),
        ("/api/ways/a%20b", line(way("x")), 400),
        (
            LINE_PATH,
            line(json!({ "text": "x", "roles": ["all"], "more": 1 })),
            422,
        ),
        // A field that is missing takes nothing out.
        (LINE_PATH, json!({ "shown": now }), 422),
        (LINE_PATH, json!({ "line": null }), 422),
    ] {
        let (got, why) = desk.told(owner.post(path, &said)).await;
        assert_eq!(
            (got, why.contains("not sent")),
            (status, true),
            "{said}: {why}"
        );
    }
    // The first that unit owner gets is a good one. Until it takes such an act it refuses.
    let refusal = json!({ "state": "refused", "reason": "not taken here yet" });
    let good = line(way("Mine."));
    let (status, why, _) = desk.asks(owner.post(LINE_PATH, &good), Some(refusal)).await;
    assert_eq!(status, 409);
    assert!(
        why.contains("It was not taken: not taken here yet"),
        "{why}"
    );
}

#[tokio::test]
async fn the_page_has_the_earlier_versions_of_each_line_with_their_time() {
    let desk = Desk::new().await;
    assert_eq!(desk.past().await, json!({}));
    let rules = desk.hub.connect("rules");
    let archive = async |n: u64, ways: Value| {
        let value =
            json!({ "document": { "ways": ways }, "event": { "stamp": format!("at-{n}") } });
        let name = format!("doc.rules.archive.r{n}");
        rules.doc_create(&name, value).await.unwrap();
    };
    let (a, b, other) = (way("A."), way("B."), way("Other."));
    // By number and not by name: 10 is after 9.
    archive(9, json!({ "short": a })).await;
    archive(10, json!({ "short": a, "other": other })).await;
    archive(12, json!({ "short": b, "other": other })).await;
    let version = |n: u64, line: &Value| json!({ "at": format!("at-{n}"), "line": line });
    let mut all = json!({
        "short": [version(9, &a), version(12, &b)], "other": [version(10, &other)],
    });
    assert_eq!(desk.past().await, all);
    // What comes later is added to what was read.
    archive(13, json!({ "short": b })).await;
    all["other"] = json!([version(10, &other), version(13, &Value::Null)]);
    assert_eq!(desk.past().await, all);
}

const FIND: &str = "/api/find";

#[tokio::test]
async fn a_reader_searches_without_a_sign_in_and_sees_no_login_and_no_secret() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.find", &["console"]);
    let nobody = Reader::default();

    let asked = json!({ "words": "two weeks", "projects": ["demo"], "decided": true });
    let found = json!({ "threads": [], "days": [], "next": "n-0001" });
    let reply = json!({ "state": "done", "value": found });
    let (status, body, ask) = desk
        .asks_whole(nobody.post(FIND, &asked), Some(reply))
        .await;
    assert_eq!((status, body), (200, found));
    assert_eq!((ask.env.kind.as_str(), ask.env.v), ("req.owner.find", 1));
    assert_eq!(ask.body, asked);

    let key = ["gh", "p_", "0123456789abcdefghij"].concat();
    let place = json!({ "thread": "c-0123abcd", "message": "m-1", "after": 0 });
    let message = json!({ "id": "m-1", "sender": "owner", "at": "20261223T160000Z",
        "body": format!("Use {key} now"), "user": "slack:U0123", "handle": "This Dude" });
    let around = json!({ "thread": "c-0123abcd", "messages": [message], "older": 3, "newer": 0 });
    let reply = json!({ "state": "done", "value": around });
    let (status, body, ask) = desk
        .asks_whole(nobody.post(FIND, &place), Some(reply))
        .await;
    assert_eq!((status, &ask.body), (200, &place));
    let shown = json!({ "id": "m-1", "sender": "owner", "at": "20261223T160000Z",
        "body": "Use [redacted] now" });
    assert_eq!((&body["messages"][0], &body["older"]), (&shown, &json!(3)));
}

#[tokio::test]
async fn a_search_that_is_not_answered_says_why() {
    let mut desk = Desk::new().await;
    let nobody = Reader::default();
    let search = || nobody.post(FIND, &json!({}));

    // Until its key has the right (units/install), nothing goes out.
    let (status, why) = desk.told(search()).await;
    assert_eq!((status, why.contains("not search")), (502, true), "{why}");
    desk.hub.only("req.owner.find", &["console"]);

    for body in [
        json!({ "words": "" }),
        json!({ "from": "yesterday" }),
        json!({ "words": "a", "thread": "c-0123abcd", "message": "m-1" }),
        json!([]),
    ] {
        let (status, why) = desk.told(nobody.post(FIND, &body)).await;
        assert_eq!((status, why.as_str()), (400, "This is not a search."));
    }
    // What a form of another site can send.
    let mut form = search();
    let plain = "text/plain".parse().unwrap();
    form.headers_mut().insert("content-type", plain);
    assert_eq!(desk.told(form).await.0, 415);

    let refusal = json!({ "state": "refused", "reason": "there is no word to look for" });
    let (status, why, _) = desk.asks(search(), Some(refusal)).await;
    assert_eq!((status, why.contains("no word")), (409, true), "{why}");
    let odd = json!({ "state": "done", "value": { "threads": [{ "id": "7" }], "days": [] } });
    let (status, why, _) = desk.asks(search(), Some(odd)).await;
    assert_eq!((status, why.contains("cannot be read")), (502, true));
    let (status, why, _) = desk.asks(search(), None).await;
    assert_eq!((status, why.contains("did not reply")), (504, true));
}

#[tokio::test]
async fn a_hit_is_held_against_its_whole_message() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.find", &["console"]);
    let at = "20261223T160000Z";
    let hit = |message: &str, after: &str| json!({ "message": message, "at": at, "hit": "two", "after": after });
    let found = json!({ "threads": [{ "id": "c-0123abcd", "title": "T", "kind": "conversation",
        "state": "open", "updated_at": at,
        "hits": [hit("m-1", " weeks."), hit("m-2", "defghij"), hit("m-3", " days.")] }],
        "days": [] });
    let key = ["gh", "p_", "0123456789abctwodefghij"].concat();
    let message =
        |id: &str, body: &str| json!({ "id": id, "sender": "owner", "at": at, "body": body });
    let around = json!({ "thread": "c-0123abcd", "older": 0, "newer": 0, "messages": [
        message("m-1", "Every week.\nEvery two weeks."), message("m-2", &key)] });

    let request = Reader::default().post(FIND, &json!({ "words": "two" }));
    let (status, body, count) = desk
        .served(request, |ask| match ask["message"].as_str() {
            None => json!({ "state": "done", "value": found }),
            Some("m-3") => json!({ "state": "refused", "reason": "no message" }),
            Some(_) => json!({ "state": "done", "value": around }),
        })
        .await;
    // The search, one place for the first two hits, and one for the third, which is not there.
    assert_eq!((status, count), (200, 3));
    let hits = body["threads"][0]["hits"].as_array().unwrap();
    let shown: Vec<_> = hits.iter().map(|h| (&h["hit"], &h["after"])).collect();
    let (none, two, weeks) = (json!(""), json!("two"), json!(" weeks."));
    assert_eq!(shown, [(&two, &weeks), (&none, &none), (&none, &none)]);
}

#[tokio::test]
async fn a_search_asks_for_so_many_messages_and_leaves_the_rest_empty() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.find", &["console"]);
    let at = "20261223T160000Z";
    let threads: Vec<_> = (0..30)
        .map(|n| {
            json!({ "id": format!("c-{n:08x}"), "title": "T", "kind": "conversation",
                "state": "open", "updated_at": at,
                "hits": [{ "message": "m-1", "at": at, "hit": "two" }] })
        })
        .collect();
    let found = json!({ "threads": threads, "days": [] });
    let request = Reader::default().post(FIND, &json!({ "words": "two" }));
    let (status, body, count) = desk
        .served(request, |ask| {
            let value = match ask["thread"].as_str() {
                None => found.clone(),
                Some(id) => json!({ "thread": id, "older": 0, "newer": 0, "messages": [
                    { "id": "m-1", "sender": "owner", "at": at, "body": "one two" }] }),
            };
            json!({ "state": "done", "value": value })
        })
        .await;
    assert_eq!((status, count), (200, 21));
    let threads = body["threads"].as_array().unwrap();
    let shown: Vec<_> = threads
        .iter()
        .map(|t| t["hits"][0]["hit"] == "two")
        .collect();
    assert_eq!(shown, [[true; 20].as_slice(), &[false; 10]].concat());
}

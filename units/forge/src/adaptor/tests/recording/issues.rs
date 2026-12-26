//! The search in the copy of the issues' text (hgl-ai#3982).
use super::*;
use crate::command::{self, ask, parse};
use crate::http::Reply as Page;
use hgl_ai_kit::{
    Clock, Draft, Message, Place, Reply, State, Time, clock::utc_stamp, hub::relay::RelayHub,
    testing::relay::PlayedRelay,
};
use std::sync::Mutex as Lock;

const API: &str = "https://forge.example/api/v1";
const NEVER: &str = "19700101T000000Z";

mod whole;

/// Each wait on it ends at once, at its time.
struct Leaping(Lock<Time>);

impl Leaping {
    fn pass(&self, hours: i64) {
        *self.0.lock().unwrap() += chrono::Duration::hours(hours);
    }
}

#[async_trait::async_trait]
impl Clock for Leaping {
    fn now(&self) -> Time {
        *self.0.lock().unwrap()
    }

    async fn until(&self, time: Time) {
        let mut now = self.0.lock().unwrap();
        *now = (*now).max(time);
    }
}

/// The forge as it stands.
#[derive(Default)]
struct Forge {
    private: bool,
    /// What it says of the repository, where that is not only `private`.
    shown: Option<Value>,
    items: BTreeMap<u64, Value>,
    comments: BTreeMap<u64, Vec<Value>>,
    /// Someone deletes this comment once the first page of the edited ones is read.
    withdrawn: Option<u64>,
    /// Someone writes a comment after each page of the edited ones.
    busy: bool,
    /// It answers so many more requests.
    left: Option<usize>,
}

impl Forge {
    fn item(&mut self, number: u64, title: &str, body: &str, at: &str) {
        let row = json!({"number":number,"title":title,"body":body,"state":"open","comments":0,
            "labels":[],"user":{"login":"ada"},"created_at":"2026-12-01T09:00:00Z","updated_at":at});
        self.items.insert(number, row);
    }

    fn comment(&mut self, number: u64, id: u64, body: &str, at: &str) {
        let of = format!("https://forge.example/Owner/alpha/issues/{number}");
        let row = json!({"id":id,"body":body,"user":{"login":"bob"},"created_at":at,
            "updated_at":at,"issue_url":of,"pull_request_url":""});
        let rows = self.comments.entry(number).or_default();
        rows.retain(|row| row["id"] != id);
        rows.push(row);
        self.items.get_mut(&number).unwrap()["comments"] = json!(rows.len());
    }

    fn answer(&mut self, url: &str) -> Page {
        if let Some(left) = &mut self.left {
            if *left == 0 {
                return Page::new(503, "");
            }
            *left -= 1;
        }
        let path = url.strip_prefix(API).unwrap();
        let path = path.strip_prefix("/repos/Owner/").unwrap();
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let asked = |name: &str| {
            let mut all = query.split('&').filter_map(|p| p.split_once('='));
            all.find(|(n, _)| *n == name).map(|(_, v)| v)
        };
        let (_, path) = path.split_once('/').unwrap_or((path, ""));
        let rows: Vec<Value> = match path.split('/').collect::<Vec<_>>()[..] {
            [""] => {
                let shown = json!({"private":self.private,"internal":false,
                    "owner":{"visibility":"public"}});
                return Page::new(200, self.shown.as_ref().unwrap_or(&shown).to_string());
            }
            ["issues"] => self.items.values().rev().cloned().collect(),
            ["issues", "comments"] => {
                let since = asked("since").unwrap();
                let all = self.comments.values().flatten();
                let new = all.filter(|c| c["updated_at"].as_str().unwrap() >= since);
                let mut new: Vec<Value> = new.cloned().collect();
                new.sort_by_key(|c| c["id"].as_u64());
                if self.busy {
                    let id = 2000 + u64::try_from(new.len()).unwrap();
                    self.comment(40, id, "one more", "2026-12-18T07:00:00Z");
                }
                if let Some(id) = self.withdrawn.take() {
                    for rows in self.comments.values_mut() {
                        rows.retain(|row| row["id"] != id);
                    }
                }
                new
            }
            ["issues", number] => {
                return match self.items.get(&number.parse().unwrap()) {
                    Some(item) => Page::new(200, item.to_string()),
                    None => Page::new(404, ""),
                };
            }
            // Forgejo gives them all, whatever page is asked.
            ["issues", number, "comments"] => {
                let rows = self.comments.get(&number.parse().unwrap());
                let rows = json!(rows.cloned().unwrap_or_default());
                let count = rows.as_array().unwrap().len().to_string();
                return Page::new(200, rows.to_string()).with_header("x-total-count", count);
            }
            _ => panic!("{url}"),
        };
        let page: usize = asked("page").unwrap().parse().unwrap();
        let shown: Vec<_> = rows.iter().skip((page - 1) * 50).take(50).collect();
        Page::new(200, json!(shown).to_string())
            .with_header("x-total-count", rows.len().to_string())
    }
}

struct Rig {
    forge: Arc<Lock<Forge>>,
    script: Arc<Scripted>,
    clock: Leaping,
    dir: tempfile::TempDir,
    texts: find::Texts,
}

fn texts(script: &Arc<Scripted>, dir: &std::path::Path) -> find::Texts {
    let repo = find::yielding(
        &provider(script.clone()),
        script.clone(),
        &find::Others::default(),
    );
    find::Texts::new(vec![repo], Some(dir.into()), FindFigures::default(), None)
}

/// The answer of `texts` to `who`.
async fn answered(texts: &find::Texts, clock: &Leaping, who: &str, body: Value) -> Reply {
    answered_in(1, texts, clock, who, body).await
}

/// The same, asked in this version.
async fn answered_in(
    v: u32,
    texts: &find::Texts,
    clock: &Leaping,
    who: &str,
    body: Value,
) -> Reply {
    let (env, body) = Draft::new(find::REQUEST, body).v(v).stamp(who, clock);
    let place = Place::new("REQ", 1);
    texts.answer(clock, &Message { env, body, place }).await
}

impl Rig {
    fn new() -> Self {
        let mut forge = Forge::default();
        forge.item(
            7,
            "Sign in",
            "With a passkey first. Nothing else.",
            "2026-12-10T10:00:00Z",
        );
        forge.items.get_mut(&7).unwrap()["state"] = json!("closed");
        forge.item(
            12,
            "Passkeys",
            "One for each device.",
            "2026-12-12T11:00:00+01:00",
        );
        forge.item(40, "The page", "", "2026-12-11T10:00:00Z");
        forge.items.get_mut(&40).unwrap()["pull_request"] = json!({});
        forge.comment(
            40,
            901,
            "Two\nweeks for the zoned_datetime.",
            "2026-12-11T10:00:00Z",
        );
        let forge = Arc::new(Lock::new(forge));
        let shown = forge.clone();
        let script = Arc::new(Scripted::handler(API, move |req| {
            Ok(shown.lock().unwrap().answer(req.url))
        }));
        let dir = tempfile::tempdir().unwrap();
        Self {
            texts: texts(&script, dir.path()),
            clock: Leaping(Lock::new("2026-12-18T00:00:00Z".parse().unwrap())),
            forge,
            script,
            dir,
        }
    }

    async fn filled() -> Self {
        let rig = Self::new();
        rig.once().await;
        rig
    }

    /// The adaptor starts again.
    fn restart(&mut self) {
        self.texts = texts(&self.script, self.dir.path());
    }

    fn forge(&self) -> std::sync::MutexGuard<'_, Forge> {
        self.forge.lock().unwrap()
    }

    async fn once(&self) {
        self.texts.once(&self.clock).await;
    }

    fn check(&self) -> hgl_ai_kit::Check {
        self.texts.check(self.clock.now())
    }

    fn hear(&self, number: u64) {
        self.texts.hear("alpha", number, self.clock.now());
    }

    async fn ask(&self, who: &str, body: Value) -> Reply {
        answered(&self.texts, &self.clock, who, body).await
    }

    async fn found(&self, body: Value) -> Value {
        let reply = self.ask("bridge.host-a", body).await;
        let value = reply.value.unwrap_or_else(|| panic!("{:?}", reply.reason));
        assert!(
            crate::schema::accepts("forge-find-result.v1", &value),
            "{value}"
        );
        value
    }

    async fn numbers(&self, words: &str) -> Vec<u64> {
        let found = self.found(json!({ "words": words })).await;
        let rows = found["issues"].as_array().unwrap().iter();
        rows.map(|row| row["issue"].as_u64().unwrap()).collect()
    }

    fn asked(&self, path: &str) -> usize {
        let calls = self.script.calls();
        let of = |call: &&String| call.split('?').next().unwrap().ends_with(path);
        calls.iter().filter(of).count()
    }
}

#[tokio::test(start_paused = true)]
async fn every_word_is_found_and_the_newest_stands_first() {
    let rig = Rig::filled().await;
    let found = rig.found(json!({"words":"passkey"})).await;
    let now = utc_stamp(rig.clock.now());
    assert_eq!(
        found,
        json!({"as_of":now,"issues":[
            {"repo":"alpha","issue":12,"title":"Passkeys","state":"open","updated_at":"20261212T100000Z"},
            {"repo":"alpha","issue":7,"title":"Sign in","state":"closed","updated_at":"20261210T100000Z",
                "hits":[{"before":"With a ","hit":"passkey","after":" first."}]},
        ]})
    );
    // In any order, in the title and a comment, and inside a longer word.
    let found = rig.found(json!({"words":"DATETIME page"})).await;
    assert_eq!(found["issues"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["issues"][0]["hits"],
        json!([{"comment":901,"before":"weeks for the zoned_","hit":"datetime","after":"."}])
    );
    assert_eq!(rig.numbers("\"two weeks\"").await, [40]);
    assert!(rig.numbers("\"weeks two\"").await.is_empty());
    assert!(rig.numbers("\"device sign\"").await.is_empty());
    assert!(rig.numbers("passkey datetime").await.is_empty());
    for (field, value, expected) in [
        ("state", "open", 12),
        ("state", "closed", 7),
        ("from", "20261212T100000Z", 12),
        ("to", "20261212T100000Z", 7),
    ] {
        let mut body = json!({"words":"passkey","repos":["Alpha"]});
        body[field] = json!(value);
        let found = rig.found(body).await;
        assert_eq!(found["issues"].as_array().unwrap().len(), 1, "{field}");
        assert_eq!(found["issues"][0]["issue"], expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_search_goes_on_where_it_ended() {
    let rig = Rig::filled().await;
    let first = rig.found(json!({"words":"passkey","limit":1})).await;
    assert_eq!(first["issues"][0]["issue"], 12);
    let next = &first["next"];
    let second = rig.found(json!({"words":"passkey","after":next})).await;
    assert_eq!(second["issues"][0]["issue"], 7);
    assert_eq!(second["issues"].as_array().unwrap().len(), 1);
    assert!(second.get("next").is_none());
    for body in [
        json!({"words":"device","after":next}),
        json!({"words":"passkey","after":"n-0001"}),
        json!({"words":"\"\" "}),
        json!({"words":"passkey","repos":["other"]}),
        json!({"words":"passkey","state":"merged"}),
    ] {
        let reply = rig.ask("operator", body.clone()).await;
        assert_eq!(reply.state, State::Refused, "{body}");
    }
}

#[tokio::test(start_paused = true)]
async fn events_bring_an_edited_and_a_deleted_comment() {
    let rig = Rig::filled().await;
    let heard = utc_stamp(rig.clock.now());
    let walks = rig.asked("alpha/issues");
    rig.forge()
        .comment(40, 901, "Every month.", "2026-12-18T00:01:00Z");
    rig.hear(40);
    rig.clock.pass(1);
    // Until it is read the copy goes only up to then.
    let before = rig.ask("operator", json!({"words":"zoned"})).await;
    let before = before.value.unwrap();
    assert_eq!(before["as_of"], heard);
    assert_eq!(before["issues"].as_array().unwrap().len(), 1);
    rig.once().await;
    assert!(rig.numbers("zoned").await.is_empty());
    assert_eq!(rig.numbers("month").await, [40]);
    {
        let mut forge = rig.forge();
        forge.comments.clear();
        forge.items.get_mut(&40).unwrap()["comments"] = json!(0);
        forge.items.remove(&7);
        forge.item(41, "New", "every month", "2026-12-18T01:00:00Z");
    }
    for number in [40, 7, 41] {
        rig.hear(number);
    }
    rig.once().await;
    assert_eq!(rig.numbers("month").await, [41]);
    assert_eq!(rig.numbers("passkey").await, [12]);
    let after = rig.found(json!({"words":"month"})).await;
    assert_eq!(after["as_of"], utc_stamp(rig.clock.now()));
    // All that without another full read.
    assert_eq!(rig.asked("alpha/issues"), walks);
}

#[tokio::test(start_paused = true)]
async fn a_delivery_has_its_item_read_again() {
    let mut rig = Rig::filled().await;
    let (bus, _) = MemoryHub::scripted();
    let row = json!({"id":18,"body":"a lighthouse","user":{"login":"person"}});
    let live = Scripted::new(API)
        .ok("repos/Owner/alpha/issues/12", &issue(12).to_string())
        .ok("repos/Owner/alpha/issues/comments/18", &row.to_string());
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), provider(Arc::new(live)));
    let service = Arc::get_mut(&mut ingress).unwrap();
    std::mem::swap(&mut service.find, &mut rig.texts);
    rig.forge()
        .comment(12, 18, "a lighthouse", "2026-12-18T00:00:00Z");
    let mut payload = json!({"action":"created","issue":issue(12),"comment":row,
        "repository":{"full_name":"Owner/alpha","private":false}});
    delivery(&ingress, signed("issue_comment", payload.clone()))
        .await
        .unwrap();
    ingress.find.once(&rig.clock).await;
    // The repository is made private. That counts at once.
    payload["repository"]["private"] = json!(true);
    delivery(&ingress, signed("issue_comment", payload))
        .await
        .unwrap();
    let service = Arc::get_mut(&mut ingress).unwrap();
    std::mem::swap(&mut service.find, &mut rig.texts);
    let body = json!({"words":"lighthouse"});
    let reply = rig.ask("operator", body.clone()).await;
    assert_eq!(reply.value.unwrap()["issues"][0]["issue"], 12);
    let reply = rig.ask("bridge.host-a", body).await;
    assert_eq!(reply.state, State::Refused);
}

#[tokio::test(start_paused = true)]
async fn the_next_full_read_finds_what_no_event_told() {
    let rig = Rig::filled().await;
    {
        let mut forge = rig.forge();
        // The edit of a comment does not change its issue.
        forge.comment(40, 901, "Every month.", "2026-12-18T00:30:00Z");
        forge.item(41, "New", "every month", "2026-12-18T00:30:00Z");
        forge.items.remove(&7);
    }
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(rig.numbers("zoned").await, [40]);
    rig.clock.pass(6);
    rig.once().await;
    assert!(rig.numbers("zoned").await.is_empty());
    assert_eq!(rig.numbers("month").await, [41, 40]);
    assert_eq!(rig.numbers("passkey").await, [12]);
    // What did not change is not read again.
    assert_eq!(rig.asked("issues/12"), 0);
    assert_eq!(rig.asked("issues/40/comments"), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stop_while_filling_loses_nothing_and_a_search_says_that_it_goes_on() {
    let mut rig = Rig::new();
    // The repository is not known to be public yet.
    let body = json!({"words":"passkey"});
    let reply = rig.ask("bridge.host-a", body.clone()).await;
    assert_eq!(reply.state, State::Refused);
    let empty = rig.ask("operator", body.clone()).await.value.unwrap();
    assert_eq!(empty, json!({"issues":[],"as_of":NEVER,"filling":true}));
    for n in 100..160 {
        rig.forge()
            .item(n, "More", "passkey", "2026-12-01T00:00:00Z");
    }
    rig.forge()
        .comment(150, 5, "a lighthouse", "2026-12-01T00:00:00Z");
    // The repository, the first page with the comment of one, and no second page.
    rig.forge().left = Some(3);
    rig.once().await;
    let check = rig.check();
    assert!(check.detail.contains("50 copied, still being filled"));
    assert!(check.detail.contains("HTTP 503"), "{}", check.detail);
    rig.restart();
    rig.forge().left = Some(1);
    rig.once().await;
    let part = rig.found(json!({"words":"lighthouse"})).await;
    assert_eq!(part["issues"][0]["issue"], 150);
    assert_eq!(
        (&part["filling"], &part["as_of"]),
        (&json!(true), &json!(NEVER))
    );
    assert!(rig.numbers("device").await.is_empty());
    // It was edited meanwhile, which its issue does not show.
    rig.forge()
        .comment(150, 5, "a tower", "2026-12-18T00:01:00Z");
    rig.forge().left = None;
    rig.clock.pass(1);
    rig.once().await;
    let whole = rig.found(json!({"words":"tower"})).await;
    assert_eq!(whole["issues"][0]["issue"], 150);
    assert!(whole.get("filling").is_none());
    assert_eq!(rig.numbers("device").await, [12]);
    assert_eq!(rig.asked("issues/150/comments"), 2);
    // A later start has it all at once, up to the last full read.
    rig.restart();
    rig.forge().left = Some(1);
    rig.once().await;
    let kept = rig.found(json!({"words":"tower"})).await;
    assert_eq!(kept["issues"][0]["issue"], 150);
    assert!(kept.get("filling").is_none());
    assert!(kept["as_of"].as_str().unwrap() < whole["as_of"].as_str().unwrap());
}

#[tokio::test(start_paused = true)]
async fn an_item_that_cannot_be_read_does_not_hold_the_others() {
    let rig = Rig::new();
    // The count is of a list that the forge does not give.
    rig.forge().items.get_mut(&12).unwrap()["comments"] = json!(1);
    rig.forge()
        .comments
        .insert(12, vec![json!({"body":"no ID"})]);
    rig.once().await;
    let found = rig.found(json!({"words":"passkey"})).await;
    assert_eq!(found["issues"].as_array().unwrap().len(), 1);
    assert_eq!(found["filling"], true);
    assert!(rig.check().detail.contains("alpha#12"));
    rig.forge()
        .comments
        .insert(12, vec![json!({"id":3,"body":"now"})]);
    rig.clock.pass(1);
    rig.once().await;
    let found = rig.found(json!({"words":"passkey now"})).await;
    assert_eq!(found["issues"][0]["issue"], 12);
    assert!(found.get("filling").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_deleted_copy_is_filled_again() {
    let rig = Rig::filled().await;
    std::fs::remove_dir_all(rig.dir.path().join("alpha")).unwrap();
    // The words are in memory, their sentence is gone.
    let found = rig.found(json!({"words":"first"})).await;
    assert!(found["issues"][0].get("hits").is_none());
    rig.once().await;
    let found = rig.found(json!({"words":"first"})).await;
    assert!(found["issues"][0]["hits"].is_array());
    assert_eq!(rig.asked("issues/40/comments"), 2);
}

#[tokio::test(start_paused = true)]
async fn private_text_is_for_the_operator_only() {
    let mut rig = Rig::new();
    rig.forge().private = true;
    let open = Scripted::handler(API, |req| {
        let mut open = Forge::default();
        open.item(1, "Open", "passkey", "2026-12-01T00:00:00Z");
        Ok(open.answer(req.url))
    });
    let both = [("alpha", rig.script.clone()), ("beta", Arc::new(open))].map(|(name, script)| {
        let mut repo = provider(script);
        repo.repo = name.into();
        repo
    });
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(both.into(), dir, FindFigures::default(), None);
    rig.once().await;
    let found = rig.found(json!({"words":"passkey"})).await;
    assert_eq!(found["issues"].as_array().unwrap().len(), 1);
    assert_eq!(found["issues"][0]["repo"], "beta");
    assert_eq!(found["withheld"], json!(["alpha"]));
    let named = json!({"words":"passkey","repos":["alpha","beta"]});
    let reply = rig.ask("bridge.host-a", named.clone()).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("alpha"));
    let all = rig.ask("operator", named).await.value.unwrap();
    assert_eq!(all["issues"].as_array().unwrap().len(), 3);
    assert!(all.get("withheld").is_none());
}

#[tokio::test(start_paused = true)]
async fn the_copy_asks_slowly_and_gives_way() {
    let rig = Rig::new();
    let begun = rig.clock.now();
    rig.once().await;
    let asked = i64::try_from(rig.script.calls().len()).unwrap();
    assert!(asked > 3);
    assert_eq!((rig.clock.now() - begun).num_seconds(), asked - 1);

    let others = find::Others::default();
    let inner: Arc<dyn crate::http::Transport> = rig.script.clone();
    let url = format!("{API}/repos/Owner/alpha");
    let get = || crate::http::Request::get(&url, crate::http::JSON, None, 1 << 20);
    let copy = find::Yielding {
        inner: inner.clone(),
        others: others.clone(),
    };
    others.send_modify(|n| *n += 1);
    let mut waiting = copy.send(get());
    assert!(futures::poll!(&mut waiting).is_pending());
    others.send_modify(|n| *n -= 1);
    assert_eq!(waiting.await.unwrap().status, 200);
    assert!(copy.send_create(get()).await.is_err());
    let other = find::Counted {
        inner,
        others: others.clone(),
    };
    assert_eq!(other.send(get()).await.unwrap().status, 200);
    assert_eq!(*others.borrow(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_repository_that_is_made_private_is_hidden_without_an_event() {
    let rig = Rig::filled().await;
    let walks = rig.asked("alpha/issues");
    let body = || json!({"words":"passkey"});
    let state = async || rig.ask("bridge.host-a", body()).await.state;
    assert_eq!(state().await, State::Done);
    rig.forge().private = true;
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(state().await, State::Refused);
    assert_eq!(rig.ask("operator", body()).await.state, State::Done);
    rig.forge().private = false;
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(state().await, State::Done);
    // No answer of the forge is no leave to go on.
    rig.forge().left = Some(0);
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(state().await, State::Refused);
    let detail = rig.check().detail;
    assert!(detail.contains("alpha: not known to be public"), "{detail}");
    rig.forge().left = None;
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(state().await, State::Done);
    let check = rig.check();
    assert_eq!(check.level, hgl_ai_kit::Level::Ok, "{}", check.detail);
    assert!(!check.detail.contains("operator only"), "{}", check.detail);
    // Nor is an old one, where the copy does not get to ask. The health check says so.
    rig.clock.pass(1);
    assert_eq!(state().await, State::Refused);
    let check = rig.check();
    assert_eq!(check.level, hgl_ai_kit::Level::Warn);
    for said in ["alpha: 3 copied, for the operator only", "too old"] {
        assert!(check.detail.contains(said), "{}", check.detail);
    }
    // All that without another full read.
    assert_eq!(rig.asked("alpha/issues"), walks);
}

#[tokio::test(start_paused = true)]
async fn only_what_the_forge_shows_to_everybody_is_public() {
    let of = |owner: Value| json!({"private":false,"internal":false,"owner":owner});
    for (shown, state) in [
        (of(json!({"visibility":"public"})), State::Done),
        (of(json!({"visibility":"limited"})), State::Refused),
        (of(json!({"visibility":"private"})), State::Refused),
        // What the forge does not say is not known.
        (of(json!({"visibility":null})), State::Refused),
        (of(json!({})), State::Refused),
        (of(Value::Null), State::Refused),
        (
            json!({"private":false,"owner":{"visibility":"public"}}),
            State::Refused,
        ),
        (
            json!({"private":false,"internal":null,"owner":{"visibility":"public"}}),
            State::Refused,
        ),
    ] {
        let rig = Rig::new();
        rig.forge().shown = Some(shown.clone());
        rig.once().await;
        // A search in both versions, and one issue whole.
        for (v, body) in [
            (1, json!({"words":"passkey"})),
            (2, json!({"words":"passkey"})),
            (2, json!({"issue":{"repo":"alpha","number":12}})),
        ] {
            let who = "bridge.host-a";
            let reply = answered_in(v, &rig.texts, &rig.clock, who, body.clone()).await;
            assert_eq!(reply.state, state, "{shown} {body}");
            let reply = answered_in(v, &rig.texts, &rig.clock, "operator", body).await;
            assert_eq!(reply.state, State::Done, "{shown}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_delivery_of_a_hidden_owner_hides_the_repository_at_once() {
    for (owner, state) in [
        (json!({"visibility":"public"}), State::Done),
        (json!({"login":"Owner"}), State::Done),
        (json!({"visibility":"limited"}), State::Refused),
        (json!({"visibility":"private"}), State::Refused),
    ] {
        let mut rig = Rig::filled().await;
        let (bus, _) = MemoryHub::scripted();
        let live = provider(Arc::new(Scripted::new(API)));
        let mut ingress = fixture(Arc::new(bus.connect(ROLE)), live);
        let service = Arc::get_mut(&mut ingress).unwrap();
        std::mem::swap(&mut service.find, &mut rig.texts);
        let push = json!({"repository":{"full_name":"Owner/alpha","private":false,
            "internal":false,"owner":owner}});
        delivery(&ingress, signed("push", push)).await.unwrap();
        let body = json!({"words":"passkey"});
        let reply = answered(&ingress.find, &rig.clock, "bridge.host-a", body).await;
        assert_eq!(reply.state, state, "{owner}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_on_its_way_does_not_undo_what_an_event_says() {
    let rig = Rig::new();
    let copy: Arc<std::sync::OnceLock<Arc<find::Texts>>> = Arc::default();
    let heard = copy.clone();
    // The event comes while the forge answers that the repository is public.
    let script = Arc::new(Scripted::handler(API, move |req| {
        if req.url.ends_with("/alpha") {
            heard.get().unwrap().hide("alpha");
        }
        let mut forge = Forge::default();
        forge.item(1, "Open", "passkey", "2026-12-01T00:00:00Z");
        Ok(forge.answer(req.url))
    }));
    let texts = Arc::new(texts(&script, rig.dir.path()));
    assert!(copy.set(texts.clone()).is_ok());
    texts.once(&rig.clock).await;
    let body = json!({"words":"passkey"});
    let reply = answered(&texts, &rig.clock, "bridge.host-a", body.clone()).await;
    assert_eq!(reply.state, State::Refused);
    let reply = answered(&texts, &rig.clock, "operator", body).await;
    assert_eq!(reply.state, State::Done);
}

#[tokio::test(start_paused = true)]
async fn every_repository_is_looked_at_before_the_first_is_filled() {
    let mut rig = Rig::new();
    let both = ["alpha", "beta"].map(|name| {
        let mut repo = provider(rig.script.clone());
        repo.repo = name.into();
        repo
    });
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(both.into(), dir, FindFigures::default(), None);
    // The two repositories, and nothing of their issues.
    rig.forge().left = Some(2);
    rig.once().await;
    let found = rig.found(json!({"words":"passkey"})).await;
    assert_eq!(found["filling"], true);
    assert!(found.get("withheld").is_none());
}

#[tokio::test(start_paused = true)]
async fn an_edited_comment_that_moves_between_two_pages_is_found() {
    let rig = Rig::new();
    for id in 1000..1060 {
        rig.forge()
            .comment(40, id, "the same", "2026-12-11T10:00:00Z");
    }
    rig.once().await;
    for id in 1000..1060 {
        let body = if id == 1050 {
            "a lighthouse"
        } else {
            "the same"
        };
        rig.forge().comment(40, id, body, "2026-12-18T00:30:00Z");
    }
    // The first of the second page goes to the first one, which was read.
    rig.forge().withdrawn = Some(1003);
    rig.clock.pass(7);
    rig.once().await;
    assert!(rig.forge().withdrawn.is_none());
    assert_eq!(rig.numbers("lighthouse").await, [40]);
}

#[tokio::test(start_paused = true)]
async fn a_new_comment_does_not_hide_that_another_was_deleted_between_two_pages() {
    let rig = Rig::new();
    // The first comment of the second page is on an issue of its own.
    let on = |id| if id == 1050 { 12 } else { 40 };
    for id in 1000..1060 {
        rig.forge()
            .comment(on(id), id, "the same", "2026-12-11T10:00:00Z");
    }
    rig.once().await;
    for id in 1000..1060 {
        rig.forge()
            .comment(on(id), id, "a lighthouse", "2026-12-18T00:30:00Z");
    }
    // After the first page one of it goes and one comes at the end: the count stays.
    rig.forge().withdrawn = Some(1003);
    rig.forge().busy = true;
    rig.clock.pass(7);
    rig.once().await;
    assert!(rig.forge().withdrawn.is_none());
    assert_eq!(rig.numbers("lighthouse").await, [12, 40]);
}

#[tokio::test(start_paused = true)]
async fn a_list_does_not_undo_a_change_of_the_same_second() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Leaping(Lock::new("2026-12-18T00:00:00Z".parse().unwrap()));
    let copy: Arc<std::sync::OnceLock<Arc<find::Texts>>> = Arc::default();
    let heard = copy.clone();
    let mut forge = Forge::default();
    forge.item(1, "Open", "passkey", "2026-12-17T10:00:00Z");
    let forge = Lock::new(forge);
    // It is closed, and the event of that comes, while the list with the open one is on its way.
    let script = Arc::new(Scripted::handler(API, move |req| {
        let mut forge = forge.lock().unwrap();
        let page = forge.answer(req.url);
        let item = forge.items.get_mut(&1).unwrap();
        if req.url.contains("/issues?") && item["state"] == "open" {
            item["state"] = json!("closed");
            let now = "2026-12-18T00:00:00Z".parse().unwrap();
            heard.get().unwrap().hear("alpha", 1, now);
        }
        Ok(page)
    }));
    let texts = Arc::new(texts(&script, dir.path()));
    assert!(copy.set(texts.clone()).is_ok());
    texts.once(&clock).await;
    let body = json!({"words":"passkey"});
    let found = answered(&texts, &clock, "operator", body).await;
    assert_eq!(found.value.unwrap()["issues"][0]["state"], "closed");
}

#[tokio::test(start_paused = true)]
async fn a_list_does_not_bring_back_what_was_deleted_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Leaping(Lock::new("2026-12-18T00:00:00Z".parse().unwrap()));
    let copy: Arc<std::sync::OnceLock<Arc<find::Texts>>> = Arc::default();
    let heard = copy.clone();
    let mut forge = Forge::default();
    forge.item(1, "Gone", "passkey", "2026-12-17T10:00:00Z");
    forge.item(2, "Stays", "passkey", "2026-12-17T10:00:00Z");
    let forge = Lock::new(forge);
    // It is deleted, and the event of that comes, while the list that shows it is on its way.
    let script = Arc::new(Scripted::handler(API, move |req| {
        let mut forge = forge.lock().unwrap();
        let page = forge.answer(req.url);
        if req.url.contains("/issues?") && forge.items.remove(&1).is_some() {
            let now = "2026-12-18T00:00:00Z".parse().unwrap();
            heard.get().unwrap().hear("alpha", 1, now);
        }
        Ok(page)
    }));
    let texts = Arc::new(texts(&script, dir.path()));
    assert!(copy.set(texts.clone()).is_ok());
    texts.once(&clock).await;
    let body = json!({"words":"passkey"});
    let found = answered(&texts, &clock, "operator", body).await;
    let found = found.value.unwrap();
    assert_eq!(found["issues"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["issues"][0]["issue"], 2);
}

#[tokio::test(start_paused = true)]
async fn a_renamed_label_has_what_carries_it_read_again() {
    let rig = Rig::new();
    rig.forge().items.get_mut(&12).unwrap()["labels"] = json!([{"name":"Codex"}]);
    rig.once().await;
    rig.texts.hear_label("alpha", "codex", rig.clock.now());
    assert_eq!(rig.texts.take_heard(), [("alpha".to_owned(), 12)]);
}

#[tokio::test(start_paused = true)]
async fn a_label_that_is_renamed_while_an_issue_is_read_has_it_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Leaping(Lock::new("2026-12-18T00:00:00Z".parse().unwrap()));
    let copy: Arc<std::sync::OnceLock<Arc<find::Texts>>> = Arc::default();
    let heard = copy.clone();
    let mut forge = Forge::default();
    forge.item(1, "Open", "passkey", "2026-12-17T10:00:00Z");
    forge.items.get_mut(&1).unwrap()["labels"] = json!([{"name":"codex"}]);
    forge.comment(1, 5, "more", "2026-12-17T10:00:00Z");
    let forge = Lock::new(forge);
    // The issue came with the old name, and its comments are on their way.
    let script = Arc::new(Scripted::handler(API, move |req| {
        let mut forge = forge.lock().unwrap();
        let page = forge.answer(req.url);
        let labels = &mut forge.items.get_mut(&1).unwrap()["labels"];
        if req.url.contains("/issues/1/comments") && labels[0]["name"] == "codex" {
            *labels = json!([{"name":"Up next"}]);
            let now = "2026-12-18T00:00:00Z".parse().unwrap();
            heard.get().unwrap().hear_label("alpha", "codex", now);
        }
        Ok(page)
    }));
    let texts = Arc::new(texts(&script, dir.path()));
    assert!(copy.set(texts.clone()).is_ok());
    texts.once(&clock).await;
    let body = json!({"words":"passkey"});
    let found = answered_in(2, &texts, &clock, "operator", body).await;
    assert_eq!(
        found.value.unwrap()["issues"][0]["labels"],
        json!(["Up next"])
    );
}

#[tokio::test(start_paused = true)]
async fn comments_that_arrive_between_two_pages_do_not_hold_a_full_read() {
    let rig = Rig::new();
    for id in 1000..1060 {
        rig.forge()
            .comment(40, id, "the same", "2026-12-11T10:00:00Z");
    }
    rig.once().await;
    for id in 1000..1060 {
        rig.forge()
            .comment(40, id, "a lighthouse", "2026-12-18T00:30:00Z");
    }
    rig.forge().busy = true;
    rig.clock.pass(7);
    rig.once().await;
    // Two pages, and the first once more.
    assert_eq!(rig.asked("issues/comments"), 3);
    assert_eq!(rig.numbers("lighthouse").await, [40]);
    assert_eq!(rig.numbers("\"one more\"").await, [40]);
    let detail = rig.check().detail;
    assert!(!detail.contains("not read"), "{detail}");
}

#[tokio::test(start_paused = true)]
async fn a_delivery_without_an_event_of_its_own_counts_for_the_copy() {
    let mut rig = Rig::filled().await;
    let (bus, _) = MemoryHub::scripted();
    let live = provider(Arc::new(Scripted::new(API)));
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), live);
    let service = Arc::get_mut(&mut ingress).unwrap();
    std::mem::swap(&mut service.find, &mut rig.texts);
    for (event, action, number) in [("issues", "milestoned", 7), ("other", "assigned", 12)] {
        rig.forge()
            .item(number, "Moved", "a lighthouse", "2026-12-18T00:00:00Z");
        let payload = json!({"action":action,"issue":issue(number)});
        delivery(&ingress, signed(event, payload)).await.unwrap();
    }
    ingress.find.once(&rig.clock).await;
    let body = json!({"words":"lighthouse"});
    let reply = answered(&ingress.find, &rig.clock, "bridge.host-a", body.clone()).await;
    let found = reply.value.unwrap();
    assert_eq!(found["issues"].as_array().unwrap().len(), 2);
    // One that names no item still says that the repository is private.
    let push = json!({"repository":{"full_name":"Owner/alpha","private":true}});
    delivery(&ingress, signed("push", push)).await.unwrap();
    let reply = answered(&ingress.find, &rig.clock, "bridge.host-a", body).await;
    assert_eq!(reply.state, State::Refused);
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_bounded_whatever_the_text() {
    let mut rig = Rig::new();
    let body = "passkey ".repeat(200_000);
    rig.forge().item(50, "Long", &body, "2026-12-17T00:00:00Z");
    let body = format!("{} lighthouse", "x".repeat(400_000));
    rig.forge().item(51, "Wide", &body, "2026-12-17T00:00:00Z");
    let figures = FindFigures {
        side_chars: 1_000_000,
        ..FindFigures::default()
    };
    let repo = provider(rig.script.clone());
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(vec![repo], dir, figures, None);
    rig.once().await;
    let found = rig.found(json!({"words":"passkey","limit":1})).await;
    let hit = &found["issues"][0]["hits"][0];
    assert_eq!(hit["hit"].as_str().unwrap().chars().count(), 1000);
    assert_eq!(hit["after"], "\u{2026}");
    // Context is trimmed so the hit stays within the answer byte cap.
    let found = rig.found(json!({"words":"lighthouse"})).await;
    assert!(found.to_string().len() <= 256 << 10);
    assert_eq!(found["issues"][0]["issue"], 51);
    let hit = &found["issues"][0]["hits"][0];
    assert_eq!(hit["hit"], "lighthouse");
    assert!(hit["before"].as_str().unwrap().starts_with('\u{2026}'));
}

/// The command in a control seat's turn: there it goes by the turn's relay.
#[tokio::test]
async fn the_command_searches_by_the_relay_of_a_turn() {
    let rig = Rig::filled().await;
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.forge.*", &["operator", "bridge"]);
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    let live = provider(Arc::new(Scripted::new(API)));
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), live);
    Arc::get_mut(&mut ingress).unwrap().find = rig.texts.public();
    let hub = ingress.hub.clone();
    let running = Service::new(ROLE, "test", hub.clone())
        .boot(hub.clock().now(), None)
        .start(read::Reader(ingress))
        .await
        .unwrap();
    let bridge = Arc::new(bus.connect("bridge.host-a"));
    let sends = [(find::REQUEST, 1)];
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &sends)
        .await
        .unwrap();
    let turn = RelayHub::of(&relay.env(), Arc::new(clock))
        .unwrap()
        .unwrap();
    let run = async |words: &str| {
        let mut place = command::Place {
            zone: &chrono::Utc,
            now: Time::UNIX_EPOCH,
            read: &mut |_| unreachable!("a search reads no file"),
        };
        let asked = parse(&["issues", "find", words, "--open"], &mut place).unwrap();
        ask(
            &turn,
            asked,
            &command::Caller::default(),
            &mut std::io::sink(),
        )
        .await
        .unwrap()
    };
    let done = run("passkey").await;
    assert_eq!(done.value["issues"].as_array().unwrap().len(), 1);
    assert!(
        done.text.contains("alpha#12  open  Passkeys"),
        "{}",
        done.text
    );
    assert!(run("nowhere").await.text.starts_with("nothing found\n"));
    let sent = relay.exchanges();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["request"]["send"]["kind"], find::REQUEST);
    running.stop().await.unwrap();
}

#[test]
fn find_figures_reject_zero_and_oversized_answers() {
    assert!(FindFigures::default().valid().is_ok());
    for bad in [
        FindFigures {
            visibility_looks: 0,
            ..Default::default()
        },
        FindFigures {
            skew_s: 0,
            ..Default::default()
        },
        FindFigures {
            comment_tries: 0,
            ..Default::default()
        },
        FindFigures {
            hit_chars: 0,
            ..Default::default()
        },
        FindFigures {
            answer_bytes: 0,
            ..Default::default()
        },
        FindFigures {
            answer_bytes: hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES,
            ..Default::default()
        },
    ] {
        assert!(bad.clone().valid().is_err(), "{bad:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn find_settings_control_hit_cap_answer_bytes_visibility_skew_and_comment_tries() {
    // hit_chars and answer_bytes in search answers.
    let mut rig = Rig::new();
    let body = "passkey ".repeat(50);
    rig.forge().item(50, "First", &body, "2026-12-17T00:00:00Z");
    rig.forge()
        .item(51, "Second", "passkey here", "2026-12-16T00:00:00Z");
    let figures = FindFigures {
        hit_chars: 40,
        answer_bytes: 300,
        visibility_looks: 2,
        visibility_s: 60,
        skew_s: 120,
        comment_tries: 1,
        ..FindFigures::default()
    };
    let repo = provider(rig.script.clone());
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(vec![repo], dir, figures, None);
    let start = rig.clock.now();
    rig.once().await;

    let found = rig.found(json!({"words":"passkey"})).await;
    assert!(found.to_string().len() <= 300, "{found}");
    let issues = found["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{found}");
    assert!(found.get("next").is_some(), "{found}");
    let hit = &issues[0]["hits"][0];
    assert_eq!(hit["hit"].as_str().unwrap().chars().count(), 40);
    assert_eq!(hit["after"], "\u{2026}");

    // visibility_looks = 2 with visibility_s = 60 expires at 120 seconds.
    *rig.clock.0.lock().unwrap() = start + chrono::Duration::seconds(119);
    let reply = rig.ask("bridge.host-a", json!({"words":"passkey"})).await;
    assert_eq!(reply.state, State::Done);
    *rig.clock.0.lock().unwrap() = start + chrono::Duration::seconds(120);
    let reply = rig.ask("bridge.host-a", json!({"words":"passkey"})).await;
    assert_eq!(reply.state, State::Refused);

    // skew_s = 120 controls `?since=` for edited comments, and comment_tries = 1 stops on a
    // shrinking comment list without retrying.
    for id in 1000..1060 {
        rig.forge()
            .comment(40, id, "the same", "2026-12-18T00:05:00Z");
    }
    rig.forge().withdrawn = Some(1003);
    rig.clock.pass(7);
    rig.once().await;
    let calls = rig.script.calls();
    let edited = calls
        .iter()
        .find(|url| url.contains("issues/comments?since="))
        .expect("edited comments request");
    assert!(edited.contains("since=2026-12-17T23:58:00Z"), "{edited}");
    assert!(rig.check().detail.contains("not read"));
}

#[tokio::test(start_paused = true)]
async fn search_and_list_bound_the_whole_answer_and_keep_or_refuse_hits() {
    let mut rig = Rig::new();
    let body = format!("{} needle {}", "a".repeat(100), "b".repeat(100));
    rig.forge().item(50, "Short", &body, "2026-12-17T00:00:00Z");
    let big_label = "l".repeat(120);
    rig.forge().items.get_mut(&50).unwrap()["labels"] = json!([{"name": big_label}]);
    let set = |rig: &mut Rig, answer_bytes: usize| {
        let figures = FindFigures {
            answer_bytes,
            side_chars: 100,
            ..FindFigures::default()
        };
        let repo = provider(rig.script.clone());
        let dir = Some(rig.dir.path().to_owned());
        rig.texts = find::Texts::new(vec![repo], dir, figures, None);
    };

    // Tiny answer_bytes refuses instead of returning an oversized answer.
    set(&mut rig, 1);
    rig.once().await;
    let reply = rig.ask("bridge.host-a", json!({"words":"needle"})).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("answer_bytes"));

    // Oversized labels on the first row of a v2 list are refused rather than exceeding the cap.
    set(&mut rig, 180);
    rig.once().await;
    let reply = answered_in(
        2,
        &rig.texts,
        &rig.clock,
        "bridge.host-a",
        json!({"repos":["alpha"],"state":"open","labels":[big_label]}),
    )
    .await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("answer_bytes"));

    // A body-only match with wide context trims context rather than dropping all hits.
    set(&mut rig, 220);
    rig.once().await;
    let found = rig.found(json!({"words":"needle"})).await;
    assert!(found.to_string().len() <= 220, "{found}");
    assert_eq!(found["issues"][0]["issue"], 50);
    let hit = &found["issues"][0]["hits"][0];
    assert_eq!(hit["hit"], "needle");
    assert!(hit["before"].as_str().unwrap().starts_with('\u{2026}'));
    assert!(hit["after"].as_str().unwrap().ends_with('\u{2026}'));

    // Exact match without context fits at 156 bytes, while 151 bytes refuses rather than
    // silently shortening "needle" to "n".
    set(&mut rig, 156);
    rig.once().await;
    let found = rig.found(json!({"words":"needle"})).await;
    assert!(found.to_string().len() <= 156, "{found}");
    assert_eq!(found["issues"][0]["hits"][0]["hit"], "needle");

    for small in [150, 151] {
        set(&mut rig, small);
        rig.once().await;
        let reply = rig.ask("bridge.host-a", json!({"words":"needle"})).await;
        assert_eq!(reply.state, State::Refused, "{small}: {reply:?}");
        assert!(reply.reason.unwrap().contains("answer_bytes"));
    }
}

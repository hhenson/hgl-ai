//! The owner's answer: who may give one, what is sent of it, and what the page is told.
use futures::StreamExt;
use hgl_ai_console::schema;
use hgl_ai_kit::{
    Hub, Message, ScriptedClock,
    hub::{
        Deliveries,
        memory::{MemoryClient, MemoryHub},
    },
};
use serde_json::{Value, json};

#[path = "support/signin.rs"]
mod common;
use common::*;

const PATH: &str = "/api/threads/q-0123abcd/answer";

/// The console on a hub in memory, with the test in the place of unit owner.
struct Desk {
    _dir: Harness,
    base: String,
    hub: MemoryHub,
    owner: MemoryClient,
    asked: Deliveries,
    clock: ScriptedClock,
}

impl Desk {
    async fn new() -> Self {
        let (pem, public) = apple_key();
        let providers = Providers::start(public).await;
        let h = Harness::new(&providers, &pem);
        let (hub, clock) = MemoryHub::scripted();
        let owner = hub.connect("owner");
        Self {
            base: h.serve_on(&hub).await,
            asked: owner.requests("owner").await.unwrap(),
            _dir: h,
            hub,
            owner,
            clock,
        }
    }

    /// `post` as far as unit owner's request, which `reply` answers; without one, none comes; what the page
    /// is told in the end, and the request.
    async fn asks(
        &mut self,
        post: impl Future<Output = reqwest::Response>,
        reply: Option<Value>,
    ) -> (u16, String, Message) {
        let mut post = std::pin::pin!(post);
        let ask = tokio::select! {
            r = &mut post => panic!("nothing was asked: {:?}", told(r).await),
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
        let (status, why) = told(post.await).await;
        (status, why, ask)
    }
}

async fn told(r: reqwest::Response) -> (u16, String) {
    let status = r.status().as_u16();
    let body: Value = r.json().await.unwrap();
    let error = body["error"].as_str().unwrap_or_default();
    (status, error.to_owned())
}

#[tokio::test]
async fn only_a_signed_in_owner_on_our_own_page_answers() {
    let mut desk = Desk::new().await;
    desk.hub.only("req.owner.answer", &["console"]);
    let (mut b, _) = signed_in(&desk.base).await;
    let csrf = b.csrf().await;
    let said =
        |csrf: &str, option: &str| json!({ "csrf": csrf, "choice": "option", "option": option });

    let mut reader = Browser::new(&desk.base);
    let nobody = reader.post_json(PATH, &said(&csrf, "a")).await;
    assert_eq!(nobody.status(), 401);
    // A proxy of the network names a login in a header. It is nobody here.
    let named = (reader.http.post(format!("{}{PATH}", desk.base)))
        .header("origin", ORIGIN)
        .header("tailscale-user-login", "owner@example.com")
        .json(&said(&csrf, "b"))
        .send();
    assert_eq!(named.await.unwrap().status(), 401);
    let sent = said(&csrf, "c");
    let other = b.post_json_from(PATH, &sent, "https://other.example").await;
    assert_eq!(other.status(), 403);
    assert_eq!(b.post_json(PATH, &said("", "d")).await.status(), 403);
    let half = json!({ "csrf": csrf, "choice": "maybe" });
    assert_eq!(b.post_json(PATH, &half).await.status(), 400);

    // The first request that unit owner gets is the one that was let through.
    let good = json!({ "csrf": csrf, "choice": "option", "option": "e", "note": "but slowly", "text": " " });
    let done = json!({ "state": "done", "value": { "id": "q-0123abcd" } });
    let (status, why, ask) = desk.asks(b.post_json(PATH, &good), Some(done)).await;
    assert_eq!((status, why.as_str()), (200, ""));
    assert_eq!((ask.env.kind.as_str(), ask.env.v), ("req.owner.answer", 1));
    // The handle and never the email, since the record is read without a sign-in.
    assert_eq!(
        ask.body,
        json!({ "type": "answer", "id": "q-0123abcd", "choice": "option", "option": "e",
            "note": "but slowly", "user": "This Dude", "handle": "This Dude" })
    );
    assert!(schema::accepts("req.owner.answer.v1", &ask.body));
}

#[tokio::test]
async fn the_page_is_told_when_an_answer_is_refused_or_not_replied_to() {
    let mut desk = Desk::new().await;
    let (mut b, _) = signed_in(&desk.base).await;
    let said = json!({ "csrf": b.csrf().await, "choice": "reject" });

    // Until its key has the right (units/install), nothing goes out.
    let (status, why) = told(b.post_json(PATH, &said).await).await;
    assert_eq!((status, why.contains("not sent")), (502, true), "{why}");
    desk.hub.only("req.owner.answer", &["console"]);

    let refusal = json!({ "state": "refused", "reason": "only an open question is answered" });
    let (status, why, first) = desk.asks(b.post_json(PATH, &said), Some(refusal)).await;
    assert_eq!((status, why.contains("only an open")), (409, true), "{why}");

    let (status, why, second) = desk.asks(b.post_json(PATH, &said), None).await;
    assert_eq!((status, why.contains("not known")), (504, true), "{why}");
    // The same words again are another try.
    assert_ne!(first.env.id, second.env.id);
}

//! An answer from the real program over the real hub: the console's own key may send it.

use std::{fs, sync::Arc};

use futures::StreamExt;
use hgl_ai_kit::{Hub, UtcClock, testing::layout::LaidOut};
use serde_json::json;

use super::{
    layout,
    signin::{common::*, guarded, start},
};

#[tokio::test]
async fn a_signed_in_owners_answer_reaches_unit_owner_and_its_reply_the_page() {
    let live = LaidOut::start(&layout(), &["console", "owner"]).await;
    let (pem, public) = apple_key();
    let providers = Providers::start(public).await;
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("console.nk");
    fs::write(&key, live.credential("console").render()).unwrap();
    let hub = format!("hub = {{ url = {:?}, credential = {key:?} }}", live.url());
    let h = guarded(&providers, &pem, &hub);
    let (_daemon, base) = start(&h);
    let (mut b, _) = signed_in(&base).await;

    let owner = live.connect("owner", Arc::new(UtcClock)).await.unwrap();
    let mut asked = owner.requests("owner").await.unwrap();
    // Each post borrows the browser for its block.
    {
        let path = "/api/threads/q-0123abcd/answer";
        let said = json!({ "choice": "other", "text": "Ask me later" });
        let mut post = std::pin::pin!(b.post_json(path, &said));
        let given = tokio::select! {
            r = &mut post => panic!("nothing was asked: {:?}", r.text().await),
            given = asked.next() => given.unwrap().unwrap(),
        };
        let ask = given.message.as_ref().unwrap();
        assert_eq!((ask.env.sender.as_str(), ask.env.v), ("console", 2));
        let session = ask.body["session"].as_str().unwrap();
        assert_eq!(session.len(), 64);
        let known = fs::read_to_string(h.dir.path().join("own/passkeys.json")).unwrap();
        let known: serde_json::Value = serde_json::from_str(&known).unwrap();
        let user = format!("console:{}", known["users"][0]["uuid"].as_str().unwrap());
        assert_eq!(
            ask.body,
            json!({ "type": "answer", "id": "q-0123abcd", "choice": "other", "text": "Ask me later",
            "user": user, "handle": "This Dude", "session": session })
        );
        let reply = json!({ "id": ask.env.id, "state": "done", "value": { "id": "q-0123abcd" } });
        owner.answer(ask, reply).await.unwrap();
        given.ack().await.unwrap();
        assert_eq!(post.await.status(), 200);
    }

    // A tap goes the same way.
    let (_, thread) = super::examples("doc.owner.thread.v1")
        .find(|(name, _)| name == "with-proposals")
        .unwrap();
    let id = thread["id"].as_str().unwrap();
    owner
        .doc_create(&format!("doc.owner.thread.{id}"), thread.clone())
        .await
        .unwrap();
    let card = (thread["proposals"].as_array().unwrap().iter())
        .find(|p| p["state"] == "waiting")
        .unwrap();
    let proposal = card["id"].as_str().unwrap();
    let path = format!("/api/threads/{id}/proposals/{proposal}/accept");
    let said = json!({ "seen": { "sentence": card["sentence"], "shows": card["shows"] } });
    {
        let mut post = std::pin::pin!(b.post_json(&path, &said));
        let given = tokio::select! {
            r = &mut post => panic!("nothing was asked: {:?}", r.text().await),
            given = asked.next() => given.unwrap().unwrap(),
        };
        let ask = given.message.as_ref().unwrap();
        assert_eq!((ask.env.v, &ask.body["type"]), (2, &json!("accept")));
        let reply = json!({ "id": ask.env.id, "state": "done", "value": { "id": id } });
        owner.answer(ask, reply).await.unwrap();
        given.ack().await.unwrap();
        assert_eq!(post.await.status(), 200);
    }

    // So does a message, under the id that the page gave it.
    let said = json!({ "id": format!("say-{:032x}", 7), "text": "What waits?" });
    let mut post = std::pin::pin!(b.post_json("/api/chat", &said));
    let given = tokio::select! {
        r = &mut post => panic!("nothing was asked: {:?}", r.text().await),
        given = asked.next() => given.unwrap().unwrap(),
    };
    let ask = given.message.as_ref().unwrap();
    assert_eq!(
        (json!(ask.env.id), &ask.body["type"]),
        (said["id"].clone(), &json!("start"))
    );
    let reply = json!({ "id": ask.env.id, "state": "done", "value": { "id": "c-0123abcd" } });
    owner.answer(ask, reply).await.unwrap();
    given.ack().await.unwrap();
    let answer: serde_json::Value = post.await.json().await.unwrap();
    assert_eq!(answer, json!({ "thread": "c-0123abcd" }));
}

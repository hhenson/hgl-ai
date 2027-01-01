//! An override asked again under its id.
use hgl_ai_kit::testing::player::{OPERATOR, Player};
use hgl_ai_kit::{Reply, Running};
use serde_json::{Value, json};

/// Ask `unit` for the override `id` a second time, and wait for the answer to it.
pub async fn ask_again(
    player: &Player,
    running: &mut Running,
    unit: &str,
    id: &str,
    body: Value,
) -> Reply {
    let (kind, inbox) = (format!("req.{unit}.override"), "_INBOX.operator.again");
    let again = json!({
        "env": { "id": id, "kind": kind, "v": 1, "time": "20261218T000000Z",
                 "sender": OPERATOR, "until": "20261218T010000Z", "reply": inbox },
        "body": body,
    });
    player
        .hub
        .inject(&kind, serde_json::to_vec(&again).unwrap());
    running
        .wait(|s| s.answered.iter().filter(|a| *a == id).count() == 2)
        .await;
    let (of, reply) = Reply::of(&player.hub.take_reply(inbox).unwrap().body).unwrap();
    assert_eq!(of, id);
    reply
}

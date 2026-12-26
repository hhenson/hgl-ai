//! Shared behavior of the Slack stand-ins.

use serde_json::Value;

pub fn update_message(items: &mut [Value], body: &Value) {
    assert_eq!(body["mrkdwn"], false);
    let item = items
        .iter_mut()
        .find(|item| item["channel"] == body["channel"] && item["ts"] == body["ts"])
        .expect("the Slack message exists");
    for name in ["text", "blocks", "metadata"] {
        item[name] = body[name].clone();
    }
}

//! An answer of a scripted GitHub.

use hgl_ai_release::github::http::Reply;
use serde_json::Value;

pub fn answer(status: u16, body: Value) -> Reply {
    let body = match body {
        Value::Null => String::new(),
        body => body.to_string(),
    };
    Reply {
        status,
        body,
        ..Reply::default()
    }
}

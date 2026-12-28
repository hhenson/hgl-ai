//! Read a build or test log through either a direct hub or the turn relay.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::way::decode_base64;
use crate::{Answer, Draft, Hub, Reply, State};

/// The original reply value remains available for JSON output.
#[derive(Debug, PartialEq)]
pub struct LogReply {
    pub value: Value,
    pub content: LogContent,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LogContent {
    Bytes(Vec<u8>),
    GoneWithTask,
    /// A reply without log data that callers may display as JSON.
    Other,
}

/// Send a log draft with the standard five-minute deadline. The caller supplies the
/// request body and any routing fields.
pub async fn request(hub: &dyn Hub, draft: Draft) -> Result<LogReply> {
    let until = hub.clock().now() + chrono::Duration::minutes(5);
    match hub.request(draft, until).await? {
        Answer::Reply(message) => read_reply(&message.body),
        Answer::NoAnswer { id } => bail!("outcome unknown for {id}"),
    }
}

fn read_reply(body: &Value) -> Result<LogReply> {
    let (_, reply) = Reply::of(body).context("invalid reply")?;
    ensure!(
        reply.state != State::Refused,
        "{}",
        reply.reason.unwrap_or_default()
    );
    let value = reply.value.unwrap_or_default();
    let content = if value["gone"] == "with-task" {
        LogContent::GoneWithTask
    } else if let Some(data) = value["data"].as_str() {
        let bytes = if data.is_empty() {
            Vec::new()
        } else {
            decode_base64(data).context("invalid base64 log data")?
        };
        LogContent::Bytes(bytes)
    } else {
        LogContent::Other
    };
    Ok(LogReply { value, content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Clock;
    use crate::hub::memory::MemoryHub;
    use serde_json::json;

    #[test]
    fn log_replies_keep_the_wire_value_and_distinguish_empty_logs_from_gone_logs() {
        for (value, content) in [
            (
                json!({"data":"AP9h"}),
                LogContent::Bytes(vec![0, 255, b'a']),
            ),
            (json!({"data":""}), LogContent::Bytes(Vec::new())),
            (
                json!({"gone":"with-task","task":{"repo":"demo","issue":12}}),
                LogContent::GoneWithTask,
            ),
            (Value::Null, LogContent::Other),
        ] {
            let body = Reply::value(value.clone()).body("request");
            assert_eq!(read_reply(&body).unwrap(), LogReply { value, content });
        }
    }

    #[test]
    fn refusals_and_invalid_replies_report_the_error() {
        for (body, error) in [
            (
                Reply::refused("only this task").body("request"),
                "only this task",
            ),
            (
                Reply::value(json!({"data":"AB=="})).body("request"),
                "invalid base64 log data",
            ),
            (json!({}), "invalid reply"),
        ] {
            assert_eq!(read_reply(&body).unwrap_err().to_string(), error);
        }
    }

    #[tokio::test]
    async fn a_log_request_sets_the_deadline_and_reports_its_request_id() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.builder.log", &["operator"]);
        let operator = hub.connect("operator");
        let body = json!({"id":"20261218-170500-9c2e41","step":"check","bytes":"0-42"});
        let draft = Draft::new("req.builder.log", body.clone());
        let mut pending = std::pin::pin!(request(&operator, draft));
        assert!(futures::poll!(&mut pending).is_pending());
        let sent = hub.stored()[0].decode().unwrap();
        assert_eq!(sent.body, body);
        let wait = chrono::Duration::minutes(5);
        assert_eq!(sent.env.until, Some(clock.now() + wait));
        clock.advance(wait);
        assert_eq!(
            pending.await.unwrap_err().to_string(),
            format!("outcome unknown for {}", sent.env.id)
        );
    }
}

//! Turn records (hgl-ai#728 phase 3): bridges publish one immutable record per completed
//! controller, architect or triage turn to `hgl.turns.record.<turn-id>` on `HGL_TURNS`;
//! the console's, controller's and coordinator's hub users read them. The record's contract is
//! [`hgl_ai_proto::turns`].

use async_nats::jetstream::context::Publish;
use hgl_ai_proto::turns::TurnRecord;

use crate::{Bus, BusError, Result, nats, publish_error};

impl Bus {
    /// Publish one turn record. The turn id is the message id, so a resend is a duplicate.
    pub async fn turn_put(&self, rec: &TurnRecord) -> Result<u64> {
        rec.validate().map_err(BusError::Nats)?;
        let subject = rec.subject();
        let payload =
            serde_json::to_vec(rec).map_err(|e| nats(&format!("encoding {subject}"), e))?;
        let publish = Publish::build().message_id(&rec.id).payload(payload.into());
        let ack = self
            .guarded(&subject, async {
                self.js
                    .send_publish(subject.clone(), publish)
                    .await
                    .map_err(|e| publish_error(&subject, e))?
                    .await
                    .map_err(|e| publish_error(&subject, e))
            })
            .await?;
        Ok(ack.sequence)
    }
}

use super::*;

impl Bus {
    /// Read the rule list and its revision on either hub layout.
    pub async fn precheck_rules_get(&self) -> Result<Option<(String, u64)>> {
        Ok(self
            .precheck_entry()
            .await?
            .and_then(|(value, revision)| value.map(|v| (v, revision))))
    }

    // The inner Option distinguishes a deletion marker from a live value; retain its
    // revision so a subsequent create cannot overwrite an intervening writer.
    async fn precheck_entry(&self) -> Result<Option<(Option<String>, u64)>> {
        let key = format!("DIRECT.GET.KV_{KV_PRECHECK}.$KV.{KV_PRECHECK}.rules");
        let native = format!("$JS.API.{key}");
        let imported = format!("{}.{key}", hgl_ai_proto::HUB_API_PREFIX);
        match self.precheck_get_on(&native).await {
            Err(BusError::Denied { .. } | BusError::NoRoute(_)) => {
                self.precheck_get_on(&imported).await
            }
            result => result,
        }
    }

    async fn precheck_get_on(&self, subject: &str) -> Result<Option<(Option<String>, u64)>> {
        self.guarded(subject, async {
            let msg = self
                .client
                .request(subject.to_string(), "".into())
                .await
                .map_err(|e| {
                    if e.kind() == async_nats::client::RequestErrorKind::NoResponders {
                        BusError::NoRoute(subject.into())
                    } else {
                        nats("reading pre-check rules", e)
                    }
                })?;
            if msg.status == Some(async_nats::StatusCode::NOT_FOUND) {
                return Ok(None);
            }
            if let Some(status) = msg.status {
                return Err(BusError::Nats(format!("reading pre-check rules: {status}")));
            }
            let rev = msg
                .headers
                .as_ref()
                .and_then(|h| h.get(async_nats::header::NATS_SEQUENCE))
                .and_then(|v| v.as_str().parse().ok())
                .ok_or_else(|| BusError::Nats("pre-check rules missing revision".into()))?;
            if msg
                .headers
                .as_ref()
                .and_then(|h| h.get("KV-Operation"))
                .is_some_and(|v| matches!(v.as_str(), "DEL" | "PURGE"))
            {
                return Ok(Some((None, rev)));
            }
            check_value_size("precheck rules", msg.payload.len())?;
            let value = String::from_utf8(msg.payload.to_vec())
                .map_err(|_| BusError::Nats("pre-check rules are not UTF-8".into()))?;
            Ok(Some((Some(value), rev)))
        })
        .await
    }

    /// Compare-and-set; revision zero creates only if absent or deleted.
    pub async fn precheck_rules_set(&self, value: &str, expected: u64) -> Result<u64> {
        check_value_size("precheck rules", value.len())?;
        let result = self.precheck_set_route(value, expected).await;
        if expected == 0
            && matches!(result, Err(BusError::Conflict { .. }))
            && let Some((None, deleted_revision)) = self.precheck_entry().await?
        {
            return self
                .precheck_set_route(value, deleted_revision)
                .await
                .map_err(|e| match e {
                    BusError::Conflict { key, .. } => BusError::Conflict { key, expected: 0 },
                    other => other,
                });
        }
        result
    }

    // Try another route only after an explicit refusal or no responder: an uncertain
    // publish must not be replayed on a second route.
    async fn precheck_set_route(&self, value: &str, expected: u64) -> Result<u64> {
        let native = format!("$KV.{KV_PRECHECK}.rules");
        let imported = format!("{}.{native}", hgl_ai_proto::HUB_API_PREFIX);
        match self.precheck_set_on(&native, value, expected).await {
            Err(BusError::Denied { .. } | BusError::NoRoute(_)) => {
                self.precheck_set_on(&imported, value, expected).await
            }
            result => result,
        }
    }

    async fn precheck_set_on(&self, subject: &str, value: &str, expected: u64) -> Result<u64> {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(
            async_nats::header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
            async_nats::HeaderValue::from(expected),
        );
        self.guarded(subject, async {
            let ack = self
                .js
                .publish_with_headers(subject.to_string(), headers, value.to_owned().into())
                .await
                .map_err(|e| nats("writing pre-check rules", e))?;
            ack.await.map(|a| a.sequence).map_err(|e| match e.kind() {
                jetstream::context::PublishErrorKind::WrongLastSequence => BusError::Conflict {
                    key: "precheck rules".into(),
                    expected,
                },
                jetstream::context::PublishErrorKind::StreamNotFound => {
                    BusError::NoRoute(subject.into())
                }
                _ => nats("writing pre-check rules", e),
            })
        })
        .await
    }
}

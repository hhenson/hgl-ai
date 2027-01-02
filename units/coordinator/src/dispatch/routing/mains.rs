use super::*;

pub(in super::super) fn main_key(repo: &str) -> Result<String> {
    Ok(format!(
        "doc.coordinator.main.{}",
        hgl_ai_kit::key_token(repo).map_err(anyhow::Error::msg)?
    ))
}

/// The newest `main` that a lander event named, and its place.
pub(super) fn known_main(doc: &Value) -> Option<(At, &str)> {
    let known = doc.get("known").unwrap_or(doc);
    let created = serde_json::from_value(doc["created"].clone()).ok();
    let at = At {
        seq: known["at"].as_u64()?,
        origin: created.map(Origin::of),
    };
    Some((at, known["main"].as_str()?))
}

/// What a review goes by of this document. A newer place with the same tip says
/// nothing of it, as in `MainWrite::prepare`.
pub(in super::super) fn tips(doc: &Value) -> Value {
    let known = known_main(doc).map(|(_, tip)| tip);
    json!([doc["created"], doc["main"], known, doc["train"]])
}

pub(in super::super) async fn newest_main(
    hub: &dyn Hub,
    repo: &str,
) -> Result<Option<(At, String)>> {
    let doc = hub.doc_get(&main_key(repo)?).await?;
    let known = doc.as_ref().and_then(|d| known_main(&d.value));
    Ok(known.map(|(at, main)| (at, main.to_owned())))
}

/// Validate a landing before even staging a PR without a known task.
/// Publish its tip and remaining members together once the task agrees.
pub(in super::super) struct MainWrite {
    pub(super) repo: String,
    pub(super) key: String,
    pub(super) revision: Option<Revision>,
    pub(super) before_pool: Option<Value>,
    pub(super) after_pool: Option<Value>,
    /// Clear the pending pass only after routing succeeds, also on redelivery.
    pub(super) after_reviews: Option<Value>,
    /// A later member of a train. The first one named the main that they all made.
    pub(in super::super) follows: bool,
}

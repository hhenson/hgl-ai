//! Fold turn ends in EVT order. Store a transition before publishing it so
//! redelivery resumes the same notice even after the deduplication window.
use super::*;
use hgl_ai_kit::{Draft, Seat};
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Default, Serialize, Deserialize)]
struct Series {
    through: Option<At>,
    count: usize,
    since: Option<String>,
    opening: Option<String>,
    pending: Option<(String, Value)>,
}

pub(super) fn failed(body: &Value) -> bool {
    matches!(body["phase"].as_str(), Some("ended" | "failed"))
        && matches!(body["outcome"].as_str(), Some("failed" | "prep-failed"))
        && body["ending"]["kind"] != "allowance-spent"
}

impl Handling<'_> {
    pub(super) async fn seat_failures(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        let failed = failed(b);
        let good = b["phase"] == "ended" && b["outcome"] == "clean";
        if !failed && !good {
            return Ok(());
        }
        let Ok(seat) = serde_json::from_value::<Seat>(b["seat"].clone()) else {
            return Ok(());
        };
        let key = format!(
            "doc.coordinator.seat-failures.{}",
            seat.key().map_err(anyhow::Error::msg)?
        );
        let (mut series, mut revision) = match hub.doc_get(&key).await? {
            Some(doc) => (
                serde_json::from_value::<Series>(doc.value)?,
                Some(doc.revision),
            ),
            None => (Series::default(), None),
        };
        if series.pending.is_some() {
            revision = Some(flush(hub, &key, &seat, &mut series, revision).await?);
        }
        if good && revision.is_none() {
            return Ok(());
        }
        let at = self.place_of(hub, m.place.seq).await?;
        if series.through.is_some_and(|through| !at.newer(&through)) {
            return Ok(());
        }
        series.through = Some(at);
        if failed {
            let since = series
                .since
                .get_or_insert_with(|| b["ended_at"].as_str().unwrap_or_default().to_owned());
            series.count += 1;
            if series.count >= self.tuning.get().seat_failure_threshold && series.opening.is_none()
            {
                let digest = Sha256::digest(m.env.id.as_bytes());
                let opening = format!("seat-failures-{digest:x}");
                let reason = [
                    &b["ending"]["why"],
                    &b["ending"]["reason"],
                    &b["error"],
                    &b["ending"]["kind"],
                    &b["outcome"],
                ]
                .into_iter()
                .filter_map(Value::as_str)
                .find(|s| !s.trim().is_empty())
                .unwrap_or("turn failed");
                series.pending = Some((
                    opening.clone(),
                    json!({
                        "cause":"seat_failures", "opening":opening, "state":"open", "seat":seat,
                        "count":series.count, "since":since, "reason":crate::redact::single_line(reason, 512)
                    }),
                ));
                series.opening = Some(opening);
            }
        } else {
            if let Some(opening) = series.opening.take() {
                series.pending = Some((
                    format!("{opening}-over"),
                    json!({
                        "cause":"seat_failures", "opening":opening, "state":"recovered", "seat":seat,
                        "at":b["ended_at"]
                    }),
                ));
            }
            series.count = 0;
            series.since = None;
        }
        let revision = save(hub, &key, revision, &series).await?;
        if series.pending.is_some() {
            flush(hub, &key, &seat, &mut series, Some(revision)).await?;
        }
        Ok(())
    }
}

async fn flush(
    hub: &dyn Hub,
    key: &str,
    seat: &Seat,
    series: &mut Series,
    revision: Option<Revision>,
) -> Result<Revision> {
    if let Some((id, body)) = series.pending.take() {
        let draft = Draft::new("evt.coordinator.alert", body.clone())
            .v(2)
            .id(id);
        if routing::published(hub, &draft, None).await?.is_none() {
            hub.publish(draft).await?;
            if body["state"] == "open" {
                eprintln!(
                    "coordinator: {} failed {} turns since {}: {}",
                    seat.written(),
                    body["count"],
                    body["since"].as_str().unwrap_or_default(),
                    body["reason"].as_str().unwrap_or_default()
                );
            } else {
                eprintln!(
                    "coordinator: {} recovered at {}",
                    seat.written(),
                    body["at"].as_str().unwrap_or_default()
                );
            }
        }
    }
    save(hub, key, revision, series).await
}

async fn save(
    hub: &dyn Hub,
    key: &str,
    revision: Option<Revision>,
    series: &Series,
) -> Result<Revision> {
    let value = serde_json::to_value(series)?;
    Ok(match revision {
        Some(rev) => hub.doc_update(key, value, rev).await?,
        None => hub.doc_create(key, value).await?,
    })
}

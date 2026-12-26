use super::Hub;
use crate::clock::parse_stamp;

/// A bridge sample can be written long after it was taken. A missing or
/// silent bridge supplies no ranking or display value.
pub async fn one_minute_load(h: &dyn Hub, host: &str) -> Option<f64> {
    let doc = h.doc_get(&format!("doc.bridge.load.{host}")).await.ok()??;
    let at = parse_stamp(doc.value["at"].as_str()?)?;
    let every = doc.value["every_s"].as_i64().filter(|n| *n > 0)?;
    let lifetime = chrono::Duration::try_seconds(every.checked_mul(3)?)?;
    if h.clock().now().signed_duration_since(at) > lifetime {
        return None;
    }
    doc.value["now"]["load_1"].as_f64().filter(|n| *n >= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clock, clock::utc_stamp, hub::memory::MemoryHub};

    #[tokio::test(start_paused = true)]
    async fn a_new_write_cannot_revive_an_expired_load_sample() {
        let (hub, clock) = MemoryHub::scripted();
        let h = hub.connect("bridge");
        let at = utc_stamp(clock.now());
        let sample = serde_json::json!({"at":at,"every_s":10,"now":{"load_1":1.25}});
        clock.advance(chrono::Duration::seconds(30));
        let name = "doc.bridge.load.test";
        let rev = h.doc_create(name, sample.clone()).await.unwrap();
        assert_eq!(one_minute_load(&h, "test").await, Some(1.25));
        clock.advance(chrono::Duration::seconds(1));
        h.doc_update(name, sample, rev).await.unwrap();
        assert_eq!(one_minute_load(&h, "test").await, None);
    }
}

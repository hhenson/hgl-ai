//! Ways past the work of a tester that will not come back (hgl-ai#4311). Only its owner
//! ends a run or runs it, so that without this such a run would wait for good, and with
//! it each run that waits for its result.
use super::*;
use chrono::Duration;
use hgl_ai_kit::{Alive, Time};

/// `alive.v1`: a service is silent once its sign is older than so many of its beats,
/// where the sign states no `silent_after`.
const BEATS: i64 = 3;

/// Until when `sign`, written at `written`, holds, by the interval and the number of beats
/// that it states. `None`: past the end of the calendar, or `silent_after` is no count.
pub(super) fn holds_until(written: Time, sign: &Value) -> Option<Time> {
    let every_s = i64::try_from(sign["every_s"].as_u64().unwrap_or(0)).ok()?;
    let beats = match sign.get("silent_after") {
        None => BEATS,
        Some(beats) => beats.as_i64().filter(|n| *n > 0)?,
    };
    written.checked_add_signed(Duration::try_seconds(every_s.checked_mul(beats)?)?)
}

/// Whether the request `id` has ended or replaced the run `r` before. A change made is no
/// longer refused, whoever answers by now.
pub(super) async fn committed(h: &dyn Hub, r: &Value, id: &str, way: &str) -> Result<bool> {
    Ok(match way {
        "end" => r["ended_by"] == id,
        _ => get(h, work(r)).await?.value["replaced"]["override"] == id,
    })
}

impl Worker {
    /// The hub's time now, from a write of this tester.
    pub(super) async fn hub_now(&self, h: &dyn Hub) -> Result<Time> {
        let name = format!("doc.tester.mark.{}", self.lane.cfg.host);
        loop {
            let written = match h.doc_get(&name).await? {
                None => h.doc_create(&name, json!({})).await,
                Some(d) => h.doc_update(&name, json!({}), d.revision).await,
            };
            match written {
                Ok(_) => return Ok(h.doc_get(&name).await?.context("lost own mark")?.created),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// A routing hint only. A decision to take over needs the hub clock below.
    pub(super) async fn seen(&self, h: &dyn Hub, host: &str) -> bool {
        let Ok(name) = Alive::name("tester", host) else {
            return false;
        };
        let Ok(Some(doc)) = h.doc_get(&name).await else {
            return false;
        };
        let Some(at) = doc.value["at"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp)
        else {
            return false;
        };
        let every = doc.value["every_s"].as_u64().unwrap_or(0);
        every > 0 && holds_until(at, &doc.value).is_some_and(|end| h.clock().now() <= end)
    }

    /// Whether the kit's sign of life of the tester of `host` still holds.
    async fn answers(&self, h: &dyn Hub, host: &str) -> Result<bool> {
        let name = Alive::name("tester", host).map_err(anyhow::Error::msg)?;
        let Some(d) = h.doc_get(&name).await? else {
            return Ok(false);
        };
        let now = self.hub_now(h).await?;
        Ok(holds_until(d.created, &d.value).is_none_or(|end| now <= end))
    }

    /// Before an override saves or changes anything of the run `r`. True: its own tester
    /// will not come back, and this one acts for it. That is so once no setting here names
    /// that tester and it gives no sign of life.
    pub(super) async fn acts_for(&self, h: &dyn Hub, r: &Value, way: &str) -> Result<bool> {
        if self.owns(r) {
            return Ok(false);
        }
        let host = r["host"].as_str().unwrap_or("unknown");
        let named = self.peers(h).contains_key(host);
        if !named && !self.answers(h, host).await? {
            return Ok(true);
        }
        // With one identity for all, whoever has the request does it.
        if h.host().is_none() && way == "fresh" {
            return Ok(false);
        }
        let here = &self.lane.cfg.host;
        let first = match named {
            true => format!("take it out of [tester.peers] on {here}, then"),
            false => "it still gives signs of life: once they stop,".into(),
        };
        bail!(
            "run belongs to tester {host}, address the override to it. If it will not come \
             back: {first} send a new one with --host {here}"
        )
    }

    /// The run that an override names. `end` finds one too that `fresh` promised in the
    /// record of the run that it replaces, if its tester was gone before it queued it.
    pub(super) async fn named(&self, h: &dyn Hub, id: &str, way: &str) -> Result<Doc> {
        crate::build::check_build_id(id)?;
        if let Some(doc) = h.doc_get(&key(id)).await? {
            return Ok(doc);
        }
        if way == "end" {
            let rows = self.history(h).await?;
            if let Some(old) = rows.values().find(|d| d.value["replacement"]["id"] == id) {
                let run = &old.value["replacement"];
                ensure!(
                    self.acts_for(h, run, way).await?,
                    "this tester queues run {id} itself: end it then"
                );
                match h.doc_create(&key(id), run.clone()).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        get(h, id).await
    }

    /// `end`, by the request `by`, of a run whose tester will not come back. A write that
    /// lost to another one may have lost to that tester: each looks for it again.
    pub(super) async fn end_of_gone(&self, h: &dyn Hub, id: &str, by: &str) -> Result<Doc> {
        let ended = loop {
            let d = get(h, id).await?;
            if !pending(&d.value) {
                break d.value;
            }
            self.acts_for(h, &d.value, "end").await?;
            let mut r = d.value;
            line::clear_finished(&mut r);
            let host = r["host"].as_str().unwrap_or("unknown");
            let why = format!("ended: tester {host} will not come back");
            not_run(&mut r, &why, Some("ended"));
            r["ended_at"] = utc_stamp(h.clock().now()).into();
            r["ended_by"] = by.into();
            match h.doc_update(&d.name, r.clone(), d.revision).await {
                Ok(_) => break r,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        };
        if !judged(&ended) {
            announce(self, h, ended).await?;
        }
        get(h, id).await
    }
}

#[test]
fn a_sign_of_life_holds_for_the_beats_that_it_states_and_else_for_three() {
    let at = Time::from_timestamp(1_800_000_000, 0).unwrap();
    for every_s in [1, 60, 3600, 7200, 86_400] {
        let end = holds_until(at, &json!({"every_s":every_s})).unwrap();
        assert_eq!((end - at).num_seconds(), 3 * every_s);
        for beats in [1, 3, 5] {
            let sign = json!({"every_s":every_s,"silent_after":beats});
            let end = holds_until(at, &sign).unwrap();
            assert_eq!((end - at).num_seconds(), beats * every_s);
        }
    }
    for every_s in [i64::MAX as u64 / 3, u64::MAX] {
        assert_eq!(holds_until(at, &json!({"every_s":every_s})), None);
    }
    for beats in [json!(0), json!("5"), json!(null), json!(u64::MAX)] {
        let sign = json!({"every_s":60,"silent_after":beats});
        assert_eq!(holds_until(at, &sign), None, "{sign}");
    }
}

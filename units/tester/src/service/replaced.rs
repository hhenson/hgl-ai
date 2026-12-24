//! A gate's run that still waits when a newer gate build of the same pull request has
//! passed (hgl-ai#4606). Nobody reads its result any more: the lander looks only at the
//! gate on the present `main`. So it ends as not run, and one that has begun goes on.
//!
//! Only a gate: it names no worker, so the coordinator does not ask for its run again.
use super::*;

/// What two gate builds have in common if the newer one replaces the other.
fn gate(r: &Value) -> Option<[&Value; 5]> {
    let pr = &r["about"]["pr"];
    let is = r["kind"] == "release" && r["purpose"] == "gate" && pr.is_u64();
    is.then(|| [&r["repo"], pr, &r["unit"], &r["platform"], &r["arch"]])
}

/// Who asked for the build of `r`, and when. `again` and `fresh` keep both.
async fn asked(h: &dyn Hub, r: &Value) -> Result<Option<(String, String)>> {
    let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
    let Some(d) = h.doc_get(&name).await? else {
        return Ok(None);
    };
    let env = &d.value["asked"]["request"]["env"];
    let text = |k: &str| env[k].as_str().map(str::to_owned);
    Ok(text("sender").zip(text("time")))
}

impl Worker {
    /// `new` is the run of a build that has just passed. End the runs of this tester that
    /// wait with an older build of the same gate.
    pub(super) async fn drop_replaced(&self, h: &dyn Hub, new: &Value) -> Result<()> {
        let Some(slot) = gate(new) else {
            return Ok(());
        };
        let mut others = self.at_work();
        others.retain(|id| new["id"] != **id && crate::build::check_build_id(id).is_ok());
        let mut newest = None;
        for id in others {
            let Some(d) = h.doc_get(&key(&id)).await? else {
                continue;
            };
            let old = d.value;
            // One that an earlier delivery ended can still have to be said.
            let open = old["status"] == "queued"
                || (old["status"] == "not-run" && old["published"] != true);
            if !open || !self.owns(&old) || gate(&old) != Some(slot) || old["build"] == new["build"]
            {
                continue;
            }
            if newest.is_none() {
                newest = asked(h, new).await?;
            }
            // Builders can finish in another order than they were asked. Both times are of
            // one sender's clock. If they are the same, both builds are tested.
            let (Some((by, at)), Some((old_by, old_at))) = (&newest, asked(h, &old).await?) else {
                continue;
            };
            if *by == old_by && *at > old_at {
                self.drop_queued(h, &id, field(new, "build")?).await?;
            }
        }
        Ok(())
    }

    async fn drop_queued(&self, h: &dyn Hub, id: &str, by: &str) -> Result<()> {
        let why = format!("replaced: build {by} of the same pull request is newer");
        // This write and the one that starts the run exclude each other.
        let d = amend(h, id, |r| {
            let waits = r["status"] == "queued";
            if waits {
                line::clear(r);
                not_run(r, &why, None);
                r["ended_at"] = utc_stamp(h.clock().now()).into();
            }
            Ok(waits)
        })
        .await?;
        if d.value["status"] != "not-run" {
            return Ok(());
        }
        tracing::info!(%id, %by, "a run that waited is dropped: its build is replaced");
        // It leaves the line. Its record has the outcome, which its job cannot change.
        self.end(h, id).await?;
        self.complete(h, id).await
    }
}

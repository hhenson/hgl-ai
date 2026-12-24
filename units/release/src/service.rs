//! The `release` service. It reads no event and serves no request of its own yet: the
//! kit's `health`, with the check of the list, `up`, and `override` with `skip` and
//! `unskip`. `req.release.run` comes with the first piece that starts a run (hgl-ai#4351).

use std::sync::Arc;

use async_trait::async_trait;
use hgl_ai_kit::{Ctx, Hub, Running, Service, Unit, hub, way::Check};

use crate::list::List;

struct Release;

/// The list that is in force.
pub fn check() -> Check {
    match List::own() {
        Ok(list) => {
            let (released, synced) = (list.releases.len(), list.sync.len());
            Check::ok("list", format!("{released} released, {synced} only synced"))
        }
        Err(e) => Check::fail(
            "list",
            format!("{e:#}"),
            "install a version of the unit whose list can be read",
        ),
    }
}

#[async_trait]
impl Unit for Release {
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        vec![check()]
    }
}

pub async fn start(hub: Arc<dyn Hub>) -> hub::Result<Running> {
    Service::new("release", env!("CARGO_PKG_VERSION"), hub)
        .start(Release)
        .await
}

//! The service: the kit's part, which answers health and overrides, beside the feed and
//! the page. It consumes no message, so nothing here can be set aside.

use std::{net::SocketAddr, sync::Arc};

use async_trait::async_trait;
use hgl_ai_kit::{Check, Ctx, Hub, HubError, Running, Service, Unit, hub};
use tokio::net::TcpListener;

use crate::{
    feed::{self, Feed, Turns},
    settings::Live,
    signin::{Auth, keep},
    ways::Past,
    web::{self, App},
};

struct Console {
    live: Arc<Live>,
    feed: Arc<Feed>,
    auth: Arc<Auth>,
}

#[async_trait]
impl Unit for Console {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        vec![self.live.check(), self.feed.check(), self.auth.check()]
    }
}

/// The parts that run beside the kit's service. None of them ends but by an error.
pub struct Page {
    app: Arc<App>,
}

pub async fn start(
    hub: Arc<dyn Hub>,
    live: Arc<Live>,
    address: SocketAddr,
) -> hub::Result<(Running, Page)> {
    let feed = Arc::new(Feed::default());
    let auth =
        Auth::new(live.clone(), hub.clock()).map_err(|e| HubError::Invalid(e.to_string()))?;
    let auth = Arc::new(auth);
    let unit = Console {
        auth: auth.clone(),
        live: live.clone(),
        feed: feed.clone(),
    };
    let running = Service::new("console", env!("CARGO_PKG_VERSION"), hub.clone())
        .start(unit)
        .await?;
    let app = Arc::new(App {
        address,
        feed,
        hub,
        live,
        auth,
        past: Past::default(),
        turns: Turns::default(),
    });
    Ok((running, Page { app }))
}

impl Page {
    pub async fn run(self, listener: TcpListener) -> std::io::Result<()> {
        let App {
            feed,
            hub,
            live,
            auth,
            ..
        } = &*self.app;
        // Before the first request, so that no one who is signed in is asked again.
        let kept = keep::restore(auth, hub.as_ref()).await;
        let keep = keep::run(auth.clone(), hub.clone(), kept);
        let follow = feed::run(feed.clone(), hub.clone(), live.clone());
        tokio::select! {
            done = axum::serve(listener, web::router(self.app.clone())) => done,
            () = self.app.past.follow(&self.app) => Ok(()),
            () = follow => Ok(()),
            () = keep => Ok(()),
        }
    }
}

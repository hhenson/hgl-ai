//! A watcher beside the decisions, never in the path of one: it looks after each
//! change of the documents that it follows, and when time alone can change what it
//! finds. No fault of the hub or of a record ends it: that is logged, and tried again
//! at the next look.
use crate::{Live, redact};
use anyhow::{Error, Result, anyhow};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream, SelectAll},
};
use hgl_ai_kit::{Hub, Revisions, Time};
use std::convert::Infallible;

/// One look. It gives the time at which the next can find something else with no
/// event.
pub(crate) type Look<'a> = BoxFuture<'a, Result<Option<Time>>>;

pub(crate) struct Watcher<'a> {
    pub hub: &'a dyn Hub,
    pub tuning: &'a Live,
    /// The documents that it follows, by name and by prefix.
    pub names: &'a [&'a str],
    pub prefixes: &'a [&'a str],
    /// What the log says of a look that failed, before the reason.
    pub failed: &'a str,
}

impl<'a> Watcher<'a> {
    pub async fn run(&self, look: impl Fn() -> Look<'a>) -> Infallible {
        let clock = self.hub.clock();
        let mut last = None;
        loop {
            let Err(e) = self.follow(&look, &mut last).await;
            log(self.tuning, self.failed, &mut last, &e);
            clock
                .until(clock.now() + every(self.hub, self.tuning).await)
                .await;
        }
    }

    /// Look after each change, until a watch fails. The first look follows the
    /// opened watches, so a restart finds what changed before it.
    async fn follow(
        &self,
        look: &impl Fn() -> Look<'a>,
        last: &mut Option<String>,
    ) -> Result<Infallible> {
        let clock = self.hub.clock();
        let mut changed = SelectAll::new();
        for name in self.names {
            changed.push(changes(self.hub.doc_watch(name).await?));
        }
        for prefix in self.prefixes {
            changed.push(changes(self.hub.doc_watch_all(prefix).await?));
        }
        loop {
            // One look serves every change that is here already.
            while let Some(Some(change)) = changed.next().now_or_never() {
                change?;
            }
            let ready = clock.now() + every(self.hub, self.tuning).await;
            let next = match look().await {
                Ok(next) => {
                    *last = None;
                    next
                }
                Err(e) => {
                    log(self.tuning, self.failed, last, &e);
                    Some(ready)
                }
            };
            let due = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => futures::future::pending().await,
                }
            };
            tokio::select! {
                Some(change) = changed.next() => change?,
                () = due => (),
            }
            clock.until(ready).await;
        }
    }
}

/// Restart just the failed reader. Each opening reconciles persisted state.
pub(crate) async fn supervise<F: Future<Output = Result<()>>>(
    hub: &dyn Hub,
    tuning: &Live,
    key: &str,
    open: impl Fn() -> F,
) -> Infallible {
    let clock = hub.clock();
    let mut last = None;
    loop {
        let error = open().await.err().unwrap_or_else(|| anyhow!("watch ended"));
        log(tuning, key, &mut last, &error);
        clock.until(clock.now() + every(hub, tuning).await).await;
    }
}

/// The time from one look to the next, at least.
async fn every(hub: &dyn Hub, tuning: &Live) -> chrono::Duration {
    tuning.refresh_from(hub).await;
    chrono::Duration::seconds(tuning.get().accounts_look_seconds as i64)
}

/// Say a failure once for as long as it stays the same.
fn log(tuning: &Live, failed: &str, last: &mut Option<String>, e: &Error) {
    let bytes = tuning.get().escalation_bytes;
    let why = redact::single_line(&format!("{e:#}"), bytes);
    if last.as_ref() != Some(&why) {
        eprintln!("coordinator: {failed}: {why}");
        *last = Some(why);
    }
}

/// A watch that ends is an error, so that it is opened again.
fn changes(docs: Revisions) -> BoxStream<'static, Result<()>> {
    let docs = docs.map(|doc| doc.map(drop).map_err(Error::from));
    let end = stream::once(async { Err(anyhow!("a watch ended")) });
    docs.chain(end).boxed()
}

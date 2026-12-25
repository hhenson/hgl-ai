//! `doc.coordinator.accounts`: for each account of the rules, whether it gets
//! work now, and if not why and until when (#3904). A watcher writes it beside
//! the decisions, never in the path of one. It looks when something changes
//! that a decision reads, and when time alone changes what one would say.
use crate::{Kept, Live, Pool, again, allowance, dispatch, redact};
use anyhow::{Error, Result, anyhow};
use futures::{
    FutureExt, StreamExt,
    stream::{self, BoxStream, SelectAll},
};
use hgl_ai_kit::{Hub, Revisions, Time, clock::utc_stamp};
use serde_json::json;
use std::{convert::Infallible, sync::Arc};

const DOC: &str = "doc.coordinator.accounts";
const SEATS: &str = "doc.bridge.seat.";

/// Keep the document true. No fault of the hub or of a record ends this: it is
/// logged, and tried again at the next look. `kept` is that of the dispatch, whose
/// documents a look takes too.
pub async fn watch_accounts(hub: Arc<dyn Hub>, tuning: Live, kept: Kept) -> Infallible {
    let mut log = Log::default();
    loop {
        let Err(e) = follow(hub.as_ref(), &tuning, &kept, &mut log).await;
        log.failed(&e, &tuning);
        let clock = hub.clock();
        clock.until(clock.now() + every(&tuning)).await;
    }
}

/// The last failure that was logged, so that one which stays is said once.
#[derive(Default)]
struct Log(Option<String>);

impl Log {
    fn failed(&mut self, e: &Error, tuning: &Live) {
        let why = redact::single_line(&format!("{e:#}"), tuning.get().escalation_bytes);
        if self.0.as_ref() != Some(&why) {
            eprintln!("coordinator: {DOC} is not up to date: {why}");
            self.0 = Some(why);
        }
    }
}

fn every(tuning: &Live) -> chrono::Duration {
    tuning.refresh();
    chrono::Duration::seconds(tuning.get().accounts_look_seconds as i64)
}

/// A watch that ends is an error, so that it is opened again.
fn changes(docs: Revisions) -> BoxStream<'static, Result<()>> {
    let docs = docs.map(|doc| doc.map(drop).map_err(Error::from));
    let end = stream::once(async { Err(anyhow!("a watch ended")) });
    docs.chain(end).boxed()
}

/// Look after each change, until a watch fails. The first look follows the
/// opened watches, so a restart finds what changed before it.
async fn follow(hub: &dyn Hub, tuning: &Live, kept: &Kept, log: &mut Log) -> Result<Infallible> {
    let clock = hub.clock();
    let mut changed = SelectAll::new();
    // The list of waits has the logins that are signed out, and the turns that
    // ran out (`ran_out`), which spend an account before a reading does,
    // and the list of open binds names the hosts that do not answer.
    let lists = [allowance::WAITS, again::BIND.doc];
    for name in [dispatch::RULES, dispatch::KEY].into_iter().chain(lists) {
        changed.push(changes(hub.doc_watch(name).await?));
    }
    for prefix in [allowance::ACCOUNTS, SEATS] {
        changed.push(changes(hub.doc_watch_all(prefix).await?));
    }
    loop {
        // One look serves every change that is here already.
        while let Some(Some(change)) = changed.next().now_or_never() {
            change?;
        }
        let ready = clock.now() + every(tuning);
        let next = match Box::pin(look(hub, dispatch::Reading::new(kept, tuning.get()))).await {
            Ok(next) => {
                log.0 = None;
                next
            }
            Err(e) => {
                log.failed(&e, tuning);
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

/// Write the document if it says something else now. Gives the time at which
/// it can change with no event.
async fn look(hub: &dyn Hub, reading: dispatch::Reading) -> Result<Option<Time>> {
    let rules = dispatch::rules(hub).await?;
    let mut snapshot = dispatch::places(hub, reading.clone()).await?;
    // For any task, so also the hosts that one of the listed tasks waits for.
    snapshot.silent = again::silent_hosts(hub, None).await?;
    let usage = reading.usage(hub).await?;
    let signed_out = allowance::signed_out(hub).await?;
    let pool = Pool {
        rules: &rules,
        snapshot: &snapshot,
        usage: &usage,
        signed_out: &signed_out,
        now: hub.clock().now(),
    };
    let accounts = serde_json::to_value(pool.accounts())?;
    let old = hub.doc_get(DOC).await?;
    if old.as_ref().is_none_or(|d| d.value["accounts"] != accounts) {
        let value = json!({"at": utc_stamp(pool.now), "accounts": accounts});
        match old {
            Some(old) => hub.doc_update(DOC, value, old.revision).await?,
            None => hub.doc_create(DOC, value).await?,
        };
    }
    Ok(pool.next_turn())
}

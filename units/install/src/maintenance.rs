//! One administrator page per interval. Never carry a server connection or
//! a purge boundary across a restore. Cursors are only iteration hints.
use std::{
    io::{IsTerminal, stdin},
    num::{NonZeroU32, NonZeroUsize},
    path::Path,
    time::Duration,
};

use anyhow::{Result, ensure};
use async_nats::jetstream::Context;
use hgl_ai_kit::{
    hub::nats::{
        bucket,
        maintenance::{BucketMaintenance, Cursor, History},
    },
    testing::layout::Layout,
};
use tokio::signal::unix::{SignalKind, signal};

use crate::{files, plan};

pub fn shared(home: &Path) -> Result<files::DirectoryLock> {
    // Apply and offline restore take this directory exclusively.
    let root = home.join(".local/share/hgl-v3/nats");
    files::DirectoryLock::shared(files::directory(&root, false)?)
}

fn protected_stream(layout: &Layout, unit: &str) -> Result<String> {
    ensure!(
        layout
            .units
            .iter()
            .any(|u| u.unit == unit && u.identity.is_some()),
        "unknown bucket owner: {unit}"
    );
    Ok(format!("KV_{}", bucket(unit)))
}

pub async fn manual(home: &Path, unit: &str) -> Result<()> {
    let stream = protected_stream(&crate::hub::contracts()?, unit)?;
    ensure!(stdin().is_terminal(), "need an interactive terminal");
    let _held = shared(home)?;
    let js = plan::admin(&plan::profile(home)?.1).await?;
    let lock = BucketMaintenance::acquire(&js, unit).await?;
    eprintln!(
        "Locked {stream} for {unit}. After the server confirms replacement, type 'finished {unit}'."
    );
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        stdin().read_line(&mut line)?;
        Ok::<_, std::io::Error>(line)
    })
    .await??;
    ensure!(line.trim() == format!("finished {unit}"), "lock retained");
    lock.finish().await
}

pub struct Pass<'a> {
    unit: &'a str,
    history: History,
    /// None before a pass begins and once it has come to its end.
    pub cursor: Option<Cursor>,
}

pub fn passes<'a>(units: &[&'a str]) -> Result<Vec<Pass<'a>>> {
    ensure!(
        !units.is_empty(),
        "name the units with coordinated replacement"
    );
    let layout = crate::hub::contracts()?;
    let mut work = Vec::new();
    for (i, &unit) in units.iter().enumerate() {
        protected_stream(&layout, unit)?;
        ensure!(!units[..i].contains(&unit), "duplicate unit: {unit}");
        let mut add = |history| {
            work.push(Pass {
                unit,
                history,
                cursor: None,
            })
        };
        add(History::Stuck);
        if unit == "coordinator" {
            add(History::Evidence);
        }
    }
    Ok(work)
}

impl Pass<'_> {
    #[cfg(test)]
    pub fn unit(&self) -> &str {
        self.unit
    }

    pub fn kind(&self) -> &'static str {
        match self.history {
            History::Stuck => "stuck",
            History::Evidence => "evidence",
        }
    }

    pub async fn page(&mut self, js: &Context, limit: NonZeroUsize) -> Result<u64> {
        let lock = BucketMaintenance::acquire(js, self.unit).await?;
        let history = if matches!(self.history, History::Evidence) {
            History::Evidence
        } else {
            History::Stuck
        };
        let page = lock.reclaim(history, self.cursor, limit).await?;
        self.cursor = page.next;
        Ok(page.purged)
    }

    async fn tick(&mut self, home: &Path, limit: NonZeroUsize) -> Result<u64> {
        let _held = shared(home)?;
        let js = plan::admin(&plan::profile(home)?.1).await?;
        self.page(&js, limit).await
    }
}

pub async fn run(
    home: &Path,
    seconds: NonZeroU32,
    limit: NonZeroUsize,
    units: &[&str],
) -> Result<()> {
    let mut work = passes(units)?;
    let delay = Duration::from_secs(seconds.get().into());
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        for pass in &mut work {
            let unit = pass.unit;
            let kind = pass.kind();
            match pass.tick(home, limit).await {
                Ok(n) => println!("{unit} {kind}: purged {n}"),
                Err(e) => eprintln!("{unit} {kind}: maintenance failed: {e:#}"),
            }
            // A signal during reclaim waits for confirmation and release.
            tokio::select! {
                _ = term.recv() => return Ok(()),
                _ = interrupt.recv() => return Ok(()),
                _ = tokio::time::sleep(delay) => (),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_lock_names_the_stream_and_requires_its_owner() {
        let layout = crate::hub::contracts().unwrap();
        assert_eq!(
            protected_stream(&layout, "coordinator").unwrap(),
            "KV_doc_coordinator"
        );
        for wrong in ["doc_coordinator", "KV_doc_coordinator", "missing"] {
            assert!(protected_stream(&layout, wrong).is_err());
        }
    }

    #[test]
    fn only_named_buckets_and_only_coordinator_evidence() {
        assert!(passes(&[]).is_err());
        assert!(passes(&["missing"]).is_err());
        assert!(passes(&["builder", "builder"]).is_err());
        let work = passes(&["builder", "coordinator"]).unwrap();
        assert_eq!(work.len(), 3);
        assert!(matches!(work[0].history, History::Stuck));
        assert!(matches!(work[1].history, History::Stuck));
        assert!(matches!(work[2].history, History::Evidence));
        assert_eq!(work[2].unit, "coordinator");
    }
}

crate::integration_items!("src_maintenance.rs");

//! What the receiver has to say about a push that goes on. Git ignores how a
//! `committed` hook ends, and the forge drops the error stream of a push that
//! succeeded. So a report goes to a file of the receiver's own first. A copy
//! goes to the hub, if that can be reached.
use super::{Config, Place, hub, wait};
use anyhow::{Context, Result};
use hgl_ai_kit::{
    Clock, Draft, Hub, UtcClock,
    hub::{About, nats::NatsHub},
};
use serde_json::json;
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf, sync::Arc};

pub(super) fn file(place: &Place) -> PathBuf {
    place.state.join("receiver.log")
}

fn line(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The disk has the line when this returns. One write, so two do not mix.
fn append(place: &Place, text: &str) -> Result<()> {
    let time = UtcClock.now().format("%Y-%m-%dT%H:%M:%SZ");
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(file(place))?;
    log.write_all(format!("{time} {}\n", line(text)).as_bytes())?;
    Ok(log.sync_all()?)
}

/// For the log alone: the push holds locks here, and the hub could be slow.
pub(super) fn note(place: &Place, text: &str) {
    // Whoever runs this by hand, or pushes over SSH, sees it at once.
    eprintln!("{text}");
    if let Err(err) = append(place, text) {
        eprintln!("the receiver's log cannot be written: {err:#}");
    }
}

/// A state that every push meets again. It is not repeated until another line
/// has come.
pub(super) fn note_once(place: &Place, text: &str) {
    let log = std::fs::read_to_string(file(place)).unwrap_or_default();
    let last = log.lines().last().and_then(|l| l.split_once(' '));
    if last.is_some_and(|(_, said)| said == line(text)) {
        eprintln!("{text}");
    } else {
        note(place, text);
    }
}

/// After the push, with no lock held: the log, then `evt.receiver.report`.
/// `land` is the pull request and its head.
pub(super) fn tell(place: &Place, land: Option<(u64, &str)>, text: &str) {
    note(place, text);
    let Some(cfg) = place.glance().filter(|cfg| cfg.hub.is_some()) else {
        return;
    };
    let about = About {
        repo: std::env::var("GITEA_REPO_NAME").ok(),
        pr: land.map(|(pr, _)| pr),
        head: land.map(|(_, head)| head.to_owned()),
        ..About::default()
    };
    if let Err(err) = send(&cfg, about, text) {
        note(place, &format!("the hub did not take that report: {err:#}"));
    }
}

fn send(cfg: &Config, about: About, text: &str) -> Result<()> {
    let at = cfg.hub.as_ref().context("the settings name no hub")?;
    let runtime = hub::runtime()?;
    hub::within(&runtime, wait(&cfg.hub_wait)?, async {
        let hub = NatsHub::connect(&at.url, &at.credential, Arc::new(UtcClock)).await?;
        let event = Draft::new("evt.receiver.report", json!({ "text": text }));
        hub.publish(event.about(about)).await?;
        Ok(())
    })
}

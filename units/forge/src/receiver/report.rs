//! What the receiver has to say about a push that goes on. Git ignores how a
//! `committed` hook ends, and the forge drops the error stream of a push that
//! succeeded. So a report goes to the receiver's own log first. A copy goes to the
//! hub. It waits in a file of its own until the hub has taken it.
use super::{Config, Place, hub, wait};
use anyhow::{Context, Result};
use hgl_ai_kit::{
    Clock, Draft, Hub, Time, UtcClock,
    clock::{compact, utc_stamp},
    hub::{About, nats::NatsHub, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::Arc,
};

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

/// `what` of `evt.receiver.report.v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum What {
    LocksLost,
    EndUnknown,
    EndUnrecorded,
}

/// A report for the hub, as its file has it until the hub has taken it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Report {
    /// The event's too, each time it is sent.
    id: String,
    about: About,
    what: What,
    text: String,
    /// When the receiver found it.
    #[serde(with = "compact")]
    at: Time,
}

const WAITING: &str = "report";

impl Report {
    /// By name the oldest comes first.
    fn file(&self, place: &Place) -> PathBuf {
        let name = format!("{}-{}.{WAITING}", utc_stamp(self.at), self.id);
        place.state.join(name)
    }

    fn keep(&self, place: &Place) -> Result<()> {
        super::replace(&self.file(place), &serde_json::to_string(self)?)
    }

    fn event(&self) -> Draft {
        let body = json!({ "what": self.what, "text": self.text, "at": utc_stamp(self.at) });
        Draft::new("evt.receiver.report", body)
            .id(&self.id)
            .about(self.about.clone())
    }
}

/// Every report that the hub has not taken, the oldest first.
fn waiting(place: &Place) -> Result<Vec<Report>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&place.state)? {
        let path = entry?.path();
        if path.extension().is_some_and(|end| end == WAITING) {
            files.push(path);
        }
    }
    files.sort();
    let read = |path: PathBuf| match std::fs::read_to_string(&path) {
        // Another push has sent it since.
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        text => text
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(serde_json::from_str(&text)?))
            .map_err(|err| {
                let file = path.display();
                note_once(place, &format!("the report {file} cannot be read: {err:#}"));
            })
            .ok(),
    };
    Ok(files.into_iter().filter_map(read).collect())
}

/// The log, then a file that keeps the report until the hub has it. The caller
/// sends it. `land` is the pull request and its head.
pub(super) fn tell(place: &Place, what: What, land: Option<(u64, &str)>, text: &str) -> Report {
    let report = Report {
        id: new_id(),
        about: About {
            repo: std::env::var("GITEA_REPO_NAME").ok(),
            pr: land.map(|(pr, _)| pr),
            head: land.map(|(_, head)| head.to_owned()),
            ..About::default()
        },
        what,
        text: text.to_owned(),
        at: UtcClock.now(),
    };
    note(place, text);
    // Without a hub in the settings the log is all there is.
    if place.glance().is_none_or(|cfg| cfg.hub.is_some())
        && let Err(err) = report.keep(place)
    {
        note(place, &format!("that report cannot be kept: {err:#}"));
    }
    report
}

/// At the end of a push, with no lock held: send `own`, what this push has told,
/// as `evt.receiver.report`. With `again` then those that wait from before.
pub(super) fn send(place: &Place, own: Vec<Report>, again: bool) {
    let told = own.len();
    let mut all = own;
    if again {
        match waiting(place) {
            Ok(mut old) => {
                old.retain(|o| all.iter().all(|r| r.id != o.id));
                all.extend(old);
            }
            Err(err) => note_once(place, &format!("no waiting report can be read: {err:#}")),
        }
    }
    let Some(cfg) = place.glance().filter(|cfg| cfg.hub.is_some()) else {
        return;
    };
    if all.is_empty() {
        return;
    }
    let mut taken = 0;
    if let Err(err) = publish(place, &cfg, &all, &mut taken) {
        if taken < told {
            note(place, &format!("the hub did not take that report: {err:#}"));
        } else {
            // The lander asks often, and the hub may be away for long.
            let text = format!("the hub did not take a report that waits: {err:#}");
            note_once(place, &text);
        }
    }
}

/// All of them within one `hub_wait`, up to the first that fails.
fn publish(place: &Place, cfg: &Config, all: &[Report], taken: &mut usize) -> Result<()> {
    let at = cfg.hub.as_ref().context("the settings name no hub")?;
    let runtime = hub::runtime()?;
    hub::within(&runtime, wait(&cfg.hub_wait)?, async {
        let hub = NatsHub::connect(&at.url, &at.credential, Arc::new(UtcClock)).await?;
        for report in all {
            hub.publish(report.event()).await?;
            *taken += 1;
            // One that stays is sent again under its id, which the hub knows.
            match std::fs::remove_file(report.file(place)) {
                Err(err) if err.kind() != ErrorKind::NotFound => {
                    let text = format!("a report that was sent cannot be removed: {err}");
                    note_once(place, &text);
                }
                _ => {}
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::parse_stamp;

    #[test]
    fn a_report_waits_in_its_file_as_it_was_told() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            file: dir.path().join("receiver.toml"),
            state: dir.path().into(),
            push: 1,
            nonce: Arc::default(),
        };
        assert_eq!(waiting(&place).unwrap(), []);
        let settings = |hub: &str| {
            let text =
                format!("[receiver]\nlander = 2\nrepositories = \"/r\"\ndatabase = \"/d\"\n{hub}");
            std::fs::write(&place.file, text).unwrap();
        };
        // Nothing would ever take it.
        settings("");
        tell(&place, What::EndUnrecorded, None, "no hub");
        assert_eq!(waiting(&place).unwrap(), []);
        settings("[receiver.hub]\nurl = \"nats://hub.invalid\"\ncredential = \"/k\"\n");
        let head = "a".repeat(40);
        let mut late = tell(&place, What::LocksLost, Some((7, &head)), "look");
        late.at = parse_stamp(&utc_stamp(late.at)).unwrap();
        assert_eq!(waiting(&place).unwrap(), std::slice::from_ref(&late));
        let early = Report {
            id: new_id(),
            at: parse_stamp("20261222T165900Z").unwrap(),
            ..late.clone()
        };
        early.keep(&place).unwrap();
        // One that cannot be read keeps no other from being sent.
        std::fs::write(dir.path().join("0.report"), "{").unwrap();
        assert_eq!(waiting(&place).unwrap(), [early.clone(), late]);
        let event = early.event();
        assert_eq!(event.id, Some(early.id));
        let want = json!({ "what": "locks_lost", "text": "look", "at": "20261222T165900Z" });
        assert_eq!(event.body, want);
        assert_eq!(event.about.unwrap().pr, Some(7));
    }
}

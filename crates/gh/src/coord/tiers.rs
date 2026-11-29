//! Label hgl-ai pull requests when an authenticated Ready comment stands at their head.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note};
use serde::{Deserialize, Serialize};

use crate::exec::Gh;
use crate::lock::{LandLock, holder};
use crate::table::{PrInfo, parse_time};
use crate::{Error, Result, Settings, invalid, tier};

const KEY: &str = "coord.tiers";
const LOCK: &str = "lock.coord.tiers";

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Ready {
    head: String,
    at: DateTime<Utc>,
}

impl Ready {
    fn at(pr: &PrInfo) -> Option<Self> {
        if pr.row.repo != tier::LANDING_REPO
            || pr.row.number == 0
            || pr.row.draft
            || pr.base != "main"
            || hgl_ai_proto::check_head(&pr.row.head).is_err()
        {
            return None;
        }
        Some(Self {
            head: pr.row.head.clone(),
            at: parse_time(pr.ready_at.as_deref()?)?,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Record {
    #[serde(flatten)]
    ready: Ready,
    // Records written before failures were tracked contain only the Ready fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Failure {
    reason: Reason,
    notified: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    LabelWrite,
    Verification,
}

impl Reason {
    fn message(self) -> &'static str {
        match self {
            Self::LabelWrite => {
                "could not write the Ready review tier label. Run `hgl-ai doctor` as the coordinator to check label access."
            }
            Self::Verification => "could not verify the Ready review tier.",
        }
    }
}

type Records = BTreeMap<u64, Record>;

pub(super) async fn round<G: Gh>(gh: &G, s: &Settings, b: &Bus, infos: &[PrInfo]) -> Result<()> {
    let ready: BTreeMap<_, _> = infos
        .iter()
        .filter_map(|pr| Some((pr.row.number, (pr, Ready::at(pr)?))))
        .collect();
    if ready.is_empty() && b.state_get(KEY).await?.is_none() {
        return Ok(());
    }
    let lock =
        match LandLock::acquire_named(b, LOCK, &holder(s, "Ready tiers"), Duration::ZERO).await {
            Ok(lock) => lock,
            Err(Error::Locked(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
    let result = apply(gh, s, b, &lock, ready).await;
    lock.release().await;
    result
}

async fn apply<G: Gh>(
    gh: &G,
    s: &Settings,
    b: &Bus,
    lock: &LandLock,
    ready: BTreeMap<u64, (&PrInfo, Ready)>,
) -> Result<()> {
    let (mut records, mut revision): (Records, _) = match b.state_get(KEY).await? {
        Some(entry) => (
            serde_json::from_str(&entry.value).map_err(|_| invalid("invalid Ready tier record"))?,
            entry.revision,
        ),
        None => (BTreeMap::new(), 0),
    };
    // Finish sending alerts stored by an earlier round before pruning or replacing entries.
    flush(s, b, lock, &mut records, &mut revision, true).await?;
    let mut next = records.clone();
    next.retain(|number, record| {
        ready
            .get(number)
            .is_some_and(|(_, mark)| record.ready == *mark)
    });
    let mut error = None;
    for (number, (pr, mark)) in ready {
        if next.get(&number).is_some_and(|r| r.failure.is_none()) {
            continue;
        }
        let e = match tier::label_ready(gh, s, b, lock, pr).await {
            Ok(true) => {
                next.insert(
                    number,
                    Record {
                        ready: mark,
                        failure: None,
                    },
                );
                continue;
            }
            Ok(false) => continue,
            Err(
                e @ (Error::RateLimited(_)
                | Error::Held { .. }
                | Error::LeaseLost(_)
                | Error::Bus(_)),
            ) => {
                error = Some(e);
                break;
            }
            Err(e) => e,
        };
        let (reason, rate_limited) = match e {
            Error::ReadyTierWrite { rate_limited, .. } => (Reason::LabelWrite, rate_limited),
            _ => (Reason::Verification, false),
        };
        let same_failure = next
            .get(&number)
            .and_then(|r| r.failure.as_ref())
            .is_some_and(|f| f.reason == reason);
        if !same_failure {
            next.insert(
                number,
                Record {
                    ready: mark,
                    failure: Some(Failure {
                        reason,
                        notified: false,
                    }),
                },
            );
        }
        if rate_limited {
            error = Some(Error::RateLimited("applying Ready review tiers".into()));
            break;
        }
        error.get_or_insert(e);
    }
    // Avoid a state write on every unchanged round. Entries that no longer stand
    // are pruned so the record stays bounded by the coordinator's PR batch.
    let saved = async {
        if next != records {
            save(b, lock, &next, &mut revision).await?;
            flush(s, b, lock, &mut next, &mut revision, false).await?;
        }
        Ok(())
    }
    .await;
    match (saved, error) {
        (Err(save_error), Some(e @ Error::RateLimited(_))) => {
            tracing::warn!("recording Ready tier results: {save_error}");
            Err(e)
        }
        (Err(e), _) | (Ok(()), Some(e)) => Err(e),
        (Ok(()), None) => Ok(()),
    }
}

async fn save(b: &Bus, lock: &LandLock, records: &Records, revision: &mut u64) -> Result<()> {
    let value = serde_json::to_string(records).expect("Ready tier record encodes");
    lock.confirm("recording Ready review tiers").await?;
    *revision = b.state_update(KEY, &value, *revision).await?;
    Ok(())
}

async fn flush(
    s: &Settings,
    b: &Bus,
    lock: &LandLock,
    records: &mut Records,
    revision: &mut u64,
    recover: bool,
) -> Result<()> {
    let mut changed = false;
    for (&number, record) in records.iter_mut() {
        let Some(failure) = record.failure.as_mut().filter(|f| !f.notified) else {
            continue;
        };
        let repo = tier::LANDING_REPO;
        let head = &record.ready.head;
        hgl_ai_proto::check_head(head).map_err(|_| invalid("invalid Ready tier alert head"))?;
        // The pending batch's revision survives a crash between publishing and saving
        // the acknowledgements. Look up the ID on recovery even outside the dedup window.
        let id = format!("coord-tier/{revision}/{number}");
        if !recover
            || b.retained_note(Some(&s.controller), 1, &id)
                .await?
                .is_none()
        {
            let mut note = Note::new(
                s.coord_seat.clone(),
                s.controller.clone(),
                Kind::Note,
                format!(
                    "[coord] Alert: {repo}#{number} at {head}: {}",
                    failure.reason.message()
                ),
            );
            note.repo = Some(repo.into());
            note.issue = number;
            note.head = Some(head.clone());
            lock.confirm("sending Ready tier failure alert").await?;
            b.send_with_id(&note, &id).await?;
        }
        failure.notified = true;
        changed = true;
    }
    if changed {
        save(b, lock, records, revision).await?;
    }
    Ok(())
}

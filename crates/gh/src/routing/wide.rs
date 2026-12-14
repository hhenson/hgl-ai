//! Post-landing Astra reviews. The operator and the lander both append to
//! landed.log. Only the forge can bind an operator's merge to its reviewed head.
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{HostRecord, Kind, Note, Seat, check_head, repo_key};
use serde::{Deserialize, Serialize};

use crate::forge::Forge;
use crate::gate::land_check::{Evidence, Seats, read_evidence};
use crate::gate::policy::Model;
use crate::{Error, Result, Settings, invalid, state, table};

const GROUP: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Landing {
    pr: u64,
    merge: String,
}

fn log_rows(log: &str, repo: &str) -> Vec<(Landing, DateTime<Utc>)> {
    let mut seen = BTreeSet::new();
    log.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let at = table::parse_time(fields.next()?)?;
            if !fields.next()?.eq_ignore_ascii_case(repo) {
                return None;
            }
            let pr = fields.next()?.strip_prefix('#')?.parse().ok()?;
            let merge = fields.next()?;
            check_head(merge).ok()?;
            (pr > 0 && seen.insert(pr)).then(|| {
                (
                    Landing {
                        pr,
                        merge: merge.into(),
                    },
                    at,
                )
            })
        })
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
struct Count {
    through: Option<(Landing, DateTime<Utc>)>,
    pending: Vec<Landing>,
    sending: Option<Reservation>,
}

#[derive(Serialize, Deserialize)]
struct Reservation {
    to: Seat,
    stream: String,
    after: u64,
}

impl Count {
    // Import the controller's numbered interim list once. Resolve abbreviated
    // hashes against the landing log, never against an arbitrary Git ref.
    fn load(value: &str, repo: &str, rows: &[(Landing, DateTime<Utc>)]) -> Result<Self> {
        if value.trim_start().starts_with('{') {
            return serde_json::from_str(value).map_err(|_| invalid("invalid Sol review counter"));
        }
        let mut count = Self::default();
        for line in value.lines().filter(|l| !l.trim().is_empty()) {
            if let Some(rest) = line.strip_prefix("last wide review: main@")
                && line.ends_with("since: none")
            {
                let short = rest.split_whitespace().next().unwrap_or_default();
                let row = rows
                    .iter()
                    .find(|(l, _)| l.merge.starts_with(short))
                    .ok_or_else(|| invalid("last wide review missing from landed.log"))?;
                count.through = Some(row.clone());
                continue;
            }
            let fields: Vec<_> = line.split_whitespace().collect();
            let [_, pull, _, "->", "main", short, model, ..] = fields.as_slice() else {
                return Err(invalid("unrecognized interim review count"));
            };
            let row = rows
                .iter()
                .find(|(l, _)| format!("{repo}#{}", l.pr) == *pull && l.merge.starts_with(short))
                .ok_or_else(|| invalid("interim landing missing from landed.log"))?;
            count.through = Some(row.clone());
            if *model == "(Sol" && !count.pending.contains(&row.0) {
                count.pending.push(row.0.clone());
            }
        }
        Ok(count)
    }

    fn unseen<'a>(
        &self,
        rows: &'a [(Landing, DateTime<Utc>)],
    ) -> Result<&'a [(Landing, DateTime<Utc>)]> {
        let Some((last, at)) = &self.through else {
            return Ok(rows);
        };
        match rows.iter().position(|(l, _)| l == last) {
            Some(i) => Ok(&rows[i + 1..]),
            // A quiet repo's previous merge can roll out of the shared log.
            // Never replay an older log snapshot read by a racing coordinator.
            None if rows.iter().all(|(_, t)| t > at) => Ok(rows),
            None => Err(invalid("Sol review cursor missing from landed.log")),
        }
    }

    async fn save(&self, bus: &Bus, key: &str, revision: u64) -> Result<u64> {
        let json = serde_json::to_string(self).expect("counter encodes");
        Ok(bus.state_update(key, &json, revision).await?)
    }

    async fn deliver(
        &mut self,
        bus: &Bus,
        s: &Settings,
        hosts: &[HostRecord],
        repo: &str,
        key: &str,
        mut rev: u64,
    ) -> Result<()> {
        while self.pending.len() >= GROUP {
            let group = &self.pending[..GROUP];
            let last = &group[GROUP - 1];
            let id = format!("wide/{repo}/{}", last.merge);
            let sent = if let Some(r) = &self.sending {
                // Resolve a lost ack even after broker deduplication expires.
                match bus
                    .close_note_position(Some(&r.stream), r.after, &r.to, &id)
                    .await?
                {
                    Some(true) => Some(r.after + 1),
                    Some(false) => None,
                    None => return Err(invalid("wide review publication cannot be verified")),
                }
            } else {
                None
            };
            let seq = if let Some(seq) = sent {
                seq
            } else {
                let to = reviewer(hosts)
                    .ok_or_else(|| invalid("wide review waiting for an Astra reviewer"))?;
                let note = request(s, repo, group, to.clone());
                let position = bus.reserve_note_position().await?;
                self.sending = Some(Reservation {
                    to,
                    stream: position.stream_created.clone(),
                    after: position.after,
                });
                rev = self.save(bus, key, rev).await?;
                bus.send_with_id_after(&note, &id, &position).await?.seq
            };
            let record = serde_json::json!({
                "landings": group, "seq": seq,
                "reviewer": self.sending.as_ref().unwrap().to
            });
            let coverage = format!("review.wide.{repo}.{}", last.merge);
            let value = record.to_string();
            match bus.state_get(&coverage).await? {
                None => {
                    bus.state_create(&coverage, &value).await?;
                }
                Some(e) if e.value == value => {}
                Some(_) => return Err(invalid("conflicting wide review coverage")),
            }
            self.pending.drain(..GROUP);
            self.sending = None;
            rev = self.save(bus, key, rev).await?;
        }
        Ok(())
    }
}

fn reviewer(hosts: &[HostRecord]) -> Option<Seat> {
    hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|r| {
            r.held.is_none()
                && !HostRecord::sleeping_seat(hosts, &r.seat)
                && Model::Astra.serves(hosts, &r.seat)
        })
        .min_by_key(|r| (r.turn.is_some(), &r.seat))
        .map(|r| r.seat.clone())
}

fn request(s: &Settings, repo: &str, group: &[Landing], to: Seat) -> Note {
    let first = &group[0].merge;
    let last = &group[GROUP - 1];
    let members = group
        .iter()
        .map(|l| format!("{repo}#{} {}", l.pr, l.merge))
        .collect::<Vec<_>>()
        .join("\n");
    let body = format!(
        "[coord] Wide Astra review of five Sol-only landings in {repo}\n\nReview {first}^1..{} together. Scope findings to these five first-parent changes, excluding intervening landings.\n{members}\n\nSend the result and findings to {} with --kind note. This is a post-landing audit. File follow-up issues, P1 immediately at top priority. Fix forward unless fundamentally wrong.",
        last.merge, s.controller
    );
    let mut note = Note::new(s.coord_seat.clone(), to, Kind::Review, body);
    note.repo = Some(repo.into());
    note.issue = last.pr;
    note.head = Some(last.merge.clone());
    note
}

async fn collect(
    forge: &impl Forge,
    repo: &str,
    count: &mut Count,
    rows: &[(Landing, DateTime<Utc>)],
    evidence: &BTreeMap<(String, u64), Evidence>,
) -> Result<()> {
    for (landing, at) in rows {
        if let Some(ev) = evidence.get(&(repo_key(repo), landing.pr)) {
            let clean = || {
                ev.reviews
                    .iter()
                    .filter(|r| r.clean && r.at.is_some_and(|t| t <= *at))
            };
            let sol = |r: &crate::gate::land_check::Review| {
                Model::parse(r.family, &r.model) == Some(Model::Sol)
            };
            if clean().any(sol) {
                let pr = forge.fetch_pr(repo, landing.pr).await?;
                if !pr.merged || pr.merge_commit.as_ref() != Some(&landing.merge) {
                    return Err(invalid("wide review landing disagrees with the forge"));
                }
                let mut reviews = clean().filter(|r| r.head == pr.head).peekable();
                if reviews.peek().is_some() && reviews.all(sol) {
                    count.pending.push(landing.clone());
                }
            }
        }
        count.through = Some((landing.clone(), *at));
    }
    Ok(())
}

pub(crate) async fn round<F: Forge>(
    bus: &Bus,
    s: &Settings,
    forge_for: impl Fn(&str) -> Result<F>,
) -> Result<()> {
    let Some(log) = bus.state_get(state::KEY_LANDED).await? else {
        return Ok(());
    };
    let hosts = bus.hosts().await?;
    let mut evidence = None;
    for repo in &s.repos {
        let rows = log_rows(&log.value, repo);
        if rows.is_empty() {
            continue;
        }
        let key = format!("review.sol-only.{repo}");
        let (value, mut rev) = bus
            .state_get(&key)
            .await?
            .map_or_else(Default::default, |e| (e.value, e.revision));
        let result: Result<()> = async {
            let mut count = Count::load(&value, repo, &rows)?;
            let unseen = count.unseen(&rows)?;
            if !unseen.is_empty() {
                if evidence.is_none() {
                    evidence = Some(read_evidence(bus, s, &Seats::from_hosts(&hosts)).await?);
                }
                collect(
                    &forge_for(repo)?,
                    repo,
                    &mut count,
                    unseen,
                    evidence.as_ref().unwrap(),
                )
                .await?;
            }
            if !unseen.is_empty() || !value.trim_start().starts_with('{') {
                rev = count.save(bus, &key, rev).await?;
            }
            count.deliver(bus, s, &hosts, repo, &key, rev).await
        }
        .await;
        match result {
            Err(e @ Error::RateLimited(_)) => return Err(e),
            Err(e) => tracing::warn!(repo, "wide review deferred: {e}"),
            Ok(()) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interim_counts_resolve_only_the_recorded_landings() {
        let log = format!(
            "20261214T120000Z demo #1 {}\n20261214T120000Z demo #2 {}\n",
            "a".repeat(40),
            "b".repeat(40)
        );
        let rows = log_rows(&log, "demo");
        let c = Count::load(
            "1 demo#1 12345678 -> main aaaaaaaa (Sol r22 only) 2026-12-14",
            "demo",
            &rows,
        )
        .unwrap();
        assert_eq!(c.pending, [rows[0].0.clone()]);
        assert_eq!(c.unseen(&rows).unwrap(), &rows[1..]);
        let covered = Count::load(
            "last wide review: main@aaaaaaaa (#1), sent r6; Sol-only landings since: none",
            "demo",
            &rows,
        )
        .unwrap();
        assert!(covered.pending.is_empty());
        assert_eq!(covered.unseen(&rows).unwrap(), &rows[1..]);
        let mut newer = rows[1..].to_vec();
        assert!(covered.unseen(&newer).is_err());
        newer[0].1 += chrono::Duration::days(1);
        assert_eq!(covered.unseen(&newer).unwrap(), newer);
        assert!(
            Count::load(
                "1 demo#1 12345678 -> main cccccccc (Sol r22 only) 2026-12-14",
                "demo",
                &rows
            )
            .is_err()
        );
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod live {
    use super::*;
    use crate::live_tests::{bus, hub};
    use crate::testutil::forgejo::Fixture;
    use serde_json::json;

    fn astra() -> HostRecord {
        serde_json::from_value(json!({
            "host":"test","updated_at":"20261214T110000Z","memcap_gb":64,"work_root_free_gb":100,
            "seats":[{"seat":"r5","family":"gpt","role":"reviewer","runtime":"codex","model":"gpt-6.3-astra"}]
        })).unwrap()
    }

    #[tokio::test]
    async fn two_coordinators_count_each_exact_sol_only_landing_once() {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let fx = Fixture::new(&["alpha", "beta"]);
        let s = &fx.s;
        b.host_put(&astra()).await.unwrap();
        let mut log = String::new();
        for pr in 1..=8 {
            let repo = if pr == 3 { "beta" } else { "alpha" };
            let head = format!("{pr:040x}");
            let merge = format!("{:040x}", 100 + pr);
            fx.api.repo(&s.full(repo)).pull(pr, &head).merged = Some(merge.clone());
            log.push_str(&format!("20261214T120000Z {repo} #{pr} {merge}\n"));
            for (reviewer, model) in [("r22", "gpt-6.2-sol"), ("r5", "gpt-6.3-astra")] {
                if reviewer == "r5" && pr != 2 {
                    continue;
                }
                let reviewed = if pr == 4 {
                    "a".repeat(40)
                } else {
                    head.clone()
                };
                let body = json!({
                    "repo": repo, "pr": pr, "head": reviewed, "main": "f".repeat(40),
                    "family": "gpt", "model": model, "verdict": "clean",
                    "reviewer": reviewer, "evidence": "ok", "limitations": "none"
                });
                let mut note = Note::new(
                    Seat::new(reviewer).unwrap(),
                    s.controller.clone(),
                    Kind::Receipt,
                    body.to_string(),
                );
                note.repo = Some(repo.into());
                note.issue = pr;
                note.head = Some(reviewed);
                note.created_at = "20261214T110000Z".into();
                b.send(&note).await.unwrap();
            }
        }
        let run = || fx.run(round(&b, s, |repo| crate::forge::for_repo(&fx.gh, s, repo)));
        let seat = Seat::new("r5").unwrap();
        let notes = async || {
            b.read_page(std::slice::from_ref(&seat), 1, 10)
                .await
                .unwrap()
                .0
        };
        b.state_put(
            state::KEY_LANDED,
            &log.lines().take(7).collect::<Vec<_>>().join("\n"),
        )
        .await
        .unwrap();
        run().await.unwrap();
        assert!(notes().await.is_empty());
        b.state_put(state::KEY_LANDED, &log).await.unwrap();
        let (a, c) = tokio::join!(run(), run());
        a.unwrap();
        c.unwrap();
        run().await.unwrap();
        let sent = notes().await;
        assert_eq!(sent.len(), 1);
        let n = &sent[0].note;
        assert_eq!(n.kind, Kind::Review);
        assert!(n.body.contains(&format!("{:040x}^1..{:040x}", 101, 108)));
        let record = b
            .state_get(&format!("review.wide.alpha.{:040x}", 108))
            .await
            .unwrap()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&record.value).unwrap();
        let prs: Vec<_> = value["landings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["pr"].as_u64().unwrap())
            .collect();
        assert_eq!(prs, [1, 5, 6, 7, 8]);
        for (repo, len) in [("alpha", 0), ("beta", 1)] {
            let e = b
                .state_get(&format!("review.sol-only.{repo}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Count>(&e.value)
                    .unwrap()
                    .pending
                    .len(),
                len
            );
        }
    }

    #[tokio::test]
    async fn lost_wide_ack_closes_the_same_position_after_restart() {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let s = crate::testutil::settings();
        let key = "review.sol-only.demo";
        let to = Seat::new("r5").unwrap();
        let pos = b.reserve_note_position().await.unwrap();
        let mut count = Count {
            pending: (1..=5)
                .map(|pr| Landing {
                    pr,
                    merge: format!("{pr:040x}"),
                })
                .collect(),
            sending: Some(Reservation {
                to: to.clone(),
                stream: pos.stream_created.clone(),
                after: pos.after,
            }),
            ..Count::default()
        };
        let rev = count.save(&b, key, 0).await.unwrap();
        b.send_with_id_after(
            &request(&s, "demo", &count.pending, to.clone()),
            &format!("wide/demo/{:040x}", 5),
            &pos,
        )
        .await
        .unwrap();
        let next = bus(&h).await;
        count
            .deliver(&next, &s, &[astra()], "demo", key, rev)
            .await
            .unwrap();
        assert!(count.pending.is_empty());
        assert_eq!(next.read_page(&[to], 1, 10).await.unwrap().0.len(), 1);
    }
}

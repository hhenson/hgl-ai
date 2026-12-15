//! Post-landing Astra reviews. The operator and the lander both append to
//! landed.log. Only the forge can bind an operator's merge to its reviewed head.
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{HostRecord, Kind, Note, Seat, check_head};
use serde::{Deserialize, Serialize};

use super::LandLock;
use crate::forge::Forge;
use crate::gate::policy::{Model, SolApproval};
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
        let mut baseline = None;
        let mut pending = BTreeSet::new();
        let mut through = None;
        if let Some((prefix, list)) = value.split_once("Sol-only landings since:") {
            // The controller used both main@<merge> and a cumulative <start>..<merge>.
            let end = prefix
                .split_once("main@")
                .or_else(|| prefix.rsplit_once(".."))
                .map(|(_, end)| {
                    end.trim()
                        .split(|c: char| !c.is_ascii_hexdigit())
                        .next()
                        .unwrap()
                })
                .filter(|end| end.len() >= 8)
                .ok_or_else(|| invalid("invalid wide review baseline"))?;
            let mut matches = rows
                .iter()
                .enumerate()
                .filter(|(_, (l, _))| l.merge.starts_with(end));
            let (index, _) = matches
                .next()
                .filter(|_| matches.next().is_none())
                .ok_or_else(|| {
                    invalid("wide review baseline missing or ambiguous in landed.log")
                })?;
            baseline = Some(index);
            through = baseline;
            let list = list.split('.').next().unwrap().trim();
            if list != "none" {
                for entry in list.split(" and ").flat_map(|part| part.split(',')) {
                    let entry = entry.trim();
                    let number = entry
                        .strip_prefix('#')
                        .or_else(|| entry.strip_prefix("PR "))
                        .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
                        .ok_or_else(|| invalid("invalid interim Sol landing"))?;
                    pending.insert(number);
                }
            }
        } else {
            for line in value.lines().filter(|l| !l.trim().is_empty()) {
                let fields: Vec<_> = line.split_whitespace().collect();
                let (pull, short, model) = match fields.as_slice() {
                    [_, pull, _, "->", "main", short, model, ..]
                    | [_, pull, "->", "main", short, model, ..] => (pull, short, model),
                    _ => return Err(invalid("unrecognized interim review count")),
                };
                let index = rows
                    .iter()
                    .position(|(l, _)| {
                        format!("{repo}#{}", l.pr) == *pull && l.merge.starts_with(short)
                    })
                    .ok_or_else(|| invalid("interim landing missing from landed.log"))?;
                through = through.max(Some(index));
                if *model == "(Sol" {
                    pending.insert(rows[index].0.pr);
                }
            }
        }
        Self::in_order(rows, pending, baseline, through)
    }

    // Landing order is independent of PR number and of the order in the interim note.
    fn in_order(
        rows: &[(Landing, DateTime<Utc>)],
        mut remaining: BTreeSet<u64>,
        baseline: Option<usize>,
        mut through: Option<usize>,
    ) -> Result<Self> {
        let mut pending = Vec::new();
        for (i, (landing, _)) in rows.iter().enumerate().skip(baseline.map_or(0, |i| i + 1)) {
            if remaining.remove(&landing.pr) {
                pending.push(landing.clone());
                through = through.max(Some(i));
            }
        }
        if !remaining.is_empty() {
            return Err(invalid(
                "interim landing missing after baseline in landed.log",
            ));
        }
        Ok(Self {
            through: through.map(|i| rows[i].clone()),
            pending,
            sending: None,
        })
    }

    // This format records PR heads. Require the forge to bind each one to the
    // corresponding landed merge before advancing any part of the counter.
    async fn from_heads(
        forge: &impl Forge,
        value: &str,
        repo: &str,
        rows: &[(Landing, DateTime<Utc>)],
    ) -> Result<Self> {
        let mut pending = BTreeSet::new();
        for line in value.lines().filter(|l| !l.trim().is_empty()) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [number, head, "landed", _] = fields.as_slice() else {
                return Err(invalid("invalid interim landing row"));
            };
            let number = number
                .parse()
                .map_err(|_| invalid("invalid interim PR number"))?;
            let pr = forge.fetch_pr(repo, number).await?;
            if pr.number != number
                || !pr.merged
                || pr.head != *head
                || !rows
                    .iter()
                    .any(|(l, _)| l.pr == number && Some(&l.merge) == pr.merge_commit.as_ref())
            {
                return Err(invalid("interim head disagrees with landed merge"));
            }
            pending.insert(number);
        }
        Self::in_order(rows, pending, None, None)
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
        lease: &LandLock,
        mut rev: u64,
    ) -> Result<()> {
        let key = &format!("review.sol-only.{repo}");
        while self.pending.len() >= GROUP {
            let group = &self.pending[..GROUP];
            let last = &group[GROUP - 1];
            let id = format!("wide/{repo}/{}", last.merge);
            let coverage = format!("review.wide.{repo}.{}", last.merge);
            let sent = if let Some(r) = &self.sending {
                if let Some(record) = bus.state_get(&coverage).await? {
                    let prior: serde_json::Value = serde_json::from_str(&record.value)
                        .map_err(|_| invalid("invalid wide review coverage"))?;
                    if prior["landings"] != serde_json::json!(group)
                        || prior["reviewer"] != r.to.as_str()
                        || prior["seq"] != r.after + 1
                    {
                        return Err(invalid("conflicting wide review coverage"));
                    }
                    Some(r.after + 1)
                } else {
                    // Resolve a lost ack even after broker deduplication expires.
                    match bus
                        .close_note_position(Some(&r.stream), r.after, &r.to, &id)
                        .await?
                    {
                        Some(true) => Some(r.after + 1),
                        Some(false) => None,
                        None => match recover(bus, s, repo, last, r).await? {
                            Some(true) => Some(r.after + 1),
                            Some(false) => None,
                            None => return Ok(()),
                        },
                    }
                }
            } else {
                None
            };
            let seq = if let Some(seq) = sent {
                seq
            } else {
                let Some(to) = reviewer(bus, hosts).await? else {
                    return Ok(());
                };
                let note = request(s, repo, group, to.clone());
                let position = bus.reserve_note_position().await?;
                self.sending = Some(Reservation {
                    to,
                    stream: position.stream_created.clone(),
                    after: position.after,
                });
                rev = self.save(bus, key, rev).await?;
                lease.confirm("sending a wide Astra review").await?;
                bus.send_with_id_after(&note, &id, &position).await?.seq
            };
            let record = serde_json::json!({
                "landings": group, "seq": seq,
                "reviewer": self.sending.as_ref().unwrap().to
            });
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

/// Unknown broker history cannot justify a second publication. Keep the
/// reservation until the controller has checked with the assigned reviewer.
async fn recover(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    last: &Landing,
    r: &Reservation,
) -> Result<Option<bool>> {
    let key = format!("review.recover.{repo}.{}.{}", last.merge, r.after);
    if let Some(state) = bus.state_get(&key).await? {
        return match state.value.trim() {
            "sent" => Ok(Some(true)),
            "retry" => Ok(Some(false)),
            "pending" => Ok(None),
            _ => Err(invalid("invalid wide review recovery instruction")),
        };
    }
    let note = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        format!(
            "Wide Astra review publication unknown for {repo}#{} at {}. Check with {} about note {}. If delivered, run `hgl-ai state put {key} sent`. If absent, run `hgl-ai state put {key} retry`. Later groups wait for this decision.",
            last.pr,
            last.merge,
            r.to,
            r.after + 1
        ),
    );
    bus.send_with_id(&note, &key).await?;
    bus.state_create(&key, "pending").await?;
    Ok(None)
}

/// Review rounds have priority. Re-read each durable floor between groups
/// so an audit just sent by this or another coordinator also occupies its seat.
async fn reviewer(bus: &Bus, hosts: &[HostRecord]) -> Result<Option<Seat>> {
    let candidates: BTreeSet<_> = hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|r| {
            r.held.is_none()
                && r.turn.is_none()
                && !HostRecord::sleeping_seat(hosts, &r.seat)
                && Model::Astra.serves(hosts, &r.seat)
        })
        .map(|r| &r.seat)
        .collect();
    for seat in candidates {
        let (floor, _) = bus.inbox_ack(seat).await?;
        let (pending, _) = bus
            .read_page(std::slice::from_ref(seat), floor + 1, 1)
            .await?;
        if pending.is_empty() {
            return Ok(Some(seat.clone()));
        }
    }
    Ok(None)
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
    // Keep the repository for checkout but use a separate task namespace
    // from forge PRs. A late Landed must never retire the audit.
    note.issue = hgl_ai_proto::WIDE_REVIEW_BIT | last.pr;
    note.head = Some(last.merge.clone());
    note
}

async fn collect(
    bus: &Bus,
    forge: &impl Forge,
    repo: &str,
    count: &mut Count,
    rows: &[(Landing, DateTime<Utc>)],
) -> Result<()> {
    for (landing, at) in rows {
        let key = SolApproval::key(repo, landing.pr);
        if let Some(record) = bus.state_get(&key).await?
            && let Some(approval) = serde_json::from_str::<Option<SolApproval>>(&record.value)
                .map_err(|_| invalid("invalid Sol approval"))?
        {
            let pr = forge.fetch_pr(repo, landing.pr).await?;
            if !pr.merged || pr.merge_commit.as_ref() != Some(&landing.merge) {
                return Err(invalid("wide review landing disagrees with the forge"));
            }
            let merge = forge
                .commit_meta(repo, &landing.merge)
                .await?
                .ok_or_else(|| invalid("wide review merge unavailable"))?;
            if pr.head == approval.head
                && merge.sha == landing.merge
                && merge.parents.first() == Some(&approval.main)
            {
                count.pending.push(landing.clone());
            }
        }
        count.through = Some((landing.clone(), *at));
    }
    Ok(())
}

pub(crate) async fn round<F: Forge>(
    bus: &Bus,
    s: &Settings,
    infos: &[crate::table::PrInfo],
    lease: &LandLock,
    forge_for: impl Fn(&str) -> Result<F>,
) -> Result<()> {
    let Some(log) = bus.state_get(state::KEY_LANDED).await? else {
        return Ok(());
    };
    let mut available = None;
    for repo in &s.repos {
        let rows = log_rows(&log.value, repo);
        let key = format!("review.sol-only.{repo}");
        let (value, mut rev) = bus
            .state_get(&key)
            .await?
            .map_or_else(Default::default, |e| (e.value, e.revision));
        if rows.is_empty() && value.is_empty() {
            continue;
        }
        let result: Result<()> = async {
            let mut count = if value.split_whitespace().nth(2) == Some("landed") {
                Count::from_heads(&forge_for(repo)?, &value, repo, &rows).await?
            } else {
                Count::load(&value, repo, &rows)?
            };
            let unseen = count.unseen(&rows)?;
            if !unseen.is_empty() {
                collect(bus, &forge_for(repo)?, repo, &mut count, unseen).await?;
            }
            if !unseen.is_empty() || !value.trim_start().starts_with('{') {
                rev = count.save(bus, &key, rev).await?;
            }
            if count.pending.len() < GROUP {
                return Ok(());
            }
            if available.is_none() {
                // An acknowledged request still occupies its reviewer until
                // answered. Reuse the routing history for current open PRs.
                let facts = super::Facts::load(bus, s, infos).await?;
                let mut hosts = facts.hosts;
                for host in &mut hosts {
                    host.seats
                        .retain(|r| facts.history.load(&r.seat, "", 0) == 0);
                }
                available = Some(hosts);
            }
            count
                .deliver(bus, s, available.as_deref().unwrap(), repo, lease, rev)
                .await
        }
        .await;
        match result {
            Err(e @ (Error::RateLimited(_) | Error::LeaseLost(_))) => return Err(e),
            Err(e) => tracing::warn!(repo, "wide review deferred: {e}"),
            Ok(()) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interim_baselines_and_pr_heads_follow_landing_order() {
        use crate::testutil::forgejo::Fixture;
        let fx = Fixture::new(&["alpha"]);
        let base = "a".repeat(40);
        let first = "b".repeat(40);
        let second = "c".repeat(40);
        let log = format!(
            "20261214T120000Z alpha #1 {base}\n20261214T120100Z alpha #31 {first}\n20261214T120200Z alpha #30 {second}\n"
        );
        let rows = log_rows(&log, "alpha");
        let expected = [rows[1].0.clone(), rows[2].0.clone()];
        for value in [
            "last wide review: main@aaaaaaaa (#1), sent r6; Sol-only landings since: #30, #31",
            "Last cumulative review sent for 12345678..aaaaaaaa (PRs 1). Sol-only landings since: PR 31 receipt 8 and PR 30 receipt 9. PR 32 requires Astra.",
            "1 alpha#30 -> main cccccccc (Sol r22 clean receipt 9)\n2 alpha#31 bbbbbbbb -> main bbbbbbbb (Sol r23 only)",
        ] {
            let c = Count::load(value, "alpha", &rows).unwrap();
            assert_eq!(c.pending, expected);
            assert!(c.unseen(&rows).unwrap().is_empty());
        }
        let h31 = "d".repeat(40);
        let h30 = "e".repeat(40);
        fx.api.set(|r| {
            r.pull(31, &h31).merged = Some(first);
            r.pull(30, &h30).merged = Some(second);
        });
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
            let value = format!("30 {h30} landed 2026-12-14\n31 {h31} landed 2026-12-14");
            let c = Count::from_heads(&forge, &value, "alpha", &rows)
                .await
                .unwrap();
            assert_eq!(c.pending, expected);
            assert!(c.unseen(&rows).unwrap().is_empty());
            assert!(
                Count::from_heads(&forge, &value.replace(&h31, &h30), "alpha", &rows)
                    .await
                    .is_err()
            );
        })
        .await;
    }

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
mod live_tests {
    use super::*;
    use crate::live_tests::{bus, hub};
    use crate::testutil::forgejo::Fixture;
    use serde_json::json;

    async fn routing_lease(b: &Bus) -> LandLock {
        LandLock::acquire_named(b, super::super::LOCK, "routing", std::time::Duration::ZERO)
            .await
            .unwrap()
    }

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
            let main = "c".repeat(40);
            fx.api.repo(&s.full(repo)).commit(&merge, &main);
            if pr == 2 {
                // A raw independent Sol receipt is not a gate approval.
                let body = json!({"repo": repo, "pr": pr, "head": head, "main": main, "family": "gpt",
                    "model": "gpt-6.2-sol","verdict":"clean","reviewer":"r22","evidence":"ok","limitations":"none"});
                let mut note = Note::new(
                    Seat::new("r22").unwrap(),
                    s.controller.clone(),
                    Kind::Receipt,
                    body.to_string(),
                );
                note.repo = Some(repo.into());
                note.issue = pr;
                note.head = Some(head);
                note.receipt_identity = Some((
                    hgl_ai_proto::Role::Reviewer,
                    "gpt".into(),
                    "gpt-6.2-sol".into(),
                ));
                b.send(&note).await.unwrap();
                continue;
            }
            let approval = SolApproval {
                main,
                head: if pr == 4 { "a".repeat(40) } else { head },
                reviewer: "r22".into(),
                model: "gpt-6.2-sol".into(),
            };
            SolApproval::record(&b, repo, pr, 0, Some(approval))
                .await
                .unwrap();
        }
        let router = super::super::Coordinator::new(&fx.gh, s, &b, &());
        let now = hgl_ai_proto::parse_stamp("20261214T120000Z").unwrap();
        let run = || fx.run(Box::pin(router.route_through(&[], now, u64::MAX)));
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
        assert_ne!(n.issue, 8);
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
        let lease = routing_lease(&b).await;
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
            .deliver(&next, &s, &[astra()], "demo", &lease, rev)
            .await
            .unwrap();
        lease.release().await;
        assert!(count.pending.is_empty());
        assert_eq!(next.read_page(&[to], 1, 10).await.unwrap().0.len(), 1);
    }
    #[tokio::test]
    async fn expired_position_needs_one_controller_decision_then_resumes() {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let s = crate::testutil::settings();
        let lease = routing_lease(&b).await;
        let key = "review.sol-only.demo";
        let mut count = Count {
            pending: (1..=10)
                .map(|pr| Landing {
                    pr,
                    merge: format!("{pr:040x}"),
                })
                .collect(),
            sending: Some(Reservation {
                to: Seat::new("r5").unwrap(),
                stream: "lost".into(),
                after: 100,
            }),
            ..Count::default()
        };
        let rev = count.save(&b, key, 0).await.unwrap();
        for _ in 0..2 {
            count
                .deliver(&b, &s, &[astra()], "demo", &lease, rev)
                .await
                .unwrap();
        }
        let alerts = b
            .read_page(std::slice::from_ref(&s.controller), 1, 10)
            .await
            .unwrap()
            .0;
        assert_eq!(alerts.len(), 1);
        let action = format!("review.recover.demo.{:040x}.100", 5);
        assert!(alerts[0].note.body.contains(&action));
        b.state_put(&action, "sent").await.unwrap();
        count
            .deliver(&b, &s, &[astra()], "demo", &lease, rev)
            .await
            .unwrap();
        lease.release().await;
        assert!(count.pending.is_empty());
        let notes = b
            .read_page(&[Seat::new("r5").unwrap()], 1, 10)
            .await
            .unwrap()
            .0;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note.head, Some(format!("{:040x}", 10)));
    }

    #[tokio::test]
    async fn a_scheduled_audit_yields_to_the_coordinator_dispatching_a_final() {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let fx = Fixture::new(&["alpha"]);
        let mut host = astra();
        let mut second = host.seats[0].clone();
        second.seat = Seat::new("r6").unwrap();
        host.seats.push(second);
        b.host_put(&host).await.unwrap();
        let count = Count {
            pending: (1..=5)
                .map(|pr| Landing {
                    pr,
                    merge: format!("{pr:040x}"),
                })
                .collect(),
            ..Default::default()
        };
        count.save(&b, "review.sol-only.alpha", 0).await.unwrap();
        b.state_put(state::KEY_LANDED, "no newer landings")
            .await
            .unwrap();
        let router = super::super::Coordinator::new(&fx.gh, &fx.s, &b, &());
        let now = hgl_ai_proto::parse_stamp("20261214T120000Z").unwrap();
        let run = || fx.run(Box::pin(router.route_through(&[], now, u64::MAX)));
        let lease = routing_lease(&b).await;
        let r5 = Seat::new("r5").unwrap();
        let r6 = Seat::new("r6").unwrap();
        run().await.unwrap();
        assert!(
            b.read_page(&[r5.clone(), r6.clone()], 1, 10)
                .await
                .unwrap()
                .0
                .is_empty()
        );
        let mut note = Note::new(
            fx.s.coord_seat.clone(),
            r5.clone(),
            Kind::Review,
            "Astra final",
        );
        note.issue = 7;
        note.repo = Some("alpha".into());
        note.head = Some("a".repeat(40));
        b.send(&note).await.unwrap();
        lease.release().await;
        run().await.unwrap();
        assert_eq!(b.read_page(&[r5], 1, 10).await.unwrap().0.len(), 1);
        let notes = b.read_page(&[r6], 1, 10).await.unwrap().0;
        assert_eq!(notes.len(), 1);
        assert!(notes[0].note.body.contains("Wide Astra"));
    }

    #[tokio::test]
    async fn final_reviews_and_queued_audits_take_priority() {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let s = crate::testutil::settings();
        let mut host = astra();
        let mut other = host.seats[0].clone();
        other.seat = Seat::new("r6").unwrap();
        host.seats.push(other);
        let hosts = &[host];
        let first = reviewer(&b, hosts).await.unwrap().unwrap();
        assert_eq!(first.as_str(), "r5");
        let mut note = Note::new(s.coord_seat.clone(), first, Kind::Review, "Astra final");
        note.issue = 7;
        note.repo = Some("demo".into());
        note.head = Some("a".repeat(40));
        b.send(&note).await.unwrap();
        let second = reviewer(&b, hosts).await.unwrap().unwrap();
        assert_eq!(second.as_str(), "r6");
        let group: Vec<_> = (1..=5)
            .map(|pr| Landing {
                pr,
                merge: format!("{pr:040x}"),
            })
            .collect();
        b.send(&request(&s, "demo", &group, second)).await.unwrap();
        assert!(reviewer(&b, hosts).await.unwrap().is_none());
    }
}

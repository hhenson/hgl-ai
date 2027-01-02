//! An author's own build before the work is done (hgl-ai#8069). With `ready_placement` it gets
//! its host as a Ready does, but for two things. It needs a TEST slot for its repository there,
//! and a host that has compiled the change before comes first while the wait there is short.
use super::*;
use std::time::Duration;

/// How many of a host's last builds tell how long one takes there.
const SAMPLE: usize = 20;

/// The TEST slots for one repository at one host, from its live figures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TestSlots {
    /// Confirmed in-force count for the host's current start (`None` = key not set in rules).
    InForce(Option<u64>),
    /// The host has claimed a start epoch whose `doc.builder.resources.<host>`
    /// row is not published yet (e.g. during startup or restart).
    Unavailable,
}

impl TestSlots {
    pub(super) fn count(self) -> u64 {
        match self {
            Self::InForce(Some(n)) => n,
            Self::InForce(None) | Self::Unavailable => 0,
        }
    }

    pub(super) fn confirmed(self) -> bool {
        matches!(self, Self::InForce(Some(n)) if n > 0)
    }

    pub(super) fn may_have_slot(self) -> bool {
        self.confirmed() || matches!(self, Self::Unavailable)
    }
}

/// By host, how many builds of one repository use its TEST slots and how many wait for them.
/// One that is known to end for a newer ask takes no place.
pub(super) struct Tests(BTreeMap<String, (u64, u64)>);

/// Where the pending build `r` is or will be. One that was accepted has a host once it is chosen.
pub(super) fn host_of(r: &Value) -> Option<&str> {
    match accepted::is_unplaced(r) {
        true => r["placing"]["choice"]["host"].as_str(),
        false => r["host"].as_str(),
    }
}

/// How long a new build waits for the checkout of its task, which one build has at a time.
fn wait_in_turn(before: usize, usual: Option<Duration>) -> Option<Duration> {
    match u32::try_from(before).unwrap_or(u32::MAX) {
        0 => Some(Duration::ZERO),
        before => Some(usual?.saturating_mul(before)),
    }
}

/// The places, and the builds that come before a new one.
fn line(counts: &Value) -> (u64, u64) {
    let count = |k: &str| counts[k].as_u64().unwrap_or(0);
    (count("slots").max(1), count("used") + count("waiting"))
}

/// How long a new build waits behind `counts`, where one takes `usual`.
fn wait(counts: &Value, usual: Option<Duration>) -> Option<Duration> {
    let (slots, before) = line(counts);
    // So many have to end before it starts, and `slots` of them run at a time.
    let ends = (before + 1).saturating_sub(slots);
    if ends == 0 {
        return Some(Duration::ZERO);
    }
    let ms = u128::from(ends) * usual?.as_millis() / u128::from(slots);
    Some(Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX)))
}

/// The median time of the last builds of `repo` that `host` itself made.
fn usual<'a>(rows: impl Iterator<Item = &'a Value>, host: &str, repo: &Value) -> Option<Duration> {
    let mut made: Vec<_> = rows
        .filter(|r| r["host"] == host && r["repo"] == *repo && judged(r) && r["reused"].is_null())
        .filter_map(|r| Some((r["started_at"].as_str()?, r["wall_ms"].as_u64()?)))
        .filter(|(_, ms)| *ms > 0)
        .collect();
    made.sort_unstable_by(|a, b| b.cmp(a));
    made.truncate(SAMPLE);
    let mut times: Vec<_> = made.into_iter().map(|(_, ms)| ms).collect();
    times.sort_unstable();
    times
        .get(times.len() / 2)
        .map(|ms| Duration::from_millis(*ms))
}

/// What the rules in force at one host allow the builds of one repository.
pub(super) struct Limits {
    pub(super) tests: u64,
    /// Of these, for builds whose steps an implementor named. `None`: no limit of its own.
    pub(super) named: Option<u64>,
    /// The steps that one may name, or null.
    pub(super) steps: Value,
}

/// Why an implementor may not name the steps of `request` on `host`, which lists `allowed`.
pub(super) fn barred(request: &Value, allowed: &Value, host: &str) -> Option<String> {
    if !request::author_names_steps(request) {
        return None;
    }
    let b = &request["body"];
    let step = request::unlisted(b, allowed)?;
    let repo = b["repo"].as_str().unwrap_or_default();
    Some(format!(
        "an author may not name step {step} on {host}: builder.author_steps.{host}.{repo} is {allowed}"
    ))
}

impl Tests {
    pub(super) fn total(&self, host: &str) -> u64 {
        let (used, waiting) = self.0.get(host).copied().unwrap_or_default();
        used + waiting
    }

    /// `build`, the counts of all places of `host`, or those of its TEST `slots` where these
    /// are the fuller ones.
    pub(super) fn tighter(&self, host: &str, slots: u64, build: Value) -> Value {
        let (used, waiting) = self.0.get(host).copied().unwrap_or_default();
        let tests = json!({"slots":slots,"used":used,"waiting":waiting});
        let ((all, before), (own, same)) = (line(&build), line(&tests));
        let fuller =
            u128::from(same + 1) * u128::from(all) > u128::from(before + 1) * u128::from(own);
        if fuller { tests } else { build }
    }
}

impl Worker {
    /// The pending TEST builds of `repo` in `history`. With `named` only those whose steps an
    /// author named.
    pub(super) async fn tests_in(
        &self,
        h: &dyn Hub,
        history: &hgl_ai_kit::HeldDocs,
        repo: &str,
        named: bool,
    ) -> Result<Tests> {
        let mut hosts = BTreeMap::<_, (u64, u64)>::new();
        for r in history.values().map(|d| &d.value) {
            if !pending(r) || queue::test_repo(r) != Some(repo) {
                continue;
            }
            if named && !request::author_names_steps(&r["asked"]["request"]) {
                continue;
            }
            let Some(host) = host_of(r) else {
                continue;
            };
            // Its host may not have stopped it yet.
            if superseded::superseded_in(h, history, r).await?.is_some() {
                continue;
            }
            let (used, waiting) = hosts.entry(host.to_owned()).or_default();
            match r["status"] == "running" {
                true => *used += 1,
                false => *waiting += 1,
            }
        }
        Ok(Tests(hosts))
    }

    /// The pending TEST builds of `repo`. With `named` only those whose steps an author named.
    pub(super) async fn tests(&self, h: &dyn Hub, repo: &str, named: bool) -> Result<Tests> {
        self.tests_in(h, &self.history(h).await?, repo, named).await
    }

    /// What limits the builds of `repo` at `host`, by the start `owner` of its builder. The
    /// rules can ask for other limits that it refused, or has not read yet. `None`: it tells
    /// nothing.
    pub(super) async fn limits_of(
        &self,
        h: &dyn Hub,
        host: &str,
        owner: i64,
        repo: &str,
    ) -> Result<Option<Limits>> {
        if host == self.lane.cfg.host {
            return Ok(Some(Limits {
                tests: self.slots.test_slots(repo).into(),
                named: self.slots.named_slots(repo).map(u64::from),
                steps: self.author_steps(repo),
            }));
        }
        let shown = h.doc_get(&format!("{}{host}", resources::IN_FORCE)).await?;
        let shown = shown.filter(|d| d.value["owner"] == owner);
        Ok(shown.map(|d| {
            let set = &d.value["in_force"]["set"];
            Limits {
                tests: set["test_slots"][repo].as_u64().unwrap_or(0),
                named: set["author_step_slots"][repo].as_u64(),
                steps: set["author_steps"][repo].clone(),
            }
        }))
    }

    fn author_steps(&self, repo: &str) -> Value {
        json!(self.lane.operating.read().author_steps.get(repo))
    }

    /// Why the steps that `request` names may not run here. Asked as a build is accepted: a
    /// later change of the rules ends none.
    pub(in crate::service) fn barred_here(&self, request: &Value) -> Option<String> {
        let allowed = self.author_steps(request["body"]["repo"].as_str()?);
        barred(request, &allowed, &self.lane.cfg.host)
    }

    /// The TEST slots for `repo` that are in force at `host`, by its current owner epoch.
    /// Distinguishes a confirmed zero from figures that a restarting start has not published yet.
    pub(super) async fn in_force_test_slots(
        &self,
        h: &dyn Hub,
        host: &str,
        repo: &str,
    ) -> Result<TestSlots> {
        if host == self.lane.cfg.host {
            return Ok(match self.slots.test_slot_setting(repo) {
                queue::TestSlotSetting::Unknown | queue::TestSlotSetting::Missing => {
                    TestSlots::InForce(None)
                }
                queue::TestSlotSetting::Count(n) => TestSlots::InForce(Some(n.into())),
            });
        }
        let owner = h.doc_get(&owner::owner_doc(host)).await?;
        let epoch = match &owner {
            Some(owner) => owner.value["epoch"].as_i64(),
            None => h
                .doc_get(&format!("doc.builder.sign.{host}"))
                .await?
                .and_then(|sign| sign.value["owner"].as_i64()),
        };
        let shown = h.doc_get(&format!("{}{host}", resources::IN_FORCE)).await?;
        let Some(epoch) = epoch else {
            return Ok(if owner.is_some() || shown.is_some() {
                TestSlots::Unavailable
            } else {
                TestSlots::InForce(None)
            });
        };
        match shown {
            Some(d) if d.value["owner"] == epoch => Ok(TestSlots::InForce(
                d.value["in_force"]["set"]["test_slots"][repo].as_u64(),
            )),
            Some(_) => Ok(TestSlots::Unavailable),
            None if owner.is_some() => Ok(TestSlots::Unavailable),
            None => Ok(TestSlots::InForce(None)),
        }
    }

    /// The choice of a host among `candidates` that holds compiled files for the build `of`,
    /// the last one first. `None`: there is none, each has a longer wait than `warm_wait`, or
    /// the build uses none.
    pub(in crate::service) async fn warm(
        &self,
        h: &dyn Hub,
        of: &Value,
        candidates: &[Value],
    ) -> Result<Option<Value>> {
        let most = self.lane.cfg.waits.get().warm_wait;
        let task = task_issue(of);
        if task.is_none() || crate::lane::gates::cold(of) {
            return Ok(None);
        }
        let history = self.history(h).await?;
        let rows = || history.values().map(|d| &d.value);
        let mut holders: Vec<_> = rows()
            .filter(|r| {
                (judged(r) || r["status"] == "running")
                    && r["repo"] == of["repo"]
                    && r["unit"] == of["unit"]
                    && task_issue(r) == task
                    && crate::lane::warms_task(r)
                    // Its files went with the task's place, or are another build's.
                    && r["gone"] != true
                    && r["reused"].is_null()
            })
            .collect();
        holders.sort_by_key(|r| std::cmp::Reverse((r["started_at"].as_str(), r["id"].as_str())));
        let mut seen = BTreeSet::new();
        for r in holders {
            let host = field(r, "host")?;
            let Some(pair) = candidates.iter().find(|c| c["host"] == host) else {
                continue;
            };
            if !seen.insert(host) {
                continue;
            }
            let counts = &pair["build"];
            let same = rows().filter(|r| {
                pending(r)
                    && r["id"] != of["id"]
                    && host_of(r) == Some(host)
                    && queue::tree(r) == queue::tree(of)
            });
            // Each other build of the task there, but for those that are known to end for a
            // newer ask.
            let mut before = 0;
            for r in same {
                before += usize::from(self.superseded(h, r).await?.is_none());
            }
            let usual = usual(rows(), host, &of["repo"]);
            let waits = wait(counts, usual).zip(wait_in_turn(before, usual));
            let Some(wait) = waits.map(|(a, b)| a.max(b)).filter(|w| *w <= most) else {
                continue;
            };
            let reason = format!(
                "holds the compiled files of build {}, expected wait {}s of at most {}s, \
                 build {}/{} used and {} waiting",
                field(r, "id")?,
                wait.as_secs(),
                most.as_secs(),
                counts["used"],
                counts["slots"],
                counts["waiting"]
            );
            return Ok(Some(json!({"host":host,"reason":reason})));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_is_what_has_to_end_first_over_the_places() {
        let minutes = |n: u64| Some(Duration::from_secs(60 * n));
        for (slots, used, waiting, usual, want) in [
            (2, 1, 0, None, minutes(0)),
            (2, 2, 0, minutes(4), minutes(2)),
            (2, 2, 3, minutes(4), minutes(8)),
            // After a reduction more run than there are places.
            (1, 3, 0, minutes(4), minutes(12)),
            // Full, and nothing tells how long a build takes.
            (2, 2, 0, None, None),
        ] {
            let counts = json!({"slots":slots,"used":used,"waiting":waiting});
            assert_eq!(wait(&counts, usual), want, "{counts}");
        }
    }

    #[test]
    fn the_usual_time_is_of_the_last_builds_that_the_host_made() {
        let row = |n: u64, host: &str, ms: u64| {
            json!({"host":host,"repo":"demo","status":"pass","wall_ms":ms,
                "started_at":format!("20261218T{n:06}Z")})
        };
        let mut rows: Vec<_> = (0..SAMPLE as u64)
            .map(|n| row(100 + n, "a", 7000))
            .collect();
        // Older ones, another host's, and one that carried a result.
        rows.extend((0..30).map(|n| row(n, "a", 1000)));
        rows.extend((0..30).map(|n| row(200 + n, "b", 2000)));
        let mut reused = row(300, "c", 3000);
        reused["reused"] = json!({"from":"x"});
        rows.push(reused);
        let of = |host| usual(rows.iter(), host, &"demo".into());
        assert_eq!(of("a"), Some(Duration::from_secs(7)));
        assert_eq!(of("b"), Some(Duration::from_secs(2)));
        assert_eq!(of("c"), None);
        assert_eq!(usual(rows.iter(), "a", &"other".into()), None);
    }
}

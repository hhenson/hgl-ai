//! An author's own build before the work is done (hgl-ai#8069). With `ready_placement` it gets
//! its host as a Ready does, but for two things. It needs a TEST slot for its repository there,
//! and a host that has compiled the change before comes first while the wait there is short.
use super::*;
use std::time::Duration;

/// How many of a host's last builds tell how long one takes there.
const SAMPLE: usize = 20;

/// The TEST slots of one repository by host, and the builds that use them or wait for them.
pub(super) struct Tests {
    limits: Value,
    repo: String,
    rows: hgl_ai_kit::HeldDocs,
}

/// Where the pending build `r` is or will be. One that was accepted has a host once it is chosen.
fn host_of(r: &Value) -> Option<&str> {
    match accepted::is_unplaced(r) {
        true => r["placing"]["choice"]["host"].as_str(),
        false => r["host"].as_str(),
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

impl Tests {
    /// `build`, the counts of all places of `host`, or those of its TEST slots where these are
    /// the fuller ones. `None`: no build of an author starts there.
    pub(super) fn tighter(&self, host: &str, build: Value) -> Option<Value> {
        let slots = self.limits[host][&self.repo].as_u64().filter(|n| *n > 0)?;
        let (mut used, mut waiting) = (0u64, 0u64);
        for r in self.rows.values().map(|d| &d.value) {
            if pending(r) && queue::test_repo(r) == Some(&self.repo) && host_of(r) == Some(host) {
                match r["status"] == "running" {
                    true => used += 1,
                    false => waiting += 1,
                }
            }
        }
        let tests = json!({"slots":slots,"used":used,"waiting":waiting});
        let ((all, before), (own, same)) = (line(&build), line(&tests));
        let fuller =
            u128::from(same + 1) * u128::from(all) > u128::from(before + 1) * u128::from(own);
        Some(if fuller { tests } else { build })
    }
}

impl Worker {
    pub(super) async fn tests(&self, h: &dyn Hub, repo: &str) -> Result<Tests> {
        let rules = h.doc_get("doc.rules.rules").await?;
        Ok(Tests {
            limits: rules.map_or(Value::Null, |d| d.value["builder"]["test_slots"].clone()),
            repo: repo.to_owned(),
            rows: self.history(h).await?,
        })
    }

    /// The choice of a host among `candidates` that holds compiled files of the change that
    /// `request` is for, the last one first. `None`: there is none, or each has a longer wait
    /// than `warm_wait`.
    pub(super) async fn warm(
        &self,
        h: &dyn Hub,
        request: &Value,
        candidates: &[Value],
    ) -> Result<Option<Value>> {
        let most = self.lane.cfg.waits.get().warm_wait;
        let b = &request["body"];
        let about = &request["env"]["about"]["issue"];
        let Some(task) = about.as_u64().or_else(|| b["issue"].as_u64()) else {
            return Ok(None);
        };
        let history = self.history(h).await?;
        let rows = || history.values().map(|d| &d.value);
        let mut holders: Vec<_> = rows()
            .filter(|r| {
                (judged(r) || r["status"] == "running")
                    && r["repo"] == b["repo"]
                    && r["unit"] == b["unit"]
                    && task_issue(r) == Some(task)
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
            let Some(wait) = wait(counts, usual(rows(), host, &b["repo"])).filter(|w| *w <= most)
            else {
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

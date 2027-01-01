//! A placed Ready whose tester refused it before the first step, as one step asks for more
//! memory than that host has for steps (contracts/README.md, "Placed Ready recovery"). Its
//! rebuild goes to a pair whose tester has that much, and never back to the one that refused.
use super::*;
use crate::{
    build::Platform,
    recipe::{Recipe, Step, StepTrigger},
};

const ARTIFACT: &str = "req.builder.artifact";
const TESTS: &str = "artifacts/pack/tests.toml";
/// The most that a tester reads of it.
const MOST: u64 = hgl_ai_kit::command::MAX_REQUEST_BYTES as u64;

/// What the refusal asks of the next pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Budget {
    tester: String,
    bytes: u64,
}

impl Budget {
    /// That of the fenced `run`. `None`: its tester was absent.
    pub(super) fn of(run: &Value) -> Result<Option<Self>> {
        let Some(report) = run.get("ready_budget") else {
            return Ok(None);
        };
        Ok(Some(Self {
            tester: field(report, "tester")?.to_owned(),
            bytes: report["required_bytes"]
                .as_u64()
                .context("invalid Ready budget")?,
        }))
    }

    /// Whether the build `r` is on the host that refused, whatever its pool is by now.
    pub(super) fn refused_by_host_of(&self, r: &Value) -> bool {
        r["host"] == *self.tester
    }

    /// Whether the tester of `host` can take the step, by the pool that it has in force now.
    pub(super) async fn fits(&self, h: &dyn Hub, host: &str) -> Result<bool> {
        if host == self.tester {
            return Ok(false);
        }
        let row = h.doc_get(&format!("doc.tester.resources.{host}")).await?;
        Ok(row.is_some_and(|d| {
            let pool = d.value["in_force"]["pool_bytes"].as_u64();
            d.value["host"] == host && pool.is_some_and(|pool| pool >= self.bytes)
        }))
    }
}

/// Whether the row of a test plan leaves its step out.
fn left_out(row: &Value) -> bool {
    !row["selection"].is_null() || !row["trigger_skip"].is_null()
}

/// Whether the refusal in `run`, if it has one, can be of the pass `old` and came before any
/// step. What its recipe says is [`reported`].
pub(super) fn is_sound(run: &Value, old: &Value) -> bool {
    let Some(report) = run.get("ready_budget") else {
        return true;
    };
    let plan = old["test_plan"].as_array();
    let skipped = |row: &Value| {
        row["status"] == "skipped"
            && plan.is_none_or(|plan| {
                let mut plan = plan.iter();
                plan.any(|planned| planned["name"] == row["name"] && left_out(planned))
            })
    };
    let (required, pool) = (&report["required_bytes"], &report["pool_bytes"]);
    run["ended_at"].is_string()
        && run["reason"].as_str().is_some_and(|s| !s.trim().is_empty())
        && run["note_owed"].is_null()
        && run["steps"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(skipped))
        && [&run["host"], &run["builder"], &old["host"]]
            .iter()
            .all(|host| **host == report["tester"])
        && required
            .as_u64()
            .zip(pool.as_u64())
            .is_some_and(|(required, pool)| required > pool)
}

/// Whether the release tests of a Ready without a plan run `step` (`file.tester.tests.v2`).
fn runs_unplanned(step: &Step) -> bool {
    let on = step.on.as_ref();
    !step.train_only()
        && on.is_none_or(|on| {
            let other = |t: &StepTrigger| !matches!(t, StepTrigger::Nightly | StepTrigger::Train);
            on.iter().any(other)
        })
}

/// Whether the packed recipe `bytes` of the pass `old` bears out the refusal in `run`: it is
/// the one that the tester read, and of the steps that run the first one with the largest
/// limit of its own is the step that the refusal names.
fn reported(run: &Value, old: &Value, bytes: &[u8]) -> Result<()> {
    ensure!(
        run["recipe_rev"] == crate::lane::digest(bytes),
        "another tests.toml"
    );
    let recipe = Recipe::test_plan(std::str::from_utf8(bytes)?).map_err(|e| e.told())?;
    let platform: Platform = serde_json::from_value(old["platform"].clone())?;
    let arch = field(old, "arch")?;
    let here: Vec<_> = (recipe.steps.iter())
        .filter(|s| s.applies(platform) && s.on_arch(Some(arch)))
        .collect();
    let plan = old["test_plan"].as_array();
    let row = |step: &Step| plan?.iter().find(|row| row["name"] == *step.name);
    ensure!(
        plan.is_none_or(|plan| plan.len() == here.len() && here.iter().all(|s| row(s).is_some())),
        "tests.toml has other steps than the plan"
    );
    let runs = |step: &Step| match row(step) {
        Some(row) => !left_out(row),
        None => runs_unplanned(step),
    };
    let mut rows = run["steps"].as_array().into_iter().flatten();
    ensure!(
        rows.all(|row| here.iter().any(|s| row["name"] == *s.name && !runs(s))),
        "a step that runs has a row"
    );
    let mut largest: Option<(&str, u64)> = None;
    for step in here.into_iter().filter(|s| runs(s)) {
        let Some(gb) = step.memcap_gb else { continue };
        let limit = gb.checked_mul(1 << 30).context("memcap_gb is too large")?;
        if largest.is_none_or(|(_, most)| limit > most) {
            largest = Some((&step.name, limit));
        }
    }
    let report = &run["ready_budget"];
    ensure!(
        largest.is_some_and(|(name, limit)| {
            report["step"] == name && report["required_bytes"] == limit
        }),
        "tests.toml has another largest limit"
    );
    Ok(())
}

impl Worker {
    /// What the next pair of the build `r` must have: the rebuild of a refused pass or a retry
    /// of that one. `None` for every other build.
    pub(super) async fn budget_for(&self, h: &dyn Hub, r: &Value) -> Result<Option<Budget>> {
        let Some(old) = r["replaces"].as_str() else {
            return Ok(None);
        };
        let Some(old) = h.doc_get(&key(old)).await? else {
            return Ok(None);
        };
        // Without the fence it does not start, wherever it is.
        match rebuild::fence(h, &old.value).await? {
            Some(run) => Budget::of(&run),
            None => Ok(None),
        }
    }

    /// Whether the recipe in the pack of `old` bears out the refusal in `run`. An error means
    /// that the pack cannot be read now. A link needs this once, and proves it from then on.
    pub(super) async fn bears_out(&self, h: &dyn Hub, run: &Value, old: &Value) -> Result<bool> {
        let bytes = self.packed_tests(h, old).await?;
        let borne_out = reported(run, old, &bytes);
        if let Err(error) = &borne_out {
            tracing::warn!(run = %run["id"], %error, "no such budget refusal of a Ready");
        }
        Ok(borne_out.is_ok())
    }

    /// The `tests.toml` in the pack of the build `old`, from the host that has it.
    async fn packed_tests(&self, h: &dyn Hub, old: &Value) -> Result<Vec<u8>> {
        let (id, host) = (field(old, "id")?, field(old, "host")?);
        let here = host == self.lane.cfg.host;
        if !here && let Some(reason) = self.owner_away(h, id, true).await? {
            bail!(reason);
        }
        let mut data = Vec::new();
        loop {
            let at = data.len() as u64;
            let range = format!("{at}-{}", at + crate::pieces::MAX);
            let body = json!({"id":id,"step":TESTS,"bytes":range});
            let reply = if here {
                self.local_read_until(h, ARTIFACT, &body, false, None)
                    .await?
            } else {
                let until = h.clock().now() + self.lane.cfg.waits.get().ready_ask;
                let ask = Draft::new(ARTIFACT, body).host(host);
                let hgl_ai_kit::Answer::Reply(m) = h.request(ask, until).await? else {
                    bail!("the builder of {host} did not answer for the pack of {id}")
                };
                Reply::of(&m.body).context("invalid artifact reply")?.1
            };
            ensure!(
                reply.state == hgl_ai_kit::State::Done,
                "no tests.toml of {id}: {}",
                reply.with_reason().reason.unwrap_or_default()
            );
            let piece = reply.value.context("missing artifact bytes")?;
            let size = piece["size"].as_u64().context("invalid size")?;
            let bytes = STANDARD.decode(field(&piece, "data")?)?;
            let left = size.checked_sub(at).filter(|_| size <= MOST);
            ensure!(
                left.is_some_and(|left| bytes.len() as u64 == left.min(crate::pieces::MAX)),
                "incomplete tests.toml of {id}"
            );
            data.extend(bytes);
            if data.len() as u64 == size {
                return Ok(data);
            }
        }
    }
}

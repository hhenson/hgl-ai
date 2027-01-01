//! Read-only memory check for the dedicated Mac bootstrap (#6159). Use the same
//! worker figures as stage. The v2 login can supply its own
//! configuration on stdin. Never include a value from it in a parse error.
use super::*;

const GIB: u64 = 1 << 30;

#[derive(Deserialize)]
struct Resources {
    concurrency: u32,
    slots: Option<u32>,
    step_pool_gib: u32,
    step_reserve_gib: Option<u32>,
    step_jobs: u32,
    #[serde(default)]
    jobs_by_step: BTreeMap<String, u32>,
    step_max_parallel: Option<u32>,
}

impl Resources {
    fn read(name: &str, settings: &toml::Table, ram: u64) -> Result<Self> {
        let resources = settings
            .get("resources")
            .context("missing worker resources")?;
        let r: Self = resources.clone().try_into().map_err(|_| {
            anyhow::anyhow!("invalid {name} resources: supply concurrency and step_pool_gib")
        })?;
        ensure!(
            r.concurrency > 0
                && r.slots != Some(0)
                && (1..=1024).contains(&r.step_jobs)
                && r.jobs_by_step.is_empty()
                && r.step_max_parallel == (name == "builder").then_some(1),
            "invalid {name} concurrency, slots, jobs or parallelism (no named overrides, builder needs step_max_parallel=1)"
        );
        let reserve = r.step_reserve_gib.map_or(ram / 8, |g| u64::from(g) * GIB);
        ensure!(
            (1..=65536).contains(&r.step_pool_gib)
                && u64::from(r.step_pool_gib) * GIB <= ram.saturating_sub(reserve),
            "{name} needs a positive fixed step_pool_gib that fits after step_reserve_gib"
        );
        Ok(r)
    }

    fn slots(&self) -> u32 {
        self.slots.unwrap_or(self.concurrency)
    }

    fn jobs(&self) -> u64 {
        u64::from(self.slots()) * u64::from(self.step_jobs)
    }
}

struct Workers<'a> {
    build: Resources,
    test: Resources,
    settings: &'a toml::Table,
    planned: u64,
}

fn workers(stage: &Stage, ram: u64, jobs: u32) -> Result<Workers<'_>> {
    let worker = |name: &str| {
        let key = format!("{name}.{}", stage.host);
        let program = stage
            .program
            .get(&key)
            .with_context(|| format!("missing {name} for this host"))?;
        Resources::read(name, &program.settings, ram).map(|r| (r, &program.settings))
    };
    let (build, _) = worker("builder")?;
    let (test, settings) = worker("tester")?;
    let planned = build.jobs() + test.jobs();
    ensure!(
        planned <= u64::from(jobs),
        "worker defaults need {planned} jobs, share is {jobs}"
    );
    Ok(Workers {
        build,
        test,
        settings,
        planned,
    })
}

/// The target repeats admission with its own RAM and CPU count.
pub(super) fn plan(stage: &Stage, jobs: u32) -> Result<String> {
    let Workers { build, test, .. } = workers(stage, u64::MAX, jobs)?;
    let line = |name: &str, r: Resources| {
        format!(
            "{name} concurrency {}, {} slots, {} GiB, {} default jobs per step",
            r.concurrency,
            r.slots(),
            r.step_pool_gib,
            r.step_jobs
        )
    };
    Ok(format!(
        "{}. {}",
        line("builder", build),
        line("tester", test)
    ))
}

fn v2(text: &str, share: u32, ram: u64) -> Result<String> {
    if share == 0 {
        ensure!(
            text.is_empty(),
            "v2 configuration supplied with zero v2 share"
        );
        return Ok("v2 builder excluded".into());
    }
    let cfg: toml::Table = toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid v2 TOML"))?;
    let b = cfg
        .get("builder")
        .and_then(|v| v.as_table())
        .context("missing v2 builder")?;
    let number = |v: &toml::Value| v.as_integer().and_then(|n| u32::try_from(n).ok());
    let slots = b.get("concurrency").map_or(Some(1), number);
    let slots = slots.filter(|n| *n > 0).context("invalid v2 concurrency")?;
    let pool = b
        .get("step_memory_gib")
        .and_then(number)
        .filter(|n| *n > 0)
        .context("v2 has no positive step_memory_gib")?;
    ensure!(
        b.get("local").is_none_or(|v| v.as_bool() == Some(true)) && !b.contains_key("image_digest"),
        "expected a native v2 builder"
    );
    let reserve = match b.get("step_reserve_gib") {
        None => ram / 8,
        Some(v) if v.as_str() == Some("off") => 0,
        Some(v) => u64::from(number(v).context("invalid v2 step_reserve_gib")?) * GIB,
    };
    ensure!(reserve < ram, "v2 reserve leaves no pool");
    ensure!(
        pool <= share,
        "v2 step_memory_gib {pool} exceeds its {share} GiB share"
    );
    Ok(format!(
        "v2 {slots} places, pool {pool} GiB, reserve {} MiB, share {share} GiB",
        reserve >> 20
    ))
}

fn check(
    stage: &Stage,
    ram: u64,
    headroom: u32,
    share: u32,
    jobs: u32,
    old: &str,
) -> Result<String> {
    stage.fresh_inputs(Role::Build)?;
    ensure!(
        headroom > 0,
        "leave positive headroom for the OS, seats and peaks"
    );
    let previous = v2(old, share, ram)?;
    let Workers {
        build,
        test,
        settings,
        planned,
    } = workers(stage, ram, jobs)?;
    let (path, scratch) = mac::scratch_settings(settings)?;
    ensure!(
        scratch == 0 || path.is_some(),
        "memory scratch needs a scratch path"
    );
    let steps = test
        .step_pool_gib
        .checked_sub(scratch)
        .filter(|g| *g > 0)
        .context("scratch_memory_gib leaves no tester pool")?;
    // The tester subtracts scratch from its own pool, once, after the reserve.
    let total: u64 = [headroom, share, build.step_pool_gib, test.step_pool_gib]
        .into_iter()
        .map(u64::from)
        .sum();
    ensure!(
        total <= ram / GIB,
        "fixed shares and headroom need {total} GiB, host has {} whole GiB",
        ram / GIB
    );
    Ok(format!(
        "{previous}\nv3 builder {} places, {} GiB, {} jobs per step\nv3 tester {} places, {steps} GiB steps + {scratch} GiB scratch, {} jobs per step\nheadroom {headroom} GiB, unallocated {} GiB\nv3 defaults {planned}/{jobs} jobs. Recipes and live rules may override them.",
        build.slots(),
        build.step_pool_gib,
        build.step_jobs,
        test.slots(),
        test.step_jobs,
        ram / GIB - total
    ))
}

pub(super) fn read_stage(stage: &Path) -> Result<(Stage, String)> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(stage)
        .with_context(|| format!("cannot open {}", stage.display()))?;
    let bytes = files::read_private(file, stage, 65536)?;
    let stage = crate::refusal::parsed(std::str::from_utf8(&bytes)?, "invalid stage", stage)?;
    Ok((stage, digest(&bytes)))
}

pub(crate) fn run(stage: &Path, headroom: &str, share: &str, jobs: &str) -> Result<()> {
    let headroom = headroom.parse().context("invalid headroom in GiB")?;
    let share = share.parse().context("invalid v2 share in GiB")?;
    let jobs: u32 = jobs.parse().context("invalid v3 job share")?;
    let (stage, _) = read_stage(stage)?;
    // SAFETY: sysconf takes no pointers. Use the same physical memory as the workers.
    let read = |key| u64::try_from(unsafe { libc::sysconf(key) }).ok();
    let ram = read(libc::_SC_PHYS_PAGES)
        .and_then(|n| n.checked_mul(read(libc::_SC_PAGESIZE)?))
        .filter(|n| *n > 0)
        .context("cannot determine physical memory")?;
    let processors =
        read(libc::_SC_NPROCESSORS_ONLN).context("cannot determine processor count")?;
    ensure!(
        u64::from(jobs) <= processors,
        "job share exceeds {processors} processors"
    );
    let report = check(&stage, ram, headroom, share, jobs, &crate::read_input()?)?;
    for line in report.lines() {
        report!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGE: &str = r#"
        host = "demo"
        user = "_test"
        machine = "test"
        endpoint = "nats://hub.invalid:1234"
        [program."builder.demo"]
        path = "builder"
        manifest = "manifest"
        sha256 = "unused"
        [program."builder.demo".settings.resources]
        concurrency = 2
        step_max_parallel = 1
        step_jobs = 2
        step_pool_gib = 48
        [program."tester.demo"]
        path = "tester"
        manifest = "manifest"
        sha256 = "unused"
        [program."tester.demo".settings]
        scratch = "/Volumes/fixture"
        scratch_memory_gib = 8
        [program."tester.demo".settings.resources]
        concurrency = 1
        step_jobs = 4
        step_pool_gib = 32
    "#;
    const V2: &str = "[builder]\nconcurrency=3\nstep_memory_gib=40\nsecret='PRIVATE'";

    /// Neither form of the command's failure shows a value of the stage.
    #[test]
    fn a_malformed_stage_is_named_with_the_cause() {
        use crate::refusal::tests::{file, place};
        let (_dir, root, _) = place();
        let path = root.join("stage.toml");
        let at = path.display();
        for (text, fault) in [
            (
                format!("intermittent_hosts = 's3cret'\n{STAGE}"),
                "a value of the wrong type, in `intermittent_hosts`",
            ),
            (
                "host = 1\nhost = 's3cret'\n".into(),
                "duplicate key at line 2, column 1",
            ),
        ] {
            file(&path, &text, 0o600);
            let e = read_stage(&path).err().expect("not refused");
            let said = format!("invalid stage {at}: {fault}");
            assert_eq!(crate::failure(&e, false), format!("Error: {said}"));
            let json: serde_json::Value = serde_json::from_str(&crate::failure(&e, true)).unwrap();
            assert_eq!(json["error"], said);
        }
        file(&path, STAGE, 0o600);
        read_stage(&path).unwrap();
    }

    #[test]
    fn fixed_shares_include_scratch_once_and_leave_headroom() {
        let stage = toml::from_str(STAGE).unwrap();
        let result = check(&stage, 144 * GIB, 16, 48, 8, V2).unwrap();
        assert!(result.contains("v2 3 places, pool 40 GiB, reserve 18432 MiB, share 48 GiB"));
        assert!(result.contains("24 GiB steps + 8 GiB scratch"));
        assert!(result.contains("unallocated 0 GiB"));
        assert!(!result.contains("PRIVATE"));
        assert!(check(&stage, 144 * GIB - 1, 16, 48, 8, V2).is_err());
        assert!(check(&stage, 96 * GIB, 16, 0, 8, "").is_ok());
        assert!(result.contains("defaults 8/8 jobs"));
        assert!(check(&stage, 96 * GIB, 16, 0, 7, "").is_err());
        assert!(check(&stage, 96 * GIB, 16, 0, 8, V2).is_err());
        assert!(check(&stage, 96 * GIB, 0, 0, 8, "").is_err());
        assert!(check(&stage, 144 * GIB, 16, 39, 8, V2).is_err());
    }

    #[test]
    fn neither_worker_accepts_named_overrides_in_the_plan_or_at_admission() {
        for step in ["step_jobs = 2", "step_jobs = 4"] {
            for name in ["bad name", "build"] {
                let text = STAGE.replace(step, &format!("{step}\njobs_by_step.\"{name}\"=1"));
                let stage = toml::from_str(&text).unwrap();
                assert!(plan(&stage, 8).is_err(), "{step} {name}");
                assert!(
                    check(&stage, 96 * GIB, 16, 0, 8, "").is_err(),
                    "{step} {name}"
                );
            }
        }
    }

    #[test]
    fn missing_and_unbounded_pools_are_not_fixed_shares() {
        for change in [
            ("builder.demo", "builder.other"),
            ("concurrency = 1", "concurrency = 0"),
            ("step_jobs = 4", "step_jobs = 4\nslots=2"),
            ("step_jobs = 4", "step_jobs = 4\njobs_by_step.test=5"),
            ("step_jobs = 4", "step_jobs = 0"),
            ("step_max_parallel = 1", "step_max_parallel = 2"),
            ("step_pool_gib = 48", "step_pool_gib = 0"),
            ("step_pool_gib = 48", "step_reserve_gib = 24"),
            ("step_pool_gib = 48", "step_pool_gib = 96"),
            ("step_pool_gib = 32", "step_pool_gib = 8"),
            ("scratch_memory_gib = 8", "scratch_memory_gib = -1"),
            ("scratch_memory_gib = 8", "scratch_memory_gib = 4294967295"),
        ] {
            let stage = toml::from_str(&STAGE.replace(change.0, change.1)).unwrap();
            assert!(check(&stage, 96 * GIB, 16, 0, 8, "").is_err(), "{change:?}");
        }
        for text in [
            "",
            "[builder]",
            "[builder]\nstep_memory_gib=0",
            "PRIVATE =",
            "[builder]\nstep_memory_gib='PRIVATE'",
        ] {
            let error = v2(text, 40, 144 * GIB).unwrap_err();
            assert!(!format!("{error:#}").contains("PRIVATE"));
        }
    }
}

//! Units that the agent only observes: another hand installs them, and the report says
//! which version of each is there. Deploy counts what it provides and consumes.
use super::*;
use local::Watched;
use proof::Plan;
use std::path::Path;
use upgrade::BinaryId;

/// A unit that is on a host and gets no order there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub version: String,
    /// For a person to read. The fleet sees it, so it holds no path of the host.
    #[serde(rename = "where")]
    pub place: String,
}

/// The commit in the answer of `PROGRAM --json health` (`health.v1`). `None`: the program
/// states none. An error: this is no answer of that unit. A failed check is one.
fn stated(schemas: &Schemas, unit: &str, health: &Value) -> Result<Option<String>> {
    schemas.check("health.v1", health)?;
    ensure!(health["unit"] == unit, "no health of {unit}");
    Ok(health["running_commit"].as_str().map(String::from))
}

/// How long the look before the first report can take, for an agent that began then. The
/// service manager ends one that is not ready in time, and can put deploy's version before
/// back. So this look ends when half of that time is over, whatever the figure of a health
/// command is, and leaves the rest for the report.
pub(crate) fn first_look(began: tokio::time::Instant, limits: &limits::Limits) -> Duration {
    let left = (mac::guard::START / 2).saturating_sub(began.elapsed());
    limits.command_health().min(left)
}

/// What each program said. It is asked again only once another file has its place.
#[derive(Default)]
pub struct Observer(Map<String, (BinaryId, Option<String>)>);

impl Observer {
    /// The observed units of the settings that state their version within `most`. A unit
    /// that the agent rolls is none of them.
    pub async fn look(
        &mut self,
        cfg: &local::Config,
        p: &Plan,
        schemas: &Schemas,
        most: Duration,
    ) -> Map<String, Observed> {
        self.look_by(cfg, p, schemas, most, |_, program| program.health())
            .await
    }

    async fn look_by<'c, F: Future<Output = Result<Value>>>(
        &mut self,
        cfg: &'c local::Config,
        p: &Plan,
        schemas: &Schemas,
        most: Duration,
        ask: impl Fn(&'c str, &'c Watched) -> F,
    ) -> Map<String, Observed> {
        let watched = cfg.observed.iter();
        let watched = watched.filter(|(unit, _)| !cfg.units.contains_key(*unit));
        let (known, ask) = (&self.0, &ask);
        // Together, so one that hangs costs a pass no more than its own limit.
        let looks = watched.map(|(unit, program)| async move {
            let read = async {
                let id = BinaryId::of(&program.binary)?;
                if let Some(said) = known.get(unit).filter(|(of, _)| *of == id) {
                    return Ok(said.clone());
                }
                let answer = tokio::time::timeout(most, ask(unit, program)).await;
                let answer = answer.context("no answer in time")??;
                let commit = stated(schemas, unit, &answer)?;
                ensure!(
                    BinaryId::of(&program.binary)? == id,
                    "the program was replaced meanwhile"
                );
                if commit.is_none() {
                    tracing::warn!(%unit, "the observed program does not state its commit");
                }
                Ok((id, commit))
            };
            match read.await {
                Ok(said) => Some((unit.clone(), said)),
                Err(e) => {
                    tracing::warn!(%unit, error = %e, "cannot tell the version of an observed unit");
                    None
                }
            }
        });
        let looks = futures::future::join_all(looks).await;
        self.0 = looks.into_iter().flatten().collect();
        let stated = self.0.iter().filter_map(|(unit, (_, commit))| {
            // A stamp names the commit that was built, or the version.
            let version = p.version_at(unit, commit.as_deref()?).into();
            let place = place(&cfg.observed[unit].binary);
            Some((unit.clone(), Observed { version, place }))
        });
        stated.collect()
    }
}

fn place(binary: &Path) -> String {
    let name = binary.file_name().unwrap_or_default().to_string_lossy();
    format!("program {name}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const MOST: Duration = Duration::from_secs(30);
    const COMMIT: &str = "1111111111111111111111111111111111111111";
    const LANDING: &str = "2222222222222222222222222222222222222222";

    fn config(dir: &Path, units: &[&str]) -> local::Config {
        let program = |unit: &&str| {
            let binary = dir.join(format!("hgl-ai-{unit}"));
            std::fs::write(&binary, unit).unwrap();
            ((*unit).to_owned(), json!({"binary": binary}))
        };
        let observed: Map<_, _> = units.iter().map(program).collect();
        serde_json::from_value(json!({
            "platform": "linux-x86_64", "reboot": "/reboot", "lock": "/lock",
            "units": {"deploy": {"helper": "/helper", "stage": "/stage", "binary": "/binary",
                "artifact": "hgl-ai-deploy", "service": true}},
            "observed": observed,
        }))
        .unwrap()
    }

    fn health(unit: &str, commit: Option<&str>) -> Value {
        let mut value = hgl_ai_kit::way::health(unit, "0.1.0", &[]);
        // A stamped build may state its own commit.
        value.as_object_mut().unwrap().remove("running_commit");
        if let Some(commit) = commit {
            value["running_commit"] = json!(commit);
        }
        value
    }

    #[tokio::test(start_paused = true)]
    async fn a_program_is_asked_again_only_once_another_file_has_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &["roles"]);
        let mut p = Plan::default();
        let heads = p.heads.entry("roles".into()).or_default();
        heads.insert(COMMIT.into(), LANDING.into());
        let schemas = Schemas::built().unwrap();
        let mut observer = Observer::default();
        let asked = Mutex::new(0);
        let says = |commit: Option<&'static str>| {
            let asked = &asked;
            move |unit: &str, _: &Watched| {
                *asked.lock().unwrap() += 1;
                std::future::ready(Ok(health(unit, commit)))
            }
        };
        // The stamp is the version, or the landing that it was built at.
        for (stamp, size) in [(COMMIT, 10), (LANDING, 11)] {
            for _ in 0..2 {
                let found = observer
                    .look_by(&cfg, &p, &schemas, MOST, says(Some(stamp)))
                    .await;
                let want = json!({"roles": {"version": COMMIT, "where": "program hgl-ai-roles"}});
                assert_eq!(json!(found), want);
            }
            std::fs::write(&cfg.observed["roles"].binary, vec![b'x'; size]).unwrap();
        }
        assert_eq!(*asked.lock().unwrap(), 2);
        // The new one states no commit, so nobody can tell: the last version is not kept.
        for _ in 0..2 {
            let found = observer.look_by(&cfg, &p, &schemas, MOST, says(None)).await;
            assert!(found.is_empty());
        }
        assert_eq!(*asked.lock().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_answer_of_that_very_program_tells_a_version() {
        let dir = tempfile::tempdir().unwrap();
        let units = [
            "bare", "cap", "deploy", "failed", "gone", "other", "refused", "replaced", "short",
        ];
        let cfg = config(dir.path(), &units);
        std::fs::remove_file(&cfg.observed["gone"].binary).unwrap();
        let schemas = Schemas::built().unwrap();
        let mut observer = Observer::default();
        let asked = Mutex::new(Vec::new());
        let answer = |unit: &str, program: &Watched| {
            asked.lock().unwrap().push(unit.to_owned());
            std::future::ready(match unit {
                "bare" => Ok(json!({"unit": unit, "running_commit": COMMIT})),
                "failed" => {
                    let mut value = health(unit, Some(COMMIT));
                    value["checks"] = json!([{"name": "hub", "level": "fail"}]);
                    Ok(value)
                }
                "other" => Ok(health("tree", Some(COMMIT))),
                "refused" => Err(anyhow::anyhow!("no answer")),
                "replaced" => {
                    let mut text = std::fs::read(&program.binary).unwrap();
                    text.push(b'x');
                    std::fs::write(&program.binary, text).unwrap();
                    Ok(health(unit, Some(COMMIT)))
                }
                "short" => Ok(health(unit, Some(&COMMIT[..12]))),
                _ => Ok(health(unit, Some(COMMIT))),
            })
        };
        for _ in 0..2 {
            let found = observer
                .look_by(&cfg, &Plan::default(), &schemas, MOST, answer)
                .await;
            assert!(found.keys().eq(["cap", "failed"]), "{found:?}");
        }
        // What failed is asked again at the next pass. The agent rolls `deploy` itself.
        let asked = asked.lock().unwrap();
        let times = |unit: &str| asked.iter().filter(|a| *a == unit).count();
        assert_eq!((times("cap"), times("failed")), (1, 1));
        assert_eq!((times("deploy"), times("gone")), (0, 0));
        for unit in ["bare", "other", "refused", "replaced", "short"] {
            assert_eq!(times(unit), 2, "{unit}");
        }
    }

    /// One that hangs does not keep the agent from its first report, however long a health
    /// command may take, and the others are still in it.
    #[tokio::test(start_paused = true)]
    async fn the_first_look_leaves_time_to_get_ready() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &["cap", "roles"]);
        let schemas = Schemas::built().unwrap();
        let p = Plan::default();
        let answer = async |unit: &str, _: &Watched| {
            if unit == "roles" {
                std::future::pending::<()>().await;
            }
            Ok(health(unit, Some(COMMIT)))
        };
        // A health command's figure, what the helpers took before, and the end of the look.
        for (figure, before, end) in [(30, 0, 30), (360, 0, 150), (360, 100, 150), (30, 200, 200)] {
            let limits = limits::Limits {
                command_health_seconds: figure,
                ..Default::default()
            };
            let began = tokio::time::Instant::now();
            tokio::time::advance(Duration::from_secs(before)).await;
            let most = first_look(began, &limits);
            let mut observer = Observer::default();
            let look = observer.look_by(&cfg, &p, &schemas, most, answer);
            let found = look.await;
            assert!(found.keys().eq(["cap"]), "{found:?}");
            let took = began.elapsed();
            assert_eq!(took.as_secs(), end, "{figure} {before}");
            assert!(took < mac::guard::START);
        }
    }
}

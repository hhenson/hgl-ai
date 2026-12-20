//! A verdict names the work. Never carry a cached "passed" bit across a check.
use super::*;

#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub builds: Map<String, String>,
    #[serde(default)]
    pub runs: Map<String, String>,
}
#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Release {
    pub units: Map<String, Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehearsal: Option<Rehearsal>,
}
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Rehearsal {
    pub run: String,
    pub deploy_build: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    #[serde(flatten)]
    pub release: Release,
    pub landed: Map<String, Map<String, Vec<String>>>,
    pub wanted: Map<String, String>,
    pub builds: Map<String, Artifact>,
    pub runs: Map<String, String>,
    pub verdicts: Map<String, String>,
    pub retries: Map<String, String>,
    pub up: Map<String, Map<String, Value>>,
    pub drains: Map<String, Map<u64, Value>>,
    pub asks: Map<String, Roll>,
    pub seen: Set<String>,
    pub flight: Option<Flight>,
    pub blocked: Option<String>,
    pub seq: u64,
    pub tick_time: String,
    pub tick: String,
    pub last_round: String,
    pub requested: bool,
    pub main: String,
    pub health: crate::restart::FleetHealth,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct Artifact {
    pub unit: String,
    pub version: String,
    pub platform: String,
    pub without: Vec<String>,
    pub passed: bool,
    pub evidence: String,
    pub seq: u64,
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Roll {
    pub unit: String,
    pub version: String,
    pub prior: Option<String>,
    pub signed: Option<SignedOrder>,
    pub force: Option<String>,
    #[serde(default)]
    pub builds: Map<String, String>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Flight {
    pub signed: SignedOrder,
    pub prior_build: String,
    pub platform: String,
    pub without: Vec<String>,
    pub force: Option<String>,
    pub request: Option<String>,
}
impl Flight {
    pub fn op(&self) -> &Operation {
        &self.signed.order.operation
    }
    pub fn id(&self) -> &str {
        &self.signed.order.id
    }
}

pub fn platform(b: &Value) -> String {
    let arch = match string(&b["arch"]) {
        "aarch64" => "arm64",
        a => a,
    };
    format!("{}-{arch}", string(&b["platform"]))
}

impl Release {
    pub fn tester_set(&self) -> Result<Value> {
        let deploy = self.units.get("deploy").context("missing deploy")?;
        let recipe = deploy
            .builds
            .values()
            .next()
            .context("missing deploy build")?;
        let mut units = vec![];
        for (unit, entry) in &self.units {
            ensure!(
                entry.builds.keys().eq(deploy.builds.keys()),
                "unequal platform sets for {unit}"
            );
            let mut builds = vec![];
            for (key, build) in &entry.builds {
                let (os, arch) = key.split_once('-').context("invalid platform")?;
                let arch = if arch == "arm64" { "aarch64" } else { arch };
                builds.push(json!({"platform":os,"arch":arch,"build":build}));
            }
            units.push(json!({"unit":unit,"version":entry.version,"builds":builds}));
        }
        Ok(json!({"units":units,"deploy":recipe}))
    }
}

impl Plan {
    pub async fn load(h: &dyn Hub) -> Result<(Self, Revision)> {
        match h.doc_get(SET).await? {
            Some(d) => Ok((serde_json::from_value(d.value)?, d.revision)),
            None => Ok((Self::default(), Revision(0))),
        }
    }
    pub async fn save(&self, h: &dyn Hub, rev: Revision) -> Result<Revision> {
        put(h, SET, serde_json::to_value(self)?, rev).await
    }

    pub fn ingest(&mut self, m: &Message, repo: &str) {
        let b = &m.body;
        let id = string(&b["id"]);
        self.seq = m.place.seq;
        match m.env.kind.as_str() {
            "evt.lander.landed"
                if m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo) =>
            {
                let head = string(&b["merge"]["resulting_main"]);
                self.main = head.into();
                for row in b["units"].as_array().into_iter().flatten() {
                    let unit = string(&row["unit"]);
                    if matches!(unit, "kit" | "contracts") {
                        continue;
                    }
                    self.landed.entry(unit.into()).or_default().insert(
                        head.into(),
                        serde_json::from_value(row["platforms"].clone()).unwrap(),
                    );
                    self.wanted.insert(unit.into(), head.into());
                }
            }
            "evt.builder.built"
                if b["repo"] == repo && b["purpose"] == "artifact" && b["version"] == b["head"] =>
            {
                self.retries.remove(id);
                self.builds.insert(
                    id.into(),
                    Artifact {
                        unit: string(&b["unit"]).into(),
                        version: string(&b["version"]).into(),
                        platform: platform(b),
                        without: b["without"]
                            .as_str()
                            .map(String::from)
                            .into_iter()
                            .collect(),
                        passed: b["status"] == "pass",
                        evidence: build_key(b),
                        seq: self.seq,
                    },
                );
            }
            "evt.tester.verdict" if b["repo"] == repo => {
                self.retries.remove(id);
                if b["purpose"] == "artifact" && b["kind"] == "release" {
                    self.runs.insert(string(&b["build"]).into(), id.into());
                }
                if b["kind"] == "rehearsal" || b["purpose"] == "artifact" {
                    self.verdicts.insert(id.into(), verdict_key(b, &b["word"]));
                }
            }
            "evt.builder.not_run" if b["purpose"] == "artifact" && b["repo"] == repo => {
                self.retries.insert(id.into(), "builder".into());
            }
            "evt.tester.not_run"
                if b["repo"] == repo
                    && (b["purpose"] == "artifact"
                        || self.release.rehearsal.as_ref().is_some_and(|r| r.run == id)) =>
            {
                self.retries.insert(id.into(), "tester".into());
            }
            "evt.bridge.drain" => {
                self.drains
                    .entry(string(&b["host"]).into())
                    .or_default()
                    .entry(b["hold"].as_u64().unwrap())
                    .or_insert_with(|| b.clone());
            }
            "evt.scheduler.tick" => {
                self.tick = m.env.id.clone();
                self.tick_time = m.env.time.format("%Y%m%d-%H%M%S").to_string();
            }
            k if k.ends_with(".up") => {
                if let Some(host) = b["host"].as_str() {
                    let mut up = b.clone();
                    up["seq"] = self.seq.into();
                    self.up
                        .entry(host.into())
                        .or_default()
                        .insert(k.split('.').nth(1).unwrap().into(), up);
                }
            }
            _ => {}
        }
    }

    pub fn artifact(
        &self,
        unit: &str,
        version: &str,
        platform: &str,
        explicit: Option<&String>,
    ) -> Result<(&str, &Artifact)> {
        let (id, a) = self
            .builds
            .iter()
            .filter(|(id, a)| {
                a.unit == unit
                    && a.version == version
                    && a.platform == platform
                    && explicit.map_or(a.without.is_empty(), |wanted| *id == wanted)
            })
            .max_by_key(|(_, a)| a.seq)
            .with_context(|| format!("waiting for artifact {unit} {version} {platform}"))?;
        ensure!(a.passed, "artifact {id} failed");
        Ok((id, a))
    }

    // Do not publish a partial update of a landing or a set with unequal platforms.
    pub fn candidate(&self) -> Result<Release> {
        let mut candidate = self.release.clone();
        for (unit, version) in &self.wanted {
            let mut e = Entry {
                version: version.clone(),
                commit: Some(version.clone()),
                ..Default::default()
            };
            for platform in &self.landed[unit][version] {
                let (id, _) = self.artifact(unit, version, platform, None)?;
                let run = self
                    .runs
                    .get(id)
                    .with_context(|| format!("waiting for release tests of {id}"))?;
                e.builds.insert(platform.clone(), id.into());
                e.runs.insert(platform.clone(), run.clone());
            }
            candidate.units.insert(unit.clone(), e);
        }
        candidate.tester_set()?;
        if self.release.units != candidate.units {
            candidate.rehearsal = None;
        }
        Ok(candidate)
    }
}

pub struct Proof<'a> {
    pub hub: &'a dyn Hub,
    pub schemas: &'a Schemas,
    pub repo: &'a str,
}

impl Proof<'_> {
    // Restatements carry no independent proof. Follow them back to their
    // maker, even when the work there was for the gate rather than deploy.
    async fn work(&self, kind: &str, id: &str) -> Result<Value> {
        let (prefix, schema) = if kind == "builder" {
            ("doc.builder.build", "doc.builder.build.v2")
        } else {
            ("doc.tester.run", "doc.tester.run.v1")
        };
        let mut current = id.to_owned();
        let mut first: Option<Value> = None;
        let mut seen = Set::new();
        loop {
            ensure!(seen.insert(current.clone()), "cyclic reuse at {current}");
            let d = self
                .schemas
                .doc(self.hub, &format!("{prefix}.{current}"), schema)
                .await?
                .value;
            ensure!(
                d["id"] == current && d["repo"] == self.repo,
                "wrong work for {current}"
            );
            if d.get("replaced").is_some_and(|r| !r.is_null()) {
                return Err(Replaced {
                    kind: kind.into(),
                    id: current,
                }
                .into());
            }
            ensure!(d["status"] == "pass", "{kind} {current} did not pass");
            if let Some(initial) = &first {
                ensure!(
                    ["unit", "recipe_rev", "without", "full", "kind"]
                        .iter()
                        .all(|k| d[*k] == initial[*k])
                        && platform(&d) == platform(initial)
                        && d["dirty"] != true,
                    "different work at {current}"
                );
            } else {
                first = Some(d.clone());
            }
            if let Some(from) = d["reused"]["from"].as_str() {
                current = from.into();
            } else {
                break;
            }
        }
        Ok(first.unwrap())
    }

    pub async fn build(
        &self,
        op: &Operation,
        platform_key: &str,
        without: &[String],
    ) -> Result<Value> {
        let d = self.work("builder", &op.build).await?;
        ensure!(
            d["purpose"] == "artifact"
                && d["unit"] == op.unit
                && d["version"] == op.version
                && d["head"] == op.version
                && d["base_sha"] == op.version
                && platform(&d) == platform_key
                && d["dirty"] != true
                && d["without"]
                    .as_str()
                    .into_iter()
                    .eq(without.iter().map(String::as_str)),
            "wrong artifact {}",
            op.build
        );
        Ok(d)
    }

    pub async fn check(&self, p: &Plan, rehearsed: bool) -> Result<()> {
        let set = p.release.tester_set()?;
        for (name, entry) in &p.release.units {
            for (key, id) in &entry.builds {
                let op = Operation {
                    unit: name.clone(),
                    host: String::new(),
                    version: entry.version.clone(),
                    prior: String::new(),
                    build: id.clone(),
                };
                let build = self.build(&op, key, &[]).await?;
                ensure!(
                    p.builds
                        .get(id)
                        .is_some_and(|a| a.evidence == build_key(&build)),
                    "changed build {id}"
                );
                let run = entry.runs.get(key).context("missing release tests")?;
                let d = self.verdict(p, run).await?;
                ensure!(
                    d["build"] == *id
                        && d["kind"] == "release"
                        && d["purpose"] == "artifact"
                        && d["unit"] == *name
                        && d["head"] == build["head"]
                        && d["base_sha"] == build["base_sha"]
                        && d["full"] == true
                        && platform(&d) == *key,
                    "wrong release tests {run}"
                );
            }
        }
        if rehearsed {
            let r = p.release.rehearsal.as_ref().context("missing rehearsal")?;
            let d = self.verdict(p, &r.run).await?;
            ensure!(
                d["kind"] == "rehearsal"
                    && d["set"] == set
                    && set["deploy"] == r.deploy_build
                    && d["reused"].is_null()
                    && d["asked"]["request"]["body"]["set"] == set
                    && d["asked"]["request"]["body"]["id"] == r.run
                    && d["asked"]["request"]["env"]["sender"] == "deploy",
                "wrong rehearsal {}",
                r.run
            );
        }
        Ok(())
    }

    async fn verdict(&self, p: &Plan, id: &str) -> Result<Value> {
        let v = p
            .verdicts
            .get(id)
            .with_context(|| format!("waiting for verdict {id}"))?;
        let d = self.work("tester", id).await?;
        ensure!(
            *v == verdict_key(&d, &d["status"]),
            "failed or mismatched verdict {id}"
        );
        Ok(d)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{kind} work {id} replaced")]
pub struct Replaced {
    pub kind: String,
    pub id: String,
}

fn verdict_key(d: &Value, word: &Value) -> String {
    digest((
        word,
        &d["status"],
        &d["kind"],
        &d["set"],
        &d["build"],
        &d["recipe_rev"],
        &d["purpose"],
        &d["unit"],
        &d["head"],
        &d["base_sha"],
        &d["reused"],
        &d["full"],
        platform(d),
    ))
}

fn build_key(b: &Value) -> String {
    digest((&b["recipe_rev"], &b["reused"], &b["steps"], &b["without"]))
}

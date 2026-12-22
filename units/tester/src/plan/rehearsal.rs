//! Rehearsals are retired (#2636), and a valid request still says so in its
//! run. A set that no verdict could state is refused before it is queued.
use super::*;
use std::collections::BTreeMap;

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

pub(super) async fn check(h: &dyn Hub, lane: &Lane, set: &Value) -> Result<()> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut units: BTreeMap<String, BTreeMap<(String, String), String>> = BTreeMap::new();
    let mut named = Vec::new();
    for u in list(&set["units"]) {
        let unit = field(&u, "unit")?;
        let mut builds = BTreeMap::new();
        for b in list(&u["builds"]) {
            let on = (text(&b, "platform").into(), text(&b, "arch").into());
            let id = field(&b, "build")?.to_owned();
            named.push((unit.to_owned(), text(&u, "version").to_owned(), b));
            ensure!(
                builds.insert(on, id).is_none(),
                "set: unit {unit} has two builds for one platform"
            );
        }
        ensure!(!builds.is_empty(), "set: unit {unit} has no build");
        ensure!(
            units.insert(unit.into(), builds).is_none(),
            "set: unit {unit} is named twice"
        );
    }
    ensure!(!units.is_empty(), "set: no unit");
    let all: BTreeSet<_> = units.values().flat_map(|b| b.keys()).collect();
    for (unit, builds) in &units {
        if let Some((platform, arch)) = all.iter().find(|on| !builds.contains_key(**on)) {
            anyhow::bail!("set: unit {unit} has no build for {platform} {arch}");
        }
    }
    let recipe = field(set, "deploy")?;
    ensure!(
        units
            .get("deploy")
            .is_some_and(|b| b.values().any(|id| id == recipe)),
        "set: the recipe is not from a build of deploy"
    );
    for (unit, version, b) in named {
        let id = field(&b, "build")?;
        let record = lane.build(h, id).await?;
        ensure!(
            record["unit"] == unit
                && record["version"] == version
                && record["platform"] == b["platform"]
                && record["arch"] == b["arch"],
            "set: build {id} is not of {unit} at its version and platform"
        );
    }
    Ok(())
}

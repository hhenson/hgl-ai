//! Verify the reviewed plan against Git's modes and object IDs. For kit
//! and contracts the two recipes run from the kit package.
use super::*;

pub(super) fn check(
    src: &impl Source,
    train: &Train,
    gate: &[Pass],
    unit: &str,
    dir: &str,
    recipes: [&Recipe; 2],
) -> Result<()> {
    let plan = src.files_below(&train.base, dir)?;
    ensure!(
        ["recipe.toml", "tests.toml"]
            .iter()
            .all(|name| plan.contains_key(*name))
            && plan
                .values()
                .all(|(mode, _)| matches!(mode.as_str(), "100644" | "100755")),
        "invalid reviewed plan files"
    );
    let area = matches!(unit, "kit" | "contracts");
    let package = if area {
        "kit/".into()
    } else {
        format!("units/{unit}/")
    };
    let own = src.files_below(&train.tip, &package)?;
    if area {
        ensure!(plan.len() == 2, "unexpected area plan file");
    } else {
        let text = src.file(&train.base, &format!("{dir}unit.toml"))?;
        let manifest: Value = toml::from_str(&text)
            .ok()
            .context("invalid reviewed manifest")?;
        let platforms = manifest["platforms"]
            .as_array()
            .context("missing reviewed platforms")?;
        ensure!(
            plan.contains_key("unit.toml")
                && manifest["name"] == unit
                && platforms.iter().all(Value::is_string)
                && gate
                    .iter()
                    .filter(|p| p.unit == unit)
                    .all(|p| platforms.iter().any(|v| *v == p.platform)),
            "wrong reviewed unit or platform"
        );
        ensure!(
            plan.iter().all(|(name, file)| own.get(name) == Some(file)),
            "new unit differs from its reviewed plan"
        );
        for name in own.keys() {
            if name == "rehearsal.toml"
                || name.starts_with("scripts/")
                || name.starts_with("rehearsal/")
            {
                ensure!(plan.contains_key(name), "unreviewed packaging file");
            }
        }
    }

    // Match Builder's command word and cwd rules for every platform,
    // without interpreting a command or checking out either tree.
    for step in recipes.into_iter().flat_map(|r| &r.step) {
        let commands = step.run.as_str().into_iter().chain(
            step.run
                .as_object()
                .into_iter()
                .flat_map(|m| m.values().filter_map(Value::as_str)),
        );
        for command in commands {
            for word in
                command.split(|c: char| !(c.is_ascii_alphanumeric() || "_-./+@%".contains(c)))
            {
                let mut parts = Vec::new();
                for part in step.cwd.split('/').chain(word.split('/')) {
                    match part {
                        "" | "." => {}
                        ".." => {
                            parts.pop();
                        }
                        part => parts.push(part),
                    }
                }
                let path = parts.join("/");
                ensure!(
                    !own.contains_key(&path) || plan.contains_key(&path),
                    "gate command names an unreviewed file"
                );
            }
        }
    }
    Ok(())
}

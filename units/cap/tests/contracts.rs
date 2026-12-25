//! Validate the declared command and its fixtures independently of the OS.
use hgl_ai_kit::testing::player::{Contracts, UnitToml};

mod inputs;

#[test]
fn cap_contract() {
    let inputs = inputs::Inputs::new();
    let unit = UnitToml::load(&inputs.unit_toml()).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v1", "cmd.cap.run.v2"]);
    assert_eq!(unit.commands, ["cap"]);
    assert!(unit.consumes.is_empty());
    let mut contracts = Contracts::open(&[inputs.contracts()]).unwrap();
    for id in unit.provides {
        let (ok, bad) = contracts.examples(&id).unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for example in ok {
            let errors = contracts.check(&id, &example.value);
            assert!(errors.is_empty(), "{:?}: {errors:?}", example.file);
        }
        for example in bad {
            assert!(
                !contracts.check(&id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
        }
    }
}

/// The steps of a `tests.toml`, each a list of (key, value) with the spacing around `=`
/// dropped. The unit has no TOML parser; anything but a `key = value` line, a comment,
/// a blank line or `[[step]]` is refused, so a selector cannot hide in another form.
fn steps(text: &str) -> Result<Vec<Vec<(String, String)>>, String> {
    let mut steps: Vec<Vec<(String, String)>> = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[step]]" {
            steps.push(Vec::new());
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("not a key = value line: {line}"))?;
        let (key, value) = (key.trim().trim_matches('"'), value.trim());
        match steps.last_mut() {
            Some(step) => step.push((key.to_owned(), value.to_owned())),
            None if matches!(key, "repo" | "unit") => {}
            None => return Err(format!("unexpected top-level key {key}")),
        }
    }
    Ok(steps)
}

/// Each step's name, command and needs, in order, and no other key than the parser and
/// time. A platform, architecture or any other selector would leave a platform out.
fn check(text: &str) -> Result<(), String> {
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    // The two library filters select every case once. The harness of the `hgl-ai`
    // program has no case.
    let expected = [
        ("unit", "tests/hgl_ai_cap --skip integration::", None),
        ("contracts", "tests/contracts", Some(r#"["step:unit"]"#)),
        (
            "integration-library",
            "tests/hgl_ai_cap integration::",
            Some(r#"["step:contracts"]"#),
        ),
        ("cap", "tests/cap", Some(r#"["step:contracts"]"#)),
        (
            "integration",
            "tests/integration",
            Some(r#"["step:contracts"]"#),
        ),
    ];
    let steps = steps(text)?;
    if steps.len() != expected.len() {
        return Err(format!("{} steps", steps.len()));
    }
    for (step, (name, run, needs)) in steps.iter().zip(expected) {
        let get = |key: &str| {
            let mut values = step.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
            let value = values.next();
            match values.next() {
                Some(_) => Err(format!("{name}: {key} twice")),
                None => Ok(value.map(String::as_str)),
            }
        };
        let quoted = |s: &str| format!("{s:?}");
        if get("name")? != Some(&quoted(name)) || get("run")? != Some(&quoted(run)) {
            return Err(format!("{name}: name or run differs"));
        }
        if get("needs")? != needs || get("parser")? != Some(r#""cargo""#) {
            return Err(format!("{name}: needs or parser differs"));
        }
        if let Some((key, _)) = step
            .iter()
            .find(|(k, _)| !matches!(k.as_str(), "name" | "run" | "needs" | "parser" | "time"))
        {
            return Err(format!("{name}: unexpected key {key}"));
        }
    }
    Ok(())
}

#[test]
fn release_tests_run_each_program_after_its_tier() {
    let text = include_str!("../tests.toml");
    assert_eq!(check(text), Ok(()));
    // Any selector on any step, however it is spaced or quoted, is refused, as are a
    // step that changes its command, a dropped step and a line the check cannot read.
    let last = "needs = [\"step:contracts\"]\ntime = \"20m\"\n";
    assert!(text.ends_with(last));
    let base = &text[..text.len() - last.len()];
    for extra in [
        "platforms = [\"linux\"]",
        "platforms=[\"linux\"]",
        "  arch   =   [\"x86_64\"]",
        "\"os\" = [\"macos\"]",
        "platforms = [",
        "[step.env]",
    ] {
        let mutated = format!("{base}{extra}\n{last}");
        assert!(check(&mutated).is_err(), "{extra}");
        let first = text.replacen("time = \"10m\"", &format!("time = \"10m\"\n{extra}"), 1);
        assert!(check(&first).is_err(), "first step: {extra}");
    }
    let format = text.replacen("tests/contracts\"", "tests/contracts --format=json\"", 1);
    assert!(check(&format).is_err());
    let dropped = &text[..text.rfind("[[step]]").unwrap()];
    assert!(check(dropped).is_err());
}

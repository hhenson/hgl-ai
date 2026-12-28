//! Select only integration targets that Cargo reports and the log shows failing.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

pub(super) const MODE: &str = "HGL_AI_RETRY_CARGO_TESTS";
pub(super) const TARGETS: &str = "HGL_AI_RETRY_CARGO_TARGETS";

fn name(s: &str) -> Option<&str> {
    (!s.is_empty()
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some(s)
}

fn binary(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

pub(super) fn targets(log: &[u8]) -> Option<String> {
    let log = std::str::from_utf8(log).ok()?.strip_suffix('\n')?;
    let mut artifacts = BTreeMap::new();
    let mut current = None;
    let mut failures = BTreeSet::new();
    let mut reported = BTreeSet::new();
    let mut count = None;
    let mut built = false;
    for line in log.lines() {
        if line.starts_with('{') {
            let v: Value = serde_json::from_str(line).ok()?;
            match v["reason"].as_str() {
                Some("build-finished") => built = v["success"].as_bool()?,
                Some("compiler-artifact")
                    if v["target"]["kind"][0] == "test" && v["executable"].is_string() =>
                {
                    let id = v["package_id"].as_str()?;
                    let (source, suffix) = id.rsplit_once('#')?;
                    let pkg = suffix
                        .split_once('@')
                        .map_or_else(|| source.rsplit('/').next().unwrap_or(""), |(pkg, _)| pkg);
                    let target = v["target"]["name"].as_str()?;
                    let key = (name(pkg)?.to_owned(), name(target)?.to_owned());
                    let exe = binary(v["executable"].as_str()?).to_owned();
                    if let Some(old) = artifacts.insert(exe, key.clone())
                        && old != key
                    {
                        return None;
                    }
                }
                _ => {}
            }
        } else if let Some(run) = line.trim_start().strip_prefix("Running ") {
            current = run
                .rsplit_once(" (")
                .and_then(|(_, path)| path.strip_suffix(')'))
                .and_then(|path| artifacts.get(binary(path)).cloned());
        } else if line.trim_start().starts_with("Doc-tests ") {
            current = None;
        } else if line.starts_with("test result: FAILED.") {
            if !failures.insert(current.take()?) {
                return None;
            }
        } else if let Some(summary) = line.strip_prefix("error: ") {
            if let Some(n) = summary.strip_suffix(" targets failed:") {
                if count.replace(n.parse::<usize>().ok()?).is_some() {
                    return None;
                }
            } else if let Some(target) = summary.strip_prefix("test failed, to rerun pass ") {
                add_report(&mut reported, target)?;
            } else {
                return None;
            }
        } else if count.is_some() {
            let target = line.trim().strip_prefix("- ").unwrap_or(line.trim());
            add_report(&mut reported, target)?;
        }
    }
    if !built
        || failures.is_empty()
        || failures != reported
        || count.is_some_and(|n| n != reported.len())
    {
        return None;
    }
    let selection = failures
        .into_iter()
        .map(|(pkg, test)| format!("{pkg}:{test}"))
        .collect::<Vec<_>>()
        .join(" ");
    (selection.len() <= 2048).then_some(selection)
}

fn add_report(reported: &mut BTreeSet<(String, String)>, target: &str) -> Option<()> {
    let (pkg, test) = target
        .strip_prefix("`-p ")?
        .strip_suffix('`')?
        .split_once(" --test ")?;
    reported
        .insert((name(pkg)?.into(), name(test)?.into()))
        .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pkg: &str, target: &str) -> String {
        format!(
            concat!(
                "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///work#{}@1.0.0\",",
                "\"target\":{{\"kind\":[\"test\"],\"name\":\"{}\"}},\"executable\":\"target/{}\"}}\n",
                "{{\"reason\":\"build-finished\",\"success\":true}}\n",
                "Running tests/demo.rs (target/{})\ntest result: FAILED.\n"
            ),
            pkg, target, target, target
        )
    }

    #[test]
    fn selects_only_reported_failed_programs() {
        let one = run("demo", "lists");
        let report = "error: test failed, to rerun pass `-p demo --test lists`\n";
        assert_eq!(
            targets(format!("{one}{report}").as_bytes()).as_deref(),
            Some("demo:lists")
        );

        let two = run("other", "smoke");
        let report =
            "error: 2 targets failed:\n    `-p demo --test lists`\n    `-p other --test smoke`\n";
        assert_eq!(
            targets(format!("{one}{two}{report}").as_bytes()).as_deref(),
            Some("demo:lists other:smoke")
        );
        assert_eq!(
            targets(
                format!(
                    "{one}{two}{}",
                    report.lines().take(2).collect::<Vec<_>>().join("\n") + "\n"
                )
                .as_bytes()
            ),
            None
        );
    }

    #[test]
    fn rejects_unobserved_or_unsafe_targets() {
        let log = run("demo", "lists");
        for report in [
            "error: test failed, to rerun pass `-p demo --test other`\n",
            "error: test failed, to rerun pass `-p demo --test lists;pwd`\n",
            "error: test failed, to rerun pass `--doc`\n",
        ] {
            assert_eq!(targets(format!("{log}{report}").as_bytes()), None);
        }
    }
}

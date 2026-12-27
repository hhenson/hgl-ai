//! Static policy for hosted release publication (FORGE-12, hgl-ai#6116).

use anyhow::Result;
use serde_yaml_ng::Value;

use crate::{
    finding::{Finding, Report},
    source::Source,
};

const FILE: &str = ".github/workflows/release.yml";
const RULE: &str = "release-workflow";
const VERIFY: &str = "bash ci/verify-release.sh";
const PUBLISH: &str = "bash ci/publish-release.sh";
const MANIFEST: &str = "${{ needs.verify.outputs.manifest }}";
const PUBLISH_IF: &str = "!cancelled() && github.ref_type == 'tag' && needs.verify.result == 'success' && needs.plan.outputs.published != 'true'";

pub(crate) fn check(head: &dyn Source, paths: &[String], report: &mut Report) -> Result<()> {
    if !paths.iter().any(|path| path == FILE) {
        return Ok(());
    }
    let text = head.read(FILE)?.unwrap_or_default();
    match serde_yaml_ng::from_str(&text) {
        Ok(workflow) => {
            for message in violations(&workflow) {
                report.push(Finding::new(RULE, FILE, message));
            }
        }
        Err(err) => {
            let message = format!("cannot read workflow: {err}");
            report.push(Finding::new(RULE, FILE, message));
        }
    }

    for path in paths.iter().filter(|path| {
        (path.starts_with(".github/workflows/") || path.starts_with("ci/"))
            && path.as_str() != "ci/test-release.sh"
    }) {
        if let Some(text) = head.read(path)? {
            for (line, content) in text.lines().enumerate() {
                if content.contains("TAP_TOKEN") {
                    let finding = Finding::new(RULE, path.as_str(), "use the scoped tap app token");
                    report.push(finding.at(line + 1));
                }
            }
        }
    }
    Ok(())
}

fn violations(workflow: &Value) -> Vec<&'static str> {
    let mut errors = Vec::new();
    let concurrency = &workflow["concurrency"];
    if concurrency["group"].as_str() != Some("release-${{ github.ref }}")
        || concurrency["cancel-in-progress"].as_bool() != Some(false)
    {
        errors.push("serialize releases by full ref without cancelling the active run");
    }

    let jobs = &workflow["jobs"];
    let Some(job_map) = jobs.as_mapping() else {
        errors.push("release workflow must declare its jobs");
        return errors;
    };
    for (permission, message) in [
        ("id-token", "grant id-token write only to the build job"),
        (
            "attestations",
            "grant attestations write only to the build job",
        ),
    ] {
        let write = |permissions: &Value| {
            permissions.as_str() == Some("write-all")
                || permissions[permission].as_str() == Some("write")
        };
        if write(&workflow["permissions"])
            || job_map
                .iter()
                .any(|(name, job)| name.as_str() != Some("build") && write(&job["permissions"]))
            || jobs["build"]["permissions"][permission].as_str() != Some("write")
        {
            errors.push(message);
        }
    }

    let steps = || {
        job_map.iter().flat_map(|(name, job)| {
            job["steps"]
                .as_sequence()
                .into_iter()
                .flatten()
                .map(move |step| (name, step))
        })
    };
    let attest: Vec<_> = steps()
        .filter(|(_, step)| {
            step["uses"]
                .as_str()
                .and_then(|action| action.split_once('@'))
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("actions/attest"))
        })
        .collect();
    if !matches!(attest.as_slice(), [(name, _)] if name.as_str() == Some("build")) {
        errors.push("attest the archives once in the build job");
    }

    let verify: Vec<_> = steps()
        .filter(|(_, step)| step["run"].as_str().map(str::trim) == Some(VERIFY))
        .collect();
    if !matches!(verify.as_slice(), [(name, step)] if name.as_str() == Some("verify")
        && step["id"].as_str() == Some("provenance") && required(step))
        || jobs["verify"]["outputs"]["manifest"].as_str()
            != Some("${{ steps.provenance.outputs.manifest }}")
        || !no_continue_on_error(&jobs["verify"])
    {
        errors.push("verify the archives in the verify job and expose the resulting manifest");
    }

    let release = &jobs["release"];
    let needs_verify = release["needs"]
        .as_sequence()
        .is_some_and(|needs| needs.iter().any(|need| need.as_str() == Some("verify")));
    let guard = release["if"].as_str().unwrap_or_default().trim();
    let guard = guard
        .strip_prefix("${{")
        .and_then(|s| s.strip_suffix("}}"))
        .unwrap_or(guard);
    let publish: Vec<_> = steps()
        .filter(|(_, step)| step["run"].as_str().map(str::trim) == Some(PUBLISH))
        .collect();
    if !needs_verify
        || !guard.split_whitespace().eq(PUBLISH_IF.split_whitespace())
        || !matches!(publish.as_slice(), [(name, step)] if name.as_str() == Some("release")
            && step["env"]["VERIFIED_MANIFEST"].as_str() == Some(MANIFEST))
    {
        errors.push("publish tags only after verification succeeds and pass its manifest");
    }

    errors
}

fn required(step: &Value) -> bool {
    step["if"].is_null() && no_continue_on_error(step)
}

fn no_continue_on_error(value: &Value) -> bool {
    let setting = &value["continue-on-error"];
    setting.is_null() || setting.as_bool() == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    const WORKFLOW: &str = r#"
concurrency:
  group: release-${{ github.ref }}
  cancel-in-progress: false
permissions: {contents: read}
jobs:
  build:
    permissions: {id-token: write, attestations: write}
    steps:
      - uses: actions/attest@revision
  verify:
    outputs: {manifest: "${{ steps.provenance.outputs.manifest }}"}
    steps:
      - id: provenance
        run: bash ci/verify-release.sh
  release:
    needs: [verify]
    if: >-
      !cancelled() && github.ref_type == 'tag' && needs.verify.result == 'success' &&
      needs.plan.outputs.published != 'true'
    steps:
      - env: {VERIFIED_MANIFEST: "${{ needs.verify.outputs.manifest }}"}
        run: bash ci/publish-release.sh
"#;

    #[test]
    fn accepts_workflow_with_scoped_signing_and_verified_publication() {
        let workflow = serde_yaml_ng::from_str(WORKFLOW).unwrap();
        assert!(violations(&workflow).is_empty());
    }

    #[test]
    fn reports_release_policy_regressions() {
        for (old, new, expected) in [
            (
                "cancel-in-progress: false",
                "cancel-in-progress: true",
                "serialize releases",
            ),
            (
                "permissions: {contents: read}",
                "permissions: write-all",
                "grant id-token",
            ),
            (
                "actions/attest@revision",
                "actions/checkout@revision",
                "attest the archives",
            ),
            (
                "id: provenance",
                "id: provenance\n        continue-on-error: true",
                "verify the archives",
            ),
            ("needs: [verify]", "needs: [build]", "publish tags only"),
            (
                "needs.verify.result == 'success'",
                "always()",
                "publish tags only",
            ),
            (
                "needs.verify.outputs.manifest",
                "needs.build.outputs.manifest",
                "publish tags only",
            ),
        ] {
            let workflow = serde_yaml_ng::from_str(&WORKFLOW.replace(old, new)).unwrap();
            let findings = violations(&workflow);
            assert!(
                findings.iter().any(|message| message.starts_with(expected)),
                "{findings:?}"
            );
        }
    }

    #[test]
    fn reports_legacy_tap_token_in_workflow_scripts() {
        let tree = Mem::new([(FILE, WORKFLOW), ("ci/release-tap.sh", "$TAP_TOKEN")]);
        let mut report = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut report).unwrap();
        assert_eq!(report.findings().len(), 1);
        assert_eq!(report.findings()[0].file, "ci/release-tap.sh");
    }
}

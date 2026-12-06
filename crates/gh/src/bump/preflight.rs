//! Release preflight (hgl-ai#1198): every repository variable and secret the tag
//! workflows read must exist before a tag is pushed. `gh bump` refuses at the
//! release commit; doctor checks at main on the release host. This module holds
//! the pure parts; the GitHub reads live with the runner ([`crate::exec::actions`])
//! and the checks run in [`super::publish`]. Each missing name is reported with
//! the owner step that provides it, kept in one checklist
//! (docs/install.md#tap-app-checklist).

use std::collections::BTreeSet;

use regex::Regex;

use crate::{Result, invalid};

/// A repository variable or secret a tag workflow reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Requirement {
    pub(crate) kind: &'static str,
    pub(crate) name: String,
}

/// The `${{ vars.NAME }}` and `${{ secrets.NAME }}` references in a workflow file,
/// deduplicated. `secrets.GITHUB_TOKEN` is provided by GitHub itself, never by an
/// owner step, and is left out. `github.*` contexts and step outputs are not
/// repository variables or secrets either.
pub(crate) fn requirements(workflow: &str) -> Vec<Requirement> {
    let expression = Regex::new(r#"\$\{\{\s*(vars|secrets)\s*\.\s*([A-Za-z0-9_]+)"#)
        .expect("static workflow expression pattern");
    let mut found = Vec::new();
    for capture in expression.captures_iter(workflow) {
        let kind = if &capture[1] == "vars" {
            "variable"
        } else {
            "secret"
        };
        if kind == "secret" && &capture[2] == "GITHUB_TOKEN" {
            continue;
        }
        let requirement = Requirement {
            kind,
            name: capture[2].to_owned(),
        };
        if !found.contains(&requirement) {
            found.push(requirement);
        }
    }
    found
}

/// The owner steps for the tag workflows' variables and secrets
/// (docs/install.md#tap-app-checklist).
const OWNER_STEPS: &[(&str, &str, &str)] = &[
    (
        "variable",
        "TAP_APP_ID",
        "create and install the tap App, then set the TAP_APP_ID repository variable to its App id",
    ),
    (
        "secret",
        "TAP_APP_PRIVATE_KEY",
        "create and install the tap App, then set the TAP_APP_PRIVATE_KEY repository secret to its private key",
    ),
];

fn owner_step(kind: &str, name: &str) -> String {
    OWNER_STEPS
        .iter()
        .find(|(k, n, _)| *k == kind && *n == name)
        .map(|(_, _, step)| *step)
        .unwrap_or("set the repository variable or secret")
        .to_owned()
}

/// Refuse while any of `required` is missing from the repository's variable and
/// secret names, naming each missing one and the owner step that provides it.
pub(crate) fn missing(
    required: &[Requirement],
    variables: &BTreeSet<String>,
    secrets: &BTreeSet<String>,
) -> Result<()> {
    let missing: Vec<&Requirement> = required
        .iter()
        .filter(|requirement| match requirement.kind {
            "variable" => !variables.contains(&requirement.name),
            _ => !secrets.contains(&requirement.name),
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let listed = missing
        .iter()
        .map(|requirement| {
            format!(
                "{} {}: {}",
                requirement.kind,
                requirement.name,
                owner_step(requirement.kind, &requirement.name)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(invalid(format!(
        "release workflow variables and secrets are missing; set them before tagging \
         (docs/install.md#tap-app-checklist): {listed}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_scans_only_vars_and_secrets_references() {
        let text = "name: Ship\non: push\njobs:\n  ship:\n    env:\n      A: ${{ vars.APP_ID }}\n      B: ${{ vars. APP_ID }}\n      C: ${{ secrets.PRIVATE_KEY }}\n      D: ${{ secrets.GITHUB_TOKEN }}\n      E: ${{ github.token }}\n      F: ${{ steps.mint.outputs.token }}\n";
        assert_eq!(
            requirements(text),
            [
                Requirement {
                    kind: "variable",
                    name: "APP_ID".into(),
                },
                Requirement {
                    kind: "secret",
                    name: "PRIVATE_KEY".into(),
                },
            ]
        );
    }

    #[test]
    fn missing_names_each_one_and_its_owner_step() {
        let required = [
            Requirement {
                kind: "variable",
                name: "TAP_APP_ID".into(),
            },
            Requirement {
                kind: "secret",
                name: "TAP_APP_PRIVATE_KEY".into(),
            },
        ];
        let error = missing(
            &required,
            &BTreeSet::new(),
            &BTreeSet::from(["TAP_TOKEN".to_owned()]),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("variable TAP_APP_ID"), "{error}");
        assert!(error.contains("secret TAP_APP_PRIVATE_KEY"), "{error}");
        assert!(error.contains("tap App"), "{error}");
        assert!(error.contains("tap-app-checklist"), "{error}");
    }

    #[test]
    fn present_variables_and_secrets_pass() {
        let required = [Requirement {
            kind: "secret",
            name: "TAP_APP_PRIVATE_KEY".into(),
        }];
        missing(
            &required,
            &BTreeSet::new(),
            &BTreeSet::from(["TAP_APP_PRIVATE_KEY".to_owned()]),
        )
        .unwrap();
        missing(&[], &BTreeSet::new(), &BTreeSet::new()).unwrap();
    }
}

//! Release preflight (hgl-ai#1198): every repository variable and secret the tag
//! workflows read must exist before a tag is pushed. `gh bump` refuses at the
//! release commit; doctor checks at main on the release host. This module holds
//! the pure parts; the GitHub reads live with the runner ([`crate::exec::actions`])
//! and the checks run in [`super::publish`]. Each missing name is reported with
//! the owner step that provides it, kept in one checklist
//! (docs/install.md#tap-app-checklist).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_yaml_ng::Value;

use crate::{Result, invalid};

/// A repository variable or secret a tag workflow reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Requirement {
    pub(crate) kind: &'static str,
    pub(crate) name: String,
}

/// Scan YAML scalars so comments disappear but quoted hashes and block text survive.
pub(crate) fn requirements(workflow: &str) -> Result<Vec<Requirement>> {
    let document = serde_yaml_ng::from_str(workflow)
        .map_err(|_| invalid("could not parse release workflow YAML for preflight"))?;
    let mut found = Vec::new();
    collect(&document, Field::Workflow, &mut found);
    Ok(found)
}

/// Only job and step conditions implicitly evaluate bare expressions. An input
/// or environment variable named `if` is an ordinary template.
#[derive(Clone, Copy)]
enum Field {
    Workflow,
    Jobs,
    Job,
    Steps,
    Step,
    Condition,
    Other,
}

fn collect(value: &Value, field: Field, found: &mut Vec<Requirement>) {
    match value {
        Value::Mapping(map) => {
            for (key, value) in map {
                let child = match (field, key.as_str()) {
                    (Field::Workflow, Some("jobs")) => Field::Jobs,
                    (Field::Jobs, _) => Field::Job,
                    (Field::Job, Some("steps")) => Field::Steps,
                    (Field::Job | Field::Step, Some("if")) => Field::Condition,
                    _ => Field::Other,
                };
                collect(key, Field::Other, found);
                collect(value, child, found);
            }
        }
        Value::Sequence(items) => {
            let child = match field {
                Field::Steps => Field::Step,
                _ => Field::Other,
            };
            for item in items {
                collect(item, child, found);
            }
        }
        Value::Tagged(tag) => collect(&tag.value, field, found),
        Value::String(text) => {
            let mut rest = text.as_str();
            if matches!(field, Field::Condition) && !rest.contains("${{") {
                scan_expression(rest, found);
            }
            while let Some((_, expression)) = rest.split_once("${{") {
                rest = scan_expression(expression, found);
            }
        }
        _ => {}
    }
}

/// Scan one expression and return the text after its closing delimiter, if any.
fn scan_expression<'a>(expression: &'a str, found: &mut Vec<Requirement>) -> &'a str {
    // Only root context references capture. Consume literals and other names
    // whole so e.g. steps.secrets.TOKEN never counts as a secret.
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)
            '(?:[^']|'')*'                       # expression string
            | \}\}                               # end of expression
            | \.\s*[\w-]+                        # property of another context
            | (?i-u:(vars|secrets))\s*\.\s*([A-Za-z0-9_]+)
            | [\w-]+                             # other identifier
        ",
        )
        .expect("static workflow token pattern")
    });
    for capture in TOKEN.captures_iter(expression) {
        if &capture[0] == "}}" {
            return &expression[capture.get(0).unwrap().end()..];
        }
        let Some(context) = capture.get(1) else {
            continue;
        };
        let kind = if context.as_str().eq_ignore_ascii_case("vars") {
            "variable"
        } else {
            "secret"
        };
        let name = capture[2].to_ascii_uppercase();
        if kind == "secret" && name == "GITHUB_TOKEN" {
            continue;
        }
        let requirement = Requirement { kind, name };
        if !found.contains(&requirement) {
            found.push(requirement);
        }
    }
    ""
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
    let canonical = |names: &BTreeSet<String>| {
        names
            .iter()
            .map(|name| name.to_ascii_uppercase())
            .collect::<BTreeSet<_>>()
    };
    let variables = canonical(variables);
    let secrets = canonical(secrets);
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
        let text = r#"name: Ship
on: push
jobs:
  ship:
    env:
      # old input: ${{ secrets.TAP_TOKEN }}
      A: ${{ vars.APP_ID }}
      B: ${{ vars. APP_ID }}
      C: ${{ secrets.PRIVATE_KEY }} # ${{ vars.RETIRED }}
      D: ${{ secrets.GITHUB_TOKEN }}
      E: ${{ github.token }}
      F: ${{ steps.mint.outputs.token }}
"#;
        assert_eq!(
            requirements(text).unwrap(),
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
    fn only_job_and_step_if_fields_imply_expressions() {
        let found = requirements(
            r#"jobs:
  tap:
    if: "contains(Vars.channels, 'vars.LITERAL')"
    env:
      if: vars.ENV_TEXT
    steps:
      - if: ${{ vars.ENABLED }} && ${{ vars.OTHER }}
        with:
          if: vars.INPUT_TEXT
      - if: contains(steps.vars.outputs.text, vars.channels) # vars.COMMENT
        run: echo vars.SCRIPT
"#,
        )
        .unwrap();
        assert_eq!(
            found.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["CHANNELS", "ENABLED", "OTHER"]
        );
    }

    #[test]
    fn action_inputs_ignore_case_in_both_workflow_and_repository() {
        let found = requirements(
            r#"env:
  ID: ${{ VaRs.tap_app_id }}
  OTHER: ${{ VARS.TAP_APP_ID }}
  KEY: ${{ secrets.tap_app_private_key || SECRETS.TAP_APP_PRIVATE_KEY }}
  TOKEN: ${{ Secrets.github_token }}
"#,
        )
        .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "TAP_APP_ID");
        assert_eq!(found[1].name, "TAP_APP_PRIVATE_KEY");
        missing(
            &found,
            &BTreeSet::from(["tap_App_Id".into()]),
            &BTreeSet::from(["tap_app_private_key".into()]),
        )
        .unwrap();
    }

    #[test]
    fn nested_references_respect_yaml_and_expression_strings() {
        let text = r##"steps:
  - run: |
      echo "${{ format('it''s }} secrets.OLD {0}', vars.ID || secrets.KEY) }}"
      echo '${{ steps.secrets.OTHER }} ${{ myvars.OTHER }}'
    name: "# ${{ secrets.NAME }} ${{ vars.ID }} ${{ vars.LAST }}"
"##;
        let found = requirements(text).unwrap();
        assert_eq!(
            found
                .iter()
                .map(|r| (r.kind, r.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("variable", "ID"),
                ("secret", "KEY"),
                ("secret", "NAME"),
                ("variable", "LAST")
            ]
        );
    }

    #[test]
    fn unreadable_yaml_refuses_without_echoing_the_workflow() {
        let error = requirements("env: [private-data").unwrap_err().to_string();
        assert!(error.contains("workflow YAML"));
        assert!(!error.contains("private-data"));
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

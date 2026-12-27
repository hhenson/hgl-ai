//! Closing directives in the author's Ready text and the corresponding PR edit.
use super::{Cause, Held, Intent, Ready, Refusal, Result, Stop, To, retry, shown, unread};
use crate::{MAX_JSON, http::Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Keep the prior prefix as well as the desired one until the next edit.
/// A lost PATCH reply can leave either prefix on the forge.
#[derive(Serialize, Deserialize)]
pub(super) struct Edit {
    before: String,
    after: String,
}

pub(super) fn lines(text: &str, issue: u64) -> Option<Vec<String>> {
    let refs = format!("Refs #{issue}");
    let mut keep_open = false;
    let mut closes = Vec::new();
    let mut fence = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let first = trimmed.as_bytes().first().copied();
        if let Some(mark @ (b'`' | b'~')) = first {
            let len = trimmed.bytes().take_while(|&byte| byte == mark).count();
            if len >= 3 {
                if fence.is_none() {
                    fence = Some((mark, len));
                } else if fence.is_some_and(|(open, width)| {
                    open == mark && len >= width && trimmed.len() == len
                }) {
                    fence = None;
                }
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        if trimmed.strip_suffix('.').unwrap_or(trimmed) == refs
            && !line.starts_with(char::is_whitespace)
        {
            keep_open = true;
        }
        if let Some(target) = line.strip_prefix("Closes ").map(str::trim_end) {
            if target.split_whitespace().count() == 1 && target.contains('#') {
                closes.push(line.to_owned());
            }
        }
    }
    (keep_open || !closes.is_empty()).then_some(closes)
}

fn worker(cause: Cause, why: String) -> Stop {
    Stop::Refused(Refusal::new(cause, why).to(To::Worker))
}

impl Ready<'_> {
    pub(super) async fn closing_block(&self) -> Result<Option<String>> {
        let Some(lines) = &self.work.closing else {
            return Ok(None);
        };
        let api = self.api()?;
        for line in lines {
            let target = line.strip_prefix("Closes ").unwrap_or_default().trim_end();
            let number = target
                .strip_suffix('.')
                .unwrap_or(target)
                .strip_prefix('#')
                .filter(|n| n.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|&n| n > 0);
            let Some(number) = number else {
                return Err(worker(
                    Cause::Closed,
                    format!(
                        "{} must name an issue in this repository as Closes #N",
                        shown(line, self.quoted)
                    ),
                ));
            };
            if number == self.work.issue {
                // The Ready's normal live checks already verify its own issue.
                continue;
            }
            let issue = self
                .repo
                .get_opt(
                    "Ready closing issue",
                    &format!("{api}/issues/{number}"),
                    MAX_JSON,
                )
                .await
                .map_err(|_| unread("an issue the Ready closes"))?;
            let Some(issue) =
                issue.filter(|issue| issue["number"] == number && issue["pull_request"].is_null())
            else {
                return Err(worker(
                    Cause::Closed,
                    format!("#{number} is not an issue in {}", self.work.repo),
                ));
            };
            if issue["state"] != "open" {
                return Err(worker(
                    Cause::Closed,
                    format!("#{number} in {} is not open", self.work.repo),
                ));
            }
        }
        Ok(Some(if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", lines.join("\n"))
        }))
    }

    pub(super) async fn write_closing(
        &self,
        number: u64,
        body: &str,
        mut held: Option<&mut Held<'_>>,
    ) -> Result<()> {
        let path = format!("{}/pulls/{number}", self.api()?);
        let payload = json!({"body":body});
        if let Some(held) = held.as_deref_mut() {
            held.writing().await?;
        }
        let result = super::super::landings::write(
            self.repo,
            Method::Patch,
            &path,
            &payload,
            "the pull request description",
        )
        .await;
        if let Some(held) = held {
            held.written().await?;
        }
        result.map_err(retry)
    }
}

impl Intent {
    pub(super) fn edit_closing(
        &self,
        pull: &Value,
        desired: &str,
    ) -> Result<Option<(Edit, String)>> {
        let body = pull["body"]
            .as_str()
            .ok_or_else(|| unread("the pull request description"))?;
        let generated = format!("Closes #{}\n\n", self.issue);
        let legacy = format!("Refs #{}\n\n", self.issue);
        let marker = format!("<!-- forge-task-{}", self.marker);
        let missing = || {
            worker(
                Cause::Branch,
                "the pull request description no longer has its generated closing block and marker"
                    .into(),
            )
        };
        if !body.lines().any(|line| {
            let Some(suffix) = line
                .strip_prefix(&marker)
                .and_then(|line| line.strip_suffix(" -->"))
            else {
                return false;
            };
            suffix.is_empty()
                || suffix
                    .strip_prefix('-')
                    .is_some_and(|n| n.parse::<usize>().is_ok())
        }) {
            return Err(missing());
        }

        let mut prefixes = vec![generated.as_str(), legacy.as_str()];
        if let Some(edit) = &self.closing_edit {
            prefixes.extend([edit.before.as_str(), edit.after.as_str()]);
        }
        // An empty prefix is also a valid previous edit. Try the longer
        // prefixes first to distinguish it from a write that has yet to land.
        let before = prefixes
            .into_iter()
            .filter(|prefix| body.starts_with(*prefix))
            .max_by_key(|prefix| prefix.len())
            .ok_or_else(missing)?;
        if before == desired {
            return Ok(None);
        }
        let updated = format!("{desired}{}", &body[before.len()..]);
        Ok(Some((
            Edit {
                before: before.into(),
                after: desired.into(),
            },
            updated,
        )))
    }
}

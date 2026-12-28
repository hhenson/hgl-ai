//! Closing directives in the author's Ready text and the corresponding PR edit.
use super::{Cause, Held, Intent, Ready, Refusal, Result, Stop, To, retry, shown, unread};
use crate::{MAX_JSON, http::Method};
use hgl_ai_kit::Hub;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Keep the prior prefix as well as the desired one until the next edit.
/// A lost reply to the create or the PATCH can leave either prefix on the forge.
#[derive(Serialize, Deserialize)]
pub(super) struct Edit {
    before: String,
    after: String,
}

pub(super) fn lines(text: &str, issue: u64) -> Option<Vec<String>> {
    let refs = format!("Refs #{issue}");
    let part = format!("Part of #{issue}");
    let mut closes = Vec::new();
    let mut fence = None;
    let mut comment = false;
    for line in text.lines() {
        if comment {
            comment = !line.contains("-->");
            continue;
        }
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
        if line.contains("<!--") {
            let mut rest = line;
            while let Some((_, tail)) = rest.split_once(if comment { "-->" } else { "<!--" }) {
                comment = !comment;
                rest = tail;
            }
            continue;
        }
        let directive = trimmed.strip_suffix('.').unwrap_or(trimmed);
        if !line.starts_with(char::is_whitespace) && (directive == refs || directive == part) {
            closes.push(part.clone());
        } else if line.starts_with(ALSO_SETTLES)
            || line.strip_prefix("Closes ").is_some_and(|target| {
                target.split_whitespace().count() == 1
                    && (target.contains('#') || target.contains("://"))
            })
        {
            closes.push(line.to_owned());
        }
    }
    (!closes.is_empty()).then_some(closes)
}

const ALSO_SETTLES: &str = "Also settles ";

fn issue_number(reference: &str) -> Option<u64> {
    reference
        .strip_prefix('#')
        .filter(|n| n.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn worker(cause: Cause, why: String) -> Stop {
    Stop::Refused(Refusal::new(cause, why).to(To::Worker))
}

impl Ready<'_> {
    fn local_issue(&self, reference: &str) -> Option<u64> {
        if let Some(number) = issue_number(reference) {
            return Some(number);
        }
        let base = self
            .repo
            .api_base
            .trim_end_matches('/')
            .strip_suffix("/api/v1")?;
        let base = url::Url::parse(base).ok()?;
        let url = url::Url::parse(reference).ok()?;
        if url.origin() != base.origin() {
            return None;
        }
        let (path, number) = url.path().trim_end_matches('/').rsplit_once('/')?;
        let issues = format!(
            "{}/{}/issues",
            base.path().trim_end_matches('/'),
            self.repo.full(&self.work.repo)
        );
        if !path.eq_ignore_ascii_case(&issues) {
            return None;
        }
        issue_number(&format!("#{number}"))
    }

    pub(super) async fn closing_block(&self) -> Result<Option<String>> {
        let Some(lines) = &self.work.closing else {
            return Ok(None);
        };
        let api = self.api()?;
        let own = self.work.issue;
        let part = format!("Part of #{own}");
        let mut keep_open = lines.is_empty();
        let mut targets = Vec::new();
        for line in lines {
            if line == &part {
                keep_open = true;
                continue;
            }
            let target = line
                .strip_prefix("Closes ")
                .or_else(|| line.strip_prefix(ALSO_SETTLES))
                .unwrap_or_default()
                .trim_end();
            let target = target.strip_suffix('.').unwrap_or(target);
            for reference in target.split(',').map(str::trim) {
                let Some(number) = self.local_issue(reference) else {
                    return Err(worker(
                        Cause::Closed,
                        format!(
                            "{} must name issues in this repository using #N",
                            shown(line, self.quoted)
                        ),
                    ));
                };
                if number == own || targets.contains(&number) {
                    continue;
                }
                let issue = self
                    .repo
                    .get_opt(
                        "Ready issue to settle",
                        &format!("{api}/issues/{number}"),
                        MAX_JSON,
                    )
                    .await
                    .map_err(|_| unread("an issue the Ready settles"))?;
                if !issue
                    .is_some_and(|row| row["number"] == number && row["pull_request"].is_null())
                {
                    return Err(worker(
                        Cause::Closed,
                        format!("#{number} is not an issue in {}", self.work.repo),
                    ));
                }
                targets.push(number);
            }
        }
        let mut block = if keep_open {
            part
        } else {
            format!("Closes #{own}")
        };
        if !targets.is_empty() {
            let references = targets
                .iter()
                .map(|number| format!("#{number}"))
                .collect::<Vec<_>>();
            block += &format!("\n{ALSO_SETTLES}{}", references.join(", "));
        }
        Ok(Some(format!("{block}\n\n")))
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
    /// Before the create that carries this block. An earlier create can still appear
    /// with the block that it had, so that one stays known.
    pub(super) fn create_closing(&mut self, block: &str) {
        let generated = format!("Closes #{}\n\n", self.issue);
        let before = match self.closing_edit.take() {
            Some(edit) if edit.after == block => edit.before,
            Some(edit) => edit.after,
            None if generated == block => return,
            None => generated,
        };
        self.closing_edit = Some(Edit {
            before,
            after: block.into(),
        });
    }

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

#[derive(Serialize, Deserialize)]
pub(in crate::adaptor) struct Settlement {
    request: String,
    pub(in crate::adaptor) keep_open: bool,
    pub(in crate::adaptor) issues: Vec<u64>,
}

fn settlement_key(repo: &str, pr: u64, head: &str) -> String {
    format!(
        "doc.forge.ready-settlement.{}",
        super::digest(&(repo, pr, head))
    )
}

pub(super) async fn save(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    head: &str,
    request: &str,
    block: &str,
) -> Result<()> {
    let key = settlement_key(repo, pr, head);
    let saved = hub.doc_get(&key).await.map_err(|_| super::hub_away())?;
    let mut entries: Vec<Settlement> = match &saved {
        Some(doc) => serde_json::from_value(doc.value.clone()).map_err(|_| super::hub_away())?,
        None => Vec::new(),
    };
    if entries.iter().any(|entry| entry.request == request) {
        return Ok(());
    }
    let issues = block
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix(ALSO_SETTLES))
        .into_iter()
        .flat_map(|line| line.split(", "))
        .filter_map(issue_number)
        .collect();
    entries.push(Settlement {
        request: request.into(),
        keep_open: block.starts_with("Part of #"),
        issues,
    });
    match saved {
        Some(doc) => hub.doc_update(&key, json!(entries), doc.revision).await,
        None => hub.doc_create(&key, json!(entries)).await,
    }
    .map_err(|_| super::hub_away())?;
    Ok(())
}

pub(in crate::adaptor) async fn accepted(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    head: &str,
) -> std::result::Result<Option<Settlement>, String> {
    let key = settlement_key(repo, pr, head);
    let unread = || "the accepted Ready settlement could not be read".to_owned();
    let Some(doc) = hub.doc_get(&key).await.map_err(|_| unread())? else {
        return Ok(None);
    };
    let entries: Vec<Settlement> = serde_json::from_value(doc.value).map_err(|_| unread())?;
    let cursor = super::record::key(repo, pr);
    for entry in entries.into_iter().rev() {
        if super::record::recorded(hub, &[&cursor], &entry.request)
            .await
            .map_err(|_| unread())?
        {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

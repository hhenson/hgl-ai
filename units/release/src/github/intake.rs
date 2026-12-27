//! What the public has open on GitHub: its issues and pull requests, in one list, as GitHub
//! gives them. v2's read is `crates/forge/src/forge/github/intake.rs`.

use anyhow::{Result, anyhow, ensure};
use hgl_ai_kit::Time;
use serde::Deserialize;
use serde_json::Value;

use super::{Client, Session, Step, address, entries};
use crate::sources::Opened;

/// One entry of the list, as far as it is read.
#[derive(Deserialize)]
struct Row {
    number: u64,
    title: String,
    body: Option<String>,
    created_at: Time,
    /// `None`: the account is gone.
    #[serde(deserialize_with = "Option::deserialize")]
    user: Option<User>,
    /// What the account is to the repository, by GitHub.
    author_association: String,
    /// It is a pull request.
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct User {
    login: String,
    #[serde(rename = "type")]
    kind: String,
}

impl Row {
    /// Whether somebody outside opened it: neither who may write to the repository or is of
    /// its owner, nor a bot.
    fn is_public(&self) -> bool {
        let own = matches!(
            self.author_association.as_str(),
            "OWNER" | "MEMBER" | "COLLABORATOR"
        );
        let kind = self.user.as_ref().map(|user| user.kind.as_str());
        !own && kind != Some("Bot")
    }
}

impl Session<'_> {
    /// What the public opened from `from` on and is open, the newest first. The whole of it,
    /// or an error. The text is as GitHub has it: nobody has looked at it.
    pub async fn opened(&self, from: Time) -> Result<Vec<Opened>> {
        let what = "issues";
        let query = [
            ("state", "open"),
            ("sort", "created"),
            ("direction", "desc"),
        ];
        let web = self.figures.web_base.as_deref().unwrap_or_default();
        let most = self.figures.max_bytes;
        let (mut all, mut bytes) = (Vec::new(), 0);
        let mut pages = self.pages(&[what], &query)?;
        while let Some(reply) = self.next(&mut pages, what).await? {
            for entry in entries(&reply, what, None)? {
                let row: Row = serde_json::from_value(entry)
                    .map_err(|_| anyhow!("GitHub gave an issue that cannot be read"))?;
                if row.created_at < from {
                    return Ok(all);
                }
                if !row.is_public() {
                    continue;
                }
                let body = row.body.unwrap_or_default();
                bytes += row.title.len() + body.len();
                ensure!(
                    bytes <= most,
                    "what the public has open on GitHub has more than {most} bytes: `max_bytes` \
                     of [release.public]"
                );
                let pull = row.pull_request.is_some();
                let kind = if pull { "pull" } else { "issues" };
                let number = row.number.to_string();
                all.push(Opened {
                    number: row.number,
                    pull,
                    title: row.title,
                    body,
                    by: row.user.map(|user| user.login),
                    at: row.created_at,
                    url: address(web, &[&self.owner, &self.repo, kind, &number], &[])?,
                });
            }
        }
        Ok(all)
    }
}

impl Client {
    /// See [`crate::sources::Github::opened`].
    pub(super) async fn public_items(&self, repo: &str, from: Time) -> Result<Vec<Opened>> {
        self.step(repo, Step::Intake).await?.opened(from).await
    }
}

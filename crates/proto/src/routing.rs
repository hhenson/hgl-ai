//! Routing decision records on the hub.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingEvent {
    pub id: String,
    pub at: String,
    pub task: super::TaskKey,
    pub trigger: u64,
    pub rule: String,
    pub action: String,
    pub to: Option<String>,
    pub reason: String,
    pub candidates: Vec<String>,
    pub state: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}

/// Encode a normalized repository as one NATS subject token. `=` cannot occur in
/// a repository name, so escaping dots is unambiguous.
pub fn repo_token(repo: &str) -> Result<String, super::ProtoError> {
    super::build::check_repo(repo)?;
    Ok(super::repo_key(repo).replace('.', "=2e"))
}

#[cfg(test)]
mod tests {
    use super::repo_token;
    #[test]
    fn repository_tokens_are_unambiguous_and_have_no_dots() {
        assert_eq!(repo_token("Foo.Bar").unwrap(), "foo=2ebar");
        assert_eq!(repo_token("a..b").unwrap(), "a=2e=2eb");
        assert_eq!(repo_token("alpha.").unwrap(), "alpha=2e");
        assert!(repo_token("foo=2ebar").is_err());
    }
}

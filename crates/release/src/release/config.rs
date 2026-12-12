use hgl_ai_bus::{Bus, BusError};
use serde_json::Value;

use super::{LockAcquire, ReleaseLock};
pub use crate::forge::version_only::{Config, Entry};
use crate::{Result, Settings, bump, guard::LeaseCheck, invalid};

pub fn config_key(repo: &str) -> String {
    format!("release.{}", hgl_ai_proto::repo_key(repo))
}

/// Import a release configuration explicitly, or validate it in a dry run.
pub async fn import_config(
    bus: &Bus,
    settings: &Settings,
    locks: &impl LockAcquire,
    repo: &str,
    text: &str,
    dry_run: bool,
) -> Result<Option<u64>> {
    Config::parse(repo, text)?;
    if dry_run {
        return Ok(None);
    }
    let key = config_key(repo);
    let bytes = text.as_bytes();
    let before = bus.build_get(&key).await?;
    if let Some(entry) = &before
        && entry.value == bytes
    {
        return Ok(Some(entry.revision));
    }
    let expected = before.map_or(0, |entry| entry.revision);
    // Keep the original CAS revision across the wait. A landed import
    // and the first tag push (including Git preparation) hold this lease too.
    let lock = locks
        .acquire_landing(
            bus,
            settings,
            &hgl_ai_proto::repo_key(repo),
            "release import",
            std::time::Duration::from_secs(5),
        )
        .await?;
    let result = async {
        lock.confirm("importing the release configuration").await?;
        let revision = match lock.build_fence()?.update(bus, &key, bytes, expected).await {
            Err(conflict @ BusError::Conflict { .. }) => match bus.build_get(&key).await? {
                Some(entry) if entry.value == bytes => entry.revision,
                _ => return Err(conflict.into()),
            },
            result => result?,
        };
        Ok(Some(revision))
    }
    .await;
    lock.release().await;
    result
}

/// Resolve a named release from the active import and display its selected adapters.
pub async fn plan(bus: &Bus, repo: &str, name: Option<&str>) -> Result<Value> {
    let (config, revision) = load(bus, repo).await?;
    Ok(config.select(repo, name)?.summary(repo, revision))
}

pub async fn load(bus: &Bus, repo: &str) -> Result<(Config, u64)> {
    bump::check_repo(repo)?;
    let entry = bus
        .build_get(&config_key(repo))
        .await?
        .ok_or_else(|| invalid(format!("no imported release configuration for {repo}")))?;
    let text =
        std::str::from_utf8(&entry.value).map_err(|_| invalid("release.toml is not UTF-8"))?;
    Ok((Config::parse(repo, text)?, entry.revision))
}

//! Landing and release-back writes share a stream-sequence CAS in HGL_BUILD.
//! Release-back storage ownership: one monotonic epoch per repository in a disjoint
//! `HGL_BUILD/release-back-epoch.<repo>` namespace, and compare-and-set writes fenced by
//! the bucket stream's last sequence (mirroring `builder.rs` / hgl-ai#774).
//!
//! Callers advance the durable epoch (alongside fork Git's `refs/release/epoch`) while
//! holding the transition claim (`HGL_LOCKS/release-back-claim.<repo>`) and BEFORE
//! committing ownership transfer on `HGL_LOCKS/release-back.<repo>`, binding each epoch
//! update to the claim generation and preserving any bound fork endpoint across every
//! subsequent acquisition or takeover.

use async_nats::jetstream::context::{Publish, PublishErrorKind, RequestErrorKind};
use async_nats::jetstream::kv;
use hgl_ai_proto::build::KV_BUILD;
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};

use super::{Bus, BusError, Lease, Result, check_kv_key, check_value_size, nats, utc_now_stamp};

const STEP_ATTEMPTS: u32 = 16;

/// Copy of the landing epoch in the stream containing the release configuration
/// and bump journal. The state bucket's fence cannot guard a build publish.
pub struct LandingBuildFence {
    key: String,
    revision: u64,
    value: Vec<u8>,
}

impl LandingBuildFence {
    pub fn key(repo: &str) -> String {
        format!("landing.{}", repo_key(repo))
    }

    /// The caller reads the revision before confirming the landing lease.
    pub async fn install(bus: &Bus, repo: &str, epoch: &str, expected: u64) -> Result<Self> {
        let key = Self::key(repo);
        let value = epoch.as_bytes().to_vec();
        let revision = bus.build_update_revision(&key, &value, expected).await?;
        Ok(Self {
            key,
            revision,
            value,
        })
    }

    /// Require both the exact installed epoch and the target revision at commit.
    pub async fn update(&self, bus: &Bus, key: &str, value: &[u8], expected: u64) -> Result<u64> {
        if !matches!(key.split_once('.'), Some(("release" | "bump", repo)) if Self::key(repo) == self.key)
        {
            return Err(BusError::Nats(format!("{} does not fence {key}", self.key)));
        }
        bus.build_epoch_put(
            &self.key,
            |entry| {
                if entry.is_some_and(|e| {
                    e.revision == self.revision && e.value.as_ref() == Some(&self.value)
                }) {
                    Ok(())
                } else {
                    Err(BusError::LeaseLost {
                        name: self.key.clone(),
                    })
                }
            },
            key,
            value,
            expected,
            || async {},
        )
        .await
    }
}

/// `HGL_LOCKS/release-back.<repo>` lease key.
pub fn release_back_lease_key(repo: &str) -> String {
    format!("release-back.{}", repo_key(repo))
}

/// `HGL_LOCKS/release-back-claim.<repo>` short-lived transition lock serializing
/// fence-before-transfer across concurrent claimants. Disjoint from `release-back.<repo>`.
pub fn release_back_claim_key(repo: &str) -> String {
    format!("release-back-claim.{}", repo_key(repo))
}

/// `HGL_BUILD/release-back-epoch.<repo>` durable epoch key fencing release-back record writes.
///
/// Uses a top-level prefix (`release-back-epoch.`) disjoint from `HGL_BUILD/release-back.<repo>`
/// so no valid repository name (such as `e.alpha`) can collide with another repository's epoch.
pub fn release_back_epoch_key(repo: &str) -> String {
    format!("release-back-epoch.{}", repo_key(repo))
}

/// Durable ownership record at `HGL_BUILD/release-back-epoch.<repo>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseBackEpoch {
    pub holder: String,
    pub at: String,
    pub epoch: u64,
    pub locks: String,
    #[serde(default)]
    pub claim_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_url: Option<String>,
}

impl ReleaseBackEpoch {
    fn same_owner(&self, other: &Self) -> bool {
        self.holder == other.holder
            && self.epoch == other.epoch
            && self.locks == other.locks
            && self.claim_generation == other.claim_generation
            && self.fork_url == other.fork_url
    }
}

/// Installed `HGL_BUILD` epoch fencing release-back record writes for one repository.
#[derive(Debug, Clone)]
pub struct ReleaseBackFence {
    repo: String,
    epoch: ReleaseBackEpoch,
    sequence: u64,
}

impl ReleaseBackFence {
    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn epoch(&self) -> &ReleaseBackEpoch {
        &self.epoch
    }

    pub fn epoch_number(&self) -> u64 {
        self.epoch.epoch
    }

    pub fn claim_generation(&self) -> u64 {
        self.epoch.claim_generation
    }

    pub fn fork_url(&self) -> Option<&str> {
        self.epoch.fork_url.as_deref()
    }

    pub fn locks(&self) -> &str {
        &self.epoch.locks
    }

    pub fn holder(&self) -> &str {
        &self.epoch.holder
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn lost(&self) -> BusError {
        BusError::LeaseLost {
            name: release_back_lease_key(&self.repo),
        }
    }
}

impl Bus {
    /// Read the currently installed durable release-back epoch for `repo`, if any.
    pub async fn release_back_epoch_current(&self, repo: &str) -> Result<Option<ReleaseBackEpoch>> {
        let repo_k = repo_key(repo);
        let key = release_back_epoch_key(&repo_k);
        check_kv_key(&key)?;
        let store = self.store(&self.build, KV_BUILD).await?;
        let Some(entry) = read_entry(self, store, &key).await? else {
            return Ok(None);
        };
        let Some(value) = entry.value else {
            return Ok(None);
        };
        let epoch: ReleaseBackEpoch = serde_json::from_slice(&value)
            .map_err(|e| nats(&format!("reading release epoch {key}"), e))?;
        Ok(Some(epoch))
    }

    /// Advance `repo`'s durable `HGL_BUILD/release-back-epoch.<repo>` entry under `claim`
    /// (`HGL_LOCKS/release-back-claim.<repo>`) BEFORE committing ownership on
    /// `HGL_LOCKS/release-back.<repo>`.
    ///
    /// Enforces on every CAS attempt:
    /// - `claim.refresh()` succeeds (expired or displaced claims stop with [`BusError::LeaseLost`]).
    /// - No same-or-newer claim generation in the same `HGL_LOCKS` bucket already installed an
    ///   epoch (prevents an expired claimant from overwriting a successor's epoch).
    /// - `HGL_LOCKS/release-back.<repo>` matches `expected_stale` (`None` = must be free;
    ///   `Some(stale)` = must be free or held by `stale`).
    /// - Once a repository is bound to a fork URL (`existing.fork_url == Some(bound)`), every
    ///   subsequent epoch advance MUST pass `fork_url == Some(bound)`.
    pub async fn release_back_epoch_advance(
        &self,
        claim: &mut Lease,
        repo: &str,
        holder: &str,
        min_epoch: u64,
        expected_stale: Option<&str>,
        fork_url: Option<&str>,
    ) -> Result<ReleaseBackFence> {
        self.release_back_epoch_advance_with_hook(
            claim,
            repo,
            holder,
            min_epoch,
            expected_stale,
            fork_url,
            || async {},
        )
        .await
    }

    /// Testable variant of [`Self::release_back_epoch_advance`] allowing a hook between the
    /// initial claim check and the destination snapshot so tests can recreate `HGL_LOCKS` and
    /// verify that post-snapshot claim revalidation stops the conditional write.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub async fn release_back_epoch_advance_with_hook<F, Fut>(
        &self,
        claim: &mut Lease,
        repo: &str,
        holder: &str,
        min_epoch: u64,
        expected_stale: Option<&str>,
        fork_url: Option<&str>,
        mut before_snapshot: F,
    ) -> Result<ReleaseBackFence>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if let Some(u) = fork_url {
            validate_fork_binding(u)?;
        }
        let repo_k = repo_key(repo);
        let expected_claim = release_back_claim_key(&repo_k);
        if claim.name() != expected_claim {
            return Err(BusError::Nats(format!(
                "release repo {repo_k} requires transition claim {expected_claim}, not {}",
                claim.name()
            )));
        }
        let lease_name = release_back_lease_key(&repo_k);
        let key = release_back_epoch_key(&repo_k);
        check_kv_key(&key)?;
        let store = self.store(&self.build, KV_BUILD).await?;
        let at = utc_now_stamp();
        let locks_id = claim.identity().to_string();
        let claim_gen = claim.generation();
        let mut last = None;

        for _ in 0..STEP_ATTEMPTS {
            claim.refresh().await?;

            before_snapshot().await;

            if let Some(held) = self.lock_get(&lease_name).await?
                && expected_stale != Some(held.holder.as_str())
            {
                return Err(BusError::Held {
                    name: lease_name,
                    holder: held.holder,
                    since: held.acquired_at,
                });
            }

            let sequence = bucket_sequence(self, store).await?;
            let current = read_entry(self, store, &key).await?;
            if current.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(&key, sequence));
                continue;
            }
            let existing = match current.and_then(|e| e.value) {
                Some(value) => {
                    let parsed: ReleaseBackEpoch = serde_json::from_slice(&value)
                        .map_err(|e| nats(&format!("reading release epoch {key}"), e))?;
                    Some(parsed)
                }
                None => None,
            };

            if let Some(ref prev) = existing {
                if prev.locks == locks_id && prev.claim_generation >= claim_gen {
                    return Err(BusError::LeaseLost { name: lease_name });
                }
                if let Some(bound) = prev.fork_url.as_deref()
                    && fork_url != Some(bound)
                {
                    return Err(BusError::Nats(format!(
                        "release lease for {repo_k} is bound to a fork endpoint; successor must fence the matching bound fork"
                    )));
                }
            }

            // Revalidate transition claim (including `HGL_LOCKS` bucket identity) AFTER taking
            // the destination snapshot and BEFORE dispatching the conditional publish so a
            // bucket recreation between pre-check and snapshot cannot supersede a successor.
            claim.refresh().await?;

            let current_epoch_num = existing.as_ref().map_or(0, |e| e.epoch);
            let next_epoch_num = current_epoch_num.saturating_add(1).max(min_epoch.max(1));
            let bound_fork = existing
                .and_then(|e| e.fork_url)
                .or_else(|| fork_url.map(String::from));
            let epoch = ReleaseBackEpoch {
                holder: holder.to_string(),
                at: at.clone(),
                epoch: next_epoch_num,
                locks: locks_id.clone(),
                claim_generation: claim_gen,
                fork_url: bound_fork,
            };
            let value = serde_json::to_vec(&epoch)
                .map_err(|e| nats(&format!("encoding release epoch {key}"), e))?;
            match publish_build_fenced(self, &key, &value, sequence).await {
                Ok(seq) => {
                    let installed = ReleaseBackFence {
                        repo: repo_k,
                        epoch,
                        sequence: seq,
                    };
                    installed.check_stale_write(self).await?;
                    return Ok(installed);
                }
                Err(e @ BusError::Conflict { .. }) | Err(e @ BusError::Unreachable { .. }) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("release epoch advance makes at least one attempt"))
    }

    /// Confirm that `fence` is still the active durable epoch in `HGL_BUILD`.
    pub async fn release_back_epoch_matches(&self, fence: &ReleaseBackFence) -> Result<bool> {
        let Some(current) = self.release_back_epoch_current(&fence.repo).await? else {
            return Ok(false);
        };
        Ok(fence.epoch.same_owner(&current))
    }

    /// Write `value` to `HGL_BUILD/<key>` asserting both `expected_revision` (0 = create-only)
    /// AND that `fence`'s epoch is still the active epoch in `HGL_BUILD/release-back-epoch.<repo>`
    /// at the exact bucket stream sequence (`Nats-Expected-Last-Sequence`).
    ///
    /// If another holder installed a newer epoch before or during the publish, JetStream rejects
    /// the write atomically and this returns [`BusError::LeaseLost`] without mutating `key`.
    pub async fn release_back_build_fenced_put(
        &self,
        fence: &ReleaseBackFence,
        key: &str,
        value: &[u8],
        expected_revision: u64,
    ) -> Result<u64> {
        self.release_back_build_fenced_put_with_hook(
            fence,
            key,
            value,
            expected_revision,
            || async {},
        )
        .await
    }

    /// Internal/testable variant allowing a hook between the epoch/key snapshot and the
    /// `Nats-Expected-Last-Sequence` publish so tests can pause an already-dispatched write
    /// across a live takeover.
    #[doc(hidden)]
    pub async fn release_back_build_fenced_put_with_hook<F, Fut>(
        &self,
        fence: &ReleaseBackFence,
        key: &str,
        value: &[u8],
        expected_revision: u64,
        before_publish: F,
    ) -> Result<u64>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let epoch_key = release_back_epoch_key(&fence.repo);
        self.build_epoch_put(
            &epoch_key,
            |entry| {
                let current = entry
                    .and_then(|e| e.value.as_deref())
                    .and_then(|bytes| serde_json::from_slice::<ReleaseBackEpoch>(bytes).ok());
                if current.is_some_and(|epoch| fence.epoch.same_owner(&epoch)) {
                    Ok(())
                } else {
                    Err(fence.lost())
                }
            },
            key,
            value,
            expected_revision,
            before_publish,
        )
        .await
    }

    // Snapshot the stream before reading either key. Any intervening write
    // invalidates the publish, so each retry must validate both keys again.
    async fn build_epoch_put<Fut: std::future::Future<Output = ()>>(
        &self,
        epoch_key: &str,
        check_epoch: impl Fn(Option<&Entry>) -> Result<()>,
        key: &str,
        value: &[u8],
        expected_revision: u64,
        mut before_publish: impl FnMut() -> Fut,
    ) -> Result<u64> {
        check_kv_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.build, KV_BUILD).await?;
        let mut last = None;

        for _ in 0..STEP_ATTEMPTS {
            let sequence = bucket_sequence(self, store).await?;
            let current_epoch = read_entry(self, store, epoch_key).await?;
            if current_epoch
                .as_ref()
                .is_some_and(|e| e.revision > sequence)
            {
                last = Some(sequence_conflict(epoch_key, sequence));
                continue;
            }
            check_epoch(current_epoch.as_ref())?;

            let entry = read_entry(self, store, key).await?;
            if entry.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(key, sequence));
                continue;
            }
            let actual_rev = entry
                .as_ref()
                .and_then(|e| e.value.as_ref().map(|_| e.revision))
                .unwrap_or(0);
            if actual_rev != expected_revision {
                return Err(BusError::Conflict {
                    key: key.to_string(),
                    expected: expected_revision,
                });
            }

            before_publish().await;

            match publish_build_fenced(self, key, value, sequence).await {
                Ok(new_seq) => return Ok(new_seq),
                Err(e @ BusError::Conflict { .. }) | Err(e @ BusError::Unreachable { .. }) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("fenced release write makes at least one attempt"))
    }
}

impl ReleaseBackFence {
    async fn check_stale_write(&self, bus: &Bus) -> Result<()> {
        let key = release_back_epoch_key(&self.repo);
        let value = serde_json::to_vec(&self.epoch)
            .map_err(|e| nats(&format!("encoding release epoch {key}"), e))?;
        match publish_build_fenced(bus, &key, &value, self.sequence.saturating_sub(1)).await {
            Err(BusError::Conflict { .. }) => Ok(()),
            Ok(_) => Err(BusError::FenceUnsupported(format!(
                "a deliberately stale write to {key} was accepted"
            ))),
            Err(e) => Err(e),
        }
    }
}

struct Entry {
    value: Option<Vec<u8>>,
    revision: u64,
}

async fn bucket_sequence(bus: &Bus, store: &kv::Store) -> Result<u64> {
    let mut stream = store.stream.clone();
    let info = stream.info().await.map_err(|e| match e.kind() {
        RequestErrorKind::TimedOut | RequestErrorKind::NoResponders => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!("reading bucket {}: {e}", store.name),
        },
        _ => nats(&format!("reading bucket {}", store.name), e),
    })?;
    Ok(info.state.last_sequence)
}

async fn read_entry(bus: &Bus, store: &kv::Store, key: &str) -> Result<Option<Entry>> {
    let entry = store.entry(key).await.map_err(|e| match e.kind() {
        kv::EntryErrorKind::TimedOut => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!("reading {key}: {e}"),
        },
        _ => nats(&format!("reading {key}"), e),
    })?;
    let Some(entry) = entry else { return Ok(None) };
    if entry.operation == kv::Operation::Put {
        check_value_size(key, entry.value.len())?;
    }
    Ok(Some(Entry {
        value: (entry.operation == kv::Operation::Put).then(|| entry.value.to_vec()),
        revision: entry.revision,
    }))
}

/// Validate a canonical, credential-free fork repository binding identifier before persisting
/// it in `HGL_BUILD/release-back-epoch.<repo>` (and called identically before advancing any
/// fork Git epoch so both boundaries enforce the exact same contract).
///
/// Accepted canonical formats:
/// - `file:/<abs-path>` (exact canonical local filesystem path; rejects `file://...` URLs,
///   control characters, and `.`/`..` path segments).
/// - `<scheme>://<host>[:<port>]/<path>` where `<scheme>` is `http`, `https`, `ssh`, `ssh-rel`,
///   or `git`. Authority rejects `@` (userinfo/credentials), `?`, `#`, whitespace, and control
///   characters; path rejects `?`, `#`, `\`, `//`, control characters, and `.`/`..` segments
///   while allowing legal `@` characters in repository path segments.
pub fn validate_fork_binding(binding: &str) -> Result<()> {
    if binding.is_empty() || binding.chars().any(char::is_control) {
        return Err(BusError::Nats(
            "fork binding identifier must be non-empty without control characters".into(),
        ));
    }
    if let Some(local_path) = binding.strip_prefix("file:") {
        if !local_path.starts_with('/') || local_path.starts_with("//") {
            return Err(BusError::Nats(
                "local fork binding must be canonical `file:/<abs-path>` (not a `file://` URL)"
                    .into(),
            ));
        }
        if local_path.split('/').any(|seg| seg == "." || seg == "..") {
            return Err(BusError::Nats(
                "local fork binding must not contain '.' or '..' path segments".into(),
            ));
        }
        return Ok(());
    }
    let Some((scheme, rest)) = binding.split_once("://") else {
        return Err(BusError::Nats(
            "fork binding identifier must use a canonical transport prefix".into(),
        ));
    };
    if !matches!(scheme, "http" | "https" | "ssh" | "ssh-rel" | "git") {
        return Err(BusError::Nats(
            "fork binding identifier uses an unsupported transport scheme".into(),
        ));
    }
    let Some(slash_idx) = rest.find('/') else {
        return Err(BusError::Nats(
            "fork binding identifier must include a repository path".into(),
        ));
    };
    let authority = &rest[..slash_idx];
    let path = &rest[slash_idx..];
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || authority.chars().any(char::is_whitespace)
    {
        return Err(BusError::Nats(
            "fork binding authority must be non-empty and credential-free".into(),
        ));
    }
    if path == "/"
        || path.contains('?')
        || path.contains('#')
        || path.contains('\\')
        || path.contains("//")
        || path.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err(BusError::Nats(
            "fork binding path must be non-empty without query, fragment, or dot segments".into(),
        ));
    }
    Ok(())
}

fn sequence_conflict(key: &str, sequence: u64) -> BusError {
    BusError::Conflict {
        key: format!("{KV_BUILD}.{key}"),
        expected: sequence,
    }
}

async fn publish_build_fenced(bus: &Bus, key: &str, value: &[u8], sequence: u64) -> Result<u64> {
    check_value_size(key, value.len())?;
    let publish = Publish::build()
        .payload(value.to_vec().into())
        .expected_last_sequence(sequence);
    let subject = bus.kv_subject(KV_BUILD, key);
    let ack = bus
        .js
        .send_publish(subject, publish)
        .await
        .map_err(|e| match e.kind() {
            PublishErrorKind::TimedOut => BusError::Unreachable {
                url: bus.url.clone(),
                reason: format!("writing {KV_BUILD}/{key}: {e}"),
            },
            _ => nats(&format!("writing {KV_BUILD}/{key}"), e),
        })?
        .await
        .map_err(|e| match e.kind() {
            PublishErrorKind::WrongLastSequence => sequence_conflict(key, sequence),
            PublishErrorKind::TimedOut => BusError::Unreachable {
                url: bus.url.clone(),
                reason: format!("confirming {KV_BUILD}/{key}: {e}"),
            },
            _ => nats(&format!("confirming {KV_BUILD}/{key}"), e),
        })?;
    Ok(ack.sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_record_key_namespaces_are_disjoint() {
        let record_e_alpha = format!("release-back.{}", repo_key("e.alpha"));
        let epoch_alpha = release_back_epoch_key("alpha");
        assert_ne!(
            epoch_alpha, record_e_alpha,
            "epoch key for alpha must not collide with record key for e.alpha"
        );
        assert!(epoch_alpha.starts_with("release-back-epoch."));
        assert!(record_e_alpha.starts_with("release-back."));
        for repo in ["alpha", "e.alpha", "epoch.alpha", "claim.alpha", "a-b.c"] {
            let ek = release_back_epoch_key(repo);
            let rk = format!("release-back.{}", repo_key(repo));
            let lk = release_back_lease_key(repo);
            let ck = release_back_claim_key(repo);
            assert_ne!(ek, rk);
            assert_ne!(lk, ck);
            assert!(ck.starts_with("release-back-claim."));
            check_kv_key(&ek).expect("epoch key must be a valid KV key");
            check_kv_key(&rk).expect("record key must be a valid KV key");
            check_kv_key(&ck).expect("claim key must be a valid KV key");
        }
    }

    #[test]
    fn fork_binding_validator_enforces_canonical_file_and_authority_vs_path() {
        // Valid canonical bindings (including `@` in SSH/HTTPS paths and trailing space in local path).
        for ok in [
            "file:/srv/bare/Alpha.git",
            "file:/srv/bare/repo ",
            "https://forge.example.invalid/org/repo@2.git",
            "ssh://forge.example.invalid/org/team@v2/repo.git",
            "ssh-rel://forge.example.invalid/org/team@v2/repo.git",
            "git://forge.example.invalid/org/repo.git",
        ] {
            validate_fork_binding(ok).unwrap_or_else(|e| panic!("expected {ok:?} ok, got {e}"));
        }
        // Invalid bindings (file:// URLs with userinfo/query, credentials in authority, dot segments).
        for bad in [
            "",
            "file://user:pass@localhost/srv/repo.git?token=secret",
            "file:///srv/repo.git",
            "file:/srv/../repo.git",
            "https://user:pass@forge.example.invalid/org/repo.git",
            "ssh://user@forge.example.invalid/org/repo.git",
            "https://forge.example.invalid/org/repo.git?token=secret",
            "https://forge.example.invalid/org/repo.git#frag",
            "https://forge.example.invalid/org/../repo.git",
            "ftp://forge.example.invalid/org/repo.git",
        ] {
            assert!(
                validate_fork_binding(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }
}

//! A checkout can write its own cache. Only pinned source archives cross
//! build boundaries. The supervisor never promotes objects from a checkout.
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use hgl_ai_proto::build::{CxxStats, Platform};
use sha2::{Digest as _, Sha256};

use super::{Cancel, Local, MacStepMode, Workspace, artifact_directory};
use crate::exec::CxxTools;
use crate::recipe::{CxxCache, Source};

impl Local {
    pub(super) fn ccache_tools(
        &self,
        ws: &Workspace,
        source: &Source,
        seed: Option<&Source>,
        logs: &Path,
        cancel: &Cancel,
    ) -> Result<CxxTools, String> {
        let job = ws.job.as_ref().ok_or("cache needs a builder job")?;
        if !Path::new(&ws.build).starts_with(job) {
            return Err("cache outside job".into());
        }
        let sources: Vec<_> = std::iter::once(source).chain(seed).cloned().collect();
        let (staged, root) = if self.platform == Platform::Macos
            && self.mac_mode(ws).map_err(|e| e.to_string())? == MacStepMode::MultiUser
        {
            let layout = self.fetch_layout()?;
            (
                self.profiled_sources(&layout, &sources, logs, cancel)?,
                layout.sources,
            )
        } else {
            (
                self.plain_sources(ws, &sources, logs, cancel)?,
                PathBuf::from(&ws.build),
            )
        };
        let (_, tree) = staged.first().ok_or("missing ccache archive")?;
        let mut entries = fs::read_dir(tree).map_err(|e| e.to_string())?;
        let ccache = match (entries.next(), entries.next()) {
            (Some(Ok(dir)), None) if dir.file_type().is_ok_and(|t| t.is_dir()) => {
                dir.path().join("ccache")
            }
            _ => return Err("expected one ccache directory".into()),
        };
        if !ccache
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o100 != 0)
        {
            return Err("missing ccache executable".into());
        }
        let launcher = publish(&root).map_err(|e| e.to_string())?;
        // Even a warm slot gets fresh build and tmp directories. Never put
        // checkout-produced objects in the writable generation-wide CACHE.
        let cache = tempfile::Builder::new()
            .prefix("ccache-")
            .tempdir_in(&ws.build)
            .map_err(|e| e.to_string())?
            .keep();
        Ok(CxxTools {
            launcher,
            ccache,
            cache,
            seed: staged.get(1).map(|(_, dir)| PathBuf::from(dir)),
        })
    }
}

// Only a profiled lane can publish a stable launcher in the read-only
// source root. Unconfined lanes publish inside the current build.
fn publish(root: &Path) -> std::io::Result<PathBuf> {
    let script = include_bytes!("cxx-launcher.sh");
    let path = root.join(format!("cxx-{:x}", Sha256::digest(script)));
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    tmp.write_all(script)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    tmp.into_temp_path().persist(&path)?;
    Ok(path)
}

const LOG: &str = "ccache.stats";

// Probe once inside the step profile. Never retry a failed compilation here.
pub(crate) const CHECK_TOOL: &str = r#"
if ! "$HGL_AI_CCACHE" --version >/dev/null 2>&1; then
    export CCACHE_DISABLE=1
fi
"#;

// On Apple platforms the compiler on PATH may be a dispatch stub. Include
// the actual tool as well. Resolve and hash it once inside the step profile.
pub(crate) const APPLE_COMPILER: &str = r#"
if [ -z "${CCACHE_DISABLE:-}" ] && tool=$(xcrun --find clang++) && digest=$("$HGL_AI_CCACHE" --hash-file "$tool") && [ -n "$digest" ]; then
    export CCACHE_NAMESPACE="$CCACHE_NAMESPACE:$digest"
else
    export CCACHE_DISABLE=1
fi
"#;

pub(crate) fn configure(
    config: &CxxCache,
    tools: Option<&CxxTools>,
    ws: &Workspace,
    repo: &str,
    scratch: &str,
    env: &mut Vec<(String, String)>,
) {
    let set = |env: &mut Vec<(String, String)>, key: &str, value: String| {
        env.retain(|(k, _)| k != key);
        env.push((key.into(), value));
    };
    env.retain(|(key, _)| !key.starts_with("CCACHE_"));
    let Some(tools) = tools.filter(|_| ws.job.is_some()) else {
        set(env, "CCACHE_DISABLE", "1".into());
        set(env, "CMAKE_CXX_COMPILER_LAUNCHER", "/usr/bin/env".into());
        return;
    };
    let launcher = tools.launcher.display().to_string();
    if config.direct {
        let compiler = env
            .iter()
            .rev()
            .find(|(k, _)| k == "CXX")
            .expect("validated CXX")
            .1
            .clone();
        set(env, "HGL_AI_REAL_CXX", compiler);
        set(env, "CXX", launcher);
    } else {
        set(env, "HGL_AI_REAL_CXX", String::new());
        set(env, "CMAKE_CXX_COMPILER_LAUNCHER", launcher);
    }
    for (key, value) in [
        ("HGL_AI_CCACHE", tools.ccache.display().to_string()),
        ("HGL_AI_CXX_HOST", std::env::consts::OS.into()),
        ("CCACHE_CONFIGPATH", "/dev/null".into()),
        ("CCACHE_DIR", tools.cache.display().to_string()),
        ("CCACHE_MAXSIZE", "32G".into()),
        ("CCACHE_NAMESPACE", format!("{repo}:{}", config.mode)),
        ("CCACHE_COMPILERCHECK", "content".into()),
        ("CCACHE_TEMPDIR", scratch.into()),
        ("CCACHE_STATSLOG", format!("{scratch}/{LOG}")),
    ] {
        set(env, key, value);
    }
    if let Some(seed) = &tools.seed {
        // Keep path bytes out of the URL and backend-option grammar.
        let mut url = String::from("file:");
        for &byte in seed.as_os_str().as_encoded_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._".contains(&byte) {
                url.push(char::from(byte));
            } else {
                url.push_str(&format!("%{byte:02X}"));
            }
        }
        url.push_str(" @layout=local @read-only=true");
        set(env, "CCACHE_REMOTE_STORAGE", url);
    }
}

/// The scratch file is step-controlled. Use the artifact reader's directory
/// walk, reject links and special files, and bound reads even if it grows.
pub(crate) fn stats(ws: &Workspace, scratch: &str) -> Option<CxxStats> {
    let dir = artifact_directory(ws, Path::new(scratch)).ok()?;
    const LIMIT: u64 = 16 << 20;
    let file = crate::exec::source::open_regular(&dir, LOG, LIMIT, LOG).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= LIMIT as usize).then(|| parse(&bytes))
}

fn parse(bytes: &[u8]) -> CxxStats {
    let mut stats = CxxStats::default();
    for line in bytes.split(|&b| b == b'\n') {
        match line {
            b"direct_cache_hit" | b"preprocessed_cache_hit" => stats.hits += 1,
            b"cache_miss" => stats.misses += 1,
            _ if line.starts_with(b"# ") => stats.uncacheable += 1,
            _ => {}
        }
    }
    stats.uncacheable = stats.uncacheable.saturating_sub(stats.hits + stats.misses);
    stats
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests;

//! One writable C++ cache per build, optionally reading a lane seed.
mod store;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
pub use store::CxxStore;
pub(crate) use store::Seed;

use hgl_ai_proto::build::{CxxStats, CxxUncacheable, Platform};
use sha2::{Digest as _, Sha256};

use super::{Cancel, Local, MacStepMode, Workspace, artifact_directory};
use crate::exec::CxxTools;
use crate::recipe::{CxxCache, Source};

impl Local {
    pub(super) fn ccache_tools(
        &self,
        ws: &Workspace,
        source: &Source,
        logs: &Path,
        cancel: &Cancel,
    ) -> Result<CxxTools, String> {
        let job = ws.job.as_ref().ok_or("cache needs a builder job")?;
        if !Path::new(&ws.build).starts_with(job) {
            return Err("cache outside job".into());
        }
        let sources = std::slice::from_ref(source);
        let (staged, root) = if self.platform == Platform::Macos
            && self.mac_mode(ws).map_err(|e| e.to_string())? == MacStepMode::MultiUser
        {
            let layout = self.fetch_layout()?;
            (
                self.profiled_sources(&layout, sources, logs, cancel)?,
                layout.sources,
            )
        } else {
            (
                self.plain_sources(ws, sources, logs, cancel)?,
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
        Ok(CxxTools { launcher, ccache })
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
// The driver sets this only for opted-in steps, even when staging fails.
pub(super) const TOOL_ENV: &str = "HGL_AI_CCACHE";

pub(super) fn clear_inherited(cmd: &mut std::process::Command) {
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"CCACHE_") {
            cmd.env_remove(key);
        }
    }
}

// Probe once inside the step profile. Never retry a failed compilation here.
pub(crate) const CHECK_TOOL: &str = r#"
if ! "$HGL_AI_CCACHE" --version >/dev/null 2>&1; then
    export CCACHE_DISABLE=1
fi
"#;

// On Apple platforms the compiler on PATH may be a dispatch stub. Include
// the actual tool as well. Resolve and hash it once inside the step profile.
pub(crate) const APPLE_COMPILER: &str = r#"
if [ -z "${CCACHE_DISABLE:-}" ] && CCACHE_NAMESPACE=$(
    tool=$(/usr/bin/xcrun --find clang++) &&
    digest=$("$HGL_AI_CCACHE" --hash-file "$tool") &&
    [ -n "$digest" ] &&
    printf '%s:%s' "$CCACHE_NAMESPACE" "$digest"
); then
    export CCACHE_NAMESPACE
else
    export CCACHE_DISABLE=1
fi
"#;

pub(crate) fn configure(
    config: &CxxCache,
    tools: Option<&CxxTools>,
    seed: Option<&Seed>,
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
        set(env, TOOL_ENV, String::new());
        set(env, "CCACHE_DISABLE", "1".into());
        set(env, "CMAKE_CXX_COMPILER_LAUNCHER", String::new());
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
        (TOOL_ENV, tools.ccache.display().to_string()),
        ("HGL_AI_CXX_HOST", std::env::consts::OS.into()),
        ("CCACHE_CONFIGPATH", "/dev/null".into()),
        // The executor recreates build even in a warm slot. All selected
        // archives and namespaces in this job share one cleanup budget.
        ("CCACHE_DIR", format!("{}/ccache", ws.build)),
        ("CCACHE_MAXSIZE", "32G".into()),
        ("CCACHE_NAMESPACE", format!("{repo}:{}", config.mode)),
        ("CCACHE_COMPILERCHECK", "content".into()),
        ("CCACHE_TEMPDIR", scratch.into()),
        ("CCACHE_STATSLOG", format!("{scratch}/{LOG}")),
    ] {
        set(env, key, value);
    }
    if let Some(seed) = seed {
        // Path bytes must not introduce URL delimiters or backend options.
        let mut url = String::from("file:");
        for &byte in seed.path.as_os_str().as_encoded_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._".contains(&byte) {
                url.push(char::from(byte));
            } else {
                url.push_str(&format!("%{byte:02X}"));
            }
        }
        url.push_str(" @layout=local read-only=true");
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
    let mut breakdown = CxxUncacheable::default();
    let mut calls = 0_u32;
    let mut complete = bytes.ends_with(b"\n");
    let mut lines = bytes.split(|&b| b == b'\n').peekable();
    while let Some(line) = lines.next() {
        match line {
            b"direct_cache_hit" | b"preprocessed_cache_hit" => stats.hits += 1,
            b"cache_miss" => stats.misses += 1,
            b"# bypass" => {
                calls += 1;
                // A legacy or incomplete bypass still counts towards the
                // total. Never charge an unknown reason to ccache.
                match lines.peek().copied() {
                    Some(b"#hgl-explicit-pch") => breakdown.explicit_pch += 1,
                    Some(b"#hgl-implicit-pch") => breakdown.implicit_pch += 1,
                    Some(b"#hgl-other") => breakdown.other_bypass += 1,
                    _ => {
                        complete = false;
                        continue;
                    }
                }
                lines.next();
            }
            _ if line.starts_with(b"# ") => {
                calls += 1;
                complete &= lines
                    .peek()
                    .is_some_and(|l| !l.is_empty() && !l.starts_with(b"#"));
            }
            _ if line.starts_with(b"#hgl-") => complete = false,
            _ => {}
        }
    }
    let cacheable = stats.hits + stats.misses;
    stats.uncacheable = calls.saturating_sub(cacheable);
    let bypasses = breakdown.explicit_pch + breakdown.implicit_pch + breakdown.other_bypass;
    if complete && let Some(remainder) = calls.checked_sub(cacheable + bypasses) {
        breakdown.ccache = remainder;
        stats.breakdown = Some(breakdown);
    }
    stats
}

#[cfg(test)]
mod attribution {
    use super::*;

    #[test]
    fn breakdown_counts_calls_once_and_keeps_only_counts() {
        let stats = parse(
            b"# private.cpp\ndirect_cache_hit\n# b\npreprocessed_cache_hit\n\
            # bypass\n#hgl-explicit-pch\n# c\ncache_miss\ndirect_cache_miss\n\
            # bypass\n#hgl-other\n# d\nunsupported_code_directive\n\
            # bypass\n#hgl-implicit-pch\n# bypass\n#hgl-other\n",
        );
        assert_eq!((stats.hits, stats.misses, stats.uncacheable), (2, 1, 5));
        assert_eq!(
            stats.breakdown,
            Some(CxxUncacheable {
                explicit_pch: 1,
                implicit_pch: 1,
                other_bypass: 2,
                ccache: 1,
            })
        );
        let json = serde_json::to_string(&stats).unwrap();
        assert!(!json.contains("private.cpp"));
        assert_eq!(serde_json::from_str::<CxxStats>(&json).unwrap(), stats);
    }

    #[test]
    fn missing_or_inconsistent_reasons_are_unknown() {
        let legacy = r#"{"hits":0,"misses":0,"uncacheable":1}"#;
        let stats: CxxStats = serde_json::from_str(legacy).unwrap();
        assert_eq!(stats.breakdown, None);
        assert_eq!(serde_json::to_string(&stats).unwrap(), legacy);
        assert_eq!(parse(b"# bypass\n"), stats);
        for log in [
            "",
            "# bypass\n#hgl-other\n# bypass\n",
            "# bypass\n#hgl-unknown\n",
            "# bypass\n#hgl-explicit-pch",
            "# bypass\n#hgl-other\ncache_miss\n",
            "# bypass\n#hgl-implicit-pch\n#hgl-other\n",
            "# truncated.cpp\n",
        ] {
            assert_eq!(parse(log.as_bytes()).breakdown, None, "{log}");
        }
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod tests;

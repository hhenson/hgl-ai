//! One writable C++ cache per build, optionally reading a lane seed.
mod store;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
pub use store::CxxStore;
pub(crate) use store::Seed;
pub use store::rust::RustSeed;
pub(in crate::exec::local) use store::rust::incremental_bytes;

use crate::build::{CxxStats, CxxUncacheable, Platform};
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
                self.profiled_sources(ws, &layout, sources, logs, cancel)?,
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
const LITERAL_LOG: &str = "ccache.stats.literal";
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
if [ -z "${CCACHE_DISABLE:-}" ] &&
    HGL_AI_CXX_APPLE=$(/usr/bin/xcrun --find clang++) &&
    HGL_AI_CXX_APPLE=${HGL_AI_CXX_APPLE%/*} &&
    CCACHE_NAMESPACE=$(
    digest=$("$HGL_AI_CCACHE" --hash-file "$HGL_AI_CXX_APPLE/clang++") &&
    [ -n "$digest" ] &&
    printf '%s:%s' "$CCACHE_NAMESPACE" "$digest"
); then
    export CCACHE_NAMESPACE HGL_AI_CXX_APPLE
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
    let Some((tools, job)) = tools.zip(ws.job.as_ref()) else {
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
        // The executor clears this directory after each build. All selected
        // archives and namespaces in this job share one cleanup budget.
        ("CCACHE_DIR", format!("{}/ccache", ws.build)),
        ("CCACHE_MAXSIZE", "32G".into()),
        ("CCACHE_NAMESPACE", format!("{repo}:{}", config.mode)),
        ("CCACHE_COMPILERCHECK", "content".into()),
        // The checkout and the build folder are below the job, whose path carries the
        // task's name. ccache makes paths below it relative to the working directory.
        ("CCACHE_BASEDIR", job.clone()),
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

/// A replacement at the same mounted prefix must miss even if the
/// translation unit observes identical preprocessed bytes.
pub(crate) fn key_sdk(env: &mut [(String, String)], tag: &str, commit: &str) {
    if let Some((_, namespace)) = env.iter_mut().find(|(k, _)| k == "CCACHE_NAMESPACE") {
        namespace.push_str(&format!(":{tag}:{commit}"));
    }
}

/// The scratch file is step-controlled. Use the artifact reader's directory
/// walk, reject links and special files, and bound reads even if it grows.
pub(crate) fn stats(ws: &Workspace, scratch: &str) -> Option<CxxStats> {
    use rustix::fs::{AtFlags, statat};
    use rustix::io::Errno;

    let dir = artifact_directory(ws, Path::new(scratch)).ok()?;
    const LIMIT: u64 = 16 << 20;
    // Each call writes to exactly one of the two logs. They share the
    // original byte budget, and either can be the only log for a step.
    let mut remaining = LIMIT;
    let mut logs = [None, None];
    for (name, log) in [LOG, LITERAL_LOG].into_iter().zip(&mut logs) {
        if matches!(
            statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW),
            Err(Errno::NOENT)
        ) {
            continue;
        }
        let file = crate::exec::source::open_regular(&dir, name, remaining, name).ok()?;
        let mut bytes = Vec::new();
        file.take(remaining + 1).read_to_end(&mut bytes).ok()?;
        remaining = remaining.checked_sub(bytes.len() as u64)?;
        *log = Some(bytes);
    }
    let [raw, literal] = logs;
    if raw.is_none() && literal.is_none() {
        return None;
    }
    let mut stats = parse_logs(raw.as_deref(), literal.as_deref());
    // Only confirmed absence permits attribution. Never follow a substituted
    // link or charge this step-wide warning against the two data logs.
    if !matches!(
        statat(&dir, "ccache.stats.ambiguous", AtFlags::SYMLINK_NOFOLLOW),
        Err(Errno::NOENT)
    ) {
        stats.breakdown = None;
    }
    Some(stats)
}

// ccache 4.14.4 statistics.cpp marks these call outcomes FLAG_UNCACHEABLE
// or FLAG_ERROR. Storage events and direct/preprocessor misses are only
// auxiliary counters, never evidence of a complete call on their own.
fn uncacheable_outcome(line: &[u8]) -> bool {
    matches!(
        line,
        b"autoconf_test"
            | b"bad_compiler_arguments"
            | b"bad_input_file"
            | b"bad_output_file"
            | b"called_for_link"
            | b"called_for_preprocessing"
            | b"compile_failed"
            | b"compiler_check_failed"
            | b"compiler_produced_no_output"
            | b"compiler_produced_empty_output"
            | b"compiler_produced_stdout"
            | b"could_not_find_compiler"
            | b"could_not_use_modules"
            | b"could_not_use_precompiled_header"
            | b"disabled"
            | b"error_hashing_extra_file"
            | b"internal_error"
            | b"missing_cache_file"
            | b"modified_input_file"
            | b"multiple_source_files"
            | b"no_input_file"
            | b"output_to_stdout"
            | b"preprocessor_error"
            | b"recache"
            | b"unsupported_code_directive"
            | b"unsupported_compiler_option"
            | b"unsupported_environment_variable"
            | b"unsupported_source_encoding"
            | b"unsupported_source_language"
    )
}

#[derive(Default)]
struct CcacheRecord {
    outcomes: u32,
    miss: bool,
    internal_error: bool,
}

impl CcacheRecord {
    fn complete(self) -> bool {
        // ccache 4.14.4 reports a result serialization error alongside
        // the completed miss. An internal_error alone is still an outcome.
        self.outcomes == 1 || (self.outcomes == 2 && self.miss && self.internal_error)
    }
}

#[cfg(test)]
fn parse(bytes: &[u8]) -> CxxStats {
    parse_logs(Some(bytes), None)
}

fn parse_logs(raw: Option<&[u8]>, literal: Option<&[u8]>) -> CxxStats {
    let mut stats = CxxStats::default();
    let mut breakdown = CxxUncacheable::default();
    let mut complete = true;
    for (log, saw_bypass) in [(raw, false), (literal, true)] {
        if let Some(bytes) = log {
            complete &= parse_records(bytes, saw_bypass, &mut stats, &mut breakdown);
        }
    }
    // Subtract cacheable calls once across both logs, even if one is partial.
    stats.uncacheable = stats.uncacheable.saturating_sub(stats.hits + stats.misses);
    let bypasses = breakdown.explicit_pch + breakdown.implicit_pch + breakdown.other_bypass;
    if complete && let Some(remainder) = stats.uncacheable.checked_sub(bypasses) {
        breakdown.ccache = remainder;
        stats.breakdown = Some(breakdown);
    }
    stats
}

fn parse_records(
    bytes: &[u8],
    saw_bypass: bool,
    stats: &mut CxxStats,
    breakdown: &mut CxxUncacheable,
) -> bool {
    let mut complete = bytes.ends_with(b"\n");
    let mut possible_legacy_bypass = false;
    // Keep computing legacy totals even after attribution becomes unknown.
    let mut record = None;
    for line in bytes
        .strip_suffix(b"\n")
        .unwrap_or(bytes)
        .split(|&b| b == b'\n')
    {
        // Older launchers wrote their warning inline. It is not a call.
        if line == b"#\0:amb" {
            complete = false;
            continue;
        }
        if line.starts_with(b"# ") || line.starts_with(b"#\0:") {
            // In an unmarked log "# bypass" plus an error before another
            // filename can be one multiline input. Require a hit or miss
            // to disambiguate the legacy marker at that boundary.
            complete &= !(possible_legacy_bypass && line.starts_with(b"# "));
            possible_legacy_bypass = !saw_bypass && line == b"# bypass";
            complete &= record.take().is_none_or(CcacheRecord::complete);
            stats.uncacheable += 1;
            match line {
                b"#\0:exp" => breakdown.explicit_pch += 1,
                b"#\0:imp" => breakdown.implicit_pch += 1,
                b"#\0:oth" => breakdown.other_bypass += 1,
                _ if line.starts_with(b"# ") => record = Some(CcacheRecord::default()),
                _ => complete = false,
            }
            continue;
        }
        complete &= record.is_some();
        match line {
            b"direct_cache_hit" | b"preprocessed_cache_hit" => {
                possible_legacy_bypass = false;
                stats.hits += 1;
            }
            b"cache_miss" => {
                possible_legacy_bypass = false;
                stats.misses += 1;
            }
            _ if uncacheable_outcome(line) => {}
            _ => continue,
        }
        if let Some(call) = &mut record {
            call.outcomes += 1;
            call.miss |= line == b"cache_miss";
            call.internal_error |= line == b"internal_error";
        }
    }
    complete && record.is_none_or(CcacheRecord::complete)
}

#[cfg(test)]
mod attribution {
    use super::*;

    #[test]
    fn replacing_the_selected_sdk_under_the_same_tag_changes_the_key() {
        let key = |commit: &str| {
            let mut env = [("CCACHE_NAMESPACE".into(), "demo:plain".into())];
            key_sdk(&mut env, "1.2.3", commit);
            env
        };
        assert_ne!(key(&"a".repeat(40)), key(&"b".repeat(40)));
    }

    #[test]
    fn filename_continuations_are_not_launcher_calls() {
        for name in [
            "fixture\n#hgl:notes/input.cpp",
            "fixture\ninternal_error\n#hgl:exp\nnotes/input.cpp",
        ] {
            let stats = parse(format!("# {name}\ncache_miss\ndirect_cache_miss\n").as_bytes());
            assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 0));
            assert_eq!(stats.breakdown, Some(CxxUncacheable::default()));
        }
    }

    #[test]
    fn extensionless_bypass_is_a_filename_when_followed_by_an_outcome() {
        let stats = parse(b"# bypass\ncache_miss\ndirect_cache_miss\nlocal_storage_miss\n");
        assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 0));
        assert_eq!(stats.breakdown, Some(CxxUncacheable::default()));
        let adjacent =
            parse(b"# bypass\ncache_miss\ninternal_error\n# next.cpp\ndirect_cache_hit\n");
        assert_eq!(adjacent.breakdown, Some(CxxUncacheable::default()));
        assert_eq!(parse(b"# bypass\n# a\ncache_miss\n").breakdown, None);
    }

    #[test]
    fn embedded_outcome_and_header_cannot_confirm_a_bypass() {
        // One cold ccache 4.14.4 compile. The directory name contains
        // both newlines before "suffix/input.cpp".
        let stats = parse(
            b"# bypass\ninternal_error\n# suffix/input.cpp\ncache_miss\n\
              direct_cache_miss\nlocal_storage_miss\nlocal_storage_read_miss\n\
              local_storage_read_miss\nlocal_storage_write\npreprocessed_cache_miss\n",
        );
        assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 1));
        assert_eq!(stats.breakdown, None);
    }

    #[test]
    fn literal_bypass_evidence_never_overrides_an_ambiguous_filename() {
        for outcome in [
            "unsupported_compiler_option",
            "could_not_use_modules",
            "output_to_stdout",
        ] {
            let log = format!("# bypass\n{outcome}\n# ordinary.cpp\ncache_miss\n");
            assert_eq!(parse(log.as_bytes()).breakdown, None);
            let counts = parse_logs(None, Some(log.as_bytes()));
            assert_eq!((counts.hits, counts.misses, counts.uncacheable), (0, 1, 1));
            assert_eq!(counts.breakdown.unwrap().ccache, 1);
            for raw in [
                &b"# bypass\ninternal_error\n# suffix/input.cpp\ncache_miss\n"[..],
                b"#\0:amb\n# other.cpp\ncache_miss\n",
            ] {
                let mixed = parse_logs(Some(raw), Some(log.as_bytes()));
                assert_eq!(mixed.misses, 2);
                assert_eq!(mixed.breakdown, None);
            }
        }
    }

    #[test]
    fn an_outcome_in_one_log_cannot_complete_a_record_in_the_other() {
        let stats = parse_logs(Some(b"# input.cpp\n"), Some(b"cache_miss\n"));
        assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 0));
        assert_eq!(stats.breakdown, None);
    }

    #[test]
    fn breakdown_counts_calls_once_and_keeps_only_counts() {
        let stats = parse(
            b"# private.cpp\ndirect_cache_hit\n# b\npreprocessed_cache_hit\n\
            #\0:exp\n# c\ncache_miss\ndirect_cache_miss\n\
            #\0:oth\n# d\nremote_storage_miss\nunsupported_code_directive\n\
            #\0:imp\n#\0:oth\n",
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
            "#\0:oth\n# bypass\n",
            "#\0:unknown\n",
            "#\0:exp",
            "#\0:oth\ncache_miss\n",
            "#\0:imp\nremote_storage_miss\n",
            "# truncated.cpp\n",
        ] {
            assert_eq!(parse(log.as_bytes()).breakdown, None, "{log}");
        }
    }

    #[test]
    fn storage_error_on_miss_preserves_step_breakdown() {
        for record in [
            "cache_miss\ninternal_error",
            "internal_error\nlocal_storage_miss\ncache_miss",
        ] {
            let log =
                format!("#\0:exp\n# unit.cpp\n{record}\n# failed.cpp\ninternal_error\n#\0:oth\n");
            let stats = parse(log.as_bytes());
            assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 3));
            assert_eq!(
                stats.breakdown,
                Some(CxxUncacheable {
                    explicit_pch: 1,
                    implicit_pch: 0,
                    other_bypass: 1,
                    ccache: 1,
                })
            );
        }
    }

    #[test]
    fn incomplete_and_orphaned_counters_keep_totals_without_attribution() {
        for (log, totals) in [
            ("# a\ncache_miss\ncompile_failed\n", (0, 1, 0)),
            (
                "# a\ncache_miss\ninternal_error\ndirect_cache_hit\n",
                (1, 1, 0),
            ),
            (
                "# a\ninternal_error\n# b\ncache_miss\ncache_miss\n",
                (0, 2, 0),
            ),
            ("# unit.cpp\nremote_storage_miss\n", (0, 0, 1)),
            (
                "direct_cache_hit\n# unit.cpp\nunsupported_code_directive\n",
                (1, 0, 0),
            ),
            (
                "# a\ndirect_cache_miss\n# b\ncache_miss\ndirect_cache_hit\n",
                (1, 1, 0),
            ),
            (
                "# a\ncache_miss\n# b\npreprocessed_cache_miss\n#\0:exp\n",
                (0, 1, 2),
            ),
        ] {
            let stats = parse(log.as_bytes());
            assert_eq!(
                (stats.hits, stats.misses, stats.uncacheable),
                totals,
                "{log}"
            );
            assert_eq!(stats.breakdown, None, "{log}");
        }
    }
}

crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../../../integration/ccache.rs"]
    mod tests;
}

//! Optional, lane-local C++ object cache. Stage the tool through the same
//! verified archive path as other offline inputs. Only steps execute it.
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
        logs: &Path,
        cancel: &Cancel,
        cache: PathBuf,
    ) -> Result<CxxTools, String> {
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
                self.sources_dir(),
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
        Ok(CxxTools {
            launcher,
            ccache,
            cache,
        })
    }
}

// Direct drivers hash CXX's absolute path and contents into their toolchain
// directory. Keep both stable across slots. The profile already grants this
// source root read-only. Concurrent publishers rename identical complete files.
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

// On Apple platforms the compiler on PATH may be a dispatch stub. Include
// the actual tool as well. Resolve and hash it once inside the step profile.
pub(crate) const APPLE_COMPILER: &str = r#"
if tool=$(xcrun --find clang++) && digest=$("$HGL_AI_CCACHE" --hash-file "$tool") && [ -n "$digest" ]; then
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
    let Some((tools, job)) = tools.zip(ws.job.as_ref()) else {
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
        ("CCACHE_CONFIGPATH", "/dev/null".into()),
        ("CCACHE_DIR", tools.cache.display().to_string()),
        ("CCACHE_MAXSIZE", "32G".into()),
        ("CCACHE_BASEDIR", job.clone()),
        ("CCACHE_NAMESPACE", format!("{repo}:{}", config.mode)),
        ("CCACHE_COMPILERCHECK", "content".into()),
        ("CCACHE_TEMPDIR", scratch.into()),
        ("CCACHE_STATSLOG", format!("{scratch}/{LOG}")),
    ] {
        set(env, key, value);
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

/// Offline replay of the compiler driver's PCH and Ninja command lines.
#[cfg(all(test, feature = "integration-tests"))]
#[test]
#[ignore = "requires the recipe's platform archive in HGL_AI_TEST_CCACHE_ARCHIVE and C++ compiler"]
fn cross_job_objects_follow_compiler_inputs() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let local = Local::new(root.join("lane"), Default::default(), Default::default());
    let recipe =
        crate::Recipe::parse(include_str!("../../../../../recipes/hgl-compiler.toml")).unwrap();
    let (step, suffix) = if cfg!(target_os = "macos") {
        ("macos-sdk-plain", "pch")
    } else {
        ("sdk-plain", "gch")
    };
    let step = recipe.steps.iter().find(|s| s.name == step).unwrap();
    let mut config = step.cxx_cache.clone().unwrap();
    let source = recipe
        .sources
        .iter()
        .find(|s| s.name == config.source)
        .unwrap();
    let archive = std::env::var_os("HGL_AI_TEST_CCACHE_ARCHIVE").unwrap();
    let archives = crate::exec::source::archive_dir(&local.sources_dir()).unwrap();
    fs::copy(archive, archives.join(&source.sha256)).unwrap();
    let objects = root.join("objects");
    for (i, (mode, header, flag, hits)) in [
        ("plain", 1, 1, 0),
        ("plain", 1, 1, 2),
        ("sanitize", 1, 1, 0),
        ("plain", 2, 1, 0),
        ("plain", 1, 2, 0),
        ("plain", 1, 1, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let job = root.join(format!("job-{i}"));
        let work = job.join(format!("programs/{i}"));
        fs::create_dir_all(&work).unwrap();
        let path = job.display().to_string();
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            tmp: path.clone(),
            job: Some(path.clone()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        let tools = local
            .ccache_tools(&ws, source, &job, &Cancel::default(), objects.clone())
            .unwrap();
        config.mode = mode.into();
        let mut env = vec![("CXX".into(), step.env["CXX"].clone())];
        configure(&config, Some(&tools), &ws, &recipe.repo, &path, &mut env);
        let pch = job.join("fixed.h");
        fs::write(&pch, "#include \"value.h\"\n").unwrap();
        fs::write(job.join("value.h"), format!("#define VALUE {header}\n")).unwrap();
        fs::write(work.join("module.cpp"), "int f() { return VALUE + FLAG; }").unwrap();
        fs::write(
            work.join("entry.cpp"),
            "#include <value.h>\nint main() {return VALUE + FLAG;}",
        )
        .unwrap();
        let status = Command::new("/bin/sh")
            .current_dir(&work)
            .envs(env)
            .env("PCH", &pch)
            .env("SUFFIX", suffix)
            .env("FLAG", flag.to_string())
            .arg("-ec")
            .arg(
                r#"
                set -- -std=c++23 -g -I "$CCACHE_BASEDIR" "-DFLAG=$FLAG"
                "$CXX" "$@" -x c++-header "$PCH" -o "$PCH.$SUFFIX"
                "$CXX" "$@" -include "$PCH" -MD -MF module.d -c module.cpp -o module.o
                "$CXX" "$@" -MD -MF entry.d -c entry.cpp -o entry.o
                "$CXX" module.o entry.o -o demo
            "#,
            )
            .status()
            .unwrap();
        assert!(status.success());
        let counts = stats(&ws, &path).unwrap();
        assert_eq!((counts.hits, counts.misses), (hits, 2 - hits), "job {i}");
    }
}

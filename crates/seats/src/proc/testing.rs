use super::CmdSpec;
#[cfg(feature = "integration-tests")]
use super::{Duration, Limits, Method, Stop, watch};

/// A value of `HGL_AI_TURN` unique per process and per call, as `Bridge::next_turn_id`
/// makes: `reap` kills every process carrying a turn's marker, so a fixed one lets two
/// test runs on one host kill each other's children (hgl-ai#77, hgl-ai#72).
#[cfg(feature = "integration-tests")]
pub fn marker(name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("test-{name}-{}-{n}", std::process::id())
}

pub fn sh(script: &str, cwd: &std::path::Path) -> CmdSpec {
    CmdSpec {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: vec![],
        isolated: false,
        cwd: cwd.to_path_buf(),
        input: vec![],
    }
}

#[cfg(feature = "integration-tests")]
pub fn limits(timeout_ms: u64, method: Method) -> Limits {
    Limits {
        mem_bytes: 4 << 30,
        cpus: None,
        deadline: tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
        kill_grace: Duration::from_millis(500),
        max_line: 1024,
        method: Some(method),
    }
}

#[cfg(feature = "integration-tests")]
pub fn no_stop() -> watch::Receiver<Stop> {
    watch::channel(Stop::None).1
}

#[cfg(feature = "integration-tests")]
pub fn pids(p: &std::path::Path) -> Vec<i32> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

#[cfg(feature = "integration-tests")]
pub fn methods() -> Vec<Method> {
    let mut m = vec![Method::Rlimit];
    if Method::detect() == Method::Scope {
        m.push(Method::Scope);
    }
    m
}

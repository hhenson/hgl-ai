use std::time::Duration;
/// A memory and time cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapSpec {
    /// Memory limit of the whole tree, in bytes.
    pub mem_bytes: u64,
    /// Time limit from the start; `None` for no limit.
    pub time: Option<Duration>,
    /// Grace between TERM and KILL when the time limit is reached or the run is stopped.
    pub kill_after: Duration,
    /// [`Method::Rlimit`]: also give each process an address-space limit of `mem_bytes`.
    /// Off for sanitizer builds (ASan, TSan reserve terabytes of address space); the
    /// resident-memory watchdog still limits the tree.
    pub address_limit: bool,
    /// Whether the pool of builds and tests holds the memory already (hgl-ai#3051).
    pub pooled: bool,
}

impl CapSpec {
    pub const DEFAULT_KILL_AFTER: Duration = Duration::from_secs(10);

    /// A memory cap with no time limit and the default grace.
    pub fn new(mem_bytes: u64) -> CapSpec {
        CapSpec {
            mem_bytes,
            time: None,
            kill_after: CapSpec::DEFAULT_KILL_AFTER,
            address_limit: true,
            pooled: false,
        }
    }

    pub fn with_pooled(self, pooled: bool) -> CapSpec {
        CapSpec { pooled, ..self }
    }

    pub fn with_address_limit(self, address_limit: bool) -> CapSpec {
        CapSpec {
            address_limit,
            ..self
        }
    }

    pub fn with_time(self, time: Duration) -> CapSpec {
        CapSpec {
            time: Some(time),
            ..self
        }
    }

    pub fn with_kill_after(self, kill_after: Duration) -> CapSpec {
        CapSpec { kill_after, ..self }
    }
}
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    if d.subsec_nanos() != 0 {
        format!("{:.1}s", d.as_secs_f64())
    } else if s != 0 && s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s != 0 && s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// How the memory cap is enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    #[cfg(windows)]
    Job,
    /// A systemd user scope: one cgroup limit for the whole tree (Linux).
    Scope,
    /// A per-process address-space limit and a sampled watchdog over the tree.
    Rlimit,
}
/// Format bytes like `numfmt --to=iec`: `16G`, `512M`, `1.5G`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    let mut unit = None;
    let mut value = bytes as f64;
    for u in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = Some(u);
    }
    let Some(u) = unit else {
        return bytes.to_string();
    };
    if value.fract() == 0.0 {
        format!("{value:.0}{u}")
    } else if value < 10.0 {
        format!("{:.1}{u}", (value * 10.0).ceil() / 10.0)
    } else {
        format!("{:.0}{u}", value.ceil())
    }
}

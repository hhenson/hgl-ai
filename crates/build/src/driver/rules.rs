//! The admission figures in force (docs/build.md, Admission figures). The running builder
//! reads `[builder]` again when its configuration file changes, so the owner can correct a
//! figure at once, without a restart or a handover (hgl-ai#3066). Running steps keep what
//! they were granted; a file that cannot be used changes nothing.
use hgl_ai_config::figures::Figures;
use hgl_ai_proto::{redact::single_line, utc_now_stamp};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

const GIB: u64 = 1 << 30;

/// Memory the host keeps outside the step pool: `step_reserve_gib` where set, so a
/// build-only Mac can give steps nearly all of it (hgl-ai#2364); else 24 GiB on
/// Linux and an eighth of RAM on macOS.
pub(super) fn host_reserve(ram: u64, configured: Option<u32>, linux: bool) -> u64 {
    match configured {
        Some(gib) => u64::from(gib) * GIB,
        None if linux => 24 * GIB,
        None => ram / 8,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rules {
    /// The pool: `step_memory_gib`, at most physical memory less the reserve.
    pub total: u64,
    pub reserve: u64,
    /// `Duration::MAX` with the rule off: no request holds back a later one that fits.
    pub backfill: Duration,
    /// A step asking at most `small` may pass a request that does not fit after its
    /// backfill bound, while such steps hold at most `small_total` (hgl-ai#3150).
    pub small: u64,
    pub small_total: u64,
    pub figures: Figures,
}

impl Rules {
    pub fn new(ram: u64, b: &hgl_ai_config::Builder) -> Result<Self, String> {
        let gib = b
            .step_memory_gib
            .ok_or("builder.step_memory_gib is unset: ending the pool needs a handover")?;
        let reserve = host_reserve(ram, b.step_reserve_gib, cfg!(target_os = "linux"));
        let total = (u64::from(gib) * GIB).min(ram.saturating_sub(reserve));
        if total == 0 {
            return Err("builder.step_reserve_gib leaves no memory for steps".into());
        }
        let figures = Figures::new(b)?;
        Ok(Self {
            reserve,
            backfill: match figures.step_backfill_seconds {
                0 => Duration::MAX,
                n => Duration::from_secs(n.into()),
            },
            small: u64::from(figures.step_small_mib) << 20,
            small_total: u64::from(figures.step_small_total_mib) << 20,
            figures,
            ..Self::scripted(total)
        })
    }

    /// The default figures over a pool of any size, where no step passes another.
    pub fn scripted(total: u64) -> Self {
        Self {
            total,
            reserve: 0,
            backfill: Duration::from_secs(120),
            small: 0,
            small_total: 0,
            figures: Figures::default(),
        }
    }

    pub fn poll(&self) -> Duration {
        Duration::from_millis(self.figures.step_poll_ms.into())
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        let gib = |bytes: u64| ((bytes as f64 / GIB as f64 * 10.0).round() / 10.0).to_string();
        let mut rows = vec![
            ("step_memory_gib", gib(self.total)),
            ("step_reserve_gib", gib(self.reserve)),
        ];
        rows.extend(self.figures.rows());
        rows
    }
}

/// The rules in force and the file they come from.
pub(super) struct Live {
    pub rules: Rules,
    pub ram: u64,
    pub file: Option<PathBuf>,
    /// The version last read and usable: a rename gives a new inode, an edit a new time
    /// or size. A refused file is read again at each check, since what refused it can
    /// change without a new version (a `chmod`, a read error that passes).
    seen: Option<(u64, i64, i64, u64)>,
    since: String,
    /// Why the file as it is now is not in force, and when that was found.
    refused: Option<(String, String)>,
}

impl Live {
    pub fn new(rules: Rules) -> Self {
        Self {
            rules,
            // A scripted pool is bounded by its figures alone.
            ram: u64::MAX,
            file: None,
            seen: None,
            since: format!("unchanged since the builder started {}", utc_now_stamp()),
            refused: None,
        }
    }

    /// Read a changed file. Returns the former rules when others are now in force.
    pub fn reload(&mut self) -> Option<Rules> {
        let file = self.file.as_ref()?;
        let version = std::fs::metadata(file)
            .map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.size()))
            .ok();
        if version.is_some() && version == self.seen {
            return None;
        }
        let read = hgl_ai_config::Config::load(file)
            .map_err(|e| e.to_string())
            .and_then(|cfg| Rules::new(self.ram, &cfg.builder));
        let new = match read {
            Ok(rules) => {
                self.seen = version;
                rules
            }
            Err(why) => {
                self.seen = None;
                // Only the first line: the rest of a parse error quotes the file.
                let why = single_line(why.lines().next().unwrap_or(""), 200);
                if self.refused.as_ref().is_none_or(|(_, old)| *old != why) {
                    tracing::warn!("the last good step figures stay in force: {why}");
                    self.refused = Some((utc_now_stamp(), why));
                }
                return None;
            }
        };
        if self.refused.take().is_some() {
            tracing::info!("the configuration file is usable again");
        }
        if new == self.rules {
            return None;
        }
        for ((key, old), (_, new)) in self.rules.rows().into_iter().zip(new.rows()) {
            if old != new {
                tracing::info!("builder.{key} changed from {old} to {new}");
            }
        }
        self.since = format!("changed {}", utc_now_stamp());
        Some(std::mem::replace(&mut self.rules, new))
    }

    /// The figures in force, when they last changed, and a file that is not in force.
    pub fn text(&self) -> String {
        let rows = self.rules.rows().into_iter();
        let mut text = rows.map(|(k, v)| format!("{k}={v} ")).collect::<String>();
        text += &format!("({})", self.since);
        if let Some((at, why)) = &self.refused {
            text += &format!("; configuration file refused {at}, these figures stay: {why}");
        }
        text
    }
}

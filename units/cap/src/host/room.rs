//! The rule: whether the host has room for a cap. It reads nothing of the host itself.

use std::time::Duration;

use super::entry::Entry;
use crate::format_size;

/// Default movement threshold (`held_step_mib`) before a share updates what it holds.
pub const DEFAULT_HELD_STEP_MIB: u32 = 64;
/// Default [`Settings::held_step`] in bytes.
pub const DEFAULT_HELD_STEP: u64 = (DEFAULT_HELD_STEP_MIB as u64) << 20;
/// Default share of total remaining growth held back across running caps (`growth_percent`).
pub const DEFAULT_GROWTH_PERCENT: u32 = 25;
/// Default minimum share of the largest running cap's remaining growth held back
/// (`growth_largest_percent`).
pub const DEFAULT_GROWTH_LARGEST_PERCENT: u32 = 100;
/// Default expectation ceiling (MiB) below which a cap skips the wait line (`small_mib`).
pub const DEFAULT_SMALL_MIB: u32 = 1024;
/// Default [`Settings::small`] in bytes.
pub const DEFAULT_SMALL: u64 = (DEFAULT_SMALL_MIB as u64) << 20;
/// Default share of expectation that must be available to start alone (`alone_percent`).
pub const DEFAULT_ALONE_PERCENT: u32 = 50;
/// Default time a cap waits alone for available memory before ending 125 (`alone_wait`).
pub const DEFAULT_ALONE_WAIT: Duration = Duration::from_secs(30 * 60);

/// How running shares count against the host's memory (`[cap] count`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Count {
    /// Legacy rule: count `count_percent` of each running cap's limit, require
    /// `reserve_gib` plus `start_percent` of the cap's limit available, and order
    /// waiting caps oldest-first.
    #[default]
    Size,
    /// Section 2 rule: count what running shares hold plus a share of remaining growth,
    /// require available memory less `reserve_gib` and held-back growth to cover the
    /// cap's expectation, order by `--rank` then age (skipping small runs), and apply
    /// the alone-on-host rule.
    Held,
}

impl Count {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Held => "held",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        match text {
            "size" => Ok(Self::Size),
            "held" => Ok(Self::Held),
            _ => Err("cap.count must be \"size\" or \"held\"".into()),
        }
    }
}

/// The host's settings for caps: `[cap]` of its configuration, by the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Whether running shares count by `size` (legacy) or `held` (section 2).
    pub count: Count,
    /// Bytes all running caps may hold together (`total_gib`),
    pub total: u64,
    /// each counted at this part of its size (`count_percent`): few come near their limit.
    pub count_percent: u32,
    /// Bytes that stay available when a cap starts (`reserve_gib`), beside
    pub reserve: u64,
    /// this part of its size (used when `count = "size"`).
    pub start_percent: u32,
    /// Share of all running caps' remaining growth held back (`growth_percent`, `count = "held"`).
    pub growth_percent: u32,
    /// Floor on held-back growth as a share of the largest running cap's growth
    /// (`growth_largest_percent`, `count = "held"`).
    pub growth_largest_percent: u32,
    /// Runs expecting at most this many bytes skip the wait line (`small_mib`, `count = "held"`).
    /// Zero disables skipping.
    pub small: u64,
    /// Share of expectation that must be available (beyond `reserve`) to start alone
    /// (`alone_percent`, `count = "held"`).
    pub alone_percent: u32,
    /// How long a cap waits alone for available memory before ending 125 (`alone_wait`,
    /// `count = "held"`).
    pub alone_wait: Duration,
    /// How long a waiting cap keeps later ones from starting; zero: not at all.
    pub block_for: Duration,
    /// Time between two checks of a waiting cap, at most: it also checks before each line.
    pub recheck: Duration,
    /// How often a waiting cap says what it waits for.
    pub report_every: Duration,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them.
    pub slice_wait: Duration,
    /// Bytes held memory must move before a running share updates its name (`held_step_mib`).
    pub held_step: u64,
}

impl Settings {
    /// What caps of `bytes` together count against [`Settings::total`] under `count = "size"`,
    /// and the default expectation when `--expect` is omitted.
    pub(crate) fn counted(&self, bytes: u64) -> u64 {
        percent_ceil(bytes, self.count_percent)
    }

    /// Host ceiling under `count = "held"`: `min(total_gib, RAM - reserve_gib)`.
    pub(crate) fn effective_total(&self, ram: u64) -> u64 {
        self.total.min(ram.saturating_sub(self.reserve))
    }

    /// Bytes of available memory (beyond `reserve`) needed for a cap expecting `expect`
    /// to start alone on the host under `count = "held"`.
    pub(crate) fn alone_need(&self, expect: u64) -> u64 {
        percent_ceil(expect, self.alone_percent)
    }

    /// The names of the settings behind a `count = "size"` sum, for a message.
    pub(super) fn sum_of(&self) -> String {
        match self.count_percent {
            100 => "cap.total_gib".into(),
            part => format!("cap.total_gib, each counted at {part}% cap.count_percent"),
        }
    }

    /// What must be available for a cap of this size to start under `count = "size"`.
    pub(crate) fn needs(&self, bytes: u64) -> u64 {
        self.reserve
            .saturating_add(percent_ceil(bytes, self.start_percent))
    }

    /// How [`Settings::needs`] comes about, for a message.
    pub(super) fn needed(&self, bytes: u64) -> String {
        format!(
            "{} available ({} cap.reserve_gib and {}% cap.start_percent)",
            tenths(self.needs(bytes), true),
            format_size(self.reserve),
            self.start_percent
        )
    }
}

fn percent_ceil(bytes: u64, percent: u32) -> u64 {
    let part = (u128::from(bytes) * u128::from(percent)).div_ceil(100);
    u64::try_from(part).unwrap_or(u64::MAX)
}

/// `bytes` with at most one decimal, rounded up or down. With what is needed rounded up
/// and what there is rounded down, a message never shows a shortfall as two equal sizes.
pub(crate) fn tenths(bytes: u64, up: bool) -> String {
    let units = [(50, "P"), (40, "T"), (30, "G"), (20, "M"), (10, "K")];
    let Some((shift, unit)) = units.into_iter().find(|(shift, _)| bytes >> shift != 0) else {
        return bytes.to_string();
    };
    let (ten, one) = (u128::from(bytes) * 10, 1u128 << shift);
    let n = if up { ten.div_ceil(one) } else { ten / one };
    match n % 10 {
        0 => format!("{}{unit}", n / 10),
        tenth => format!("{}.{tenth}{unit}", n / 10),
    }
}

/// What a running share holds, and the growth it may still need (moved from builder's
/// `Hold` of hgl-ai#2904 / #3008).
///
/// The total expects growth as far as the expectation exceeds the most the run has held
/// so far (`most`). Available memory expects regrowth up to the whole expectation from
/// what it holds now (`held`), since a run past one peak can reach another while a
/// competing run runs. Each pays the part [`Growth::held`] gives. Before a share has
/// published a reading (`held == 0 && most == 0`), it gets no credit: both total and
/// available memory pay its expectation whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hold {
    /// Charged against the host total: held bytes, or the whole expectation before the
    /// first sample.
    pub charged: u64,
    /// Growth the total still expects (`expect - most`, 0 before the first sample).
    pub growth: u64,
    /// Growth available memory still expects (`expect - held`, 0 before the first sample).
    pub regrowth: u64,
    /// Charged whole against available memory before the first sample (`expect`, else 0).
    pub unsampled: u64,
}

impl Hold {
    pub(super) fn from_entry(entry: &Entry) -> Self {
        Self::new(entry.expect, entry.held, entry.most)
    }

    pub(super) fn new(expect: u64, held: u64, most: u64) -> Self {
        if held == 0 && most == 0 {
            return Self {
                charged: expect,
                growth: 0,
                regrowth: 0,
                unsampled: expect,
            };
        }
        let reached = most.max(held);
        Self {
            charged: held,
            growth: expect.saturating_sub(reached),
            regrowth: expect.saturating_sub(held),
            unsampled: 0,
        }
    }
}

/// The growth all running shares may still need (moved from builder's `Growth` of
/// hgl-ai#3066 / #3128).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Growth {
    total: u64,
    largest: u64,
}

impl Growth {
    pub(super) fn add(&mut self, bytes: u64) {
        self.total = self.total.saturating_add(bytes);
        self.largest = self.largest.max(bytes);
    }

    /// What to hold back: `percent` (`growth_percent`) of the sum, and at least `least`
    /// percent (`growth_largest_percent`) of the largest growth of one share, both
    /// rounded up. Peaks are short and rarely coincide, so the whole sum idles the host;
    /// any one run can still reach its expectation.
    pub(super) fn held(self, percent: u32, least: u32) -> u64 {
        percent_ceil(self.total, percent).max(percent_ceil(self.largest, least))
    }
}

/// Aggregated `count = "held"` figures across all currently running shares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeldSummary {
    /// Sum of [`Hold::charged`] across running shares (live held + unsampled expectations).
    pub charged: u64,
    /// Held-back remaining growth (`Growth::held`) against the host total.
    pub growth: u64,
    /// Total counted against `effective_total`: `charged + growth`.
    pub counted: u64,
    /// Held-back regrowth (`Growth::held`) against available memory.
    pub regrowth: u64,
    /// Sum of [`Hold::unsampled`] across running shares.
    pub unsampled: u64,
    /// Total deducted from `available - reserve`: `unsampled + regrowth`.
    pub available_holdback: u64,
}

pub(super) fn held_summary(running: &[Entry], settings: &Settings) -> HeldSummary {
    let mut charged = 0u64;
    let mut unsampled = 0u64;
    let mut growth = Growth::default();
    let mut regrowth = Growth::default();
    for entry in running {
        let hold = Hold::from_entry(entry);
        charged = charged.saturating_add(hold.charged);
        unsampled = unsampled.saturating_add(hold.unsampled);
        growth.add(hold.growth);
        regrowth.add(hold.regrowth);
    }
    let growth_held = growth.held(settings.growth_percent, settings.growth_largest_percent);
    let regrowth_held = regrowth.held(settings.growth_percent, settings.growth_largest_percent);
    HeldSummary {
        charged,
        growth: growth_held,
        counted: charged.saturating_add(growth_held),
        regrowth: regrowth_held,
        unsampled,
        available_holdback: unsampled.saturating_add(regrowth_held),
    }
}

/// Side-by-side summary of both `size` and `held` sums over a snapshot of host shares,
/// reported by `hgl-ai cap health`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SharesSummary {
    pub count: Count,
    pub running: usize,
    pub waiting: usize,
    pub size_counted: u64,
    pub size_total: u64,
    pub held: HeldSummary,
    pub held_total: u64,
    pub reserve: u64,
}

impl SharesSummary {
    pub(super) fn from_entries(all: &[Entry], settings: &Settings, ram: Option<u64>) -> Self {
        let running: Vec<Entry> = all.iter().copied().filter(|e| e.running).collect();
        let waiting = all.len().saturating_sub(running.len());
        let size_counted = settings.counted(sum(&running));
        let held = held_summary(&running, settings);
        let held_total = ram.map_or(settings.total, |r| settings.effective_total(r));
        Self {
            count: settings.count,
            running: running.len(),
            waiting,
            size_counted,
            size_total: settings.total,
            held,
            held_total,
            reserve: settings.reserve,
        }
    }
}

/// Result of the first part of the rule (`within_total`), passed into [`room`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TotalCheck {
    pub counted: u64,
    pub total: u64,
    pub holdback: u64,
    pub running_empty: bool,
}

/// Why a cap waits.
#[derive(Debug)]
pub(super) enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The running caps, these, leave too little of the host total.
    Sum {
        running: Vec<Entry>,
        counted: u64,
        total: u64,
    },
    /// Too little memory is available: this much, alongside what running caps count.
    Memory {
        available: u64,
        need: u64,
        counted: u64,
        total: u64,
        /// `true` under `count = "held"` when no other cap is running (`alone_wait` applies).
        alone: bool,
        holdback: u64,
    },
    /// The highest-priority waiting cap and the number that go before this one.
    Behind {
        first: Entry,
        ahead: u32,
        available: u64,
        counted: u64,
        total: u64,
    },
}

impl Wait {
    /// The next cap in line checks soon enough to follow a short command.
    /// Those further back check less often.
    pub(super) fn pause(&self, recheck: Duration) -> Duration {
        match self {
            Self::Busy => crate::POLL,
            Self::Sum { .. } | Self::Memory { .. } => recheck,
            Self::Behind { ahead, .. } => crate::POLL.saturating_mul(*ahead).min(recheck),
        }
    }
}

pub(super) fn sum(running: &[Entry]) -> u64 {
    let sizes = running.iter().map(|e| e.limit);
    sizes.fold(0, u64::saturating_add)
}

/// The first part of the rule: whether `me` and the running of `all` the host's caps stay
/// within the host total. It needs no figure of the host's available memory, so none is
/// read for a cap that fails here.
pub(super) fn within_total(
    me: &Entry,
    all: &[Entry],
    ram: u64,
    settings: &Settings,
) -> Result<TotalCheck, Wait> {
    let running: Vec<_> = all.iter().copied().filter(|e| e.running).collect();
    let running_empty = running.is_empty();
    match settings.count {
        Count::Size => {
            let total = sum(&running);
            let counted = settings.counted(total);
            if settings.counted(total.saturating_add(me.limit)) > settings.total {
                return Err(Wait::Sum {
                    running,
                    counted,
                    total: settings.total,
                });
            }
            Ok(TotalCheck {
                counted,
                total: settings.total,
                holdback: 0,
                running_empty,
            })
        }
        Count::Held => {
            let summary = held_summary(&running, settings);
            let ceiling = settings.effective_total(ram);
            if summary.counted.saturating_add(me.expect) > ceiling {
                return Err(Wait::Sum {
                    running,
                    counted: summary.counted,
                    total: ceiling,
                });
            }
            Ok(TotalCheck {
                counted: summary.counted,
                total: ceiling,
                holdback: summary.available_holdback,
                running_empty,
            })
        }
    }
}

/// The rest of the rule, for a cap that is [`within_total`]: whether `available` bytes are
/// enough for `me`, and no higher-priority/older one of `all` the host's caps goes first
/// at `now`.
pub(super) fn room(
    me: &Entry,
    all: &[Entry],
    available: u64,
    check: TotalCheck,
    now: u64,
    settings: &Settings,
) -> Result<(), Wait> {
    match settings.count {
        Count::Size => {
            let need = settings.needs(me.limit);
            if available < need {
                return Err(Wait::Memory {
                    available,
                    need,
                    counted: check.counted,
                    total: check.total,
                    alone: false,
                    holdback: 0,
                });
            }
            let blockers = all
                .iter()
                .filter(|w| !w.running && w.before(me) && w.age(now) < settings.block_for);
            if let Some(first) = blockers.clone().min_by_key(|w| (w.since, w.pid, w.n)) {
                let ahead = u32::try_from(blockers.count()).unwrap_or(u32::MAX);
                return Err(Wait::Behind {
                    first: *first,
                    ahead,
                    available,
                    counted: check.counted,
                    total: check.total,
                });
            }
            Ok(())
        }
        Count::Held => {
            let (need, alone, holdback) = if check.running_empty {
                (
                    settings
                        .reserve
                        .saturating_add(settings.alone_need(me.expect)),
                    true,
                    0,
                )
            } else {
                (
                    settings
                        .reserve
                        .saturating_add(check.holdback)
                        .saturating_add(me.expect),
                    false,
                    check.holdback,
                )
            };
            if available < need {
                return Err(Wait::Memory {
                    available,
                    need,
                    counted: check.counted,
                    total: check.total,
                    alone,
                    holdback,
                });
            }
            if me.expect > settings.small {
                let blockers = all.iter().filter(|w| {
                    !w.running && w.before_ranked(me) && w.age(now) < settings.block_for
                });
                if let Some(first) = blockers
                    .clone()
                    .min_by_key(|w| (w.rank, w.since, w.pid, w.n))
                {
                    let ahead = u32::try_from(blockers.count()).unwrap_or(u32::MAX);
                    return Err(Wait::Behind {
                        first: *first,
                        ahead,
                        available,
                        counted: check.counted,
                        total: check.total,
                    });
                }
            }
            Ok(())
        }
    }
}

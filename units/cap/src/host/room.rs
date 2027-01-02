//! The rule: whether the host has room for a cap. It reads nothing of the host itself.

use std::time::Duration;

use super::entry::Entry;
use crate::format_size;

/// Default movement threshold (`held_step_mib`) before a share updates what it holds.
pub const DEFAULT_HELD_STEP_MIB: u32 = 64;
/// Default [`Settings::held_step`] in bytes.
pub const DEFAULT_HELD_STEP: u64 = (DEFAULT_HELD_STEP_MIB as u64) << 20;

/// The host's settings for caps: `[cap]` of its configuration, by the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Bytes all running caps may hold together (`total_gib`),
    pub total: u64,
    /// each counted at this part of its size (`count_percent`): few come near their limit.
    pub count_percent: u32,
    /// Bytes that stay available when a cap starts (`reserve_gib`), beside
    pub reserve: u64,
    /// this part of its size.
    pub start_percent: u32,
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
    /// What caps of `bytes` together count against [`Settings::total`].
    pub(crate) fn counted(&self, bytes: u64) -> u64 {
        let part = (u128::from(bytes) * u128::from(self.count_percent)).div_ceil(100);
        u64::try_from(part).unwrap_or(u64::MAX)
    }

    /// The names of the settings behind a sum, for a message.
    pub(super) fn sum_of(&self) -> String {
        match self.count_percent {
            100 => "cap.total_gib".into(),
            part => format!("cap.total_gib, each counted at {part}% cap.count_percent"),
        }
    }

    /// What must be available for a cap of this size to start.
    pub(crate) fn needs(&self, bytes: u64) -> u64 {
        let start = (u128::from(bytes) * u128::from(self.start_percent)).div_ceil(100);
        self.reserve
            .saturating_add(u64::try_from(start).unwrap_or(u64::MAX))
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

/// `bytes` with at most one decimal, rounded up or down. With what is needed rounded up
/// and what there is rounded down, a message never shows a shortfall as two equal sizes.
pub(super) fn tenths(bytes: u64, up: bool) -> String {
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

/// Why a cap waits.
#[derive(Debug)]
pub(super) enum Wait {
    /// Another cap is being checked.
    Busy,
    /// The running caps, these, leave too little of [`Settings::total`].
    Sum(Vec<Entry>),
    /// Too little memory is available: this much, alongside what running caps count.
    Memory { available: u64, counted: u64 },
    /// The oldest waiting cap and the number that go before this one.
    Behind {
        first: Entry,
        ahead: u32,
        available: u64,
        counted: u64,
    },
}

impl Wait {
    /// The next cap in line checks soon enough to follow a short command.
    /// Those further back check less often.
    pub(super) fn pause(&self, recheck: Duration) -> Duration {
        match self {
            Self::Busy => crate::POLL,
            Self::Sum(_) | Self::Memory { .. } => recheck,
            Self::Behind { ahead, .. } => crate::POLL.saturating_mul(*ahead).min(recheck),
        }
    }
}

pub(super) fn sum(running: &[Entry]) -> u64 {
    let sizes = running.iter().map(|e| e.limit);
    sizes.fold(0, u64::saturating_add)
}

/// The first part of the rule: whether `me` and the running of `all` the host's caps stay
/// within [`Settings::total`]. It needs no figure of the host's memory, so none is read for
/// a cap that fails here.
pub(super) fn within_total(me: &Entry, all: &[Entry], settings: &Settings) -> Result<u64, Wait> {
    let running: Vec<_> = all.iter().copied().filter(|e| e.running).collect();
    let total = sum(&running);
    if settings.counted(total.saturating_add(me.limit)) > settings.total {
        return Err(Wait::Sum(running));
    }
    Ok(settings.counted(total))
}

/// The rest of the rule, for a cap that is [`within_total`]: whether `available` bytes are
/// enough for `me`, and no older one of `all` the host's caps goes first at `now`.
pub(super) fn room(
    me: &Entry,
    all: &[Entry],
    available: u64,
    counted: u64,
    now: u64,
    settings: &Settings,
) -> Result<(), Wait> {
    if available < settings.needs(me.limit) {
        return Err(Wait::Memory { available, counted });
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
            counted,
        });
    }
    Ok(())
}

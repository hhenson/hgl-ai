//! The newest refused Readies, for the health check `ready`. A task's refusal goes
//! once a Ready of that task is taken. The log has each of them.
use super::{Hub, Ingress, rows::Rows};
use crate::adaptor::figures::Source;
use hgl_ai_kit::{Check, Time, clock::utc_stamp, redact::redact};
use serde::Deserialize;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// `[forge.refused]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// So many tasks with a refused Ready are kept and shown, the newest first.
    pub shown: u8,
    /// So many characters of a quoted name or list stand in a refusal.
    pub quoted: u16,
    /// After so many seconds a second read of the forge's histories that shows the same
    /// settles what only their lag speaks against.
    pub settle_s: u32,
    /// A Ready whose head they do not prove for so many seconds is refused.
    pub unproved_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            shown: 5,
            quoted: 300,
            settle_s: 60,
            unproved_s: 300,
        }
    }
}

impl Figures {
    pub(in crate::adaptor) fn valid(self) -> crate::Result<Self> {
        if self.shown == 0 || self.quoted == 0 || self.settle_s == 0 {
            return Err(crate::invalid("a figure of [forge.refused] is 0"));
        }
        if self.unproved_s <= self.settle_s {
            return Err(crate::invalid(
                "unproved_s of [forge.refused] is not above its settle_s",
            ));
        }
        Ok(self)
    }
}

struct Refusal {
    task: String,
    why: String,
    at: Time,
}

pub(in crate::adaptor) struct Refusals {
    figures: Source<Figures>,
    newest: Mutex<VecDeque<Refusal>>,
}

impl Refusals {
    pub(in crate::adaptor) fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.refused.valid()),
            newest: Mutex::default(),
        }
    }

    fn newest(&self) -> MutexGuard<'_, VecDeque<Refusal>> {
        self.newest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(in crate::adaptor) fn figures(&self) -> Figures {
        self.figures.now().0
    }

    pub(super) fn quoted(&self) -> usize {
        self.figures().quoted.into()
    }

    pub(super) fn add(&self, hub: &dyn Hub, task: String, why: &str) {
        let shown = self.figures.now().0.shown.into();
        let mut newest = self.newest();
        newest.retain(|refusal| refusal.task != task);
        newest.push_front(Refusal {
            task,
            why: redact(why),
            at: hub.clock().now(),
        });
        newest.truncate(shown);
    }

    pub(super) fn taken(&self, task: &str) {
        self.newest().retain(|refusal| refusal.task != task);
    }

    fn check(&self, rows: &Rows) -> Check {
        let (figures, wrong) = self.figures.now();
        let Figures { shown, quoted, .. } = figures;
        let (rows, unread) = rows.now();
        let newest = self.newest();
        let lines = newest.iter().take(shown.into()).map(|r| {
            let at = utc_stamp(r.at);
            format!("; {} refused {at}: {}", r.task, r.why)
        });
        let lines = lines.collect::<String>();
        let figures = format!(
            "{} repositories, shown {shown}, quoted {quoted}",
            rows.len()
        );
        match wrong.or(unread) {
            Some(why) => Check::warn(
                "ready",
                format!("{figures}, as last read: {why}{lines}"),
                "correct [[forge.ready]] or [forge.refused] in the host file",
            ),
            None if lines.is_empty() => Check::ok("ready", figures),
            None => Check::warn(
                "ready",
                format!("{figures}{lines}"),
                "correct what each line names, then send a new Ready",
            ),
        }
    }
}

pub(super) fn check(ingress: &Ingress) -> Check {
    ingress.refusals.check(&ingress.rows)
}

/// One of a pair: the first unit or daemon, or the `-next` one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    /// `a` or `b`, as the selection file and `builder run --launchd-slot` write it.
    pub fn letter(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "a" => Some(Self::A),
            "b" => Some(Self::B),
            _ => None,
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Legacy,
    Active(Slot),
    /// The incumbent is selected until its replacement signals readiness.
    Starting(Slot),
    /// The replacement was ready. Finish retiring the other slot on retry.
    Switching(Slot),
    /// The replacement failed: it is retired, and the other slot is selected. Only the pair of
    /// Windows writes it.
    Failed(Slot),
}
impl Selection {
    /// `a`, `b`, `start a|b`, `switch a|b` or `fail a|b` (the macOS builder's journal has the
    /// same but `fail`).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(slot) = text.strip_prefix("start ") {
            return Slot::parse(slot).map(Self::Starting);
        }
        if let Some(slot) = text.strip_prefix("switch ") {
            return Slot::parse(slot).map(Self::Switching);
        }
        if let Some(slot) = text.strip_prefix("fail ") {
            return Slot::parse(slot).map(Self::Failed);
        }
        Slot::parse(text).map(Self::Active)
    }

    /// What `parse` reads. `Legacy` is no text: without a journal the first slot is selected.
    pub fn text(self) -> Option<String> {
        let (word, slot) = match self {
            Self::Legacy => return None,
            Self::Active(slot) => ("", slot),
            Self::Starting(slot) => ("start ", slot),
            Self::Switching(slot) => ("switch ", slot),
            Self::Failed(slot) => ("fail ", slot),
        };
        Some(format!("{word}{}", slot.letter()))
    }

    pub fn slot(self) -> Slot {
        match self {
            Self::Legacy => Slot::A,
            Self::Starting(replacement) | Self::Failed(replacement) => replacement.other(),
            Self::Active(slot) | Self::Switching(slot) => slot,
        }
    }
}
/// Whether the journal `text` selects the other daemon than `slot`: this one was retired
/// and launchd restarted it. A missing or unreadable journal retires nothing.
pub fn retired(slot: Slot, text: Option<&str>) -> bool {
    match text.and_then(Selection::parse) {
        Some(Selection::Active(s) | Selection::Switching(s)) => s != slot,
        Some(Selection::Failed(s)) => s == slot,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_reads_back_as_it_was_written() {
        for text in ["a", "b", "start a", "switch b", "fail a"] {
            let read = Selection::parse(text).unwrap();
            assert_eq!(read.text().as_deref(), Some(text));
        }
        assert_eq!(Selection::Legacy.text(), None);
    }

    #[test]
    fn a_restarted_daemon_is_retired_only_when_the_other_is_selected() {
        for (text, a, b) in [
            (None, false, false),
            (Some("a\n"), false, true),
            (Some("b"), true, false),
            (Some("start b\n"), false, false),
            (Some("switch b\n"), true, false),
            (Some("fail a\n"), true, false),
            (Some("fail b\n"), false, true),
            (Some("fail"), false, false),
            (Some("garbage"), false, false),
        ] {
            assert_eq!(retired(Slot::A, text), a, "{text:?}");
            assert_eq!(retired(Slot::B, text), b, "{text:?}");
        }
    }
}

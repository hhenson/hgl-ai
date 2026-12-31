//! The tester flattens its selected blocks into lines. Until it preserves their
//! boundaries (#7565), use its Start and Open rules on the saved text.
//! Copied from units/tester/src/reason.rs at 779d53cac0e0d943dc2a8798e54ff1ec7a3c1507.
use regex::Regex;
use std::sync::LazyLock;

const BLOCK: usize = 8;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("reason pattern")
}

// new-copy: exception: The units cannot link. Keep the tester's patterns until #7565.
/// A failed case of `hgl test`: its indented lines are its details.
static CASE: LazyLock<Regex> = LazyLock::new(|| regex(r"^FAILED\s+(?:rejection|executable)\s+\S"));
static PANIC: LazyLock<Regex> = LazyLock::new(|| regex(r"^thread '.*' (?:\(\d+\) )?panicked at "));
/// These begin a block wherever they are. Each is at the start of its line, so that no line
/// of quoted source begins one.
static START: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        &[
            // hgl
            r"^[^\s:{][^:]*\.hgl:\d+:\d+: ",
            // C++, CMake, ninja
            r"^[^\s{][^|│]*?: (?:fatal )?error(?: [A-Z]+\d+)?: ",
            r"^[^\s{].*undefined reference to ",
            r"^FAILED: ",
            r"^CMake Error",
            // Catch2, doctest
            r"^\S.*(?::\d+|\(\d+\)): FAILED:",
            r"^\S.*(?::\d+|\(\d+\)): (?:FATAL )?ERROR: ",
            r"^(?:\S.*)?ERROR: .* is NOT correct!",
        ]
        .join("|"),
    )
});
static ERROR: LazyLock<Regex> = LazyLock::new(|| regex(r"^error(?:\[[^\]]+\])?: (?P<msg>.+)$"));
static ASSERTION: LazyLock<Regex> = LazyLock::new(|| regex(r"^assertion (?:failed|`)"));
static PYTHON: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\w.]*(?:Error|Exception)(?:: .*)?$"));
// new-copy: exception: The saved text needs the same classification as the tester until #7565.
/// What a line begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Case,
    Panic,
    Assertion,
    Left,
    Right,
    /// `E   ` of pytest.
    Raised,
    Python,
    Other,
}

impl Start {
    fn of(t: &str) -> Option<Self> {
        let value = t.trim_start();
        Some(if CASE.is_match(t) {
            Self::Case
        } else if PANIC.is_match(t) {
            Self::Panic
        } else if ERROR.is_match(t) || START.is_match(t) {
            Self::Other
        } else if ASSERTION.is_match(t) {
            Self::Assertion
        } else if value.starts_with("left: ") {
            Self::Left
        } else if value.starts_with("right: ") {
            Self::Right
        } else if t.starts_with("E   ") {
            Self::Raised
        } else if PYTHON.is_match(t) {
            Self::Python
        } else {
            return None;
        })
    }
}

// new-copy: exception: The saved text needs the same continuation rules until #7565.
/// The block that the next line can belong to.
struct Open {
    start: Start,
    lines: usize,
    left: bool,
    right: bool,
}

impl Open {
    fn new(start: Start) -> Self {
        Self {
            start,
            lines: 1,
            left: start == Start::Left,
            right: start == Start::Right,
        }
    }

    /// Whether a line is a detail of this block, also where it could begin its own.
    fn has(&self, t: &str, start: Option<Start>) -> bool {
        if self.start == Start::Case {
            return t.starts_with(char::is_whitespace);
        }
        let Some(start) = start else { return true };
        let compares = matches!(self.start, Start::Panic | Start::Assertion);
        match start {
            Start::Case | Start::Panic | Start::Other => false,
            // The message of a panic is the line below it.
            Start::Assertion | Start::Python => self.start == Start::Panic && self.lines == 1,
            Start::Left => compares && !self.left && !self.right,
            Start::Right => (compares || self.start == Start::Left) && !self.right,
            Start::Raised => self.start == Start::Raised,
        }
    }
}

/// The parser can put its first line before the selected blocks. Skip that
/// lead when a recognized start follows it. A report may have no such start.
pub(super) fn blocks(message: &str) -> (Vec<String>, usize) {
    let footer = message.lines().last().unwrap_or_default();
    let counts = footer.strip_prefix("[reasons ").and_then(|s| {
        let (total, shown) = s.split_once(", shown ")?;
        let shown = shown.strip_prefix("at most ").unwrap_or(shown);
        Some((
            total.parse::<usize>().ok()?,
            shown.split_once(';')?.0.parse::<usize>().ok()?,
        ))
    });
    let mut lines = message
        .lines()
        .take_while(|line| {
            *line != "[the last lines]"
                && !line.starts_with("[reasons ")
                && !line.starts_with("[no reason found;")
        })
        .filter(|line| !line.trim().is_empty())
        .peekable();
    let first = lines.peek().copied().unwrap_or_default();
    if counts.is_some()
        && Start::of(first).is_none()
        && lines.clone().skip(1).any(|l| Start::of(l).is_some())
    {
        lines.next();
    }
    let limit = counts.map_or(2, |(total, shown)| total.min(shown).min(2));
    let mut blocks = Vec::new();
    let mut open: Option<Open> = None;
    for line in lines {
        let start = Start::of(line);
        if let Some(block) = &mut open
            && block.lines < BLOCK
            && block.has(line, start)
        {
            block.lines += 1;
            block.left |= start == Some(Start::Left);
            block.right |= start == Some(Start::Right);
        } else {
            if blocks.len() == limit {
                break;
            }
            open = Some(Open::new(start.unwrap_or(Start::Other)));
            blocks.push(String::new());
        }
        let text = blocks.last_mut().unwrap();
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(line);
    }
    let total = counts.map_or(blocks.len(), |(total, _)| total);
    (blocks, total)
}

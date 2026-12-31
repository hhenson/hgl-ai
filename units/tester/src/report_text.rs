//! The texts of an XML report, line by line, without its markup (hgl-ai#7234). It keeps its
//! place between lines, as a tag, an attribute and a `CDATA` section can go over several.
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::parse::xml::unescape;

/// What is read of a text to tell what it is.
const READ: usize = 64 << 10;

/// Where markup begins. Only the elements of JUnit and Catch2 are tags, and another is text,
/// as in a report that does not escape it.
static MARKUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"<!\[CDATA\[|<!--|<\?[A-Za-z]|<(?P<end>/)?(?:(?P<failure>(?i:failure|error)|Exception|FatalErrorCondition)|(?P<check>Expression)|testsuites?|testcase|skipped|system-out|system-err|properties|property|Catch2TestRun|TestCase|Section|Original|Expanded|Info|Warning|Failure|OverallResults?|OverallResultsCases)(?P<after>[\s/>]|$)",
    )
    .expect("markup pattern")
});

/// What a line of a report has. A span is one of the line's bytes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Said {
    Text {
        span: Range<usize>,
        /// Whether it has entities. A `CDATA` section has none.
        xml: bool,
        /// Whether a failure begins with it.
        first: bool,
    },
    /// What this line has of the start tag of a failure.
    Piece(Range<usize>),
    /// That start tag ends, and whether its pieces are all that says what failed.
    Tag(bool),
    /// A failure ends.
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Failure,
    /// A check of Catch2, which has its place in its attributes.
    Check,
    FailureEnd,
    Other,
}

/// A tag that is being read.
struct Tag {
    kind: Kind,
    /// The first letters of the attribute that was read last.
    name: String,
    /// Whether that name has ended, and whether its `=` was read.
    ended: bool,
    equals: bool,
    quote: Option<char>,
    slash: bool,
    /// Whether its message has said something, or its check failed.
    told: bool,
}

impl Tag {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            name: String::new(),
            ended: true,
            equals: false,
            quote: None,
            slash: false,
            told: false,
        }
    }

    /// Read a character that is in no value.
    fn read(&mut self, c: char) {
        match c {
            '"' | '\'' => self.quote = Some(c),
            '=' => self.equals = true,
            '/' => self.slash = true,
            c if c.is_ascii_whitespace() => self.ended = true,
            c => {
                if self.ended || self.equals {
                    self.name.clear();
                    (self.ended, self.equals) = (false, false);
                }
                // Longer than each name that counts.
                if self.name.len() < 16 {
                    self.name.push(c);
                }
                self.slash = false;
            }
        }
    }
}

#[derive(Default)]
enum State {
    #[default]
    Text,
    /// Up to its end, `]]>`, `-->` or `?>`.
    Cdata,
    Other(&'static str),
    Tag(Tag),
}

#[derive(Default)]
pub(crate) struct Scanner {
    state: State,
    /// Whether a failure has begun whose text is still to come.
    begun: bool,
}

/// The start of a text as it reads, enough to tell what it is.
pub(crate) fn head(text: &str, xml: bool) -> Cow<'_, str> {
    let mut end = text.len().min(READ);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    match xml {
        true => unescape(&text[..end]),
        false => text[..end].into(),
    }
}

/// A line that is being read.
struct Row<'a, R, T> {
    line: &'a str,
    /// The message of a failure whose text can follow in this line.
    message: Option<Range<usize>>,
    reason: R,
    tell: T,
}

impl<R: Fn(&str) -> bool, T: FnMut(Said)> Row<'_, R, T> {
    fn say(&mut self, span: Range<usize>, xml: bool, first: bool) {
        (self.tell)(Said::Text { span, xml, first });
    }

    fn say_message(&mut self) {
        if let Some(message) = self.message.take() {
            self.say(message, true, true);
        }
    }

    fn text(&mut self, span: Range<usize>, xml: bool, begun: &mut bool) {
        if self.line[span.clone()].trim().is_empty() {
            return;
        }
        let mut first = std::mem::take(begun);
        if let Some(message) = &self.message {
            // A text that has the reason itself needs no message above it.
            let text = head(&self.line[span.clone()], xml);
            let message = head(&self.line[message.clone()], true);
            first = (self.reason)(&text) || text.trim_start().starts_with(message.trim());
            if first {
                self.message = None;
            }
            self.say_message();
        }
        self.say(span, xml, first);
    }
}

impl Scanner {
    /// A line was too long to be read whole: what it left open is not known.
    pub(crate) fn lost(&mut self) {
        self.state = State::Text;
    }

    /// Read the next line, without its line break. `reason` says whether a text is one.
    pub(crate) fn line(
        &mut self,
        line: &str,
        reason: impl Fn(&str) -> bool,
        tell: impl FnMut(Said),
    ) {
        let mut row = Row {
            line,
            message: None,
            reason,
            tell,
        };
        // Where this line's part of a tag starts.
        let (mut at, mut from) = (0, 0);
        while at < line.len() {
            let rest = &line[at..];
            match &mut self.state {
                State::Text => {
                    let Some(found) = MARKUP.captures(rest) else {
                        row.text(at..line.len(), true, &mut self.begun);
                        break;
                    };
                    let markup = found.get(0).expect("the whole match");
                    from = at + markup.start();
                    row.text(at..from, true, &mut self.begun);
                    // What ends the name is read with the attributes.
                    at += found.name("after").map_or(markup.end(), |m| m.start());
                    let named = |name| found.name(name).is_some();
                    self.state = match markup.as_str() {
                        "<![CDATA[" => State::Cdata,
                        "<!--" => State::Other("-->"),
                        s if s.starts_with("<?") => State::Other("?>"),
                        _ => State::Tag(Tag::new(match named("end") {
                            true if named("failure") => Kind::FailureEnd,
                            false if named("failure") => Kind::Failure,
                            false if named("check") => Kind::Check,
                            _ => Kind::Other,
                        })),
                    };
                }
                State::Cdata | State::Other(_) => {
                    let (end, cdata) = match self.state {
                        State::Other(end) => (end, false),
                        _ => ("]]>", true),
                    };
                    let found = rest.find(end);
                    let stop = found.map_or(line.len(), |n| at + n);
                    if cdata {
                        row.text(at..stop, false, &mut self.begun);
                    }
                    at = stop;
                    if found.is_some() {
                        at += end.len();
                        self.state = State::Text;
                    }
                }
                State::Tag(tag) => {
                    if let Some(quote) = tag.quote {
                        let found = rest.find(quote);
                        let span = at..found.map_or(line.len(), |n| at + n);
                        let value = &line[span.clone()];
                        at = span.end;
                        if found.is_some() {
                            at += 1;
                            (tag.quote, tag.slash) = (None, false);
                        }
                        match (tag.kind, tag.name.as_str()) {
                            _ if !tag.equals => {}
                            (Kind::Check, "success") => tag.told = value == "false",
                            (Kind::Failure, "message") if !value.trim().is_empty() => {
                                let first = !std::mem::replace(&mut tag.told, true);
                                match first && found.is_some() {
                                    true => row.message = Some(span),
                                    false => row.say(span, true, first),
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    let c = rest.chars().next().expect("a character");
                    // No tag holds another: this one is broken.
                    let broken = c == '<';
                    if c != '>' && !broken {
                        tag.read(c);
                        at += c.len_utf8();
                        continue;
                    }
                    at += usize::from(!broken);
                    let (kind, told, empty) = (tag.kind, tag.told, tag.slash);
                    self.state = State::Text;
                    if matches!(kind, Kind::Failure | Kind::Check) {
                        (row.tell)(Said::Piece(from..at));
                        let alone = match kind {
                            Kind::Check => told,
                            _ => empty && !told,
                        };
                        (row.tell)(Said::Tag(alone));
                        self.begun = kind == Kind::Failure && !told && !empty;
                    }
                    if kind == Kind::FailureEnd || kind == Kind::Failure && empty {
                        row.say_message();
                        (row.tell)(Said::End);
                        self.begun = false;
                    }
                }
            }
        }
        row.say_message();
        if let State::Tag(tag) = &self.state
            && matches!(tag.kind, Kind::Failure | Kind::Check)
        {
            (row.tell)(Said::Piece(from..line.len()));
        }
    }
}

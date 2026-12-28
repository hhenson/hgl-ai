//! Redaction for diagnostics and model evidence: the masking rule of every unit, once
//! (hgl-ai#3528). How a unit lays out its own text stays with the unit.

use regex::Regex;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

/// One sensitive shape each, but for the named fields of [`fields`]. Home paths are last.
/// An escaped line end can stand right before one, where `\b` alone sees no word start.
const SHAPES: [&str; 6] = [
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r"(?:\\[nrt]|\b)(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}",
    r"(?:\\[nrt]|\b)gh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}",
    r"(?:\\[nrt]|\b)(?:(?:AKIA|ASIA)[A-Z0-9]{16}|S[UAON][A-Z2-7]{54,56})\b",
    r"(?:\\[nrt]|\b)(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@",
    r#"(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+"#,
];

static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let shape = |s: &&str| Regex::new(&format!("(?is){s}")).expect("sensitive pattern");
    SHAPES.iter().map(shape).collect()
});

/// Horizontal white space, a tab also as an escape writes it.
macro_rules! blank {
    () => {
        r"(?:[ \t]|\\+(?-i:t))"
    };
}

/// The name of a field with a secret value, up to where the value starts, or the scheme of
/// a credential without a name. A name may have a prefix, as an environment variable has.
/// `seed` takes none: a failing test's `random_seed=42` is evidence. The white space after a
/// scheme is left to [`BLANK`]: the next name can start with a tab that an escape writes.
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:\\[nrt]|\b)(?:",
        r"(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r"|secret(?:[_-]access[_-]key)?|authorization)|seed)",
        r#"\\*["']?"#,
        blank!(),
        r"*[:=]{1,2}>?[ \t]*",
        r"|(?:Bearer|Basic)\b)",
    ))
    .expect("name pattern")
});

/// The white space after a scheme without a name, up to where its credential is measured.
static BLANK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(r"^(?:[ \t]+|\\+t", blank!(), "*)")).expect("blank pattern")
});

/// Whether a value under this name, as of an environment variable, is masked as a credential.
pub fn is_credential(name: &str) -> bool {
    let field = format!("{name}=");
    let whole = |m: regex::Match<'_>| m.start() == 0 && m.end() == field.len();
    NAME.find(&field).is_some_and(whole)
}

/// The scheme after a name, which is not yet the value. White space that an escape writes is
/// here and not in [`NAME`]: the next name can start with it.
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?i)^",
        blank!(),
        "*(?:(?:Bearer|Basic|Digest|Negotiate|token)",
        blank!(),
        "+)*"
    ))
    .expect("scheme pattern")
});

/// Counts the bytes that [`fields`] reads, for the test that it reads none too often.
fn read(bytes: usize) {
    #[cfg(test)]
    tests::READ.set(tests::READ.get() + bytes);
    #[cfg(not(test))]
    let _ = bytes;
}

/// A quote's mark and the number of backslashes before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Quote {
    slashes: usize,
    mark: u8,
}

/// A quote of a [`Line`].
struct Token {
    quote: Quote,
    /// Where its backslashes start.
    at: usize,
    /// The next quote of the same mark on the line.
    next: Option<usize>,
    /// The first of the quotes that stand together with this one, with no text between.
    run: usize,
}

impl Token {
    /// Where the text after the quote starts.
    fn text(&self) -> usize {
        self.at + self.quote.slashes + 1
    }
}

/// What a quote is that opens and stays open on its line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Unclosed {
    /// Sure to belong to the value, which takes the rest of the line.
    Line,
    /// An apostrophe in a word.
    Apostrophe,
    /// No quote of the value's.
    Outside,
}

/// How a value goes on. Quotes are indexes in [`Line::quotes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
    /// The value ends here.
    Ends(usize),
    /// Text outside quotes.
    Word(usize),
    /// A quote right after such text, and where the word ends if the quote is outside it.
    Stops { quote: usize, end: usize },
    /// The quote `open`, with its text looked at from the quote `after` on.
    Opens {
        open: usize,
        after: usize,
        unclosed: Unclosed,
    },
    /// The quote `close` closed a fragment that `open` opened.
    Closed { close: usize, open: Quote },
    /// Text in a shell's quote `open` around the field, of a value that has quotes of its
    /// own there, as in `sh -c 'TOKEN='\''a b'\'' x'`: whether it is `quoted` in those.
    Nested { open: usize, quoted: bool },
}

/// The text in the quotes around a whole field.
struct Enclosed {
    /// Its end, before the closing quote.
    end: usize,
    /// Whether it has more than one of a shell's fragments.
    fragments: bool,
    /// Whether each of its quotes can be read in one way only.
    sure: bool,
}

/// The line of a name, with its quotes read once for all names on it. No value goes on after
/// its line.
#[derive(Default)]
struct Line {
    end: usize,
    quotes: Vec<Token>,
    /// Where white space, a comma, a semicolon or a double quote stands.
    stops: Vec<usize>,
    /// What the values on the line have read of it, and how much they may.
    work: Cell<usize>,
    most: usize,
}

impl Line {
    fn new(s: &str, from: usize, name: usize) -> Self {
        let start = s[from..name]
            .rfind(['\r', '\n'])
            .map_or(from, |n| from + n + 1);
        let mut quotes: Vec<Token> = Vec::new();
        let mut last = [None; 2];
        let mut stops = Vec::new();
        let mut slashes = 0;
        let mut end = s.len();
        for (i, c) in s[start..].char_indices() {
            let i = start + i;
            read(c.len_utf8());
            match c {
                '\r' | '\n' => {
                    end = i;
                    break;
                }
                '\\' => slashes += 1,
                '"' | '\'' => {
                    let mark = if c == '"' { b'"' } else { b'\'' };
                    let (at, this) = (i - slashes, quotes.len());
                    if mark == b'"' {
                        stops.push(at);
                    }
                    if let Some(last) = last[usize::from(mark == b'"')].replace(this) {
                        quotes[last].next = Some(this);
                    }
                    let run = match quotes.last() {
                        Some(before) if before.text() == at => before.run,
                        _ => this,
                    };
                    quotes.push(Token {
                        quote: Quote { slashes, mark },
                        at,
                        next: None,
                        run,
                    });
                    slashes = 0;
                }
                _ => {
                    slashes = 0;
                    if c.is_whitespace() || ",;".contains(c) {
                        stops.push(i);
                    }
                }
            }
        }
        Self {
            end,
            quotes,
            stops,
            work: Cell::new(0),
            most: 4 * (end - start) + 4096,
        }
    }

    /// Counts what the values read of the line.
    fn read(&self, bytes: usize) {
        read(bytes);
        self.work.set(self.work.get() + bytes);
    }

    /// Whether the values have read the line so often that each further one takes the rest of
    /// it, unread. Only names in many different quotes before one long value come to that.
    fn is_spent(&self) -> bool {
        self.work.get() > self.most
    }

    /// Skip escaped double quotes in a nested command. With n trailing one bits in
    /// the slash count, the quote can open a fragment inside n JSON strings
    /// (one slash inside plain quotes, three inside once-escaped quotes, etc.).
    fn stop(&self, range: Range<usize>, around: impl Fn(Quote) -> bool) -> Option<usize> {
        self.read(1);
        let next = self.stops.partition_point(|stop| *stop < range.start);
        for &stop in &self.stops[next..] {
            if stop >= range.end {
                break;
            }
            let Some(i) = self.quote_at(stop) else {
                return Some(stop);
            };
            self.read(1);
            let quote = self.quotes[i].quote;
            let depth = quote.slashes.trailing_ones();
            if depth == 0
                || around(quote)
                || around(Quote {
                    slashes: (1 << (depth - 1)) - 1,
                    mark: b'"',
                })
            {
                return Some(stop);
            }
        }
        None
    }

    /// The quote whose backslashes start at `at`.
    fn quote_at(&self, at: usize) -> Option<usize> {
        self.quotes.binary_search_by_key(&at, |q| q.at).ok()
    }

    /// The quote that opens right before `at`, if it is not itself part of a quoted quote.
    fn quote_before(&self, at: usize) -> Option<usize> {
        let quote = self.quotes.binary_search_by_key(&at, Token::text).ok()?;
        (self.quotes[quote].run == quote).then_some(quote)
    }

    /// The quote right after another one.
    fn joined(&self, quote: usize) -> Option<usize> {
        let next = self.quotes.get(quote + 1)?;
        (next.run == self.quotes[quote].run).then_some(quote + 1)
    }

    /// The next drop in escape depth. Each drop can open a fragment, even
    /// when its first character is another quote with fewer backslashes.
    fn after_escapes(&self, at: usize) -> Option<usize> {
        let level = self.quotes[at].quote.slashes;
        let mut quote = at;
        while level > 0
            && let Some(next) = self.joined(quote)
        {
            self.read(1);
            if self.quotes[next].quote.slashes < level {
                return Some(next);
            }
            quote = next;
        }
        None
    }

    /// The quote after `after` that closes the text in the quote `open`, and whether only a
    /// shell reads it so. A quote with more backslashes than the opening one is part of the
    /// text, but for a backslash at the end of a shell's single quotes, which escapes
    /// nothing. In `literal` text, as in the shell's `$'it\'s'`, it does.
    fn closed(&self, after: usize, open: Quote, literal: bool) -> Option<(usize, bool)> {
        let level = open.slashes;
        let mut at = self.quotes[after].next;
        while let Some(close) = at {
            self.read(1);
            let Token { quote, next, .. } = self.quotes[close];
            if quote.slashes <= level || (quote.slashes - level).is_multiple_of(2 * (level + 1)) {
                return Some((close, false));
            }
            let shell = || self.quoted_quote(self.joined(close)?, Some(open));
            if !literal && open.mark == b'\'' && shell().is_some() {
                return Some((close, true));
            }
            at = next;
        }
        None
    }

    /// A shell's quote between two fragments of one value: escaped, as in `'it'\''s'`, or in
    /// quotes of the other kind, as in `'it'"'"'s'`. Tells how the value goes on after it.
    /// `last` is the quote of the fragment before it.
    fn quoted_quote(&self, first: usize, last: Option<Quote>) -> Option<Step> {
        let opens = |open| Step::Opens {
            open,
            after: open,
            unclosed: Unclosed::Line,
        };
        let Token {
            quote, next, run, ..
        } = self.quotes[first];
        if let Some(close) = next.filter(|close| *close > first + 1)
            && self.quotes[close].run == run
            && self.quotes[close].quote == quote
        {
            let next = self.joined(close);
            let next = next.filter(|next| self.quotes[*next].quote.mark != quote.mark);
            let closed = Step::Closed { close, open: quote };
            return Some(next.map_or(closed, opens));
        }
        let open = self.joined(first)?;
        let last = last.filter(|last| quote.slashes > last.slashes)?;
        (self.quotes[open].quote == last).then(|| opens(open))
    }

    /// The quote that opens a shell's text in the quotes `outer` again right after `close`
    /// closed it, for a quote that the text has: `'\''` or `'"'"'`.
    fn reopened(&self, close: usize, outer: Quote) -> Option<usize> {
        match self.quoted_quote(self.joined(close)?, Some(outer))? {
            Step::Opens { open, .. } if self.quotes[open].quote == outer => Some(open),
            _ => None,
        }
    }

    /// The end of the text in the shell's `$'` at `open` if the first quote that closes it is
    /// an escaped one in `json`.
    fn json_end(&self, open: usize, json: impl Fn(Quote) -> bool) -> Option<usize> {
        let close = |after| self.closed(after, self.quotes[open].quote, true);
        let mut last = close(open)?.0;
        if !json(self.quotes[last].quote) {
            return None;
        }
        while json(self.quotes[last].quote) {
            let Some((next, _)) = close(last) else {
                return Some(self.end);
            };
            last = next;
        }
        Some(self.quotes[last].at)
    }

    /// How the value goes on at the quote `at`, after a fragment in the quote `last` or after
    /// a word. A quote there may also be one that is `around` the field, which is no part of
    /// the value; after a fragment, any other opens the next one.
    fn next(
        &self,
        s: &str,
        at: usize,
        last: Option<Quote>,
        around: impl Fn(Quote) -> bool,
    ) -> Step {
        if let Some(step) = self.quoted_quote(at, last) {
            return step;
        }
        let token = &self.quotes[at];
        let quote = token.quote;
        let opens = |open, unclosed| Step::Opens {
            open,
            after: open,
            unclosed,
        };
        if let Some(last) = last
            && !around(quote)
        {
            let same = quote.slashes == last.slashes;
            return opens(
                at,
                if same {
                    Unclosed::Line
                } else {
                    Unclosed::Outside
                },
            );
        }
        // `$'\n'`, the shell's quotes with escapes.
        if self.is_literal(s, at) && quote.mark == b'\'' && !around(quote) {
            return opens(at, Unclosed::Line);
        }
        let escapes = self.is_literal(s, at) && s[token.text()..].starts_with('\\');
        if escapes || !value_ends(s, token.text()) {
            return opens(at, Unclosed::Apostrophe);
        }
        Step::Ends(token.at)
    }

    /// The quotes at `at`, right after a word, that open a fragment of the word whatever its
    /// text starts with, as in `hunter" two"`: one that is not `around` the field and is
    /// closed by another than those, or one of another kind right after an escaped quote.
    fn suffixes(
        &self,
        s: &str,
        at: usize,
        digest: bool,
        around: impl Fn(Quote) -> bool,
    ) -> impl Iterator<Item = Step> {
        let kind = |quote: usize| self.quotes[quote].quote;
        let opens = move |open: usize| {
            if open != at && !value_ends(s, self.quotes[open].text()) {
                return Some(Step::Opens {
                    open,
                    after: open,
                    unclosed: Unclosed::Apostrophe,
                });
            }
            let quote = kind(open);
            if digest || around(quote) {
                return None;
            }
            let (mut close, shell) = self.closed(open, quote, self.is_literal(s, open))?;
            // The shell's close can be an escaped quote in the other reading.
            if shell && around(kind(close)) {
                close = self.closed(close, quote, true)?.0;
            }
            (!around(kind(close))).then_some(Step::Opens {
                open,
                after: open,
                unclosed: Unclosed::Outside,
            })
        };
        std::iter::successors(Some(at), |&i| self.after_escapes(i))
            .take_while(|_| !self.is_spent())
            .filter_map(opens)
    }

    /// Whether a `Digest` parameter's value follows `text`: `=`, then only horizontal white space.
    fn separates(&self, text: &str) -> bool {
        let mut text = text;
        loop {
            let before = text.trim_end_matches([' ', '\t']);
            self.read(text.len() - before.len() + 1);
            let tab = before.strip_suffix('t').filter(|t| t.ends_with('\\'));
            match tab {
                Some(tab) => {
                    text = tab.trim_end_matches('\\');
                    self.read(tab.len() - text.len());
                }
                None => return before.ends_with('='),
            }
        }
    }

    /// Whether the quote is a shell's `$'`, in which a backslash escapes.
    fn is_literal(&self, s: &str, quote: usize) -> bool {
        s[..self.quotes[quote].at].ends_with('$')
    }

    /// The text in the quote `open` around a whole field. Text that stays open
    /// ends with its line. With `parameters`, a quote after `=` opens a parameter's value.
    /// `ends` has the end after each step that an earlier text went through, `context` what
    /// `around` depends on.
    fn enclosed(
        &self,
        s: &str,
        open: usize,
        parameters: bool,
        around: impl Fn(Quote) -> bool,
        context: Context,
        ends: &mut Ends,
    ) -> Enclosed {
        let first = Step::Opens {
            open,
            after: open,
            unclosed: Unclosed::Line,
        };
        // Each step, and whether it is after the first fragment.
        let mut steps = vec![(first, false)];
        let mut seen = HashSet::new();
        let mut end = 0;
        let mut passed = Vec::new();
        let (mut fragments, mut sure) = (false, true);
        // Where a quote can be read in two ways, the text has that of both.
        while let Some((step, fragment)) = steps.pop() {
            if self.is_spent() {
                end = self.end;
                break;
            }
            self.read(1);
            if !seen.insert((step, fragment)) {
                continue;
            }
            if fragment {
                fragments = true;
                if let Some((known, read_in)) = ends.get(&step) {
                    // In other quotes the text can go on for longer.
                    end = end.max(*known);
                    if *read_in == context {
                        continue;
                    }
                }
                passed.push(step);
            }
            match step {
                Step::Opens {
                    open,
                    after,
                    unclosed,
                } => {
                    let literal = self.is_literal(s, open);
                    let quote = self.quotes[open].quote;
                    let closed = |after| self.closed(after, quote, literal);
                    let mut on = |after| {
                        let step = Step::Opens {
                            open,
                            after,
                            unclosed,
                        };
                        steps.push((step, fragment));
                    };
                    let Some((close, shell)) = closed(after) else {
                        if unclosed == Unclosed::Line {
                            end = self.end;
                        }
                        continue;
                    };
                    if shell {
                        sure = false;
                        on(close);
                    }
                    let last = &self.quotes[close];
                    if parameters && self.separates(&s[self.quotes[after].text()..last.at]) {
                        let mut value = close;
                        loop {
                            let Some((after, shell)) = closed(value) else {
                                end = self.end;
                                break;
                            };
                            on(after);
                            if !shell {
                                break;
                            }
                            sure = false;
                            value = after;
                        }
                        if !shell {
                            continue;
                        }
                    }
                    end = end.max(last.text() - 1 - quote.slashes.min(last.quote.slashes));
                    steps.push((Step::Closed { close, open: quote }, fragment));
                }
                Step::Closed { close, open } => {
                    let Some(next) = self.joined(close) else {
                        continue;
                    };
                    let step = self.next(s, next, Some(open), &around);
                    match step {
                        Step::Closed { close, .. } => end = end.max(self.quotes[close].text()),
                        Step::Opens { unclosed, .. } if unclosed != Unclosed::Apostrophe => {}
                        _ => continue,
                    }
                    steps.push((step, true));
                }
                Step::Ends(_) | Step::Word(_) | Step::Stops { .. } | Step::Nested { .. } => {}
            }
        }
        ends.extend(passed.into_iter().map(|step| (step, (end, context))));
        Enclosed {
            end,
            fragments,
            sure,
        }
    }
}

/// The quotes that are open at a place on a line, from the outside in. One that is still open
/// when a quote around it closes was part of that text.
#[derive(Default)]
struct Open {
    quotes: Vec<Quote>,
    /// Where each stands in `quotes`, and whether its text is literal.
    places: HashMap<Quote, (usize, bool)>,
}

impl Open {
    /// Go past a quote. In a `shell` a backslash in single quotes escapes no quote.
    fn pass(&mut self, quote: Quote, literal: bool, shell: bool) {
        read(quote.slashes + 1);
        let closes = |slashes: usize| {
            let open = Quote { slashes, ..quote };
            let (place, literal) = *self.places.get(&open)?;
            let ends = (quote.slashes - slashes).is_multiple_of(2 * (slashes + 1))
                || (shell && quote.mark == b'\'' && !literal);
            ends.then_some(place)
        };
        if let Some(place) = (0..=quote.slashes).filter_map(closes).min() {
            for closed in self.quotes.drain(place..) {
                self.places.remove(&closed);
            }
        } else {
            self.places.insert(quote, (self.quotes.len(), literal));
            self.quotes.push(quote);
        }
    }
}

/// What the reading of a value depends on besides its steps. Whether a later quote is around
/// the field follows from the first two.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
    /// How many quotes of the line stand before the name.
    passed: usize,
    /// The quote right before the name.
    before: Option<Quote>,
    /// Whether the name has a `Digest` header, whose quotes are its parameters'.
    digest: bool,
    /// An assignment in a shell trace can have unquoted spaces.
    trace: bool,
}

/// Where a text ends after each step, and the context in which that was read. In another one
/// the text can go on for longer.
type Ends = HashMap<Step, (usize, Context)>;

/// What the names on one line share. Each line has its own: to clear a map takes as long as
/// it once was large.
#[derive(Default)]
struct Shared {
    /// Where a value ends after each step, in each of the two [`fields`] readings.
    values: [Ends; 2],
    /// Where a text in quotes around a field ends after each step.
    enclosed: Ends,
    /// The first quotes of the line, so many of which `open` has passed.
    passed: usize,
    /// The open quotes, as text with escapes and as a shell reads it.
    open: [Open; 2],
}

impl Shared {
    fn room(&self) -> usize {
        let places = self.open.iter().map(|open| open.places.capacity());
        let values = self.values.iter().map(HashMap::capacity);
        values.sum::<usize>() + self.enclosed.capacity() + places.sum::<usize>()
    }

    /// Pass the quotes of the line up to `to`.
    fn pass(&mut self, s: &str, line: &Line, to: usize) {
        while let Some(token) = line.quotes.get(self.passed)
            && token.text() <= to
        {
            let literal = line.is_literal(s, self.passed);
            for (open, shell) in self.open.iter_mut().zip([false, true]) {
                open.pass(token.quote, literal, shell);
            }
            self.passed += 1;
        }
    }
}

/// Whether a quote that ends at `at` ends the value too: what follows is no part of a word.
fn value_ends(s: &str, at: usize) -> bool {
    let next = s[at..].chars().next();
    next.is_none_or(|c| c.is_whitespace() || r#",;:.)]}>"'`\=/&|"#.contains(c))
}

/// The byte ranges of the named fields in `s`, each from its name to the end of its value.
/// A value ends at its closing quote, or at white space, a comma, a semicolon or a closing
/// bracket outside quotes; a bracket inside a word does not end it, nor does a quote. The
/// fragments that a shell joins to one word are one value. Where a quote stands right before
/// a name with `=`, as a shell quotes a whole word, the value has all text in it. A quote
/// that stays open ends with its line. After the scheme `Digest` the value is the rest of
/// the line, or of the quotes around the header. Each name is found on its own, so no value
/// can take the name of the field after it (hgl-ai#3506).
fn fields(s: &str) -> Vec<Range<usize>> {
    // Names can share a run of schemes and a value's end. These keep the search linear in
    // the text: the last two runs, before and in a quote, and whether `Digest` is in them,
    // the last value of each reading, the last stretch without a quote, the end of the last
    // `Digest` value and whether it is sure, and what the names of the line share.
    let mut runs = [(0..0, false), (0..0, false)];
    let mut values: [Option<(Range<usize>, Context)>; 2] = [None, None];
    let mut plain = 0..0;
    let mut word_end = 0;
    let mut digest_end = 0;
    let mut digest_sure = true;
    let mut line = Line::default();
    let mut shared = Shared::default();
    let mut found = Vec::new();
    for name in NAME.find_iter(s) {
        let named = name.as_str().contains([':', '=']);
        // Where the text starts that a credential without a name must be long enough in.
        let mut text = name.end();
        if !named {
            let Some(blank) = BLANK.find(&s[text..]) else {
                continue;
            };
            read(blank.len());
            text += blank.len();
        }
        let escaped = s[name.end()..text].starts_with('\\');
        if name.start() >= line.end {
            line = Line::new(s, line.end, name.start());
            read(shared.room());
            shared = Shared::default();
        }
        shared.pass(s, &line, name.end());
        let mut after_scheme = |at: usize| {
            if let Some((run, digest)) = runs.iter().find(|(run, _)| run.contains(&at)) {
                return (run.end, *digest);
            }
            let scheme = SCHEME.find(&s[at..]).map_or("", |m| m.as_str());
            read(scheme.len() + 1);
            let digest = scheme.to_ascii_lowercase().contains("digest");
            let end = at + scheme.len();
            if end > at {
                runs.swap(0, 1);
                runs[0] = (at..end, digest);
            }
            (end, digest)
        };
        let (from, mut digest) = after_scheme(name.end());
        let before = line
            .quote_before(name.start())
            .filter(|_| named && !name.as_str().contains(['"', '\'']));
        let before_quote = before.map(|before| line.quotes[before].quote);
        let mut header = before;
        let first = line.quote_at(from);
        let nested = first
            .filter(|&i| line.quotes[i].quote.mark == b'\'')
            .and_then(|i| line.reopened(i, line.quotes[i].quote));
        if let Some(first) = first
            && !digest
            && after_scheme(line.quotes[first].text()).1
        {
            (digest, header) = (true, Some(first));
        }
        let Shared {
            values: ends,
            enclosed,
            open,
            passed,
        } = &mut shared;
        let context = Context {
            passed: *passed,
            before: before_quote,
            digest,
            trace: name.as_str().ends_with('=')
                && ["+ env ", "+ export ", "+ "]
                    .iter()
                    .any(|p| s[..name.start()].ends_with(p)),
        };
        // However the line is read. The quote before the name is the one that a text around
        // the field is in.
        let is_open = |quote| open.iter().all(|open| open.places.contains_key(&quote));
        let around = |quote| is_open(quote) && before_quote != Some(quote);
        // Whether the backslashes write an escaped quote in a JSON string around the field:
        // inside n other strings, 2 to the power n + 1 of them write one.
        let json = |quote: Quote| {
            let level = quote.slashes.trailing_zeros();
            quote.slashes > 0
                && level > 0
                && open[0].places.contains_key(&Quote {
                    slashes: (1 << (level - 1)) - 1,
                    mark: b'"',
                })
        };
        // At a word boundary a quote can open an assignment even if an earlier
        // apostrophe made it look closed. The first value byte may itself be quoted.
        let word = name.as_str().trim_end().ends_with('=')
            && (first.is_none() || before_quote.is_some_and(|q| q.mark == b'\''))
            && before.is_some_and(|i| {
                let token = &line.quotes[i];
                let prefix = &s[..token.at];
                prefix.is_empty()
                    || prefix.ends_with(char::is_whitespace)
                    || open.iter().any(|o| o.places.contains_key(&token.quote))
            });
        // A nested header with quotes of its own can outlast even a sure outer one.
        let inside = name.start() < digest_end;
        let header_text = named && digest && (header.is_some() || !inside || !digest_sure);
        if header_text {
            let text = header
                .map(|open| line.enclosed(s, open, true, around, context, &mut HashMap::new()));
            let (end, sure) = text.map_or((line.end, true), |text| (text.end, text.sure));
            // A contained header cannot change the certainty of the outer end.
            if end > digest_end {
                digest_end = end;
                digest_sure = sure && !inside || end == line.end;
            }
            found.push(name.start()..end);
        }
        if (inside || !header_text)
            && let Some(open) = before
            // In sh -c 'TOKEN=…' the outer quotes hold a command, not one assignment.
            && !(nested.is_some() && s[..line.quotes[open].at].trim_end().ends_with(" -c"))
            && let Enclosed { end, fragments, .. } =
                line.enclosed(s, open, false, around, context, enclosed)
            && (fragments || word)
        {
            found.push(name.start()..end);
        }

        if let Some(open) = before
            && word
            && line.is_literal(s, open)
            && line.quotes[open].quote.slashes == 0
            && let Some(end) = line.json_end(open, json)
        {
            found.push(name.start()..end);
        }

        // The value is read twice, and has the text of both readings. The second one, with a
        // scheme before an escaped tab, with nested quotes and with JSON's escapes, keeps its
        // ends apart: they can only add to those of the first.
        let mut longest = from;
        for (second, (ends, value)) in [false, true]
            .into_iter()
            .zip(ends.iter_mut().zip(&mut values))
        {
            if escaped && !second {
                continue;
            }
            let mut end = from;
            if let Some((value, read_in)) = value.as_ref().filter(|(value, _)| value.start == from)
            {
                longest = longest.max(value.end);
                // A name in the same quotes is part of the field that has this value.
                if (read_in.passed, read_in.digest, read_in.trace)
                    == (context.passed, digest, context.trace)
                {
                    continue;
                }
            }
            let around = |quote| is_open(quote) || before_quote == Some(quote);
            let mut passed = Vec::new();
            let mut steps = vec![first.map_or(Step::Word(from), |open| {
                let empty = |quote: &usize| {
                    let token = &line.quotes[*quote].quote;
                    token.slashes == 0 && token.mark == line.quotes[open].quote.mark
                };
                let second = line.joined(open).filter(empty);
                let third = second.and_then(|second| line.joined(second).filter(empty));
                Step::Opens {
                    open,
                    after: third.unwrap_or(open),
                    unclosed: Unclosed::Line,
                }
            })];
            if second && let Some(open) = nested {
                steps.push(Step::Nested { open, quoted: true });
            }
            // Where a quote can be read in two ways, the value has the text of both. A step
            // that an earlier name went through adds what that name's value has. It is gone
            // through again if that name is in other quotes.
            'steps: while let Some(step) = steps.pop() {
                if line.is_spent() {
                    end = line.end;
                    break;
                }
                line.read(1);
                if let Step::Ends(at) = step {
                    end = end.max(at);
                    continue;
                }
                let known = ends.get(&step).copied();
                if let Some((known, read_in)) = known {
                    end = end.max(known);
                    if read_in == context {
                        continue;
                    }
                }
                ends.insert(step, (known.map_or(0, |known| known.0), context));
                passed.push(step);
                let on = |at| {
                    if value_ends(s, at) {
                        Step::Ends(at)
                    } else {
                        Step::Word(at)
                    }
                };
                match step {
                    Step::Ends(_) => {}
                    Step::Opens {
                        open,
                        after,
                        unclosed,
                    } => {
                        let quote = line.quotes[open].quote;
                        let stays_open = match unclosed {
                            Unclosed::Line => Step::Ends(line.end),
                            // Dash can print an apostrophe and spaces verbatim. No
                            // reliable end remains before the newline in that trace.
                            Unclosed::Apostrophe if context.trace && quote.mark == b'\'' => {
                                Step::Ends(line.end)
                            }
                            Unclosed::Apostrophe => Step::Word(line.quotes[after].text()),
                            Unclosed::Outside => Step::Ends(line.quotes[open].at),
                        };
                        let literal = line.is_literal(s, open);
                        match line.closed(after, quote, literal) {
                            Some((close, shell)) => {
                                if second
                                    && literal
                                    && quote.slashes == 0
                                    && json(line.quotes[close].quote)
                                {
                                    steps.push(Step::Opens {
                                        open,
                                        after: close,
                                        unclosed,
                                    });
                                }
                                steps.push(Step::Closed { close, open: quote });
                                if shell {
                                    let close = line.closed(close, quote, true);
                                    steps.push(close.map_or(stays_open, |(close, _)| {
                                        on(line.quotes[close].text())
                                    }));
                                }
                            }
                            None => steps.push(stays_open),
                        }
                    }
                    Step::Closed { close, open } => match line.joined(close) {
                        Some(next) => {
                            // After the fragment, and as after a word.
                            steps.push(line.next(s, next, Some(open), around));
                            steps.push(Step::Stops {
                                quote: next,
                                end: line.quotes[next].at,
                            });
                        }
                        None => steps.push(on(line.quotes[close].text())),
                    },
                    Step::Nested { open, quoted } => {
                        let quote = line.quotes[open].quote;
                        let mut at = line.quotes[open].text();
                        let mut close = line.closed(open, quote, false);
                        // Stay in the nested command across double-quoted fragments.
                        // A single quote inside one is literal, even when the outer
                        // shell closes and reopens its quotes to write it.
                        while !quoted
                            && let Some(stop) = line.stop(
                                at..close.map_or(line.end, |(i, _)| line.quotes[i].at),
                                around,
                            )
                        {
                            let Some(i) = line
                                .quote_at(stop)
                                .filter(|&i| !around(line.quotes[i].quote))
                            else {
                                steps.push(Step::Ends(stop));
                                continue 'steps;
                            };
                            let Some((last, _)) = line.closed(i, line.quotes[i].quote, false)
                            else {
                                steps.push(Step::Ends(line.end));
                                continue 'steps;
                            };
                            if around(line.quotes[last].quote) {
                                steps.push(Step::Ends(line.quotes[last].at));
                                continue 'steps;
                            }
                            while let Some((i, _)) = close
                                && i < last
                                && let Some(next) = line.reopened(i, quote)
                            {
                                close = line.closed(next, quote, false);
                            }
                            at = line.quotes[last].text();
                        }
                        let Some((close, _)) = close else {
                            steps.push(Step::Ends(line.end));
                            continue;
                        };
                        let Some(open) = line.reopened(close, quote) else {
                            steps.push(Step::Ends(line.quotes[close].at));
                            continue;
                        };
                        // Outside its own quotes the value can have an escaped quote.
                        let escaped = !quoted && line.quotes[close].quote.slashes > quote.slashes;
                        let quoted = !quoted && !escaped;
                        let at = line.quotes[open].text();
                        let ends = !quoted && !escaped && value_ends(s, at);
                        steps.push(if ends && !s[at..].starts_with(['\\', '\'', '"']) {
                            Step::Ends(at)
                        } else {
                            Step::Nested { open, quoted }
                        });
                    }
                    Step::Stops { quote, end } => match line.next(s, quote, None, around) {
                        Step::Ends(_) => {
                            steps.push(Step::Ends(end));
                            steps.extend(line.suffixes(s, quote, digest, around));
                        }
                        next => steps.push(next),
                    },
                    Step::Word(at) => {
                        if !plain.contains(&at) {
                            let stop = |c: char| c.is_whitespace() || ",;\"'".contains(c);
                            let mut stop = s[at..].find(stop).map_or(s.len(), |n| at + n);
                            line.read(stop - at + 1);
                            if s[stop..].starts_with(['"', '\'']) {
                                stop = at + s[at..stop].trim_end_matches('\\').len();
                            }
                            plain = at..stop;
                            word_end = at + s[at..stop].trim_end_matches([')', ']', '}']).len();
                        }
                        let stop = plain.end;
                        let end = if word_end > at { word_end } else { stop };
                        steps.push(match line.quote_at(stop) {
                            Some(quote) => Step::Stops { quote, end },
                            None => Step::Ends(end),
                        });
                    }
                }
            }
            ends.extend(passed.into_iter().map(|step| (step, (end, context))));
            let pair = |(open, close)| s[from..].starts_with(open) && s[end..].starts_with(close);
            if [('(', ')'), ('[', ']'), ('{', '}')].into_iter().any(pair) {
                end += 1;
            }
            *value = Some((from..end, context));
            longest = longest.max(end);
        }
        // A scheme with no name is a common word: a short word after it stays.
        let least = if named { 1 } else { 12 };
        if longest.saturating_sub(text) >= least {
            found.push(name.start()..longest);
        }
    }
    found
}

/// The byte ranges of `shapes` and of the named fields in `s`, in order. Each is looked for
/// in the whole text and ranges that overlap become one, so a field that ends inside a
/// longer secret does not leave the rest of it readable (hgl-ai#3460).
fn spans(shapes: &[Regex], s: &str) -> Vec<Range<usize>> {
    let found = shapes.iter().flat_map(|shape| shape.find_iter(s));
    let mut found: Vec<_> = found.map(|m| m.range()).chain(fields(s)).collect();
    for m in &mut found {
        // The escaped line end before a shape stays.
        m.start += if s[m.start..].starts_with('\\') { 2 } else { 0 };
    }
    found.sort_unstable_by_key(|m| m.start);
    let mut spans: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for m in found {
        match spans.last_mut() {
            Some(last) if m.start < last.end => last.end = last.end.max(m.end),
            _ => spans.push(m),
        }
    }
    spans
}

/// Put `mask` of its text in place of each range of [`spans`].
fn replace(shapes: &[Regex], s: &str, mask: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for span in spans(shapes, s) {
        out.push_str(&s[at..span.start]);
        out.push_str(&mask(&s[span.clone()]));
        at = span.end;
    }
    out.push_str(&s[at..]);
    out
}

/// Mask known credential shapes and local home paths.
pub fn redact(s: &str) -> String {
    replace(&SENSITIVE, s, |_| "[redacted]".into())
}

/// As [`redact`], but local home paths stay, for a caller that names paths itself.
pub fn credentials(s: &str) -> String {
    replace(&SENSITIVE[..SENSITIVE.len() - 1], s, |_| {
        "[redacted]".into()
    })
}

/// The end of a text after which an absolute path can start: a separator, an escaped line
/// end, a colour, the start of a file URL, or a compiler's option as in `-I/srv/x`. After
/// anything else it goes on a longer path or a URL.
static BEFORE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?:^|[\s"'`(=\[:,;<>{|&@!]|\\[nrt]|\x1b\[[0-9;]*m|\bfile://[^/\s]*"#,
        r#"|(?:^|[\s"'`(=\[:,;]|\\[nrt])--?[A-Za-z][A-Za-z0-9_-]*)$"#,
    ))
    .expect("path start pattern")
});

/// Rewrite recognized path spans. The caller supplies candidate prefixes and
/// decides where each span ends and what replaces it.
pub fn replace_path_matches<'a>(
    text: &'a str,
    matches: impl Iterator<Item = Range<usize>>,
    mut replacement: impl FnMut(Range<usize>) -> Option<(usize, &'a str)>,
) -> Option<String> {
    let mut result = String::new();
    let mut written = 0;
    // The boundary can look back through a single earlier path in a file URL.
    let (mut back, mut before) = (0, 0);
    for span in matches {
        let start = span.start;
        let starts = BEFORE_PATH.is_match_at(&text[..start], back);
        (back, before) = (before, start);
        if start >= written
            && starts
            && let Some((end, name)) = replacement(span)
        {
            result.push_str(&text[written..start]);
            result.push_str(name);
            written = end;
        }
    }
    if written == 0 {
        return None;
    }
    result.push_str(&text[written..]);
    Some(result)
}

/// Byte ranges of known credentials and local home paths in the original text.
pub fn sensitive_ranges(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    spans(&SENSITIVE, s).into_iter()
}

/// Render a byte range, masking overlapping credentials and any additional spans
/// mapped back to original offsets by a caller with a decoded view of the text.
pub fn redact_range(
    s: &str,
    range: Range<usize>,
    additional: impl Iterator<Item = Range<usize>>,
) -> Vec<u8> {
    Masked::new(s, additional).excerpt(range)
}

/// Reuse the original byte offsets across excerpts of a single input.
pub struct Masked<'a> {
    source: &'a [u8],
    spans: Vec<Range<usize>>,
}

impl<'a> Masked<'a> {
    pub fn new(s: &'a str, additional: impl Iterator<Item = Range<usize>>) -> Self {
        let mut spans: Vec<_> = sensitive_ranges(s)
            .chain(additional)
            .filter(|m| !m.is_empty())
            .collect();
        spans.sort_unstable_by_key(|m| m.start);
        spans.dedup_by(|next, previous| {
            if next.start >= previous.end {
                return false;
            }
            previous.end = previous.end.max(next.end);
            true
        });
        Self {
            source: s.as_bytes(),
            spans,
        }
    }

    pub fn excerpt(&self, range: Range<usize>) -> Vec<u8> {
        let mut out = Vec::with_capacity(range.len());
        if range.is_empty() {
            return out;
        }
        let first = self.spans.partition_point(|m| m.end <= range.start);
        let mut start = range.start;
        for m in self.spans[first..]
            .iter()
            .take_while(|m| m.start < range.end)
        {
            out.extend_from_slice(&self.source[start..m.start.max(range.start)]);
            out.extend_from_slice(b"[redacted]");
            start = m.end.min(range.end);
        }
        out.extend_from_slice(&self.source[start..range.end]);
        out
    }
}

/// As [`redact`], for a diff: a secret over several rows keeps their count and markers.
pub fn redact_patch(patch: &str) -> String {
    replace(&SENSITIVE, patch, |secret| {
        let mut replacement = String::from("[redacted]");
        // Preserve the diff row markers and line count when a secret spans rows.
        for row in secret.split('\n').skip(1) {
            replacement.push('\n');
            if let Some(marker @ (' ' | '+' | '-')) = row.chars().next() {
                replacement.push(marker);
            }
            replacement.push_str("[redacted]");
        }
        replacement
    })
}

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static UNPLAIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("[{UNPLAIN}&&[^ ]]")).expect("unplain class"));

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

/// Whether [`escape`] leaves `s` unchanged but for backslashes and quotes.
pub fn is_plain(s: &str) -> bool {
    !UNPLAIN_RE.is_match(s)
}

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character [`is_plain`] rejects as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
pub fn escape(s: &str) -> String {
    ESCAPED_RE
        .replace_all(s, |m: &regex::Captures<'_>| {
            m[0].chars()
                .map(|c| match c {
                    '\\' | '\'' | '"' => format!("\\{c}"),
                    '\t' => r"\t".to_owned(),
                    '\r' => r"\r".to_owned(),
                    '\n' => r"\n".to_owned(),
                    '\0' => r"\0".to_owned(),
                    c => format!("\\u{{{:x}}}", c as u32),
                })
                .collect::<String>()
        })
        .into_owned()
}

/// Mask sensitive text, escape control characters and bound the rendered bytes.
pub fn single_line(s: &str, max_bytes: usize) -> String {
    cut(escape(&redact(s)), max_bytes)
}

/// At most `max_bytes` of a rendered line, on a character boundary.
pub fn cut(mut escaped: String, max_bytes: usize) -> String {
    if escaped.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !escaped.is_char_boundary(end) {
            end -= 1;
        }
        escaped.truncate(end);
        escaped.push_str(suffix);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The bytes that `fields` has read on this thread.
        pub(super) static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn synthetic_stateless_token(prefix: &str) -> String {
        let header = format!("eyJ{}", "aB0_-".repeat(16));
        let payload = format!("eyJ{}", "cD1_-".repeat(66));
        let signature = format!("sig{}", "eF2_-".repeat(17));
        format!("{prefix}123456_{header}.{payload}.{signature}")
    }

    #[test]
    fn dotted_stateless_tokens_are_redacted_inline_and_in_patches() {
        for prefix in ["ghs_", "ghp_", "gho_", "ghu_", "ghr_"] {
            let tok = synthetic_stateless_token(prefix);
            assert!(tok.len() > 500, "len={}", tok.len());
            assert_eq!(redact(&tok), "[redacted]");

            let inline = format!("request rejected with {tok}.");
            let masked = redact(&inline);
            assert_eq!(masked, "request rejected with [redacted].");
            for segment in tok.split('.') {
                assert!(!masked.contains(segment), "{prefix}: {masked}");
            }
        }

        let ghs = synthetic_stateless_token("ghs_");
        let patch = format!(
            "@@ -1,3 +1,3 @@\n context\n-let old = \"ghs_foo.\";\n+let auth = \"{ghs}\";\n"
        );
        let redacted_patch = redact_patch(&patch);
        assert_eq!(
            redacted_patch,
            "@@ -1,3 +1,3 @@\n context\n-let old = \"ghs_foo.\";\n+let auth = \"[redacted]\";\n"
        );
        for segment in ghs.split('.') {
            assert!(!redacted_patch.contains(segment), "{redacted_patch}");
        }

        // Preserve existing short-token coverage (>= 12 chars after prefix).
        assert_eq!(redact("ghp_abcdefghijklmnop"), "[redacted]");
        assert_eq!(redact("ghs_123456789012"), "[redacted]");
    }

    /// The case list of hgl-ai#2982, hgl-ai#3460, hgl-ai#3506 and hgl-ai#3528.
    fn cases() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/redaction.json")).unwrap()
    }

    #[test]
    fn the_shared_cases_are_masked() {
        let text = |case: &serde_json::Value, key: &str| case[key].as_str().unwrap().to_owned();
        for case in cases()["inline"].as_array().unwrap() {
            let (raw, masked) = (text(case, "text"), text(case, "masked"));
            assert_eq!(redact(&raw), masked, "{raw}");
            let line = redact(&format!("env: A=1 {raw}\nB=2, end"));
            assert_eq!(line, format!("env: A=1 {masked}\nB=2, end"));
        }
        for case in cases()["whole"].as_array().unwrap() {
            assert_eq!(redact(&text(case, "text")), text(case, "masked"));
        }
    }

    /// Every form of a secret beside every other one, with each text between them
    /// (hgl-ai#3506).
    #[test]
    fn no_field_shows_the_secret_of_its_neighbour() {
        let cases = cases();
        let rows = |key: &str| cases[key].as_array().unwrap();
        let text = |row: &serde_json::Value| row["text"].as_str().unwrap().to_owned();
        for (first, second) in rows("fields")
            .iter()
            .flat_map(|first| rows("fields").iter().map(move |second| (first, second)))
        {
            for between in rows("between") {
                let between = between.as_str().unwrap();
                let log = format!("A=1 {}{between}{}\nB=2, end", text(first), text(second));
                let masked = redact(&log);
                assert!(masked.starts_with("A=1 "), "{log}");
                assert!(masked.ends_with("\nB=2, end"), "{log}");
                let masks = sensitive_ranges(&log).collect::<Vec<_>>();
                for secret in [first, second]
                    .iter()
                    .flat_map(|row| row["secret"].as_array().unwrap())
                {
                    let secret = secret.as_str().unwrap();
                    assert!(!masked.contains(secret), "{log}\n{masked}");
                    for (at, _) in log.match_indices(secret) {
                        let end = at + secret.len();
                        let whole = masks.iter().any(|m| m.start <= at && end <= m.end);
                        assert!(whole, "{log}\n{masked}");
                        let part = redact_range(&log, at + 1..end, std::iter::empty());
                        assert_eq!(part, b"[redacted]", "{log}");
                    }
                }
            }
        }
    }

    #[test]
    fn credentials_leaves_home_paths_and_masks_the_rest() {
        let text = "/home/someone/x C:\\Users\\someone\\y token=fixture ghp_abcdefghijklmnop";
        assert_eq!(
            credentials(text),
            "/home/someone/x C:\\Users\\someone\\y [redacted] [redacted]"
        );
        assert_eq!(redact(text), "[redacted] [redacted] [redacted] [redacted]");
        // The value of a name is masked whole, also when it is a home path.
        assert_eq!(credentials("token=/home/someone/x"), "[redacted]");
    }

    #[test]
    fn a_name_is_a_credential_only_as_a_whole() {
        for name in ["TOKEN", "DB_PASSWORD", "AWS_SECRET_ACCESS_KEY", "seed"] {
            assert!(is_credential(name), "{name}");
        }
        // The rules document's powers.pass and the tester's PASS are ordinary fields.
        for name in [
            "pass",
            "PASS",
            "HOME",
            "TOKEN_COUNT",
            "random_seed",
            "x token",
            "",
        ] {
            assert!(!is_credential(name), "{name}");
        }
    }

    /// A name, a run of schemes or a fragment is not read again for each name before it
    /// (hgl-ai#3533): the bytes read grow as the line does.
    #[test]
    fn a_long_line_of_names_is_read_a_fixed_number_of_times() {
        let slashes = "\\".repeat(4_000);
        for (part, tail) in [
            ("token=", ")"),
            ("token=\"", ")"),
            ("token=a'b\"", ")"),
            ("token=a'b\"", "'a'\"b\""),
            ("token=\\\"x", ")"),
            ("Basic ", "x"),
            ("Bearer Basic\t", "x"),
            ("token=Basic ", "x"),
            ("Authorization: Digest ", "x"),
            ("Authorization: Digest Basic ", "x"),
            ("'Authorization: Digest a=", "x"),
            ("\"Authorization: Digest a=\"", "x"),
            ("Authorization: \"Digest ", "x"),
            ("Basic ", "'a "),
            ("Basic ", "\\"),
            ("Basic ", "\"Basic "),
            ("token='a'\\''", "x"),
            ("'token=a'\\''", "x"),
            ("token='a'\"'\"'", "x"),
            ("token=a\"'\"", "x"),
            ("'token=", "x"),
            ("token='\\''", "x"),
            ("token='\\''a", "x"),
            ("token='\"'\"'a ", "x"),
            ("token='\\''\\'\\''", "x"),
            ("\"token=$'a\\\\'", "x"),
            ("token=$'\\n", "x"),
            ("token=a\" b ", "x"),
            ("token=a\\'\" b ", "x"),
            ("token=", &format!("{slashes}\"")),
            ("token=", &format!("{slashes}\"x")),
            ("token=", &format!("'a'{slashes}''b'")),
        ] {
            let line = format!(
                "{}{}",
                part.repeat(4_000),
                tail.repeat(4_000 / tail.len() + 1)
            );
            is_read_a_fixed_number_of_times(part, &line);
        }

        // Each quote has more backslashes than the one before, so none closes another.
        let rising = |before: &str, after: &str| {
            let parts = (100..200).map(|n| format!("{before}{}{after}", "\\".repeat(n)));
            parts.collect::<String>()
        };
        let quoted = rising("token=", "\"x ");
        for (shape, line) in [
            ("around, open", rising("", "\"token=x ")),
            (
                "around, one end",
                rising("", "\"token=x ") + &"'".repeat(10_000) + "\"",
            ),
            (
                "around, fragments",
                rising("", "'token=x ") + &"'\"'\"'a".repeat(2_000) + "'",
            ),
            ("value, open", quoted.clone()),
            ("word, open", rising("token=a", "'b ")),
            ("suffix, open", rising("token=a", "' b ")),
            (
                "value, quoted quotes",
                quoted.clone() + "\"" + &"'\"'".repeat(3_000),
            ),
            (
                "value, a join",
                quoted + "\"'b " + &"\\'".repeat(5_000) + "'",
            ),
            (
                "one end after a word",
                "token=".repeat(4_000) + "a" + &slashes + "\"'" + &slashes + "\"",
            ),
        ] {
            is_read_a_fixed_number_of_times(shape, &line);
        }

        // The words after nested quotes have one end.
        let quote = |n: usize| "\\".repeat(n) + "'";
        let nested = |n| quote(n) + &quote(n + 1) + &quote(n);
        let names = (100..200).map(|n| format!("?token={}a{}x", nested(n), nested(n)));
        let line = names.collect::<String>() + &"x".repeat(50_000) + "'";
        is_read_a_fixed_number_of_times("nested quotes, one end", &line);

        // Headers in quotes that do not close each other, inside one that can be read in two
        // ways, before one parameter with a wide gap.
        let headers = (50..150).map(|n| "\\".repeat(2 * n + 1) + "'Authorization: Digest x ");
        let line = "'Authorization: Digest \\'\"'\"'a ".to_owned()
            + &headers.collect::<String>()
            + "="
            + &" ".repeat(20_000)
            + "'b' c' d\" x";
        is_read_a_fixed_number_of_times("headers, one gap", &line);

        // The tables of a long line are not cleared again for each line after it.
        let lines = "token=x ".repeat(4_000) + &"\ntoken=x".repeat(4_000);
        is_read_a_fixed_number_of_times("many lines", &lines);
        let quotes = rising("", "\"") + "token=x" + &"\n\"token=x".repeat(4_000);
        is_read_a_fixed_number_of_times("many quotes, many lines", &quotes);
    }

    fn is_read_a_fixed_number_of_times(shape: &str, line: &str) {
        READ.set(0);
        assert!(!redact(line).contains("token"), "{shape}");
        let read = READ.get();
        assert!(read <= 12 * line.len(), "{shape}: {read} of {}", line.len());
    }

    #[test]
    fn every_range_of_a_shared_case_hides_its_secret() {
        for case in ["inline", "whole"]
            .iter()
            .flat_map(|k| cases()[k].as_array().unwrap().clone())
        {
            let log = format!("env: A=1 {}", case["text"].as_str().unwrap());
            for secret in case["secret"].as_array().into_iter().flatten() {
                let secret = secret.as_str().unwrap();
                let start = log.find(secret).unwrap();
                for at in start..start + secret.len() {
                    let part = |range| redact_range(&log, range, std::iter::empty());
                    assert_eq!(part(at..at + 1), b"[redacted]", "{log}");
                    assert!(part(at..log.len()).starts_with(b"[redacted]"), "{log}");
                    assert!(part(0..at + 1).ends_with(b"[redacted]"), "{log}");
                }
            }
        }
    }

    #[test]
    fn a_range_of_a_log_masks_a_prefixed_name() {
        let log = "HOME_DIR=x\nDB_PASSWORD=hunter2\nrandom_seed=42\n";
        let cut = |from: &str, to: &str| {
            let range = log.find(from).unwrap()..log.find(to).unwrap() + to.len();
            String::from_utf8(redact_range(log, range, std::iter::empty())).unwrap()
        };
        assert_eq!(cut("HOME", "=42"), "HOME_DIR=x\n[redacted]\nrandom_seed=42");
        // The excerpt starts inside the value, away from its name.
        assert_eq!(cut("ter2", "=42"), "[redacted]\nrandom_seed=42");
    }

    #[test]
    fn ordinary_prose_is_not_over_matched() {
        for prose in [
            "pass=12 pass=true",
            "PASS: 12 tests",
            "ghs_foo.",
            "See ghs_foo. Next sentence.",
            "ghs_foo.bar",
            "ghs_foo.bar.",
            "my_ghs_123456789012_identifier",
            "ghs_.123456789012",
        ] {
            assert_eq!(redact(prose), prose, "{prose}");
        }

        assert_eq!(
            redact("token ghs_123456789012. Next"),
            "token [redacted]. Next"
        );
        assert_eq!(
            redact("token ghs_123456789012..tail"),
            "token [redacted]..tail"
        );
    }

    #[test]
    fn single_line_bounds_and_redacts_git_errors() {
        let token = "synthetic".repeat(4);
        let tail = "é".repeat(100);
        let error = format!("git fetch failed:\n\x1b[31m remote rejected Bearer {token} {tail}");
        let diagnostic = single_line(&error, 80);
        assert!(
            diagnostic.starts_with(r"git fetch failed:\n\u{1b}[31m remote rejected [redacted] ")
        );
        assert!(!diagnostic.contains(&token));
        assert!(diagnostic.len() <= 80);
        assert!(diagnostic.ends_with('…'));
    }

    #[test]
    fn cut_keeps_within_its_bytes_on_a_character_boundary() {
        for (max, told) in [(6, "ééé"), (5, "é…"), (3, "…"), (2, "é"), (1, ""), (0, "")] {
            assert_eq!(cut("ééé".into(), max), told, "{max}");
        }
    }

    #[test]
    fn escape_is_fixed_for_marks_and_invisible_characters() {
        let raw = "a\\b'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é";
        assert_eq!(
            escape(raw),
            r#"a\\b\'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é"#
        );
        // A leading mark too, which `escape_debug` treats apart from the rest.
        assert_eq!(escape("\u{301}x"), r"\u{301}x");
        assert!(is_plain(r#"plain \ 'quoted' "text" é"#));
        for c in [
            "\n", "\u{301}", "\u{202e}", "\u{2028}", "\u{a0}", "\u{fe0f}",
        ] {
            assert!(!is_plain(c), "{c:?}");
            assert!(is_plain(&escape(c)));
        }
    }
}

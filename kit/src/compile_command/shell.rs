//! Reads the simple commands of a shell text: quotes, comments, continued lines,
//! redirections, blocks and substitutions. It expands nothing.

use super::Shell;
use std::{collections::HashSet, iter::Peekable, str::Chars};

/// One simple command. A substitution in a word is `$()`, and its content is a command
/// of its own.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Call {
    /// Without quotes. A backslash before a letter, digit, dot or underscore stays, for a Windows path.
    pub words: Vec<String>,
    pub redirected: bool,
    /// The files that it reads.
    pub inputs: Vec<String>,
    /// It expands an argument of the shell or function, such as `$1` or `"$@"`.
    pub positional: bool,
    /// Those of the words that the shell can make several words of, as an unquoted `$x`.
    pub split: HashSet<String>,
    /// A word holds an expansion, also in double quotes.
    pub expands: bool,
    /// The shell goes on before it ends. After a block the call has no words.
    pub background: bool,
}

/// The text has an open quote or block, or a form that this reader does not follow, such
/// as a here-document.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unreadable;

pub(super) fn read(text: &str) -> Result<Vec<Call>, Unreadable> {
    read_as(text, Shell::Sh)
}

pub(super) fn read_as(text: &str, shell: Shell) -> Result<Vec<Call>, Unreadable> {
    let text = text.replace("\r\n", "\n");
    let mut reader = Reader {
        text: text.chars().peekable(),
        calls: Vec::new(),
        shell,
        depth: 0,
    };
    reader.list(None)?;
    Ok(reader.calls)
}

struct Reader<'a> {
    text: Peekable<Chars<'a>>,
    calls: Vec<Call>,
    shell: Shell,
    /// How many blocks and substitutions are open.
    depth: usize,
}

/// More open blocks and substitutions than this are unreadable.
const DEPTH: usize = 64;

/// The command that is being read.
#[derive(Default)]
struct Open {
    call: Call,
    word: Option<String>,
    /// The shell can make several words of it.
    split: bool,
    /// Open braces inside the word, as in `a{b,c}`.
    braces: usize,
    /// The next word is the target of a redirection.
    target: Option<Target>,
    /// It has a block, as in `(a) &`.
    block: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Input,
    Output,
}

impl Open {
    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn add(&mut self, text: &str) {
        self.word.get_or_insert_default().push_str(text);
    }

    /// At the start of a command `&` calls a program in PowerShell.
    fn is_begun(&self) -> bool {
        let call = &self.call;
        self.block || self.word.is_some() || !call.words.is_empty() || call.redirected
    }

    fn end_word(&mut self) {
        self.braces = 0;
        let split = std::mem::take(&mut self.split);
        if let Some(word) = self.word.take() {
            match self.target.take() {
                None => {
                    if split {
                        self.call.split.insert(word.clone());
                    }
                    self.call.words.push(word);
                }
                Some(Target::Input) => self.call.inputs.push(word),
                Some(Target::Output) => {}
            }
        }
    }
}

impl Reader<'_> {
    fn list(&mut self, end: Option<char>) -> Result<(), Unreadable> {
        if self.depth > DEPTH {
            return Err(Unreadable);
        }
        self.depth += 1;
        self.commands(end)?;
        self.depth -= 1;
        Ok(())
    }

    /// Read commands up to `end`, or to the end of the text.
    fn commands(&mut self, end: Option<char>) -> Result<(), Unreadable> {
        let mut open = Open::default();
        while let Some(c) = self.text.next() {
            if Some(c) == end && !(c == '}' && open.braces > 0) {
                self.finish(&mut open);
                return Ok(());
            }
            match c {
                '\'' => self.single(&mut open)?,
                '"' => self.double(&mut open)?,
                '\\' => self.escape(&mut open)?,
                // PowerShell uses a backtick as an escape, and `sh` as a substitution.
                '`' => return Err(Unreadable),
                '$' => {
                    open.split |= self.text.peek() != Some(&'\'');
                    self.dollar(&mut open)?;
                }
                '#' if open.word.is_none() => while self.text.next_if(|c| *c != '\n').is_some() {},
                ' ' | '\t' | '\r' => open.end_word(),
                '(' => {
                    self.list(Some(')'))?;
                    open.block = true;
                    if open.word.is_some() || !open.call.words.is_empty() {
                        open.add("()");
                        open.split = true;
                    }
                }
                '{' if open.word.as_ref().is_none_or(|word| word.ends_with("()")) => {
                    self.list(Some('}'))?;
                    open.block = true;
                    if open.word.is_some() || !open.call.words.is_empty() {
                        open.add("{}");
                        open.split = true;
                    }
                }
                '{' => {
                    open.split = true;
                    open.braces += 1;
                    open.push(c);
                }
                '}' if open.braces > 0 => {
                    open.braces -= 1;
                    open.push(c);
                }
                '<' | '>' => self.redirect(c, &mut open)?,
                // `bash` redirects so, and for `sh` the command goes on in the background.
                '&' if self.text.peek() == Some(&'>') => return Err(Unreadable),
                '&' => {
                    open.call.background = self.text.next_if_eq(&'&').is_none() && open.is_begun();
                    self.finish(&mut open);
                }
                // No block is open, so the word is a pattern of `case`, such as `*)`.
                ')' if open.call.words.is_empty() => open = Open::default(),
                ';' | '|' | '\n' | ')' | '}' => self.finish(&mut open),
                _ => {
                    // `@a` is a list in PowerShell.
                    open.split |= matches!(c, '*' | '?' | '[') || c == '@' && open.word.is_none();
                    open.push(c);
                }
            }
        }
        self.finish(&mut open);
        if end.is_none() {
            Ok(())
        } else {
            Err(Unreadable)
        }
    }

    fn finish(&mut self, open: &mut Open) {
        open.end_word();
        let call = std::mem::take(open).call;
        if !call.words.is_empty() || call.redirected || call.background {
            self.calls.push(call);
        }
    }

    fn single(&mut self, open: &mut Open) -> Result<(), Unreadable> {
        open.add("");
        loop {
            match self.text.next().ok_or(Unreadable)? {
                '\'' => return Ok(()),
                c => open.push(c),
            }
        }
    }

    fn double(&mut self, open: &mut Open) -> Result<(), Unreadable> {
        open.add("");
        loop {
            match self.text.next().ok_or(Unreadable)? {
                '"' => return Ok(()),
                // PowerShell uses a backtick as an escape, and `sh` as a substitution.
                '`' => return Err(Unreadable),
                '$' if self.text.peek() != Some(&'\'') => self.dollar(open)?,
                '\\' => match self.text.next().ok_or(Unreadable)? {
                    '`' => return Err(Unreadable),
                    '\n' if self.shell == Shell::Sh => {}
                    '\n' => return Err(Unreadable),
                    c @ ('"' | '\\' | '$') => open.push(c),
                    c => {
                        open.push('\\');
                        open.push(c);
                    }
                },
                c => open.push(c),
            }
        }
    }

    fn escape(&mut self, open: &mut Open) -> Result<(), Unreadable> {
        match self.text.next() {
            Some('\n') if self.shell == Shell::Sh => {}
            Some('\n') => return Err(Unreadable),
            Some('`') => return Err(Unreadable),
            Some(c) if c.is_alphanumeric() || matches!(c, '.' | '_') => {
                open.push('\\');
                open.push(c);
            }
            Some(c) => open.push(c),
            None => open.push('\\'),
        }
        Ok(())
    }

    fn dollar(&mut self, open: &mut Open) -> Result<(), Unreadable> {
        open.call.expands |= self.text.peek() != Some(&'\'');
        if self.text.next_if_eq(&'(').is_some() {
            self.list(Some(')'))?;
            open.add("$()");
        } else if self.text.next_if_eq(&'{').is_some() {
            let (mut depth, mut inner) = (1, String::new());
            loop {
                let c = self.text.next().ok_or(Unreadable)?;
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                inner.push(c);
            }
            if inner.contains('`') || inner.contains("$(") {
                return Err(Unreadable);
            }
            // `"${a[@]}"` is several words also in quotes.
            open.split |= inner.contains('@');
            // Also inside, as in `${a:-$1}`.
            open.call.positional |= inner.split('$').any(is_positional);
            open.add(&format!("${{{inner}}}"));
        } else if self.text.next_if_eq(&'\'').is_some() {
            open.add("");
            loop {
                match self.text.next().ok_or(Unreadable)? {
                    '\'' => return Ok(()),
                    // An escape can spell any character.
                    '\\' => match self.text.next().ok_or(Unreadable)? {
                        'n' => open.push('\n'),
                        't' => open.push('\t'),
                        c @ ('\\' | '\'' | '"') => open.push(c),
                        _ => return Err(Unreadable),
                    },
                    c => open.push(c),
                }
            }
        } else {
            let next = self.text.peek().copied().unwrap_or_default();
            open.call.positional |= is_positional(next.encode_utf8(&mut [0; 4]));
            open.push('$');
        }
        Ok(())
    }

    fn redirect(&mut self, c: char, open: &mut Open) -> Result<(), Unreadable> {
        let number = |word: &String| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
        if open.word.as_ref().is_some_and(number) {
            open.word = None;
        } else {
            open.end_word();
        }
        // `<<` is a here-document, and `<<<` a word.
        if c == '<' && self.text.next_if_eq(&'<').is_some() && self.text.next_if_eq(&'<').is_none()
        {
            return Err(Unreadable);
        }
        while self
            .text
            .next_if(|c| matches!(c, '>' | '&' | '|'))
            .is_some()
        {}
        if self.text.next_if_eq(&'(').is_some() {
            self.list(Some(')'))?;
            open.add("$()");
        } else {
            open.target = Some(if c == '<' {
                Target::Input
            } else {
                Target::Output
            });
            open.call.redirected = true;
        }
        Ok(())
    }
}

/// Whether a parameter, as written after `$` or `${`, is an argument.
fn is_positional(name: &str) -> bool {
    name.trim_start_matches(['{', '!'])
        .starts_with(|c: char| c.is_ascii_digit() || matches!(c, '@' | '*'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<Vec<String>> {
        let calls = read(text).unwrap_or_else(|_| panic!("unreadable: {text}"));
        calls.into_iter().map(|call| call.words).collect()
    }

    #[test]
    fn simple_commands_and_their_words() {
        for (text, expected) in [
            ("a b;c|d&&e\nf", &["a b", "c", "d", "e", "f"][..]),
            ("a>log", &["a"]),
            ("a 2>&1 b", &["a b"]),
            ("a >log b >| c", &["a b"]),
            ("a 5 >x", &["a 5"]),
            ("a # b\nc#d", &["a", "c#d"]),
            ("# a \\\nb", &["b"]),
            ("a \\\n b", &["a b"]),
            ("a\\\r\nb", &["ab"]),
            ("'a' \"b\"c '' '#'", &["a bc  #"]),
            ("a \"$(b 'c)')\"", &["b c)", "a $()"]),
            ("{ a; }; (b)", &["a", "b"]),
            ("f() { a; }", &["a", "f() {}"]),
            ("g { a }", &["a", "g {}"]),
            ("if ($x) {a}", &["$x", "a", "if () {}"]),
            ("a b{c,d} e", &["a b{c,d} e"]),
            ("a ${b:-c} d", &["a ${b:-c} d"]),
            ("a <(b) c", &["b", "a $() c"]),
            ("a <<< 'b c'", &["a"]),
            ("case a in b) c;; esac", &["case a in b", "c", "esac"]),
            (
                "case a in b) c;; *) d;; esac",
                &["case a in b", "c", "d", "esac"],
            ),
            ("C:\\bin\\a.exe", &["C:\\bin\\a.exe"]),
            (
                "sub\\test .\\test test\\. test\\sub\\..",
                &["sub\\test .\\test test\\. test\\sub\\.."],
            ),
        ] {
            let read: Vec<_> = words(text).iter().map(|call| call.join(" ")).collect();
            assert_eq!(read, expected, "{text}");
        }
        assert_eq!(words("a 'b c'"), [["a", "b c"]]);
        assert!(read("a >b").unwrap()[0].redirected);
        assert!(!read("a '>b'").unwrap()[0].redirected);
        assert_eq!(read("a <b >c").unwrap()[0].inputs, ["b"]);
    }

    #[test]
    fn powershell_has_no_backslash_continuation() {
        for text in ["a \\\n b", "a \\\r\n b", "a \"\\\n\"", "a \"\\\r\n\""] {
            assert!(read(text).is_ok(), "{text}");
            assert_eq!(read_as(text, Shell::PowerShell), Err(Unreadable), "{text}");
        }
    }

    #[test]
    fn expanded_arguments_are_noted() {
        for text in [
            "a $1",
            "a x$1",
            "a \"b $@\"",
            "a $*",
            "a ${1}",
            "a ${10:-b}",
            "a ${@:2}",
            "a ${!1}",
            "a ${b:-$1}",
            "a ${b:-${1}}",
            "a >$1",
            "$1 a",
            "b=$1",
        ] {
            assert!(read(text).unwrap()[0].positional, "{text}");
        }
        for text in [
            "a '$1'",
            "a \\$1",
            "a $b1",
            "a ${b1}",
            "a $# $? $$ $",
            "a ${b:-$c}",
        ] {
            assert!(!read(text).unwrap()[0].positional, "{text}");
        }
    }

    #[test]
    fn words_that_can_be_several_are_noted() {
        for word in [
            "$x",
            "a$x",
            "${x}",
            "$(b)",
            "\"a\"$x",
            "\"${x[@]}\"",
            "a*",
            "a?",
            "[ab]",
            "a{b,c}",
            "{b,c}",
            "@x",
        ] {
            let calls = read(&format!("a {word} c")).unwrap();
            let call = calls.last().unwrap();
            assert!(call.split.contains(&call.words[1]), "{word}");
        }
        for word in [
            "b",
            "\"$x\"",
            "\"a $(b)\"",
            "'$x'",
            "'a[b]*?{c,d}'",
            "\"a[b]\"",
            "\\$x",
            "a\\*",
            "$'a*'",
            "a@b",
        ] {
            let calls = read(&format!("a {word} $c")).unwrap();
            let call = calls.last().unwrap();
            assert!(!call.split.contains(&call.words[1]), "{word}");
        }
        for (text, expected) in [
            ("a \"$x\"", true),
            ("a $x", true),
            ("a '$x'", false),
            ("a \\$x", false),
        ] {
            let calls = read(text).unwrap();
            assert_eq!(calls.last().unwrap().expands, expected, "{text}");
        }
    }

    #[test]
    fn a_command_in_the_background_is_noted() {
        for (text, expected) in [
            ("a & b", &[true, false][..]),
            ("a&", &[true]),
            ("a >b&", &[true]),
            ("a 2>&1 & b", &[true, false]),
            ("(a) &", &[false, true]),
            ("{ a; }& b", &[false, true, false]),
            ("a && b", &[false, false]),
            ("a 2>&1", &[false]),
            ("& a", &[false]),
            ("a; & b", &[false, false]),
            ("a | & b", &[false, false]),
            ("a '&' \\&", &[false]),
        ] {
            let calls = read(text).unwrap();
            let read: Vec<_> = calls.iter().map(|call| call.background).collect();
            assert_eq!(read, expected, "{text}");
        }
    }

    #[test]
    fn nesting_has_a_limit() {
        for (open, close) in [("(", ")"), ("{ ", "}"), ("$(", ")"), ("\"$(", ")\"")] {
            let nested = |depth: usize| open.repeat(depth) + "a" + &close.repeat(depth);
            assert!(read(&nested(DEPTH)).is_ok(), "{open}");
            assert_eq!(read(&nested(DEPTH + 1)), Err(Unreadable), "{open}");
            assert_eq!(read(&nested(1_000_000)), Err(Unreadable), "{open}");
        }
    }

    #[test]
    fn open_or_unknown_forms_are_unreadable() {
        for text in [
            "a 'b",
            "a \"b",
            "a $(b",
            "a `b",
            "{ a",
            "a ${b",
            "cat <<EOF\n\"\nEOF",
            "a $'\\x62'",
            "a ${b:-$(c)}",
            "`a \\`b\\``",
            "a `b`",
            "a \"`b`\"",
            "a \"`\n\"",
            "a \\`b",
            "a \"\\`b\"",
            "a `\n b",
            "a `\nb\n`",
            "a &>b",
        ] {
            assert_eq!(read(text), Err(Unreadable), "{text}");
        }
    }
}

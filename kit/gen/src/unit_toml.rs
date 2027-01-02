//! Minimal reader for `provides` and `consumes` in a unit's `unit.toml`.
//!
//! `hgl-ai-kit-gen` depends on `serde_json` alone, so it reads the two string lists without
//! pulling a TOML parser into every unit's build dependencies.

use std::io::{self, ErrorKind};

/// The contract ids named in a `unit.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct UnitContracts {
    pub provides: Vec<String>,
    pub consumes: Vec<String>,
}

/// Parse `provides` and `consumes` from the text of a `unit.toml`.
pub(crate) fn parse(text: &str) -> io::Result<UnitContracts> {
    let mut out = UnitContracts::default();
    let mut p = Parser::new(text);
    loop {
        p.skip_ws_and_comments();
        if p.eof() {
            break;
        }
        // A table header ends the root table; `file.unit.v1` has none, so stop reading root keys.
        if p.peek() == Some(b'[') {
            break;
        }
        let key = p.read_key()?;
        p.skip_inline_ws();
        p.expect(b'=')?;
        p.skip_inline_ws();
        match key.as_str() {
            "provides" => out.provides = p.read_string_array()?,
            "consumes" => out.consumes = p.read_string_array()?,
            _ => p.skip_value()?,
        }
        p.skip_to_eol()?;
    }
    Ok(out)
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            src: text.as_bytes(),
            pos: 0,
        }
    }

    fn eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn err(&self, msg: &str) -> io::Error {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("unit.toml at byte {}: {msg}", self.pos),
        )
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                self.pos += 1;
            }
            if self.peek() == Some(b'#') {
                while let Some(b) = self.bump() {
                    if b == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn skip_to_eol(&mut self) -> io::Result<()> {
        self.skip_inline_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(b'#') => {
                while let Some(b) = self.bump() {
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(_) => Err(self.err("unexpected trailing characters after value")),
        }
    }

    fn expect(&mut self, expected: u8) -> io::Result<()> {
        match self.bump() {
            Some(b) if b == expected => Ok(()),
            _ => Err(self.err(&format!("expected '{}'", expected as char))),
        }
    }

    fn read_key(&mut self) -> io::Result<String> {
        match self.peek() {
            Some(b'"') => self.read_basic_string(),
            Some(b'\'') => self.read_literal_string(),
            Some(_) => {
                let start = self.pos;
                while matches!(
                    self.peek(),
                    Some(b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
                ) {
                    self.pos += 1;
                }
                if self.pos == start {
                    return Err(self.err("expected a key"));
                }
                let s = std::str::from_utf8(&self.src[start..self.pos])
                    .map_err(|_| self.err("key is not UTF-8"))?;
                Ok(s.to_owned())
            }
            None => Err(self.err("unexpected end of file")),
        }
    }

    fn read_string(&mut self) -> io::Result<String> {
        match self.peek() {
            Some(b'"') => self.read_basic_string(),
            Some(b'\'') => self.read_literal_string(),
            _ => Err(self.err("expected a string")),
        }
    }

    fn read_basic_string(&mut self) -> io::Result<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while let Some(b) = self.bump() {
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self
                        .bump()
                        .ok_or_else(|| self.err("unterminated escape sequence"))?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => return Err(self.err("unsupported escape in string")),
                    }
                }
                b'\n' | b'\r' => return Err(self.err("newline inside single-line string")),
                _ => {
                    // Advance full UTF-8 character.
                    let start = self.pos - 1;
                    while self.pos < self.src.len() && (self.src[self.pos] & 0xC0) == 0x80 {
                        self.pos += 1;
                    }
                    let chunk = std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| self.err("invalid UTF-8 in string"))?;
                    out.push_str(chunk);
                }
            }
        }
        Err(self.err("unterminated basic string"))
    }

    fn read_literal_string(&mut self) -> io::Result<String> {
        self.expect(b'\'')?;
        let start = self.pos;
        while let Some(b) = self.bump() {
            if b == b'\'' {
                let s = std::str::from_utf8(&self.src[start..self.pos - 1])
                    .map_err(|_| self.err("invalid UTF-8 in literal string"))?;
                return Ok(s.to_owned());
            }
            if matches!(b, b'\n' | b'\r') {
                return Err(self.err("newline inside literal string"));
            }
        }
        Err(self.err("unterminated literal string"))
    }

    fn read_string_array(&mut self) -> io::Result<Vec<String>> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(items);
            }
            items.push(self.read_string()?);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                _ => return Err(self.err("expected ',' or ']' in string array")),
            }
        }
    }

    fn skip_value(&mut self) -> io::Result<()> {
        match self.peek() {
            Some(b'"') => {
                if self.src[self.pos..].starts_with(b"\"\"\"") {
                    self.skip_multiline(b"\"\"\"", true)
                } else {
                    self.read_basic_string().map(|_| ())
                }
            }
            Some(b'\'') => {
                if self.src[self.pos..].starts_with(b"'''") {
                    self.skip_multiline(b"'''", false)
                } else {
                    self.read_literal_string().map(|_| ())
                }
            }
            Some(b'[') => {
                self.pos += 1;
                loop {
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Ok(());
                    }
                    self.skip_value()?;
                    self.skip_ws_and_comments();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(self.err("expected ',' or ']' in array")),
                    }
                }
            }
            Some(b'{') => {
                self.pos += 1;
                loop {
                    self.skip_inline_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        return Ok(());
                    }
                    let _ = self.read_key()?;
                    self.skip_inline_ws();
                    self.expect(b'=')?;
                    self.skip_inline_ws();
                    self.skip_value()?;
                    self.skip_inline_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(self.err("expected ',' or '}' in inline table")),
                    }
                }
            }
            Some(_) => {
                while let Some(b) = self.peek() {
                    if matches!(b, b'\n' | b'\r' | b'#' | b',' | b']' | b'}') {
                        break;
                    }
                    self.pos += 1;
                }
                Ok(())
            }
            None => Err(self.err("expected a value")),
        }
    }

    fn skip_multiline(&mut self, delim: &[u8; 3], escapes: bool) -> io::Result<()> {
        self.pos += 3;
        while self.pos < self.src.len() {
            if self.src[self.pos..].starts_with(delim) {
                self.pos += 3;
                return Ok(());
            }
            if escapes && self.src[self.pos] == b'\\' {
                self.pos = (self.pos + 2).min(self.src.len());
            } else {
                self.pos += 1;
            }
        }
        Err(self.err("unterminated multiline string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_provides_and_consumes_with_comments_and_other_fields() {
        let text = r#"
# Leading comment
name = "sample"
job = "Does \"sample\" work."
platforms = ["linux-x86_64", "macos-arm64"]
provides = [
  "evt.sample.done.v1", # inline comment
  'doc.sample.state.v1',
]
consumes = [
  "evt.other.ping.v1",
  "evt.other.ping.v2",
]
commands = ["sample"]
"#;
        let parsed = parse(text).unwrap();
        assert_eq!(
            parsed.provides,
            ["evt.sample.done.v1", "doc.sample.state.v1"]
        );
        assert_eq!(parsed.consumes, ["evt.other.ping.v1", "evt.other.ping.v2"]);
    }

    #[test]
    fn defaults_missing_lists_to_empty() {
        let text = "name = \"cap\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n";
        let parsed = parse(text).unwrap();
        assert!(parsed.provides.is_empty());
        assert!(parsed.consumes.is_empty());
    }
}

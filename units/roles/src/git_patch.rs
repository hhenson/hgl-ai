//! The two ranges of a unified diff hunk. Text after the ranges can be arbitrary bytes.
use std::io;

pub(crate) struct Hunk {
    pub old: u64,
    pub old_len: u64,
    pub new: u64,
    pub new_len: u64,
}

pub(crate) fn hunk(header: &[u8]) -> io::Result<Hunk> {
    fn range(field: &[u8], sign: u8) -> Option<(u64, u64)> {
        let field = std::str::from_utf8(field.strip_prefix(&[sign])?).ok()?;
        let (start, len) = field.split_once(',').unwrap_or((field, "1"));
        Some((start.parse().ok()?, len.parse().ok()?))
    }
    let parse = || {
        let mut fields = header.strip_prefix(b"@@ ")?.split(|b| *b == b' ');
        let (old, old_len) = range(fields.next()?, b'-')?;
        let (new, new_len) = range(fields.next()?, b'+')?;
        fields.next()?.starts_with(b"@@").then_some(Hunk {
            old,
            old_len,
            new,
            new_len,
        })
    };
    parse().ok_or_else(|| io::Error::other("invalid Git diff hunk"))
}

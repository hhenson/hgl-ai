//! Read line-delimited Roles output, spooling only the top-level display string.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::fs::File;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt};

const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const TEXT_BLOCK: usize = 64 * 1024;
// Bound disk use even if the result never finishes or validates.
const SPOOL_LIMIT: usize = 64 * 1024 * 1024;

pub(super) struct Output {
    remaining: usize,
    line: Vec<u8>,
    depth: usize,
    quoted: bool,
    escaped: bool,
    key: Option<usize>,
    after_key: bool,
    seen_display_key: bool,
    previous: u8,
    display: Option<Display>,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            remaining: OUTPUT_LIMIT,
            line: Vec::new(),
            depth: 0,
            quoted: false,
            escaped: false,
            key: None,
            after_key: false,
            seen_display_key: false,
            previous: 0,
            display: None,
        }
    }
}

impl Output {
    pub(super) async fn read(
        &mut self,
        input: &mut (impl AsyncBufRead + Unpin),
        ended: bool,
    ) -> Result<Option<(Value, Option<File>)>> {
        loop {
            let bytes = input.fill_buf().await?;
            if bytes.is_empty() {
                return if self.line.is_empty() {
                    Ok(None)
                } else {
                    self.finish().map(Some)
                };
            }
            ensure!(!ended, "output after result");
            let bytes = &bytes[..bytes.len().min(TEXT_BLOCK)];
            let count = bytes
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(bytes.len(), |index| index + 1);
            let complete = bytes[count - 1] == b'\n';
            for &byte in &bytes[..count] {
                self.push(byte)?;
            }
            input.consume(count);
            if let Some(display) = &mut self.display {
                display.write_pending().await;
            }
            if complete {
                return self.finish().map(Some);
            }
        }
    }

    fn push(&mut self, byte: u8) -> Result<()> {
        if let Some(display) = &mut self.display
            && !display.closed
        {
            if byte == b'"' && !self.escaped {
                display.flush(true)?;
                display.closed = true;
                self.quoted = false;
                self.previous = b'"';
            } else {
                ensure!(byte >= b' ', "invalid roles display string");
                display.push(byte)?;
                self.escaped = byte == b'\\' && !self.escaped;
                return Ok(());
            }
        } else if self.quoted {
            if byte == b'"' && !self.escaped {
                self.quoted = false;
                self.after_key = self.key.take().is_some_and(|start| {
                    let key = &self.line[start..];
                    // Each character of last_message may be a six-byte escape.
                    key.len() <= 73
                        && serde_json::from_slice::<String>(&[key, b"\""].concat())
                            .is_ok_and(|key| key == "last_message")
                });
                if self.after_key {
                    ensure!(!self.seen_display_key, "duplicate roles display key");
                    self.seen_display_key = true;
                }
                self.previous = b'"';
            }
            self.escaped = byte == b'\\' && !self.escaped;
        } else if !byte.is_ascii_whitespace() {
            match byte {
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                b'"' => {
                    self.quoted = true;
                    if self.depth == 1 && self.after_key && self.previous == b':' {
                        self.display = Some(Display::new());
                    } else if self.depth == 1 && matches!(self.previous, b'{' | b',') {
                        self.key = Some(self.line.len());
                    }
                }
                _ => {}
            }
            self.after_key &= byte == b':' && self.previous == b'"';
            self.previous = byte;
        }
        self.remaining = self
            .remaining
            .checked_sub(1)
            .context("roles output limit")?;
        self.line.push(byte);
        Ok(())
    }

    fn finish(&mut self) -> Result<(Value, Option<File>)> {
        ensure!(!self.quoted, "unterminated roles output string");
        let mut value: Value = serde_json::from_slice(&self.line)?;
        self.line.clear();
        self.depth = 0;
        self.previous = 0;
        self.after_key = false;
        self.seen_display_key = false;
        let Some(display) = self.display.take() else {
            return Ok((value, None));
        };
        if value.get("warning").is_some() {
            self.remaining = self
                .remaining
                .checked_sub(display.wire_bytes)
                .context("roles output limit")?;
        } else {
            ensure!(display.wire_bytes != 0, "empty roles display string");
        }
        value
            .as_object_mut()
            .context("invalid roles result")?
            .remove("last_message");
        Ok((value, display.file))
    }
}

struct Display {
    file: Option<File>,
    block: Vec<u8>,
    pending: Vec<u8>,
    stored: usize,
    discarded: bool,
    closed: bool,
    wire_bytes: usize,
}

impl Display {
    fn new() -> Self {
        Self {
            file: None,
            block: vec![b'"'],
            pending: Vec::new(),
            stored: 0,
            discarded: false,
            closed: false,
            wire_bytes: 0,
        }
    }

    fn push(&mut self, byte: u8) -> Result<()> {
        self.wire_bytes = self.wire_bytes.saturating_add(1);
        self.block.push(byte);
        if self.block.len() >= TEXT_BLOCK {
            self.flush(false)?;
        }
        Ok(())
    }

    fn flush(&mut self, final_block: bool) -> Result<()> {
        self.block.push(b'"');
        let decoded = serde_json::from_slice::<String>(&self.block);
        self.block.pop();
        match decoded {
            Ok(text) => {
                if !self.discarded {
                    if text.len() <= SPOOL_LIMIT - self.stored {
                        self.pending.extend_from_slice(text.as_bytes());
                        self.stored += text.len();
                    } else {
                        self.discard();
                    }
                }
                self.block.truncate(1);
                Ok(())
            }
            // A block may end within a UTF-8 character or an escaped surrogate pair.
            Err(_) if !final_block && self.block.len() < TEXT_BLOCK + 12 => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn discard(&mut self) {
        self.file = None;
        self.pending.clear();
        self.discarded = true;
    }

    async fn write_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        if self.file.is_none() {
            let Ok(Ok(file)) = tokio::task::spawn_blocking(tempfile::tempfile).await else {
                self.discard();
                return;
            };
            self.file = Some(File::from_std(file));
        }
        let file = self.file.as_mut().unwrap();
        if file.write_all(&self.pending).await.is_err() || file.flush().await.is_err() {
            self.discard();
        }
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncSeekExt, BufReader, SeekFrom};

    #[tokio::test]
    async fn large_display_text_is_spooled_without_changing_the_result() {
        let prefix = "a".repeat(TEXT_BLOCK - 3);
        let escaped = r#"\uD83D\uDE42\"\\\n"#;
        let padding = "é".repeat(OUTPUT_LIMIT / 2);
        let wire = format!(
            "{{\"last_message\":\"{prefix}{escaped}{padding}\",\"outcome\":\"clean\",\"messages\":[]}}\n"
        );
        let mut input = BufReader::new(wire.as_bytes());
        let mut output = Output::default();
        let (result, file) = output.read(&mut input, false).await.unwrap().unwrap();
        assert_eq!(result, json!({"outcome":"clean","messages":[]}));
        let mut text = String::new();
        let mut file = file.unwrap();
        file.seek(SeekFrom::Start(0)).await.unwrap();
        file.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, format!("{prefix}🙂\"\\\n{padding}"));
        assert!(output.read(&mut input, true).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn other_output_spends_its_original_wire_bytes() {
        let spaces = " ".repeat(OUTPUT_LIMIT);
        let duplicate = format!("{{\"last_message\":\"visible\",\"x\":0,{spaces}\"x\":1}}\n");
        let warning = format!("{{\"warning\":\"{spaces}");
        let nested = format!("{{\"messages\":[{{\"last_message\":\"{spaces}\"}}]}}\n");
        for wire in [&duplicate, &warning, &nested] {
            let mut input = wire.as_bytes();
            let mut output = Output::default();
            assert!(output.read(&mut input, false).await.is_err());
            assert_eq!(output.line.len(), OUTPUT_LIMIT);
        }

        let mut input = warning.as_bytes();
        let mut output = Output::default();
        assert!(output.read(&mut input, true).await.is_err());
        assert!(output.line.is_empty());
    }

    #[tokio::test]
    async fn exhausted_spool_leaves_the_result_and_preview_available() {
        let mut output = Output::default();
        for &byte in b"{\"last_message\":\"" {
            output.push(byte).unwrap();
        }
        output.display.as_mut().unwrap().stored = SPOOL_LIMIT;
        let mut input = &b"x\",\"outcome\":\"clean\",\"record\":{\"summary\":\"preview\"}}\n"[..];
        let (result, file) = output.read(&mut input, false).await.unwrap().unwrap();
        assert_eq!(result["outcome"], "clean");
        assert_eq!(result["record"]["summary"], "preview");
        assert!(file.is_none());
    }
}

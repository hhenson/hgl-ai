//! Portable byte ranges, file replies and redaction of XML in logs.
#[cfg(unix)]
use crate::parse::xml;
use crate::redact::{Masked, sensitive_ranges};
#[cfg(windows)]
use crate::xml;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    sync::{Arc, Mutex},
};

#[cfg(any(windows, test))]
pub(crate) mod stream;

// Hub reads must be bounded even if a different root reuses the build ID.
pub(crate) const MAX_STATUS: u64 = 4 << 20;

/// Local fetch results include every step's inventory and the combined list.
/// Only individual steps have artifact limits.
#[cfg(any(windows, test))]
pub(crate) fn read_local_result(file: &mut std::fs::File) -> serde_json::Result<serde_json::Value> {
    serde_json::from_reader(std::io::BufReader::new(file))
}

/// The result is there, but it is too large to read for the hub.
#[cfg(any(windows, test))]
#[derive(Debug, thiserror::Error)]
#[error("result manifest exceeds the hub limit")]
pub(crate) struct ManifestTooLarge;

#[cfg(any(windows, test))]
pub(crate) fn read_hub_result(file: &mut std::fs::File) -> anyhow::Result<serde_json::Value> {
    use anyhow::Context;
    let data = read_bounded(file)?.ok_or(ManifestTooLarge)?;
    serde_json::from_slice(&data).context("invalid result manifest")
}

pub(crate) fn read_status<T: serde::de::DeserializeOwned>(
    file: &mut std::fs::File,
) -> std::io::Result<Option<T>> {
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    Ok(read_bounded(file)?.and_then(|data| serde_json::from_slice(&data).ok()))
}

/// The whole file, or nothing if it is over [`MAX_STATUS`].
fn read_bounded(file: &mut std::fs::File) -> std::io::Result<Option<Vec<u8>>> {
    let len = file.metadata()?.len();
    if len > MAX_STATUS {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(len as usize);
    file.take(MAX_STATUS + 1).read_to_end(&mut data)?;
    Ok((data.len() as u64 <= MAX_STATUS).then_some(data))
}

pub const MAX: u64 = 64 << 10;

/// What the last builds asked for have packed, by the ID that was asked for. It never
/// changes once a build has passed, so the next piece needs no record (hgl-ai#6604).
pub(crate) struct Recent<T>(Mutex<VecDeque<(String, Arc<T>)>>);

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T> Recent<T> {
    pub(crate) fn get(&self, id: &str, most: usize) -> Option<Arc<T>> {
        let mut builds = self.0.lock().unwrap();
        builds.truncate(most);
        let at = builds.iter().position(|(build, _)| build == id)?;
        let found = builds.remove(at)?;
        let pack = found.1.clone();
        builds.push_front(found);
        Some(pack)
    }

    pub(crate) fn put(&self, id: &str, pack: Arc<T>, most: usize) {
        let mut builds = self.0.lock().unwrap();
        builds.retain(|(build, _)| build != id);
        builds.truncate(most - 1);
        builds.push_front((id.to_owned(), pack));
    }
}

pub(crate) fn requested_range(bytes: &str) -> Result<(u64, u64), String> {
    let (a, b) = bytes.split_once('-').ok_or("--bytes START-END")?;
    let start = a.parse().map_err(|_| "--bytes START-END")?;
    let end = b.parse().map_err(|_| "--bytes START-END")?;
    Ok((start, end))
}

pub(crate) fn byte_range(bytes: Option<&str>, len: u64, limit: u64) -> Result<Range<u64>, String> {
    let (start, end) = if let Some(r) = bytes {
        let (a, b) = requested_range(r)?;
        (a.min(len), b.min(len).max(a.min(len)))
    } else {
        (len.saturating_sub(MAX), len)
    };
    Ok(start..end.min(start.saturating_add(limit)))
}

pub(crate) fn reply(
    mut file: std::fs::File,
    bytes: Option<&str>,
    mode: Option<u32>,
    limit: u64,
) -> anyhow::Result<serde_json::Value> {
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "not a file");
    let range = byte_range(bytes, meta.len(), limit).map_err(anyhow::Error::msg)?;
    file.seek(SeekFrom::Start(range.start))?;
    let mut data = vec![0; (range.end - range.start) as usize];
    file.read_exact(&mut data)?;
    let mut reply = serde_json::json!({"data":STANDARD.encode(data)});
    if let Some(mode) = mode {
        reply["size"] = meta.len().into();
        reply["mode"] = mode.into();
    }
    Ok(reply)
}

/// Put `?` for each byte that is not UTF-8, as a tool in another code page writes them.
/// The offsets stay.
pub(crate) fn readable(data: &mut [u8]) -> &str {
    let mut at = 0;
    while let Err(e) = std::str::from_utf8(&data[at..]) {
        at += e.valid_up_to();
        let count = e.error_len().unwrap_or(data.len() - at);
        data[at..at + count].fill(b'?');
        at += count;
    }
    std::str::from_utf8(data).expect("invalid bytes were replaced")
}

pub(crate) fn masked(source: &str) -> Masked<'_> {
    masked_view(source, 0, source, 0)
}

/// Mask `source` by its own text and by that of `view` with its XML decoded. Both end in the
/// same text, each after a prefix of the given length.
fn masked_view<'a>(source: &'a str, before: usize, view: &str, view_before: usize) -> Masked<'a> {
    let decoded = xml::unescape(view);
    if matches!(decoded, Cow::Borrowed(_)) && view == source {
        return Masked::new(source, std::iter::empty());
    }
    let mut offset = xml::original_offsets(view);
    let mut at = |n| before + offset(n).saturating_sub(view_before);
    Masked::new(
        source,
        sensitive_ranges(&decoded).map(|m| at(m.start)..at(m.end)),
    )
}

#[cfg(test)]
#[test]
fn the_builds_asked_for_last_are_kept() {
    let recent = Recent::default();
    let most = crate::waits::Waits::default().artifact_cache;
    assert_eq!(most, 16);
    recent.put("first", Arc::new(0), most);
    for n in 1..most {
        recent.put(&n.to_string(), Arc::new(n), most);
    }
    assert_eq!(recent.get("first", most).as_deref(), Some(&0));
    recent.put("new", Arc::new(99), most);
    assert_eq!(recent.get("first", most).as_deref(), Some(&0));
    assert_eq!(recent.get("1", most), None);
}

#[cfg(test)]
#[test]
fn only_hub_reads_of_a_fetch_result_have_a_status_limit() {
    use std::io::Write;
    let mut file = tempfile::tempfile().unwrap();
    let mut bytes = vec![b' '; MAX_STATUS as usize];
    bytes[..2].copy_from_slice(b"{}");
    file.write_all(&bytes).unwrap();
    file.rewind().unwrap();
    assert_eq!(read_hub_result(&mut file).unwrap(), serde_json::json!({}));
    file.write_all(b" ").unwrap();
    file.rewind().unwrap();
    let large = read_hub_result(&mut file).unwrap_err();
    assert!(large.is::<ManifestTooLarge>());
    file.rewind().unwrap();
    assert_eq!(read_local_result(&mut file).unwrap(), serde_json::json!({}));
    file.set_len(1).unwrap();
    file.rewind().unwrap();
    let invalid = read_hub_result(&mut file).unwrap_err();
    assert!(!invalid.is::<ManifestTooLarge>());
    assert_eq!(invalid.to_string(), "invalid result manifest");
}

#[cfg(test)]
#[test]
fn slices_share_multiline_and_encoded_masks() {
    let text = "before password=&quot;REVIEW_ONLY_SAMPLE WIDER_MARKER&quot; after\n-----BEGIN PRIVATE KEY-----\nsecret\n-----END PRIVATE KEY-----";
    let masked = masked(text);
    for label in ["WIDER_MARKER", "secret"] {
        let start = text.find(label).unwrap();
        assert_eq!(masked.excerpt(start..start + label.len()), b"[redacted]");
    }
}

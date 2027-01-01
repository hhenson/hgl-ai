//! How small parts of old events are, and how fast they are read, in two encodings:
//! `cargo run --release --example measure_parts SOURCE [ENTRIES]`. SOURCE is a file with a
//! value of `doc.state.event.<place>` a line, oldest first. Or it is `hub:HOST_FILE`: then
//! ten runs of events are read from the hub of `[state.hub]` in that host file, from the
//! oldest to the newest, and nothing is written. ENTRIES is how many a part gets, 1,500 if
//! not given. What the unit writes is `past::part`.
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_kit::{
    Doc, Hub, Revision, UtcClock,
    clock::parse_stamp,
    hub::nats::NatsHub,
    settings::{self, HubSettings},
};
use hgl_ai_state::past::{Moved, lines};
use std::{
    io::{Read, Write},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

type Pack = Box<dyn Fn(&[u8]) -> Result<Vec<u8>>>;
type Unpack = fn(&[u8]) -> Result<Vec<u8>>;

fn deflate(level: u32) -> Pack {
    Box::new(move |text| {
        let mut to = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
        to.write_all(text)?;
        Ok(to.finish()?)
    })
}
fn inflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut text = Vec::new();
    flate2::read::ZlibDecoder::new(data).read_to_end(&mut text)?;
    Ok(text)
}
fn zstd_at(level: i32) -> Pack {
    Box::new(move |text| Ok(zstd::bulk::compress(text, level)?))
}
fn unzstd(data: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::stream::decode_all(data)?)
}

fn of_file(file: &str) -> Result<Vec<Moved>> {
    let created = parse_stamp("20270101T000000Z").context("no time")?;
    let mut entries = Vec::new();
    for (n, line) in std::fs::read_to_string(file)?.lines().enumerate() {
        let doc = Doc {
            name: format!("doc.state.event.{:020}", n + 1),
            value: serde_json::from_str(line)?,
            revision: Revision(2 * n as u64 + 2),
            created,
        };
        entries.extend(Moved::of(&doc)?);
    }
    Ok(entries)
}

#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
}
#[tokio::main(flavor = "current_thread")]
async fn of_hub(host_file: &str, size: usize) -> Result<Vec<Moved>> {
    const RUNS: usize = 10;
    let hub = settings::load_from::<Settings>(Path::new(host_file), "state")?.hub;
    let (key, wait) = (hub.credential_path()?, Duration::from_secs(60));
    let hub = NatsHub::connect_waiting(&hub.url, &key, Arc::new(UtcClock), wait).await?;
    let mut keys = hub.doc_keys("doc.state.event.").await?;
    keys.retain(|key| key.ends_with(|c: char| c.is_ascii_digit()));
    keys.sort_unstable();
    let size = size.min(keys.len() / RUNS);
    ensure!(size > 0, "too few events");
    let runs = (0..RUNS).flat_map(|n| {
        let first = n * (keys.len() - size) / (RUNS - 1);
        &keys[first..first + size]
    });
    let reads = stream::iter(runs).map(|key| hub.doc_get(key)).buffered(64);
    let docs: Vec<_> = reads.try_collect().await?;
    let mut entries = Vec::new();
    for doc in docs.iter().flatten() {
        entries.extend(Moved::of(doc)?);
    }
    Ok(entries)
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let source = args.next().context("no SOURCE")?;
    let size = args.next().map_or(Ok(1_500), |n| n.parse())?;
    ensure!(size > 0, "ENTRIES is 0");
    let entries = match source.strip_prefix("hub:") {
        Some(host_file) => of_hub(host_file, size)?,
        None => of_file(&source)?,
    };
    let parts = entries.chunks(size).map(lines);
    let parts = parts.collect::<Result<Vec<_>>>()?;
    let bytes: usize = parts.iter().map(String::len).sum();
    println!(
        "{} events, {bytes} bytes in {} parts",
        entries.len(),
        parts.len()
    );
    ensure!(bytes > 0, "no events");
    println!("encoding  stored bytes  of text  largest part  write ms/part  read MB/s");
    let encodings: [(&str, Pack, Unpack); 5] = [
        ("zstd 3", zstd_at(3), unzstd),
        ("zstd 19", zstd_at(19), unzstd),
        ("zlib 1", deflate(1), inflate),
        ("zlib 6", deflate(6), inflate),
        ("zlib 9", deflate(9), inflate),
    ];
    for (name, pack, unpack) in encodings {
        let began = Instant::now();
        let packed = parts.iter().map(|part| pack(part.as_bytes()));
        let packed = packed.collect::<Result<Vec<_>>>()?;
        let write = began.elapsed().as_secs_f64() * 1e3 / parts.len() as f64;
        // Each part is stored as base64.
        let stored = |data: &Vec<u8>| data.len().div_ceil(3) * 4;
        let all: usize = packed.iter().map(stored).sum();
        let largest = packed.iter().map(stored).max().unwrap_or_default();
        let (began, mut read) = (Instant::now(), 0);
        while began.elapsed().as_secs_f64() < 1.0 {
            for (data, part) in packed.iter().zip(&parts) {
                let text = unpack(data)?;
                ensure!(text == part.as_bytes(), "{name} gives another text");
                read += text.len();
            }
        }
        let speed = read as f64 / 1e6 / began.elapsed().as_secs_f64();
        let share = 100.0 * all as f64 / bytes as f64;
        println!("{name:8}  {all:12}  {share:6.1}%  {largest:12}  {write:13.0}  {speed:9.0}");
    }
    Ok(())
}

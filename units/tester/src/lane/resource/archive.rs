//! Stream an uncompressed tar into a fresh directory. Only directories and
//! regular files can create names. No archive entry can introduce a link.
use crate::exec::Cancel;
use anyhow::{Context, Result, bail, ensure};
use std::fs;
use std::io::{BufReader, Read};
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Component, Path};
use tempfile::TempDir;

const BLOCK: usize = 512;
type Header = [u8; BLOCK];

fn field(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == 0).next().unwrap_or_default()
}

fn octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field(bytes))?.trim_matches(' ');
    Ok(u64::from_str_radix(text, 8)?)
}

fn checksum(header: &Header) -> u64 {
    // The checksum field itself counts as eight spaces.
    header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&b| u64::from(b))
        .sum::<u64>()
        + 8 * 32
}

fn name(header: &Header) -> Vec<u8> {
    let mut path = Vec::new();
    // GNU's old header uses this area for other fields.
    if &header[257..263] == b"ustar\0" {
        let prefix = field(&header[345..500]);
        if !prefix.is_empty() {
            path.extend_from_slice(prefix);
            path.push(b'/');
        }
    }
    path.extend_from_slice(field(&header[..100]));
    path
}

/// PAX record lengths include the decimal length itself and the newline.
/// Ignore descriptive metadata, but never silently change the file layout.
fn pax(mut data: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut path = None;
    while !data.is_empty() {
        let space = data
            .iter()
            .position(|&b| b == b' ')
            .context("missing length")?;
        let len = std::str::from_utf8(&data[..space])?.parse::<usize>()?;
        ensure!(
            len > space + 1 && len <= data.len(),
            "invalid record length"
        );
        let record = data[space + 1..len]
            .strip_suffix(b"\n")
            .context("invalid record")?;
        let eq = record
            .iter()
            .position(|&b| b == b'=')
            .context("missing key")?;
        match &record[..eq] {
            b"path" => {
                ensure!(path.is_none(), "duplicate path");
                path = Some(record[eq + 1..].to_vec());
            }
            b"size" | b"linkpath" | b"SCHILY.realsize" => bail!("unsupported layout"),
            key => ensure!(!key.starts_with(b"GNU.sparse"), "sparse file"),
        }
        data = &data[len..];
    }
    Ok(path)
}

fn extract(
    root: &Path,
    path: &[u8],
    header: &Header,
    size: u64,
    input: &mut impl Read,
    cancel: &Cancel,
) -> Result<()> {
    ensure!(!path.is_empty() && !path.contains(&0), "invalid name");
    let path = Path::new(std::ffi::OsStr::from_bytes(path));
    ensure!(
        path.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "invalid resource path"
    );
    let target = root.join(path);
    match header[156] {
        b'5' if size == 0 => fs::create_dir_all(target)?,
        0 | b'0' => {
            let mode = 0o400 | (octal(&header[100..108])? & 0o100) as u32;
            fs::create_dir_all(target.parent().context("missing parent")?)?;
            let mut out = fs::File::create_new(target)?;
            let mut left = size;
            while left != 0 {
                ensure!(!cancel.is_cancelled(), "ended");
                let mut chunk = input.by_ref().take(left.min(1 << 20));
                let copied = std::io::copy(&mut chunk, &mut out)?;
                ensure!(copied != 0, "short file");
                left -= copied;
            }
            out.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        _ => bail!("unsupported resource entry"),
    }
    Ok(())
}

pub(in crate::lane) fn unpack(root: &Path, file: &Path, cancel: &Cancel) -> Result<TempDir> {
    let dir = tempfile::tempdir_in(root)?;
    let mut input = BufReader::new(fs::File::open(file)?);
    let mut extension = None;
    let mut header = [0; BLOCK];
    loop {
        ensure!(!cancel.is_cancelled(), "ended");
        input.read_exact(&mut header)?;
        if header == [0; BLOCK] {
            ensure!(extension.is_none(), "orphaned extension");
            // Two end blocks, followed only by whole blocks of zero padding.
            input.read_exact(&mut header)?;
            loop {
                ensure!(!cancel.is_cancelled(), "ended");
                ensure!(header == [0; BLOCK], "invalid tar end");
                if input.read(&mut header[..1])? == 0 {
                    return Ok(dir);
                }
                input.read_exact(&mut header[1..])?;
            }
        }
        ensure!(
            checksum(&header) == octal(&header[148..156])?,
            "bad tar checksum"
        );
        let size = octal(&header[124..136])?;
        match header[156] {
            b'x' | b'L' => {
                ensure!(extension.is_none() && size <= 1 << 20, "invalid extension");
                let mut data = vec![0; size as usize];
                input.read_exact(&mut data)?;
                extension = Some(if header[156] == b'L' {
                    Some(data.strip_suffix(&[0]).unwrap_or(&data).to_vec())
                } else {
                    pax(&data)?
                });
            }
            _ => {
                let path = extension.take().flatten().unwrap_or_else(|| name(&header));
                extract(dir.path(), &path, &header, size, &mut input, cancel)?;
            }
        }
        let padding = (BLOCK - (size % BLOCK as u64) as usize) % BLOCK;
        input.read_exact(&mut header[..padding])?;
    }
}

#[cfg(test)]
fn entry(path: &[u8], kind: u8, data: &[u8]) -> Vec<u8> {
    let mut header = [0; BLOCK];
    header[..path.len()].copy_from_slice(path);
    header[100..108].copy_from_slice(b"0000644\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
    header[156] = kind;
    header[257..265].copy_from_slice(b"ustar\x0000");
    let sum = checksum(&header);
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut bytes = header.to_vec();
    bytes.extend_from_slice(data);
    bytes.resize(bytes.len().next_multiple_of(BLOCK), 0);
    bytes
}

#[cfg(test)]
pub(crate) fn fixture() -> Vec<u8> {
    let mut bytes = entry(b"version", b'0', b"one");
    bytes.extend([0; BLOCK * 2]);
    bytes
}

#[test]
fn damaged_or_unsafe_archives_leave_no_directory() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("input.tar");
    let cancel = Cancel::default();
    let mut corrupt = fixture();
    corrupt[0] ^= 1;
    for bytes in [corrupt, fixture()[..BLOCK * 3].to_vec(), b"broken".to_vec()] {
        fs::write(&file, bytes).unwrap();
        assert!(unpack(root.path(), &file, &cancel).is_err());
    }
    for mut bytes in [
        entry(b"link", b'2', b""),
        entry(b"hard", b'1', b""),
        entry(b"../outside", b'0', b"x"),
        [entry(b"meta", b'x', b"19 path=../outside\n"), fixture()].concat(),
        [entry(b"long", b'L', b"../outside\0"), fixture()].concat(),
        [entry(b"version", b'0', b"x"), fixture()].concat(),
    ] {
        bytes.extend([0; BLOCK * 2]);
        fs::write(&file, bytes).unwrap();
        assert!(unpack(root.path(), &file, &cancel).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[test]
fn extended_names_are_relative_to_the_resource() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("input.tar");
    let bytes = [
        entry(b"./", b'5', b""),
        entry(b"meta", b'x', b"20 path=lib/version\n"),
        fixture(),
    ]
    .concat();
    fs::write(&file, bytes).unwrap();
    let dir = unpack(root.path(), &file, &Cancel::default()).unwrap();
    assert_eq!(fs::read(dir.path().join("lib/version")).unwrap(), b"one");
}

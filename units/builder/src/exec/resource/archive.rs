//! Plain ustar. No extended attributes, links, device files or host paths.
use super::*;
use rustix::fs::{AtFlags, Dir, FileType, statat};
use std::io::Write;

struct Tar {
    out: io::BufWriter<File>,
    left: u64,
    count: usize,
}

impl Tar {
    fn header(&mut self, path: &str, size: u64, mode: u32, directory: bool) -> Result<()> {
        self.count += 1;
        ensure!(
            self.count <= 100_000 && size < 1 << 33,
            "resource too large"
        );
        self.left = self
            .left
            .checked_sub(512 + size.next_multiple_of(512))
            .context("resource exceeds artifact limit")?;
        let mut h = [0u8; 512];
        let (prefix, name) = if path.len() <= 100 {
            ("", path)
        } else {
            let split = path
                .match_indices('/')
                .map(|(i, _)| i)
                .find(|&i| i <= 155 && path.len() - i <= 101)
                .context("resource name too long for ustar")?;
            (&path[..split], &path[split + 1..])
        };
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        h[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        h[108..115].fill(b'0');
        h[116..123].fill(b'0');
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[136..147].fill(b'0');
        h[148..156].fill(b' ');
        h[156] = if directory { b'5' } else { b'0' };
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|&v| u32::from(v)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        self.out.write_all(&h)?;
        Ok(())
    }

    fn tree(&mut self, dir: &File, prefix: &str, depth: usize) -> Result<()> {
        ensure!(
            depth < 64 && dir.metadata()?.is_dir(),
            "invalid resource directory"
        );
        for item in Dir::read_from(dir)? {
            let item = item?;
            let name = item.file_name().to_str()?;
            if matches!(name, "." | "..") {
                continue;
            }
            ensure!(
                !name.contains(['\\', ':']) && !name.chars().any(char::is_control),
                "unsafe resource name"
            );
            let path = format!("{prefix}{name}");
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let child = crate::log::open_file(dir, Path::new(name))?;
                    self.header(&path, 0, 0o755, true)?;
                    self.tree(&child, &format!("{path}/"), depth + 1)?;
                }
                FileType::RegularFile => {
                    let file = crate::log::open_file(dir, Path::new(name))?;
                    let m = file.metadata()?;
                    ensure!(m.is_file() && m.nlink() == 1, "linked resource file");
                    let mode = if m.mode() & 0o111 != 0 { 0o755 } else { 0o644 };
                    self.header(&path, m.len(), mode, false)?;
                    let n = io::copy(&mut file.take(m.len()), &mut self.out)?;
                    ensure!(n == m.len(), "short resource file");
                    self.out
                        .write_all(&[0; 512][..((512 - n % 512) % 512) as usize])?;
                }
                _ => anyhow::bail!("resource contains a link or special file"),
            }
        }
        Ok(())
    }
}

pub(super) fn pack(build: &Path, output: &str, dest: &Path, limit: u64) -> Result<()> {
    let root = crate::log::open_dir(build)?;
    let dir = crate::log::open_file(&root, Path::new(output))?;
    let mut tar = Tar {
        out: io::BufWriter::new(File::create(dest)?),
        left: limit
            .checked_sub(1024)
            .context("resource exceeds artifact limit")?,
        count: 0,
    };
    tar.tree(&dir, "", 0)?;
    ensure!(tar.count > 0, "empty resource");
    tar.out.write_all(&[0; 1024])?;
    tar.out.flush()?;
    Ok(())
}

// Read only the plain directory and regular-file records emitted above.
// The destination is fresh, outside every writable step grant.
pub(super) fn unpack(tar: &Path, dest: &Path) -> Result<()> {
    use std::io::Seek;
    fs::create_dir_all(dest.parent().context("missing resource root")?)?;
    fs::create_dir(dest)?;
    let mut file = File::open(tar)?;
    let field = |bytes: &[u8]| -> Result<String> {
        Ok(std::str::from_utf8(bytes.split(|&b| b == 0).next().unwrap())?.to_owned())
    };
    loop {
        let mut h = [0; 512];
        file.read_exact(&mut h)?;
        if h == [0; 512] {
            return Ok(());
        }
        ensure!(&h[257..263] == b"ustar\0", "invalid resource tar");
        let prefix = field(&h[345..500])?;
        let name = field(&h[..100])?;
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        ensure!(
            relative.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "invalid resource path"
        );
        let path = dest.join(relative);
        let size = u64::from_str_radix(&field(&h[124..136])?, 8)?;
        match h[156] {
            b'5' if size == 0 => fs::create_dir(path)?,
            b'0' => {
                let mut out = File::create_new(path)?;
                ensure!(
                    io::copy(&mut (&mut file).take(size), &mut out)? == size,
                    "short resource"
                );
                let mode = u32::from_str_radix(&field(&h[100..108])?, 8)?;
                out.set_permissions(fs::Permissions::from_mode(mode & 0o555))?;
                file.seek_relative(((512 - size % 512) % 512) as i64)?;
            }
            _ => anyhow::bail!("invalid resource entry"),
        }
    }
}

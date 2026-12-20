use std::io::Read as _;
use std::path::Path;

/// Read bounded private text from an open regular file. Refuse symlinks and
/// open nonblocking so special files cannot hang before the metadata check.
pub(super) fn read(path: &Path) -> Option<String> {
    const MAX_BYTES: u64 = 4096;
    let expanded = hgl_ai_kit::settings::expand(path.to_str()?).ok()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(expanded).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_BYTES as usize {
        return None;
    }
    String::from_utf8(bytes).ok()
}

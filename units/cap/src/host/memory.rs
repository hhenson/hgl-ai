//! The host's physical and available memory, via `hgl_ai_kit::host_memory`.

use std::io;

/// Physical memory installed on this host, in bytes.
pub(crate) fn host_ram() -> io::Result<u64> {
    hgl_ai_kit::host_memory::total()
}

/// Memory available for new work on this host, in bytes.
pub(super) fn available() -> io::Result<u64> {
    hgl_ai_kit::host_memory::available()
}

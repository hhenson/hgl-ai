//! Total and available physical memory, in bytes.
//!
//! Linux takes both from `/proc/meminfo`. macOS follows Activity Monitor: memory
//! programs hold and cannot drop, wired memory and the compressor are in use;
//! free memory, purgeable memory and cached files are available.

use std::io;

#[cfg(target_os = "linux")]
fn read() -> io::Result<(u64, u64)> {
    parse(&std::fs::read_to_string("/proc/meminfo")?)
}

#[cfg(target_os = "linux")]
fn parse(meminfo: &str) -> io::Result<(u64, u64)> {
    let bytes = |key: &str| {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(key))?;
        let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        kib.checked_mul(1024)
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid /proc/meminfo");
    let total = bytes("MemTotal:").ok_or_else(invalid)?;
    let available = bytes("MemAvailable:").ok_or_else(invalid)?;
    total.checked_sub(available).ok_or_else(invalid)?;
    Ok((total, available))
}

#[cfg(target_os = "macos")]
mod mac {
    use std::io;
    use std::sync::LazyLock;

    /// `libc` has it as deprecated, in favour of another crate.
    mod mach {
        unsafe extern "C" {
            pub fn mach_host_self() -> libc::mach_port_t;
        }
    }

    /// Each call to the kernel for this port adds a reference: one is enough.
    // SAFETY: the call takes nothing and only gives a port.
    static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| unsafe { mach::mach_host_self() });

    pub fn read() -> io::Result<(u64, u64)> {
        let mut total = 0u64;
        let mut size = size_of::<u64>();
        // SAFETY: the name is a C string and the buffer is of `size` bytes.
        let result = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut total).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: it is plain data, for which zero is a value.
        let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: the buffer has the `count` integers that this flavour fills at most.
        let result = unsafe {
            libc::host_statistics64(
                *HOST,
                libc::HOST_VM_INFO64,
                (&raw mut vm).cast(),
                &raw mut count,
            )
        };
        if result != 0 {
            return Err(io::Error::other(format!(
                "host_statistics64 failed with Mach error {result}"
            )));
        }
        // SAFETY: the call takes no pointer.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| io::Error::other("invalid page size"))?;
        Ok(available(total, page, &vm))
    }

    fn available(total: u64, page: u64, vm: &libc::vm_statistics64) -> (u64, u64) {
        let held = u64::from(vm.internal_page_count).saturating_sub(vm.purgeable_count.into());
        let pages = held
            .saturating_add(vm.wire_count.into())
            .saturating_add(vm.compressor_page_count.into());
        let used = pages.saturating_mul(page).min(total);
        (total, total - used)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn available_leaves_out_free_purgeable_and_cached_pages() {
            // SAFETY: only the counts the formula reads are set; zero is valid for the rest.
            let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
            vm.internal_page_count = 100;
            vm.purgeable_count = 20;
            vm.wire_count = 10;
            vm.compressor_page_count = 5;
            vm.free_count = 7;
            assert_eq!(available(1_000_000, 4096, &vm), (1_000_000, 610_880));
            vm.purgeable_count = 200;
            assert_eq!(available(1000, 100, &vm), (1000, 0));
        }
    }
}

#[cfg(target_os = "macos")]
use mac::read;

/// Physical memory installed on this host.
pub fn total() -> io::Result<u64> {
    read().map(|(total, _)| total)
}

/// Memory available for new work without giving up the host's own workings.
pub fn available() -> io::Result<u64> {
    read().map(|(_, available)| available)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_reads_total_and_available_kib() {
        for (text, wanted) in [
            (
                "MemTotal:  100 kB\nMemAvailable:   40 kB\n",
                (100 << 10, 40 << 10),
            ),
            ("MemAvailable: 1 kB\nMemTotal: 2 kB\n", (2 << 10, 1024)),
            (
                "MemTotal: 1 kB\nMemFree: 9 kB\nMemAvailable: 1 kB\n",
                (1024, 1024),
            ),
        ] {
            assert_eq!(parse(text).unwrap(), wanted);
        }
    }

    #[test]
    fn linux_refuses_missing_malformed_and_inconsistent_readings() {
        for text in [
            "MemTotal: 100 kB\nMemFree: 40 kB\n",
            "MemAvailable: 40 kB\n",
            "MemTotal: no kB\nMemAvailable: 40 kB\n",
            "MemTotal: 100\nMemAvailable: 40 kB\n",
            "MemTotal: 100 kB\nMemAvailable: 101 kB\n",
            "MemTotal: 18446744073709551615 kB\nMemAvailable: 1 kB\n",
        ] {
            assert_eq!(
                parse(text).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{text}"
            );
        }
    }
}

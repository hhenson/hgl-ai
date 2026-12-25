//! macOS: the Mach host's counters and the I/O registry. The registry states
//! what a disk moved and not for how long it had work, so that is left out.
use super::{Device, Room, Ticks, statfs};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
    ptr::null,
    sync::LazyLock,
};

/// `libc` has it as deprecated, in favour of another crate.
mod mach {
    unsafe extern "C" {
        pub fn mach_host_self() -> libc::mach_port_t;
    }
}

/// `io_object_t`: a Mach port, 0 for none.
type Object = u32;
type CfType = *const c_void;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOBSDNameMatching(main: u32, options: u32, name: *const c_char) -> CfType;
    fn IOServiceGetMatchingService(main: u32, matching: CfType) -> Object;
    fn IORegistryEntryCreateIterator(
        entry: Object,
        plane: *const c_char,
        options: u32,
        iterator: *mut Object,
    ) -> i32;
    fn IOIteratorNext(iterator: Object) -> Object;
    fn IOObjectConformsTo(object: Object, class: *const c_char) -> i32;
    fn IOObjectRelease(object: Object) -> i32;
    fn IORegistryEntryGetRegistryEntryID(entry: Object, id: *mut u64) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: Object,
        key: CfType,
        allocator: CfType,
        options: u32,
    ) -> CfType;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(allocator: CfType, text: *const c_char, encoding: u32) -> CfType;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFGetTypeID(value: CfType) -> usize;
    fn CFDictionaryGetValue(dictionary: CfType, key: CfType) -> CfType;
    fn CFNumberGetValue(number: CfType, kind: isize, value: *mut c_void) -> u8;
    fn CFRelease(value: CfType);
}

const UTF8: u32 = 0x0800_0100;
const SINT64: isize = 4;
/// `kIORegistryIterateRecursively | kIORegistryIterateParents`
const UP: u32 = 1 | 2;

/// Each call to the kernel for this port adds a reference: one is enough.
// SAFETY: the call takes nothing and only gives a port.
static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| unsafe { mach::mach_host_self() });

pub fn cpu() -> Option<Ticks> {
    let mut ticks = [0u32; libc::CPU_STATE_MAX as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: the buffer has the `count` integers that this flavour fills.
    let r = unsafe {
        libc::host_statistics(
            *HOST,
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr().cast(),
            &raw mut count,
        )
    };
    let total = ticks.iter().copied().map(u64::from).sum();
    (r == 0).then(|| Ticks {
        busy: total - u64::from(ticks[libc::CPU_STATE_IDLE as usize]),
        total,
    })
}

pub fn cores() -> Option<u64> {
    // SAFETY: the call takes no pointer.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u64::try_from(n).ok().filter(|n| *n > 0)
}

/// Used as Activity Monitor has it: what programs hold and cannot be dropped,
/// what is wired and what the compressor takes. The rest, free memory and
/// cached files, is available.
pub fn memory() -> Option<Room> {
    let mut total = 0u64;
    let mut size = size_of::<u64>();
    // SAFETY: the name is a C string and the buffer is of `size` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut total).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    // SAFETY: it is plain data, for which zero is a value.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the buffer has the `count` integers that this flavour fills at most.
    let r = unsafe {
        libc::host_statistics64(
            *HOST,
            libc::HOST_VM_INFO64,
            (&raw mut vm).cast(),
            &raw mut count,
        )
    };
    if r != 0 {
        return None;
    }
    // SAFETY: the call takes no pointer.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    let held = u64::from(vm.internal_page_count).saturating_sub(vm.purgeable_count.into());
    let pages = held + u64::from(vm.wire_count) + u64::from(vm.compressor_page_count);
    Some(Room {
        used: (pages * page).min(total),
        total,
    })
}

pub fn block(fs: &libc::statfs) -> u64 {
    fs.f_bsize.into()
}

/// The device that the volume of `path` is mounted from. The volumes of an APFS
/// container share its room, so theirs is the container's.
pub fn id(path: &Path) -> Option<String> {
    let fs = statfs(path)?;
    // SAFETY: the kernel ends each name with a 0 within its field.
    let [from, kind] = [fs.f_mntfromname.as_ptr(), fs.f_fstypename.as_ptr()]
        .map(|name| unsafe { CStr::from_ptr(name) }.to_string_lossy());
    let container = |from: &str| {
        let number = from.strip_prefix("/dev/disk")?.split('s').next()?;
        Some(format!("apfs {number}"))
    };
    let apfs = (kind == "apfs").then(|| container(&from)).flatten();
    Some(apfs.unwrap_or_else(|| from.into_owned()))
}

/// statfs(2) of an APFS volume counts its container's blocks.
pub fn whole(path: &Path) -> Option<Room> {
    super::volume(path)
}

/// The disks under the volume: an APFS volume is a device of its own, whose
/// parents in the registry lead to the driver of each disk that holds it.
pub fn devices(work: &Path) -> Option<BTreeMap<String, Device>> {
    let fs = statfs(work)?;
    // SAFETY: the kernel ends the name with a 0 within its field.
    let from = unsafe { CStr::from_ptr(fs.f_mntfromname.as_ptr()) };
    let name = CString::new(from.to_str().ok()?.strip_prefix("/dev/")?).ok()?;
    // SAFETY: the name is a C string, and the search takes over the dictionary
    // that it is given. A null one finds nothing.
    let media =
        Owned(unsafe { IOServiceGetMatchingService(0, IOBSDNameMatching(0, 0, name.as_ptr())) });
    let mut parents = Owned(0);
    // SAFETY: `media` is an entry or 0, which the call refuses; the plane is a
    // C string and the iterator is written to live memory.
    let r = unsafe {
        IORegistryEntryCreateIterator(media.0, c"IOService".as_ptr(), UP, &raw mut parents.0)
    };
    if r != 0 {
        return None;
    }
    let mut found = BTreeMap::new();
    loop {
        // SAFETY: the iterator lives, and each entry that it gives is owned.
        let entry = Owned(unsafe { IOIteratorNext(parents.0) });
        if entry.0 == 0 {
            return Some(found);
        }
        let mut id = 0;
        // SAFETY: the entry lives, the class is a C string and `id` is a u64.
        let driver = unsafe {
            IOObjectConformsTo(entry.0, c"IOBlockStorageDriver".as_ptr()) != 0
                && IORegistryEntryGetRegistryEntryID(entry.0, &raw mut id) == 0
        };
        if driver {
            // One that does not state its bytes would make the sum too small.
            let bytes = moved(&entry)?;
            let device = Device {
                busy_ms: None,
                bytes,
            };
            found.insert(id.to_string(), device);
        }
    }
}

/// What a disk's driver read and wrote.
fn moved(driver: &Owned) -> Option<u64> {
    let key = Cf::text(c"Statistics")?;
    // SAFETY: the entry and the key live, and a property that is made is owned.
    let all = Cf::own(unsafe { IORegistryEntryCreateCFProperty(driver.0, key.0, null(), 0) })?;
    // SAFETY: `all` is a live value.
    if unsafe { CFGetTypeID(all.0) != CFDictionaryGetTypeID() } {
        return None;
    }
    let number = |key: &CStr| {
        let key = Cf::text(key)?;
        let mut n = 0i64;
        // SAFETY: `all` is a dictionary and lives, and so does the value that
        // it lends; the value is a number before it is read as one, into an i64.
        let read = unsafe {
            let value = CFDictionaryGetValue(all.0, key.0);
            !value.is_null()
                && CFGetTypeID(value) == CFNumberGetTypeID()
                && CFNumberGetValue(value, SINT64, (&raw mut n).cast()) != 0
        };
        read.then(|| u64::try_from(n).ok())?
    };
    number(c"Bytes (Read)")?.checked_add(number(c"Bytes (Write)")?)
}

struct Owned(Object);

impl Drop for Owned {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: the object is owned here and released once.
            unsafe { IOObjectRelease(self.0) };
        }
    }
}

struct Cf(CfType);

impl Cf {
    /// None for a null value, of which no `Cf` is made: its drop would release it.
    fn own(value: CfType) -> Option<Self> {
        (!value.is_null()).then(|| Self(value))
    }

    fn text(text: &CStr) -> Option<Self> {
        // SAFETY: the text is a C string, which is copied.
        Self::own(unsafe { CFStringCreateWithCString(null(), text.as_ptr(), UTF8) })
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: the value is owned here, not null, and released once.
        unsafe { CFRelease(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `CFRelease` of a null value ends the process (hgl-ai#4635).
    #[test]
    fn a_value_that_the_system_does_not_give_is_none_and_is_not_released() {
        assert!(Cf::own(null()).is_none());
        assert!(Cf::text(c"Statistics").is_some());
    }

    /// No registry entry: the lookup of its statistics gives a null value.
    #[test]
    fn a_driver_without_statistics_states_no_bytes() {
        assert_eq!(moved(&Owned(0)), None);
    }
}

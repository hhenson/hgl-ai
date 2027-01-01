//! The names of the host's caps: abstract sockets, which the kernel drops with their
//! process.

use std::any::Any;
use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};

use super::entry::next;

/// A name of the host, given back when this is dropped.
pub(super) type Name = Box<dyn Any>;
/// Takes a name; `AddrInUse` when another has it.
pub(super) type Bind = dyn Fn(&str) -> io::Result<Name>;
/// Every name taken now.
pub(super) type Names = dyn Fn() -> io::Result<Vec<String>>;

/// Starts the names of this host's caps, v2's too.
pub(super) const PREFIX: &str = "hgl-ai-cap/";

/// The names that start with `prefix`, as abstract sockets.
pub(super) fn sockets(prefix: &str) -> (Box<Bind>, Box<Names>) {
    let (prefix, ours) = (prefix.to_owned(), prefix.to_owned());
    (
        Box::new(move |name| {
            let address = SocketAddr::from_abstract_name(format!("{prefix}{name}"))?;
            Ok(Box::new(UnixDatagram::bind_addr(&address)?))
        }),
        Box::new(move || {
            let table = std::fs::read("/proc/net/unix")?;
            Ok(parse_sockets(&table, &ours))
        }),
    )
}

/// What follows `prefix` in the abstract names of `/proc/net/unix`. Other programs' names
/// may hold any bytes.
pub(super) fn parse_sockets(table: &[u8], prefix: &str) -> Vec<String> {
    table
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let name = line
                .split(|b| *b == b' ')
                .filter(|field| !field.is_empty())
                .nth(7)?;
            let ours = name.strip_prefix(b"@")?.strip_prefix(prefix.as_bytes())?;
            Some(String::from_utf8_lossy(ours).into_owned())
        })
        .collect()
}

/// Whether this process is in a cap's sandbox, whose filter refuses it every name.
pub fn confined() -> bool {
    let filtered = std::fs::read_to_string("/proc/self/status")
        .is_ok_and(|text| text.lines().any(|l| l == "Seccomp:\t2"));
    let name = format!("hgl-ai-cap-probe/{}/{}", std::process::id(), next());
    filtered
        && SocketAddr::from_abstract_name(name)
            .and_then(|address| UnixDatagram::bind_addr(&address))
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

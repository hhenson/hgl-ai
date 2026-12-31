//! The pair command of a Windows host, which an administrator runs there:
//! `docs/windows.md`. The library of this package is of Unix, so on Windows this program
//! takes the files that it shares by their paths, with their tests. On Unix it only refuses.
#![cfg_attr(windows, allow(dead_code))]

#[cfg(windows)]
#[path = "../image.rs"]
mod image;
#[cfg(windows)]
#[path = "../pair.rs"]
mod pair;
#[cfg(windows)]
#[path = "../slots.rs"]
mod slots;
#[cfg(windows)]
#[path = "../windows.rs"]
mod windows;

#[cfg(unix)]
use hgl_ai_deploy::windows;

fn main() -> std::process::ExitCode {
    windows::main()
}

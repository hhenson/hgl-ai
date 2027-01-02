//! The shared half of the seat adaptors (#2604). Each file names its sources in v2
//! at `4426287d6c542f155ff9cfbe9fc00d68f0416b1c`. Each adaptor supplies its own
//! environment policy and reads its own output.
//!
//! Build hosts on Windows use the kit without running seats. Login permissions
//! and the process group that owns a turn require Unix.

pub mod binding;
pub mod capture;
#[cfg(unix)]
pub mod child;
#[cfg(unix)]
pub mod forgotten;
pub mod frame;
#[cfg(unix)]
pub mod kept;
#[cfg(unix)]
pub mod login;
#[cfg(unix)]
pub mod proc;
pub mod stamp;
#[cfg(unix)]
pub mod turn;
#[cfg(unix)]
pub mod unattended;

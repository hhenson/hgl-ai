//! The shared half of the seat adaptors (#2604). Each file names its sources in v2
//! at `4426287d6c542f155ff9cfbe9fc00d68f0416b1c`. Each adaptor supplies its own
//! environment policy and reads its own output.

pub mod binding;
pub mod capture;
pub mod login;
pub mod proc;
#[cfg(target_os = "macos")]
pub mod run_group;
#[cfg(target_os = "linux")]
pub mod run_marker;
pub mod stamp;
pub mod turn;
pub mod unattended;

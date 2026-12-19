//! The shared half: what a seat adaptor of any vendor needs, kept in files of its own
//! (#2483 item 7), so that the next seat units (#2484-#2486) can take it as it is.

pub mod binding;
pub mod capture;
pub mod login;
pub mod proc;
pub mod stamp;
pub mod turn;
pub mod unattended;

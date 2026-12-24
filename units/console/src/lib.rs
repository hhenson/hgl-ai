//! The v3 console: one page on which the owner sees what v3 does. It reads documents and
//! shows what they say (design/v3/3-contracts.md, "console and slack"). It sends two things for a
//! signed-in owner: the answer to a question, and the tap on a proposal's card.
pub mod answer;
pub mod feed;
pub mod redact;
pub mod schema;
pub mod service;
pub mod settings;
pub mod signin;
pub mod tap;
pub mod way;
pub mod web;

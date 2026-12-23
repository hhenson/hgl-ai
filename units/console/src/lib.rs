//! The v3 console: one page on which the owner sees what v3 does. It reads documents and
//! shows what they say (design/v3/3-contracts.md, "console and slack"). It sends one thing, the
//! answer of a signed-in owner to a question.
pub mod answer;
pub mod feed;
pub mod redact;
pub mod schema;
pub mod service;
pub mod settings;
pub mod signin;
pub mod way;
pub mod web;

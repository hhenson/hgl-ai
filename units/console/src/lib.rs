//! The v3 console: one page on which the owner sees what v3 does. It reads documents and
//! shows what they say (design/v3/3-contracts.md, "console and slack"). It sends, for a signed-in
//! owner, a message of the chat, the answer to a question, the tap on a proposal's card and a change of a way of
//! working, and a reader's search of the threads.
pub mod answer;
pub mod chat;
pub mod feed;
pub mod find;
pub mod first;
pub mod landings;
pub mod mains;
pub mod program;
pub mod schema;
pub mod service;
pub mod settings;
pub mod signin;
pub mod tap;
pub mod way;
pub mod ways;
pub mod web;

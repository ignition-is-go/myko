//! Signing in without a node of one's own.
//!
//! [`token`] checks what a provider signed, from keys the caller holds.
//! [`talk`] is the messages between a page and the node that serves it.
//!
//! Every function takes bytes and gives bytes. Nothing here reads a clock,
//! draws a random number or opens a connection. The caller hands all three
//! in, so a page and a server run the same code.

#![forbid(unsafe_code)]

pub mod talk;
pub mod token;

//! What the board examples share, so each one is only board bring-up:
//!
//! * [`config`]: settings from environment variables **at build time** (no
//!   secrets in the repository);
//! * [`session`]: one connection over an open TCP socket, TLS with server
//!   certificate verification (or plain TCP with the `insecure-plain`
//!   feature);
//! * [`Demo`]: the application — subscribe to a command topic, publish a
//!   reading every 5 s, echo what arrives.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod config;
mod demo;
mod tls;

pub use demo::Demo;
pub use kestrel_client;
pub use kestrel_client::embedded::Backoff;
pub use tls::{Buffers, SdkRng, session, tls_session};

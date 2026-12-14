//! put.io client and folder mirroring, behind the `putio` command line.
//!
//! - [`api`]: the put.io HTTP API, with no knowledge of the command line or
//!   the local filesystem.
//! - [`sync`]: mirroring a put.io folder to a local directory.
//! - [`cli`]: the `putio` command line.
//! - `token`: finding the put.io token, and holding it without leaking it.

pub mod api;
pub mod cli;
pub mod sync;
mod token;

pub use cli::{run, Config};
pub use token::Token;

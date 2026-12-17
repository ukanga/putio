//! put.io client and folder mirroring, behind the `putio` command line.
//!
//! - [`api`]: the put.io HTTP API, with no knowledge of the command line or
//!   the local filesystem.
//! - [`sync`]: mirroring a put.io folder to a local directory.
//! - [`config`]: the `putio sync` configuration file.
//! - [`rclone`]: downloading put.io files with rclone.
//! - [`notify`]: desktop notifications from `putio sync`.
//! - [`schedule`]: running `putio sync` on its own with launchd.
//! - [`cli`]: the `putio` command line.
//! - `token`: finding the put.io token, and holding it without leaking it.

pub mod api;
pub mod cli;
pub mod config;
pub mod notify;
pub mod problem;
pub mod rclone;
pub mod schedule;
pub mod setup;
pub mod sync;
mod token;

pub use cli::{run, Config};
pub use token::Token;

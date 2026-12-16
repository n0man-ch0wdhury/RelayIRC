//! The RelayIRC server. `main.rs` is a thin CLI over [`Server`], which is a
//! library so that tests and benchmarks can run it in-process.

pub mod accounts;
pub mod channel;
pub mod config;
pub mod database;
pub mod history;
pub mod hub;
pub mod images;
pub mod keys;
pub mod metrics;
pub mod network;
pub mod previews;
pub mod rate_limit;
pub mod registry;
mod server;
pub mod session;
pub mod tls;
pub mod vault;
pub mod web;
pub mod websocket;

pub use config::Config;
pub use server::Server;

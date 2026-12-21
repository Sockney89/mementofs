//! MementoFS: a local-only, in-memory semantic graph filesystem for AI agents.
//!
//! The crate is organised in layers: [`model`] and [`contract`] define the
//! domain, [`store`] keeps the graph in memory, [`index`] adds discovery and
//! search, [`storage`] makes it durable, and [`ipc`]/[`mcp`]/[`daemon`]/[`cli`]
//! expose it to agent processes.

pub mod backup;
pub mod cli;
pub mod contract;
pub mod daemon;
pub mod index;
pub mod ipc;
pub mod mcp;
pub mod model;
pub mod storage;
pub mod store;

mod archive;
mod config;
mod logging;
mod maintenance;
mod scope;
mod service;

/// Current Unix timestamp in seconds.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Platform default data directory, shared by the daemon, CLI and UI.
pub fn default_data_dir() -> std::io::Result<std::path::PathBuf> {
    dirs::data_local_dir()
        .map(|dir| dir.join("mementofs"))
        .ok_or_else(|| {
            std::io::Error::other("cannot determine a local data directory; pass --data-dir")
        })
}

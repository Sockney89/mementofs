//! MementoFS: a local-only, in-memory semantic graph filesystem for AI agents.
//!
//! Milestone 1 provides the domain model, write-time contracts and the
//! in-memory graph. Persistence, search indexes, the daemon and the MCP server
//! are planned for later milestones; nothing in this crate is a stability
//! promise yet.

pub mod contract;
pub mod index;
pub mod model;
pub mod storage;
pub mod store;

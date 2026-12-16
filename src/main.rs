//! Minimal binary entry point for Milestone 1.
//!
//! The real CLI (`mementofs daemon` / `mementofs mcp`) arrives in Milestone 4.

fn main() {
    println!(
        "mementofs {} - Milestone 1 library build; daemon and MCP server are not implemented yet",
        env!("CARGO_PKG_VERSION")
    );
}

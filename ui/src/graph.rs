//! Wire-level graph types shared by the IPC client and its cache.
//!
//! Everything here is a projection: group aggregates, one bounded page of node
//! summaries, or one node's detail. The viewer never asks for the whole graph.

use mementofs::model::MemoryNode;
use mementofs::store::{GraphLevel, NodePage, NodeSummary};
use serde_json::{Value, json};

/// What the canvas asks the daemon for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GraphQuery {
    /// Groups and folded edges at one level, rooted at a prefix.
    Level { prefix: Option<String> },
    /// One page of leaf summaries under a prefix.
    #[allow(dead_code)] // requested by the canvas milestone
    Nodes {
        prefix: String,
        cursor: Option<String>,
        limit: usize,
    },
    /// One node's detail, read without touching it.
    #[allow(dead_code)] // requested by the detail-panel milestone
    Node { path: String },
    /// Header-only search over the note index.
    Find { text: String, tag: Option<String> },
    /// O(1) daemon identity and size, polled to invalidate caches.
    Fingerprint,
    /// Full namespace statistics, requested on demand.
    Stats,
}

impl GraphQuery {
    /// JSON-RPC method and params for this query.
    pub fn to_rpc(&self) -> (&'static str, Value) {
        match self {
            Self::Level { prefix } => ("mementofs/graph/level", json!({ "path_prefix": prefix })),
            Self::Nodes {
                prefix,
                cursor,
                limit,
            } => (
                "mementofs/graph/nodes",
                json!({ "path_prefix": prefix, "cursor": cursor, "limit": limit }),
            ),
            Self::Node { path } => ("mementofs/graph/node", json!({ "path": path })),
            Self::Find { text, tag } => {
                ("mementofs/graph/find", json!({ "query": text, "tag": tag }))
            }
            Self::Fingerprint => ("mementofs/fingerprint", json!({})),
            Self::Stats => ("mementofs/stats", json!({})),
        }
    }
}

/// One node's detail as returned by the peek-only RPC.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeDetail {
    Found {
        node: Box<MemoryNode>,
        rendered: String,
    },
    NotFound,
    Expired,
}

/// Replies from the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum GraphReply {
    Level {
        prefix: Option<String>,
        level: GraphLevel,
        truncated_groups: usize,
    },
    Nodes {
        prefix: String,
        cursor: Option<String>,
        page: NodePage,
    },
    Node {
        path: String,
        detail: NodeDetail,
    },
    Search {
        text: String,
        tag: Option<String>,
        nodes: Vec<NodeSummary>,
    },
    Fingerprint {
        pid: u64,
        version: String,
        nodes: u64,
        wal_bytes: u64,
        index_state: String,
    },
    Stats {
        pid: u64,
        version: String,
        nodes: u64,
        wal_bytes: u64,
        active_nodes: u64,
        expired_nodes: u64,
        superseded_nodes: u64,
        index_state: String,
    },
    Failed {
        query: GraphQuery,
        error: String,
    },
}

impl GraphReply {
    /// Parse a `graph/*` result back into a reply for the originating query.
    pub fn from_result(query: &GraphQuery, result: Value) -> Result<Self, String> {
        match query {
            GraphQuery::Level { prefix } => {
                let truncated_groups = result
                    .get("truncated_groups")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let level: GraphLevel = serde_json::from_value(result)
                    .map_err(|error| format!("invalid level response: {error}"))?;
                Ok(Self::Level {
                    prefix: prefix.clone(),
                    level,
                    truncated_groups,
                })
            }
            GraphQuery::Nodes { prefix, cursor, .. } => {
                let page: NodePage = serde_json::from_value(result)
                    .map_err(|error| format!("invalid nodes response: {error}"))?;
                Ok(Self::Nodes {
                    prefix: prefix.clone(),
                    cursor: cursor.clone(),
                    page,
                })
            }
            GraphQuery::Node { path } => {
                let status = result.get("status").and_then(Value::as_str).unwrap_or("");
                let detail = match status {
                    "found" => {
                        let node = result
                            .get("node")
                            .cloned()
                            .ok_or_else(|| "found response without a node".to_string())
                            .and_then(|node| {
                                serde_json::from_value(node)
                                    .map_err(|error| format!("invalid node: {error}"))
                            })?;
                        let rendered = result
                            .get("rendered")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        NodeDetail::Found {
                            node: Box::new(node),
                            rendered,
                        }
                    }
                    "expired" => NodeDetail::Expired,
                    _ => NodeDetail::NotFound,
                };
                Ok(Self::Node {
                    path: path.clone(),
                    detail,
                })
            }
            GraphQuery::Find { text, tag } => {
                let nodes = result
                    .get("nodes")
                    .cloned()
                    .ok_or_else(|| "search response without nodes".to_string())
                    .and_then(|nodes| {
                        serde_json::from_value(nodes)
                            .map_err(|error| format!("invalid search nodes: {error}"))
                    })?;
                Ok(Self::Search {
                    text: text.clone(),
                    tag: tag.clone(),
                    nodes,
                })
            }
            GraphQuery::Fingerprint => Ok(Self::Fingerprint {
                pid: result.get("pid").and_then(Value::as_u64).unwrap_or(0),
                version: result
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                nodes: result.get("nodes").and_then(Value::as_u64).unwrap_or(0),
                wal_bytes: result.get("wal_bytes").and_then(Value::as_u64).unwrap_or(0),
                index_state: result
                    .get("index_state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            }),
            GraphQuery::Stats => {
                let namespace = result.get("namespace");
                let count = |key: &str| {
                    namespace
                        .and_then(|namespace| namespace.get(key))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                };
                Ok(Self::Stats {
                    pid: result.get("pid").and_then(Value::as_u64).unwrap_or(0),
                    version: result
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    nodes: result.get("nodes").and_then(Value::as_u64).unwrap_or(0),
                    wal_bytes: result.get("wal_bytes").and_then(Value::as_u64).unwrap_or(0),
                    active_nodes: count("active_nodes"),
                    expired_nodes: count("expired_nodes"),
                    superseded_nodes: count("superseded_nodes"),
                    index_state: result
                        .get("index_state")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                })
            }
        }
    }
}

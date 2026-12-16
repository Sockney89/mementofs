//! Core domain types for MementoFS.
//!
//! These mirror the public data model in the technical specification
//! (`MEMENTOFS_SPEC.md`, section 4) and add the small amount of derived
//! behaviour (TTL maths, effective importance) needed by the store.

use serde::{Deserialize, Serialize};

/// Stable identifier for a memory node.
pub type NodeId = u32;

/// Number of seconds in one day.
pub const SECS_PER_DAY: i64 = 86_400;

/// Longevity classification every memory must declare at write time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtlTier {
    /// Auto-expires after 24 hours (debugging context, active scratchpad).
    Ephemeral,
    /// Auto-expires after 14 days (current feature or sprint context).
    Sprint,
    /// Auto-expires after 180 days unless accessed (API contracts, module designs).
    Architectural,
    /// Never expires automatically (core invariants, cross-repo conventions).
    Permanent,
}

impl TtlTier {
    /// Base lifetime in seconds, or `None` for [`TtlTier::Permanent`].
    pub fn base_ttl_secs(self) -> Option<i64> {
        match self {
            Self::Ephemeral => Some(SECS_PER_DAY),
            Self::Sprint => Some(14 * SECS_PER_DAY),
            Self::Architectural => Some(180 * SECS_PER_DAY),
            Self::Permanent => None,
        }
    }

    /// Importance applied when the caller does not supply one.
    pub fn default_importance(self) -> f32 {
        match self {
            Self::Ephemeral => 0.25,
            Self::Sprint => 0.50,
            Self::Architectural => 0.75,
            Self::Permanent => 0.90,
        }
    }

    /// Age-decay coefficient used by [`MemoryNode::effective_importance`].
    pub fn decay_lambda(self) -> f32 {
        match self {
            Self::Ephemeral => 0.15,
            Self::Sprint => 0.03,
            Self::Architectural => 0.003,
            Self::Permanent => 0.0,
        }
    }

    /// Lower-case name used in rendered output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ephemeral => "ephemeral",
            Self::Sprint => "sprint",
            Self::Architectural => "architectural",
            Self::Permanent => "permanent",
        }
    }
}

/// Typed relationship between two memory nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeRelation {
    RelatesTo,
    DependsOn,
    Implements,
    Calls,
    Supersedes,
}

impl EdgeRelation {
    /// Lower-case name used in rendered output and MCP payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RelatesTo => "relates_to",
            Self::DependsOn => "depends_on",
            Self::Implements => "implements",
            Self::Calls => "calls",
            Self::Supersedes => "supersedes",
        }
    }
}

/// A directed, typed edge to another node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub target: NodeId,
    pub relation: EdgeRelation,
}

/// A single atomic memory in the virtual filesystem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryNode {
    pub id: NodeId,
    /// Normalized virtual path, e.g. `/projects/auth-svc/grpc-jwt-contract`.
    pub path: String,
    /// Concise title (max 80 chars).
    pub title: String,
    /// Mandatory 1-line abstract (20..=120 chars) used in the header index and link scent.
    pub summary: String,
    /// Atomic markdown content (max 1200 chars).
    pub body: String,
    /// 2..=8 normalized lowercase kebab-case tags.
    pub tags: Vec<String>,
    pub ttl_tier: TtlTier,
    /// Agent-assigned base importance in `[0.0, 1.0]`.
    pub base_importance: f32,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_accessed_at: i64,
    pub access_count: u32,
    /// Unix timestamp in seconds; `None` if permanent.
    pub expires_at: Option<i64>,
    /// Set when a newer node supersedes this node.
    pub superseded_by: Option<NodeId>,
}

impl MemoryNode {
    /// Whether the node's TTL has elapsed at `now`.
    pub fn is_expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|expires| expires <= now)
    }

    /// Whether a newer node has replaced this one.
    pub fn is_superseded(&self) -> bool {
        self.superseded_by.is_some()
    }

    /// Seconds left before expiry, or `None` for permanent nodes.
    pub fn ttl_remaining(&self, now: i64) -> Option<i64> {
        self.expires_at.map(|expires| (expires - now).max(0))
    }

    /// Importance adjusted for access reinforcement and age decay.
    ///
    /// `I_eff = clamp(I_base + 0.05 * ln(1 + access_count) - lambda * age_days, 0, 1)`
    pub fn effective_importance(&self, now: i64) -> f32 {
        let age_days = (now - self.last_accessed_at).max(0) as f32 / SECS_PER_DAY as f32;
        let value = self.base_importance + 0.05 * (1.0 + self.access_count as f32).ln()
            - self.ttl_tier.decay_lambda() * age_days;
        value.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(tier: TtlTier, now: i64) -> MemoryNode {
        MemoryNode {
            id: 1,
            path: "/projects/demo/node".to_string(),
            title: "Demo node".to_string(),
            summary: "A demo node used by the model unit tests.".to_string(),
            body: "body".to_string(),
            tags: vec!["demo".to_string(), "test".to_string()],
            ttl_tier: tier,
            base_importance: 0.5,
            created_at: now,
            updated_at: now,
            last_accessed_at: now,
            access_count: 0,
            expires_at: tier.base_ttl_secs().map(|ttl| now + ttl),
            superseded_by: None,
        }
    }

    #[test]
    fn ttl_tiers_have_expected_durations() {
        assert_eq!(TtlTier::Ephemeral.base_ttl_secs(), Some(SECS_PER_DAY));
        assert_eq!(TtlTier::Sprint.base_ttl_secs(), Some(14 * SECS_PER_DAY));
        assert_eq!(
            TtlTier::Architectural.base_ttl_secs(),
            Some(180 * SECS_PER_DAY)
        );
        assert_eq!(TtlTier::Permanent.base_ttl_secs(), None);
    }

    #[test]
    fn expiry_is_inclusive_and_permanent_never_expires() {
        let now = 1_000;
        let mut ephemeral = node(TtlTier::Ephemeral, now);
        ephemeral.expires_at = Some(now + 10);
        assert!(!ephemeral.is_expired(now + 9));
        assert!(ephemeral.is_expired(now + 10));

        let permanent = node(TtlTier::Permanent, now);
        assert!(!permanent.is_expired(i64::MAX));
        assert_eq!(permanent.ttl_remaining(now), None);
    }

    #[test]
    fn effective_importance_clamps_to_unit_interval() {
        let now = 10 * SECS_PER_DAY;
        let mut n = node(TtlTier::Permanent, now);
        n.base_importance = 0.99;
        n.access_count = 10_000;
        assert!(n.effective_importance(now) <= 1.0);

        n.base_importance = 0.0;
        n.access_count = 0;
        n.last_accessed_at = 0;
        n.ttl_tier = TtlTier::Ephemeral;
        assert_eq!(n.effective_importance(now), 0.0);
    }

    #[test]
    fn access_reinforcement_raises_importance() {
        let now = 0;
        let fresh = node(TtlTier::Permanent, now);
        let mut used = fresh.clone();
        used.access_count = 5;
        assert!(used.effective_importance(now) > fresh.effective_importance(now));
    }

    #[test]
    fn decay_is_stronger_for_shorter_tiers() {
        let now = 10 * SECS_PER_DAY;
        let ephemeral = node(TtlTier::Ephemeral, 0);
        let architectural = node(TtlTier::Architectural, 0);
        assert!(
            ephemeral.effective_importance(now) < architectural.effective_importance(now),
            "ephemeral decay should be stronger than architectural decay"
        );
    }
}

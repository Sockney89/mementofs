//! Milestone 1 acceptance tests: the public surface working end to end.

use mementofs::contract::WriteInput;
use mementofs::index::registry::overview;
use mementofs::model::{EdgeRelation, TtlTier};
use mementofs::store::{MemoryStore, ReadOutcome, StoreError, WriteError};

const NOW: i64 = 1_700_000_000;

fn note(store: &mut MemoryStore, input: WriteInput) -> mementofs::store::WriteReceipt {
    store.write(input, NOW).expect("write should succeed")
}

fn input(path: &str, tags: &[&str], tier: TtlTier) -> WriteInput {
    WriteInput::new(
        path,
        "A demo memory",
        "A dense one-line summary for the header index.",
        "Body text with no links.",
        tags.iter().map(|tag| tag.to_string()).collect(),
        tier,
    )
}

#[test]
fn cross_project_memory_round_trip() {
    let mut store = MemoryStore::new();

    // Service B is written first and points at a Service A contract that does
    // not exist yet: the forward link must resolve when A arrives.
    let mut service_b = input(
        "/projects/service-b/auth/token-verifier",
        &["service-b", "auth", "jwt"],
        TtlTier::Architectural,
    );
    service_b.body =
        "Verifies RS256 tokens via [[/projects/service-a/auth/jwks-contract]].".to_string();
    let b = note(&mut store, service_b);
    assert_eq!(
        b.unresolved_links,
        vec!["/projects/service-a/auth/jwks-contract".to_string()]
    );

    let a = note(
        &mut store,
        input(
            "/projects/service-a/auth/jwks-contract",
            &["service-a", "auth", "jwks"],
            TtlTier::Permanent,
        ),
    );

    // Reading B hydrates the now-resolved outbound link with its scent.
    let outcomes = store.read(
        &["/projects/service-b/auth/token-verifier".to_string()],
        NOW,
    );
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected the node to be found");
    };
    assert!(rendered.contains("- OUT [relates_to] -> `/projects/service-a/auth/jwks-contract`"));
    assert!(rendered.contains("ttl: permanent"));

    // Reading A shows the backlink from B.
    let outcomes = store.read(&["/projects/service-a/auth/jwks-contract".to_string()], NOW);
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected the node to be found");
    };
    assert!(rendered.contains("- IN  [relates_to] <- `/projects/service-b/auth/token-verifier`"));

    // Layer 1 sees both projects without reading any body.
    let view = overview(&store, None, 30, NOW);
    assert_eq!(view.total_nodes, 2);
    assert_eq!(view.directories.len(), 1);
    assert_eq!(view.directories[0].path, "/projects");
    assert_eq!(view.directories[0].node_count, 2);
    assert_eq!(a.node_id, 1);
}

#[test]
fn superseding_an_outdated_decision() {
    let mut store = MemoryStore::new();
    note(
        &mut store,
        input(
            "/projects/demo/auth/old-design",
            &["demo", "auth"],
            TtlTier::Architectural,
        ),
    );
    let receipt = note(
        &mut store,
        input(
            "/projects/demo/auth/new-design",
            &["demo", "auth"],
            TtlTier::Architectural,
        )
        .with_supersedes("/projects/demo/auth/old-design"),
    );
    assert_eq!(
        receipt.superseded,
        Some("/projects/demo/auth/old-design".to_string())
    );

    // Old node is hidden from the overview but readable with a banner.
    let view = overview(&store, None, 30, NOW);
    assert_eq!(view.total_nodes, 1);
    let outcomes = store.read(&["/projects/demo/auth/old-design".to_string()], NOW);
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected the node to be found");
    };
    assert!(rendered.contains("**SUPERSEDED** by `/projects/demo/auth/new-design`"));
}

#[test]
fn contract_failures_surface_all_violations() {
    let mut store = MemoryStore::new();
    let mut bad = input("/projects/demo/bad", &["only-one"], TtlTier::Sprint);
    bad.summary = "short".to_string();
    bad.body = "x".repeat(1_201);

    let error = store.write(bad, NOW).unwrap_err();
    let WriteError::Contract(errors) = error else {
        panic!("expected contract errors");
    };
    let codes: Vec<&str> = errors.iter().map(|error| error.code.as_str()).collect();
    assert!(codes.contains(&"ERR_INVALID_TAGS"));
    assert!(codes.contains(&"ERR_INVALID_SUMMARY"));
    assert!(codes.contains(&"ERR_BODY_TOO_LONG"));
    assert!(
        store.is_empty(),
        "a rejected write must not mutate the graph"
    );
}

#[test]
fn typed_links_can_be_added_and_removed_between_projects() {
    let mut store = MemoryStore::new();
    note(
        &mut store,
        input(
            "/projects/api-gateway/routing/protected-routes",
            &["api-gateway", "routing"],
            TtlTier::Architectural,
        ),
    );
    note(
        &mut store,
        input(
            "/projects/service-b/auth/token-verifier",
            &["service-b", "auth"],
            TtlTier::Architectural,
        ),
    );

    assert!(
        store
            .link(
                "/projects/api-gateway/routing/protected-routes",
                "/projects/service-b/auth/token-verifier",
                EdgeRelation::Calls,
                false,
            )
            .unwrap()
    );
    let outcomes = store.read(
        &["/projects/service-b/auth/token-verifier".to_string()],
        NOW,
    );
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected the node to be found");
    };
    assert!(rendered.contains("- IN  [calls] <- `/projects/api-gateway/routing/protected-routes`"));

    assert!(
        store
            .link(
                "/projects/api-gateway/routing/protected-routes",
                "/projects/service-b/auth/token-verifier",
                EdgeRelation::Calls,
                true,
            )
            .unwrap()
    );
    assert!(matches!(
        store.link(
            "/projects/api-gateway/routing/protected-routes",
            "/projects/ghost",
            EdgeRelation::Calls,
            false,
        ),
        Err(StoreError::LinkTargetNotFound(_))
    ));
}

#[test]
fn forgetting_scratchpad_memory_cleans_the_registry() {
    let mut store = MemoryStore::new();
    note(
        &mut store,
        input(
            "/projects/demo/debug/scratch",
            &["demo", "debug"],
            TtlTier::Ephemeral,
        ),
    );
    note(
        &mut store,
        input(
            "/projects/demo/design/contract",
            &["demo", "design"],
            TtlTier::Architectural,
        ),
    );

    store.forget("/projects/demo/debug/scratch").unwrap();
    assert_eq!(store.len(), 1);
    let view = overview(&store, Some("/projects/demo"), 30, NOW);
    assert_eq!(view.total_nodes, 1);
    assert_eq!(view.directories.len(), 1);
    assert_eq!(view.directories[0].path, "/projects/demo/design");
}

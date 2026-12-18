//! Portable JSONL archives and encrypted archive files.
//!
//! Export is one JSON object per line so it diffs and greps well:
//!
//! ```text
//! {"kind":"meta","format":"mementofs-export","version":1,...}
//! {"kind":"node","node":{...}}
//! {"kind":"edge","source":0,"target":1,"relation":"calls","origin":"explicit"}
//! {"kind":"pending","path":"/projects/x/y","source":0,"relation":"relates_to","origin":"wikilink"}
//! {"kind":"vector","node_id":0,"vector":[1,2,3]}
//! ```
//!
//! Encrypted archives are `MEMENTOFS-ENC-1` + salt + nonce + XChaCha20-Poly1305
//! ciphertext, with the key derived from a passphrase with Argon2id.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::model::{EdgeRelation, MemoryNode, NodeId};
use crate::store::{EdgeOrigin, StateEdge, StatePending, StoreState};

pub(crate) const EXPORT_FORMAT: &str = "mementofs-export";
pub(crate) const EXPORT_VERSION: u16 = 1;

const ENCRYPTED_MAGIC: &[u8] = b"MEMENTOFS-ENC-1\n";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
// Frozen Argon2id parameters. Changing these breaks every existing archive;
// bump the archive version instead. They equal the argon2 0.6 defaults.
const KDF_M_COST_KIB: u32 = 19 * 1024;
const KDF_T_COST: u32 = 2;
const KDF_P_COST: u32 = 1;

fn derive_key(passphrase: &[u8], salt: &[u8], key: &mut [u8; 32]) -> Result<(), ArchiveError> {
    let params = argon2::Params::new(KDF_M_COST_KIB, KDF_T_COST, KDF_P_COST, Some(32))
        .map_err(|error| ArchiveError::KeyDerivation(error.to_string()))?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    argon
        .hash_password_into(passphrase, salt, key)
        .map_err(|error| ArchiveError::KeyDerivation(error.to_string()))?;
    Ok(())
}

/// One line of a JSONL export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExportRecord {
    Meta {
        format: String,
        version: u16,
        exported_at: i64,
        next_id: NodeId,
    },
    Node {
        node: MemoryNode,
    },
    Edge {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
        origin: EdgeOrigin,
    },
    Pending {
        path: String,
        source: NodeId,
        relation: EdgeRelation,
        origin: EdgeOrigin,
    },
    Vector {
        node_id: NodeId,
        vector: Vec<i8>,
    },
}

/// Decoded contents of an archive.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Archive {
    pub store: StoreState,
    pub vectors: Vec<(NodeId, Vec<i8>)>,
    pub exported_at: i64,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ArchiveError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid archive JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("archive is missing its metadata header")]
    MissingMeta,
    #[error("unsupported archive format `{format}` version {version}")]
    Unsupported { format: String, version: u16 },
    #[error("duplicate node id {0} in archive")]
    DuplicateNode(NodeId),
    #[error("archive references missing node id {0}")]
    MissingNode(NodeId),
    #[error("passphrase is required for an encrypted archive")]
    PassphraseRequired,
    #[error("encrypted archive is malformed")]
    MalformedEncrypted,
    #[error("cannot derive the archive key: {0}")]
    KeyDerivation(String),
    #[error("cannot decrypt the archive (wrong passphrase or corrupt file)")]
    Decryption,
}

/// Serialize authoritative state as JSONL.
pub(crate) fn export_jsonl<W: Write>(
    state: &StoreState,
    vectors: &[(NodeId, Vec<i8>)],
    exported_at: i64,
    writer: &mut W,
) -> Result<(), ArchiveError> {
    let meta = ExportRecord::Meta {
        format: EXPORT_FORMAT.to_string(),
        version: EXPORT_VERSION,
        exported_at,
        next_id: state.next_id,
    };
    writeln!(writer, "{}", serde_json::to_string(&meta)?)?;
    for node in &state.nodes {
        let record = ExportRecord::Node { node: node.clone() };
        writeln!(writer, "{}", serde_json::to_string(&record)?)?;
    }
    for edge in &state.edges {
        let record = ExportRecord::Edge {
            source: edge.source,
            target: edge.target,
            relation: edge.relation,
            origin: edge.origin,
        };
        writeln!(writer, "{}", serde_json::to_string(&record)?)?;
    }
    for pending in &state.pending {
        let record = ExportRecord::Pending {
            path: pending.path.clone(),
            source: pending.source,
            relation: pending.relation,
            origin: pending.origin,
        };
        writeln!(writer, "{}", serde_json::to_string(&record)?)?;
    }
    for (node_id, vector) in vectors {
        let record = ExportRecord::Vector {
            node_id: *node_id,
            vector: vector.clone(),
        };
        writeln!(writer, "{}", serde_json::to_string(&record)?)?;
    }
    Ok(())
}

/// Parse and validate a JSONL archive.
pub(crate) fn import_jsonl<R: BufRead>(reader: R) -> Result<Archive, ArchiveError> {
    let mut meta = None;
    let mut nodes: HashMap<NodeId, MemoryNode> = HashMap::new();
    let mut edges: Vec<StateEdge> = Vec::new();
    let mut pending: Vec<StatePending> = Vec::new();
    let mut vectors: Vec<(NodeId, Vec<i8>)> = Vec::new();

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<ExportRecord>(&line)? {
            ExportRecord::Meta {
                format,
                version,
                exported_at,
                next_id,
            } => {
                if format != EXPORT_FORMAT || version != EXPORT_VERSION {
                    return Err(ArchiveError::Unsupported { format, version });
                }
                meta = Some((exported_at, next_id));
            }
            ExportRecord::Node { node } => {
                let id = node.id;
                if nodes.insert(id, node).is_some() {
                    return Err(ArchiveError::DuplicateNode(id));
                }
            }
            ExportRecord::Edge {
                source,
                target,
                relation,
                origin,
            } => edges.push(StateEdge {
                source,
                target,
                relation,
                origin,
            }),
            ExportRecord::Pending {
                path,
                source,
                relation,
                origin,
            } => pending.push(StatePending {
                path,
                source,
                relation,
                origin,
            }),
            ExportRecord::Vector { node_id, vector } => vectors.push((node_id, vector)),
        }
    }

    let (exported_at, next_id) = meta.ok_or(ArchiveError::MissingMeta)?;

    for edge in &edges {
        if !nodes.contains_key(&edge.source) {
            return Err(ArchiveError::MissingNode(edge.source));
        }
        if !nodes.contains_key(&edge.target) {
            return Err(ArchiveError::MissingNode(edge.target));
        }
    }
    for link in &pending {
        if !nodes.contains_key(&link.source) {
            return Err(ArchiveError::MissingNode(link.source));
        }
    }
    for (node_id, _) in &vectors {
        if !nodes.contains_key(node_id) {
            return Err(ArchiveError::MissingNode(*node_id));
        }
    }

    let mut node_list: Vec<MemoryNode> = nodes.into_values().collect();
    node_list.sort_by_key(|node| node.id);
    let highest = node_list
        .iter()
        .map(|node| node.id.saturating_add(1))
        .max()
        .unwrap_or(0);

    Ok(Archive {
        store: StoreState {
            next_id: next_id.max(highest),
            nodes: node_list,
            edges,
            pending,
        },
        vectors,
        exported_at,
    })
}

/// Whether a byte buffer starts with the encrypted-archive magic.
pub(crate) fn is_encrypted(data: &[u8]) -> bool {
    data.starts_with(ENCRYPTED_MAGIC)
}

/// Encrypt an archive with a passphrase-derived key.
pub(crate) fn encrypt_archive(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>, ArchiveError> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

    if passphrase.is_empty() {
        return Err(ArchiveError::PassphraseRequired);
    }

    let mut salt = [0u8; SALT_LEN];
    getrandom::fill(&mut salt).map_err(|error| ArchiveError::KeyDerivation(error.to_string()))?;
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|error| ArchiveError::KeyDerivation(error.to_string()))?;

    let mut key = [0u8; 32];
    derive_key(passphrase.as_bytes(), &salt, &mut key)?;

    let cipher = XChaCha20Poly1305::new(&Key::try_from(key.as_slice()).expect("32-byte key"));
    let nonce = XNonce::try_from(nonce.as_slice()).expect("24-byte nonce");
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|_| ArchiveError::Decryption)?;

    let mut out =
        Vec::with_capacity(ENCRYPTED_MAGIC.len() + SALT_LEN + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(ENCRYPTED_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypt an encrypted archive.
pub(crate) fn decrypt_archive(data: &[u8], passphrase: &str) -> Result<Vec<u8>, ArchiveError> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};

    if !is_encrypted(data) {
        return Err(ArchiveError::MalformedEncrypted);
    }
    if passphrase.is_empty() {
        return Err(ArchiveError::PassphraseRequired);
    }
    let header = ENCRYPTED_MAGIC.len() + SALT_LEN + NONCE_LEN;
    if data.len() <= header {
        return Err(ArchiveError::MalformedEncrypted);
    }
    let salt = &data[ENCRYPTED_MAGIC.len()..ENCRYPTED_MAGIC.len() + SALT_LEN];
    let nonce = &data[ENCRYPTED_MAGIC.len() + SALT_LEN..header];
    let ciphertext = &data[header..];

    let mut key = [0u8; 32];
    derive_key(passphrase.as_bytes(), salt, &mut key)?;

    let cipher = XChaCha20Poly1305::new(&Key::try_from(key.as_slice()).expect("32-byte key"));
    let nonce = XNonce::try_from(nonce).expect("24-byte nonce");
    cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|_| ArchiveError::Decryption)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;
    use crate::store::MemoryStore;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn arbitrary_jsonl_never_panics(lines in prop::collection::vec(".{0,200}", 0..20)) {
            let text = lines.join("\n");
            let _ = import_jsonl(text.as_bytes());
        }
    }

    fn state() -> (StoreState, Vec<(NodeId, Vec<i8>)>) {
        let mut store = MemoryStore::new();
        store
            .write(
                WriteInput::new(
                    "/projects/demo/a",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body.",
                    vec!["demo".to_string(), "test".to_string()],
                    TtlTier::Sprint,
                ),
                1_000,
            )
            .unwrap();
        (store.export_state(), vec![(0, vec![1, -2, 3])])
    }

    #[test]
    fn jsonl_round_trip() {
        let (state, vectors) = state();
        let mut buffer = Vec::new();
        export_jsonl(&state, &vectors, 42, &mut buffer).unwrap();

        let archive = import_jsonl(buffer.as_slice()).unwrap();
        assert_eq!(archive.exported_at, 42);
        assert_eq!(archive.store, state);
        assert_eq!(archive.vectors, vectors);
    }

    #[test]
    fn missing_meta_is_rejected() {
        let (state, _vectors) = state();
        let mut buffer = Vec::new();
        export_jsonl(&state, &[], 0, &mut buffer).unwrap();
        let without_meta: Vec<u8> = buffer
            .split(|byte| *byte == b'\n')
            .skip(1)
            .collect::<Vec<_>>()
            .join(&b'\n');
        assert!(matches!(
            import_jsonl(without_meta.as_slice()),
            Err(ArchiveError::MissingMeta)
        ));
    }

    #[test]
    fn edges_to_missing_nodes_are_rejected() {
        let line = r#"{"kind":"meta","format":"mementofs-export","version":1,"exported_at":0,"next_id":1}"#;
        let edge =
            r#"{"kind":"edge","source":0,"target":9,"relation":"calls","origin":"explicit"}"#;
        let archive = format!("{line}\n{edge}\n");
        assert!(matches!(
            import_jsonl(archive.as_bytes()),
            Err(ArchiveError::MissingNode(_))
        ));
    }

    #[test]
    fn encrypted_round_trip_and_failure_modes() {
        let plaintext = b"hello memento";
        let encrypted = encrypt_archive(plaintext, "correct horse").unwrap();
        assert!(is_encrypted(&encrypted));
        assert_eq!(
            decrypt_archive(&encrypted, "correct horse").unwrap(),
            plaintext
        );
        assert!(matches!(
            decrypt_archive(&encrypted, "wrong"),
            Err(ArchiveError::Decryption)
        ));

        let mut tampered = encrypted.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(matches!(
            decrypt_archive(&tampered, "correct horse"),
            Err(ArchiveError::Decryption)
        ));

        assert!(matches!(
            encrypt_archive(plaintext, ""),
            Err(ArchiveError::PassphraseRequired)
        ));
    }

    #[test]
    fn encryption_is_randomized() {
        let first = encrypt_archive(b"same", "pass").unwrap();
        let second = encrypt_archive(b"same", "pass").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn frozen_encrypted_export_still_decrypts() {
        // Guards the pinned Argon2 parameters: if they ever drift, this fails
        // instead of silently making old archives unreadable.
        let encrypted = include_bytes!("../tests/fixtures/format-v2/export.enc");
        let plaintext = decrypt_archive(encrypted, "fixture-passphrase").unwrap();
        let text = String::from_utf8(plaintext).unwrap();
        assert!(text.contains("\"kind\":\"meta\""));
        assert!(text.contains("/projects/fixture/alpha"));
    }

    #[test]
    fn duplicate_nodes_are_rejected() {
        let (state, _) = state();
        let meta = r#"{"kind":"meta","format":"mementofs-export","version":1,"exported_at":0,"next_id":1}"#;
        let node = serde_json::to_string(&ExportRecord::Node {
            node: state.nodes[0].clone(),
        })
        .unwrap();
        let archive = format!("{meta}\n{node}\n{node}\n");
        assert!(matches!(
            import_jsonl(archive.as_bytes()),
            Err(ArchiveError::DuplicateNode(_))
        ));
    }

    #[test]
    fn vector_for_a_missing_node_is_rejected() {
        let meta = r#"{"kind":"meta","format":"mementofs-export","version":1,"exported_at":0,"next_id":1}"#;
        let vector = r#"{"kind":"vector","node_id":9,"vector":[1,2]}"#;
        let archive = format!("{meta}\n{vector}\n");
        assert!(matches!(
            import_jsonl(archive.as_bytes()),
            Err(ArchiveError::MissingNode(9))
        ));
    }
}

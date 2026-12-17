# Scale decision

Date: 2026-12-17. Environment: Windows, ~16 GiB RAM, release build, MementoFS 0.7.0 plus the
dense-score-buffer fix found during this spike. Measurements come from `tests/scale.rs` (synthetic
deterministic corpora, medians); the real installed graph was only inspected read-only.

These numbers are machine-specific. They are evidence for decisions, not guarantees.

## Results

Realistic corpus (200 projects x 50 topics, 4 tags, varied text):

| Nodes | Tracked memory | Process RSS | Overview root | Search rare | Search common | Search tagged | Read 1 / 5 | Snapshot | Reopen |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 10k | 17.0 MB | 43 MB | 96 us | 0.09 ms | 12.4 ms | 0.07 ms | 11 / 23 us | 52 ms | 444 ms |
| 100k | 143 MB | 246 MB | 85 us | 0.21 ms | 130 ms | 0.55 ms | 4.8 / 15 us | 626 ms | 4.3 s |
| 1M | 1.41 GB | 2.71 GB | 85 us | 0.73 ms* | ~1.5-2.0 s | ~24 ms* | 13 / 17 us* | 73.6 s | 55.5 s |

Adversarial corpus (100k, 8-segment paths, 8 tags, every node contains the query terms):

| Nodes | Tracked memory | Process RSS | Search common | Snapshot | Reopen |
|---:|---:|---:|---:|---:|---:|
| 100k | 377 MB | 975 MB | 223 ms | 694 ms | 6.8 s |

\* Before the dense-score-buffer fix, 1M selective queries were 16.4 ms (rare) and 13.5 ms
(tagged); the fix brought them to 0.73 ms and ~24 ms respectively. A few 1M figures (write 6.4 ms,
read-one 415 us) did not reproduce on a second run (28.9 us, 12.8 us) and are treated as noise.

## Findings

1. **Overview is solved.** ~0.1 ms at 1M nodes, flat with size, thanks to the incremental directory
   index.
2. **Memory is acceptable at 1M for realistic graphs.** 2.71 GB RSS fits comfortably in 16 GB.
   The adversarial shape is 3775 B/node, which projects to ~9.7 GB RSS at 1M -- that is where
   tiering or compression would eventually matter.
3. **Selective search is fast; exhaustive search is not.** A query whose terms appear in every
   node still costs ~1.5-2 s at 1M, because every posting must be scored. Tag-filtered and rare
   queries are milliseconds.
4. **Persistence is the real bottleneck at 1M.** A durable write run took 139 s, one snapshot
   73.6 s (386 MB), and reopening 55.5 s (snapshot decode + BM25/registry rebuild). At 100k the
   same figures are 7.0 s / 0.6 s / 4.3 s.
5. **The real instance is healthy but tiny** (8 nodes, 7 edges, 20 tags, integrity ok, stale
   discovery from the older daemon). It validates compatibility, not scale.

## Decisions

| Question | Decision | Reason |
|---|---|---|
| Body offload / tiering | **Defer** | realistic 1M fits in RAM; revisit for adversarial/multi-M graphs |
| Body compression | **Defer** | same; measure again after registry work |
| Background compaction | **Yes** | 73.6 s inline snapshot blocks every write at 1M |
| Faster snapshot encoding | **Yes** | 386 MB payload + a full backup copy dominate |
| Faster startup | **Yes, highest priority** | 55 s reopen is unacceptable for an always-on daemon |
| WAND / block-max | **Plan next, after per-doc improvements** | common-term queries dominate; all-match queries may remain expensive |
| Registry memory optimization | **Profile, then optimize if >25% of tracked** | contributions duplicate paths and tags per node |
| Declare scale-ready | **No** | startup and exhaustive search still miss the bar |

## Proposed next milestone

**0.8 -- Startup and storage performance**, ahead of WAND:

- Move compaction to a background task in the daemon (already designed).
- Stream snapshot encoding/decoding instead of building the whole payload in memory.
- Stop copying the previous snapshot for backups on every compaction (hard-link on Unix,
  copy-once policy, or a rename-based scheme that stays crash-safe).
- Make startup cheap: persist the BM25/registry state, or build indexes lazily/incrementally
  instead of re-tokenizing every body on open.
- Re-measure at 1M; then decide WAND based on the new common-term numbers.

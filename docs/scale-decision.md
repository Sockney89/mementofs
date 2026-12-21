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

## 0.8 outcome (startup and storage work)

Implemented:

- Streaming snapshot encode/decode in the existing v2 layout: no full-state clone, no second
  386 MB payload buffer, hard-linked backup rotation.
- Background compaction in the daemon with WAL checkpointing: records appended after the captured
  offset are preserved, and a stale job can never overwrite a newer snapshot.
- Parallel BM25 rebuild (tokenization across nodes).
- Registry refactor: no per-node path/tag mirror, compact roaring membership bitmap, and no
  per-directory timestamp maps (lazy max recomputation).

Re-measured on the same machine (realistic corpus, medians):

| Metric | 100k 0.7 | 100k 0.8 | 1M 0.7 | 1M 0.8 |
|---|---:|---:|---:|---:|
| Tracked memory | 143 MB | 102 MB | 1.41 GB | 1.00 GB |
| Process RSS | 246 MB | 182 MB | 2.71 GB | 1.98 GB |
| Reopen | 4.3 s | 3.3 s | 55.5 s | ~42.5 s |
| Snapshot | 626 ms | 1.3 s | 73.6 s | 11-41 s* |

\* High variance because the 1M runs shared the machine with other work.

Reassessment:

- **Memory target met:** 1409 -> 1004 B/node at 1M (-29%) and RSS below 2 GB. Tiering and
  compression stay deferred.
- **Startup target not met:** 55.5 -> ~42.5 s. The 1M open profile is snapshot load 1.3 s,
  `from_state` 14.0 s, BM25 rebuild 27.9 s, WAL replay 0.4 ms. The next step is a sharded, lazy or
  persisted search index (and a cheaper state rebuild), not more snapshot tuning.
- **Snapshot:** streaming trades some CPU for a much lower peak memory; the 100k foreground number
  moved from 0.63 s to 1.32 s. Variance at 1M is too high to claim a precise win.
- **Overview remains solved** (~83 us at 1M) and **common-term search remains ~1.9 s**, so WAND is
  still a candidate after the startup work.
- **Background compaction** is implemented and tested, including the stale-job/snapshot-generation
  guard.

## 0.10 status (scale completion)

Implemented:

- The state rebuild pre-sizes its maps and builds tag bitmaps in bulk
  (`RoaringBitmap::from_sorted_iter`); the gated profile now splits nodes, tags, edges, pending
  links and registry.
- The daemon opens with a lazy lexical index when the store has at least 10k nodes
  (`lazy_search_threshold`): the node set is cloned, indexed in a background blocking task, and
  writes/deletes during the build are replayed from a dirty set. Search returns
  `ERR_INDEX_WARMING` until ready; shutdown cancels the build and a generation guard discards
  stale results.

Not done / decision:

- **WAND was not implemented.** The dominant measured case is a single very common term, where
  every document matches and upper-bound pruning has little to work with; a real implementation
  also needs doc-ordered postings and block-max statistics instead of the current `HashMap`
  postings. The experiment stays open and should be attempted only with a benchmark budget.
- **Tiering remains deferred.** The last complete 1M run was 1.00 GB tracked / 1.98 GB RSS; the
  adversarial shape projects to ~9.7 GB at 1M and is the trigger to revisit.
- **The 1M re-measurement was run on a quiet machine** after the state-rebuild and lazy-index work:
  - lazy open **7.95 s** (target < 10 s) and BM25 warm-up 6.17 s -> search-ready **~14.1 s**
    (target < 20 s);
  - eager reopen 13.7 s (from 22.6 s), snapshot 11-18 s, RSS 1.98 GB, tracked 1.00 GB;
  - state rebuild 6.1 s (registry 4.1 s, tags 1.1 s, nodes 0.9 s), BM25 rebuild 6.2 s.
  - The provisional envelope is validated on this machine for 1M. The 100k "smooth" tier and the
    all-match search limit still stand as documented.

## 0.9 outcome (startup: sharded index and bulk rebuild)

Implemented:

- Borrowed (`Cow`) tokenizer tokens; posting keys are allocated only for new terms.
- BM25 postings sharded by node id across rayon threads, with IDF and field averages computed
  globally (a sharded-vs-single-shard equality test guards ranking).
- Registry rebuild from sorted paths with a rollup stack: tags merge once per directory instead of
  once per node per ancestor.

Re-measured at 1M: **reopen 22.6 s** (0.8 ~42.5 s, 0.7 55.5 s). Open profile: snapshot load 1.9 s,
state rebuild 8.9 s, BM25 rebuild 9.7 s, WAL replay 0.4 ms. At 100k, reopen is 1.3 s (0.7: 4.3 s).
Memory is unchanged at 1004 B/node and 1.98 GB RSS.

The <10 s target is **not met**. The remaining gap is roughly 12 s. The next step is a lazy
background index (preferred) or a persisted index; if lazy alone is not enough, the state rebuild
(path/tag/edge maps) needs another pass.



## Graph viewer levels (2026-12-21)

First measurements of the UI-facing aggregate queries (`graph_level`, `nodes_page`)
from the scale harness on the same machine (realistic corpus, medians):

| Nodes | Root level | Project level | Topic level | Page (100) |
|---:|---:|---:|---:|---:|
| 10k | 2.9 ms | 0.16 ms | 0.005 ms | 47 us |
| 100k | 21.4 ms | 0.33 ms | 0.011 ms | 63 us |
| 1M | 384.6 ms | 4.3 ms | 0.19 ms | 63 us |

Findings:

1. Expanding one project is cheap at every size; paging is flat. The aggregate tree
   does its job.
2. The root fold is the outlier: it streams every node and edge, and at 1M it holds
   the store mutex for ~385 ms. That stalls concurrent agents, and the viewer
   re-requests the root after each store change.
3. Recommendation: memoize graph levels per (prefix, store revision, coarse time
   bucket) in the daemon before calling 1M interactive, and only build an
   incremental edge aggregate if the memo is not enough.

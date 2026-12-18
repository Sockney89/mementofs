## MementoFS (cross-project memory)

MementoFS is shared memory across projects. Use it at these triggers, not "whenever".

**Before you start**
- If the task mentions another project, a past decision, an unfamiliar module, or asks "what do we know about X": call `memento_overview` (optionally with a path prefix), then `memento_search`.
- If a search result looks relevant, call `memento_read` on it before re-deriving the answer from the repo. Follow scent links only when their summary looks relevant.

**When you learn something durable**
Write ONE atomic note with `memento_write`:
- a decision and why, an invariant or contract, a root cause, a non-obvious workflow, or a plan a future session will need;
- path `/projects/<repo>/<topic>/<slug>`, a 20-120 character summary, 2-8 kebab-case tags (include the project tag), and a `ttl_tier` (`architectural`/`permanent` for contracts and invariants, `sprint` for current work, `ephemeral` for scratch);
- search first: if a note already covers it, update that path or supersede it instead of duplicating.

**Do not write**
Chat filler, routine edits, whole files, secrets, or anything you would not want returned by a future search.

**Housekeeping**
- `memento_link` for typed edges; `memento_forget` for obsolete scratch notes.
- When `mementofs duplicates --clusters` reports a group, read the members, merge them into one note with `supersedes_path`, and forget the weakest copies.
- `ERR_*` responses carry a hint: fix the arguments and retry.
- Stay inside `MEMENTOFS_SCOPE` if set, and respect `--read-only` / `--max-writes` policy.

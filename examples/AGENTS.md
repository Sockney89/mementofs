## MementoFS (cross-project memory)

- Before cross-project work, call `memento_overview` and `memento_search` instead of re-reading repositories.
- Follow scent links from `memento_read` when a linked memory looks relevant; do not walk whole directories.
- Record durable decisions with `memento_write`: `/projects/<repo>/<topic>/<slug>`, a 20-120 character summary, 2-8 kebab-case tags (include the project tag) and a `ttl_tier`. Use `architectural`/`permanent` for contracts and invariants, `sprint` for current work, `ephemeral` for scratch notes.
- Use `memento_link` for typed connections and `memento_forget` for obsolete scratch notes.
- When `mementofs duplicates --clusters` reports a group, read the members, merge them into one note with `supersedes_path`, and forget the weakest copies.
- Keep memories atomic (at most 1200 characters); never store secrets or whole-file dumps.
- If `MEMENTOFS_SCOPE` is set, stay inside that namespace; do not try to read or write outside it.

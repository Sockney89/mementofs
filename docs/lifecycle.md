# Memory lifecycle

MementoFS memories accumulate. TTL tiers expire short-lived notes automatically, superseded
nodes are hidden, and compaction can purge what is no longer wanted -- but nothing is deleted
behind your back. These commands keep the graph healthy.

## A monthly checkup

```sh
mementofs stats --json                 # what is in the graph
mementofs duplicates --clusters        # redundant notes
mementofs unused --older-than 30       # never read back
mementofs audit --limit 50              # what agents actually called
mementofs daemon --stop
mementofs doctor --json                # file + graph integrity
mementofs compact --dry-run            # what a compaction would purge
mementofs compact --purge-expired
mementofs daemon                       # start it again if you want it
```

`stats` works while the daemon runs; `duplicates`, `doctor` and `compact` take the
data-directory lock and need it stopped.

## Interpreting `stats`

- `active`: neither expired nor superseded -- what agents can normally use.
- `expired`: TTL elapsed; hidden from search and reads, removed on compaction after the grace
  period.
- `superseded`: replaced by a newer note; hidden unless `include_superseded` is requested.
- A node can be both expired and superseded; the counts overlap.
- `edges` counts outbound edges of nodes under the prefix, `pending_links` unresolved target
  paths under it.
- Tags are unique tag names, not occurrences.

## Interpreting `duplicates`

Pairs come from header tokens (`title + summary + tags`), never bodies.

- `identical`: the token sets match exactly.
- `similar`: Jaccard similarity at or above the threshold.

Review both notes with `memento_read` before acting. The usual outcomes are:

- merge into one better note and `memento_write` it with `supersedes_path` pointing at one of
  them,
- keep both because they describe different aspects,
- `memento_forget` the weaker one if it is scratch.

Nothing is merged automatically on purpose.

## Consolidating a cluster

`mementofs duplicates --clusters` groups related notes into connected clusters. To merge one:

1. Pick a member and run `mementofs consolidate <path>` (daemon stopped).
2. It prints every member's body and a draft: the primary path (highest effective importance),
   merged tags, the highest TTL tier, a concatenated body (truncated to 1200 characters) and
   `supersedes_path` for the next member.
3. Edit the draft, save it as `draft.json`, and apply it:
   `mementofs call memento_write @draft.json`.
4. Link or forget the remaining members with `memento_link` / `memento_forget`.

Nothing is merged automatically: the draft is a starting point, and the agent should distill the
bodies instead of keeping the concatenation.

## Pruning what nobody read

`mementofs unused --older-than 30` lists memories with `access_count == 0` that are older than 30
days, are not expired and were not superseded. Reading a memory (or any scent-rich `memento_read`)
increments the count, so the list shrinks as notes prove useful.

Removal is always explicit:

```sh
mementofs compact --purge-unread-older-than 30 --dry-run
mementofs compact --purge-unread-older-than 30
```

There is no automatic unread purge. If a note was never read but still matters, read it once or
keep it out of the purge window.

## Interpreting `audit`

`audit.log` records tool calls: timestamp, scope, tool, path-like fields and outcome. It never
records bodies or summaries. Look for:

- unexpected tools or scopes,
- a sudden rise in `tool_error` (bad contracts or containment rejections),
- activity in a namespace you thought was idle.

The log rotates at 5 MiB (`audit.log.1`). It is a local, same-user file: useful for visibility,
not tamper-proof.

## Interpreting `doctor`

`doctor` checks snapshot/WAL checksums and then the graph's internal invariants. Integrity
issues mean the in-memory structure disagrees with itself (for example a supersede pointer to a
missing node or a tag bitmap that no longer matches its nodes). If any are reported:

1. Stop the daemon.
2. Back up the whole data directory.
3. `mementofs export --out rescue.jsonl` if the store still opens.
4. Try `mementofs restore-backup 1 --yes`, or import the export into a fresh directory.
5. Re-run `doctor` before starting the daemon.

Do not delete the data directory to "fix" a report.

## Retention guidance

- `ephemeral` (24 h) and `sprint` (14 d) notes age out on their own. Use them for scratch and
  in-flight work.
- `architectural` (180 d sliding) and `permanent` notes are the long-term memory; they need
  deliberate pruning.
- Purge superseded notes only when the replacement is trusted:
  `compact --purge-superseded-older-than 90`.
- Keep an off-machine encrypted export (see the README) if the memories matter. Snapshots and
  backups protect against corruption; they do not protect against losing the machine.

## Scheduling

There is no built-in scheduler for maintenance. Use the OS: a monthly cron/systemd timer entry,
or a Windows Task Scheduler task running:

```powershell
mementofs compact --purge-expired
```

Run it while no agent session needs the daemon, or accept the short lock contention.

# Search — the durable index, structured queries, and grouping (0.4)

SORYN's search is a hybrid BM25 + vector index over your own files,
notes, and captures — built on the device, stored on the device, and
never sent anywhere.

## The durable index

The index persists to a versioned, atomically written snapshot in the
data directory (`soryn-ai/src/persist.rs`):

- **Survives restart** — `SearchService` loads from disk at boot instead
  of starting empty. A corrupt or truncated snapshot degrades typed: the
  index rebuilds from the indexed-folder scopes, you are notified, and
  no source data is lost.
- **Atomic writes** — write-to-temp → sync → rename over the target in
  the same directory. A crash mid-write leaves either the old snapshot
  or the new one, never a half-written file under the real name.
- **Versioned format** — an older format migrates or rebuilds with a
  logged reason.

## Watching your folders

File create/modify/delete events in your indexed folders update the
index incrementally, debounced (`soryn-fsevents` pump → ingest). A
storm of rapid changes coalesces without unbounded memory growth. The
optional kernel minifilter driver and the user-mode fallback watcher
feed the same pipeline — see [the driver docs](driver/README.md).

## Folder scopes

Your indexed folders are a first-class list, managed in settings or
through the `folders.manage` capability (`soryn-ai/src/folders.rs`):
add, remove, pause, resume. Each folder carries a status the indexer
itself reports — `indexed`, `indexing`, or `error` — and removing a
folder removes its documents from the index in the same call, so search
never surfaces a document whose folder left the scope.

The free tier indexes one folder; Pro lifts the limit. The limit is
enforced at the folder-scope layer with a typed block and an upgrade
affordance — no nagging. Installs that indexed multiple folders before
tier enforcement existed keep working; the limit applies to new
additions.

## Background work stays in the background

Embedding work is scheduled with a machine-local CPU budget
(`soryn-ai/src/budget.rs`): while any part of the shell holds a
foreground guard, background embedding defers (typed, without touching
the model) and resumes when idle; a rolling-hour budget caps the CPU it
may spend. Foreground use is never degraded by background indexing.

## Structured queries

Fielded predicates combine with `AND` / `OR` / `NOT` (uppercase only —
lowercase words stay search terms; adjacent atoms join with an implicit
AND) in `soryn-ai/src/query.rs`:

```text
type:<document|note|image|code|other>
folder:<path-prefix>            (quoted values allowed: folder:"my docs")
date:(>|>=|<|<=)?YYYY-MM-DD     (bare date = that UTC day)
size:(>|>=|<|<=)?<n>[b|kb|mb|gb] (bare = bytes; kb/mb/gb are 1024-based)
tag:<name>
```

Execution is plan-then-score, never score-then-filter: predicates
resolve a candidate doc-id set from the metadata indexes first, then
BM25 scores only the candidates — a selective `type:code invoice` never
walks the whole corpus. Malformed input is a typed syntax error, never
a silent "no results".

## Semantic grouping

Search results can cluster by embedding similarity into named groups
with group-level previews (`soryn-ai/src/cluster.rs`) — "these 12 look
like invoices". Grouping is pure-local and deterministic given the same
index: same corpus, same query, same groups. A result set with no
embeddings, too few embedded docs, or no real clusters degrades to a
typed ungrouped state with a displayable reason.

## History and saved searches

- **Search history** persists on the machine, powers a recent-searches
  affordance, can be cleared (clearing is honored by the analytics
  pipeline), and feeds the lab usage-timing pipeline with real query
  events.
- **Saved searches** organize into folders with ordering, and
  export/import as signed snippets over the Ed25519 signed-transfer
  path — a mutated file is rejected typed, a clean import round-trips.

## Knowledge notes

Notes anchored to files, searches, and transcripts are indexed into the
same `SearchService` and appear in results with the distinct
`type:note` — see [knowledge notes](knowledge-notes.md).

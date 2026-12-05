# Knowledge notes (0.4)

Knowledge notes are small, machine-local notes that *point at* things:
a file, a search, or a transcript. They live in the same index as your
files, so they are searchable, exportable, and covered by the same
no-egress guarantees as everything else (`soryn-ai/src/notes.rs`).

## What a note can anchor to

Anchors are typed, not strings:

| Anchor      | Example |
| ----------- | ------- |
| A file      | "this invoice is the duplicate of the March one" |
| A search    | "everything under this query needs review" |
| A transcript | "the action items start here" |

## Anchors follow files

A file anchor follows its target when the file moves: the ingest loop
calls `NoteStore::apply_file_move` on a rename event (within the
watched scope), so a note never dangles because you reorganized a
folder. See [search — watching your folders](search.md).

## Notes are first-class in search

Note content is indexed into the same `SearchService` the file corpus
lives in, and notes appear in search results with the distinct
`type:note` content type — findable by a plain text query or by the
structured `type:note` predicate.

## Storage and export

Notes are stored as a versioned JSON document in the data directory,
written atomically — the same discipline as the search index snapshot.
They export with the signed settings backup and import with the same
tamper rejection as the rest of the transfer.

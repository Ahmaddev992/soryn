# Inbox Sift

Fires when a new file lands in your downloads folder (file-event
trigger, `created` only) and suggests where it belongs — from your own
index, not a fixed taxonomy.

## What it does

1. Runs `search.query` over your local index for the topic at the top
   of the script (`TOPIC`, default "invoices") — the same hybrid search
   the app's search view uses, invoked through the permission gate.
2. Collects the parent folders of the matching documents, best match
   first, duplicates collapsed.
3. Returns the suggestions to the host, which renders the run on the
   plan strip.

## What it deliberately does not do

Nothing moves. The automation bridge exposes no file-move action — by
design — so the sift can only suggest. You drag or file the new
arrival yourself; the automation's job is to answer "where do I keep
these?" before you ask.

## Editing

`TOPIC` and `SUGGESTIONS` are the whole configuration. Every host call
stays a bridge call, so edits never touch the permission model. The
watched path lives in the manifest (`inbox-sift.json`); point it at
whatever folder your downloads land in.

## Trigger note

File-event triggers are wired to the watch pipeline (deliverable
D3.4); the manifest declares the trigger now so the pack needs no
migration when it lands. Until then the automation runs through the
same paths as any manually-fired run.

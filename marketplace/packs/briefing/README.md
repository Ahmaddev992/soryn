# Briefing

Searches your local index for a topic you pick and summarizes the hits
on-device. The starter automation pack: small enough to read in one
sitting, and the shape most packs copy.

## What it does

1. Runs `search.query` over your local index for the topic at the top
   of the script (`QUERY`, default "meeting notes") — the same hybrid
   search the app's search view uses, invoked through the permission
   gate.
2. Asks the local model (`chat.respond`) to summarize what the hits
   have in common, in one paragraph. The prompt names document paths
   only — the user can read every byte the model was given.
3. Returns the hits plus the digest to the host that ran it, which
   renders the run on the plan strip.

## Tier behavior

`chat.respond` is a Pro capability. On free tier the `pcall` catches
the typed denial (`automation.denied: ai`) and the pack returns the
raw hit list with `summarized = false` — the same degradation-never-
crash rule the app itself follows.

## Editing

The two constants at the top — `QUERY` and `HIT_LIMIT` — are the whole
configuration. Every host call stays a bridge call, so edits never
touch the permission model.

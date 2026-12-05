# Attention Rank

The early-evening question, answered on a schedule (`0 18 * * *`,
machine-local 18:00): which parts of your work deserve attention
tonight?

## What it does

1. Runs `lab.usage_timings` over your activity record — per kind: how
   often, when last, the gap rhythm — through the permission gate.
2. Feeds each kind's share of the day's activity, and its last-seen
   time, to `lab.rank`, whose recency-weighted scoring orders them.
3. Returns the ranked list to the host, which renders the run on the
   plan strip.

Both calls are local lab sidecar capabilities; the events analyzed are
the app's own usage record, kept machine-local. Nothing here touches
the network.

## Tier behavior

The lab capabilities carry no tier gate, so the pack runs identically
on every tier. A missing lab sidecar fails the run typed and the audit
trail records it — a missing dependency is visible, never silent.

## Editing

`EVENTS` (the activity record), `NOW_MS`, `HALF_LIFE_MS`, and `LIMIT`
are the whole configuration. In the app, the host hands the run the
day's real events; the constants are the shape of that hand-off. Every
host call stays a bridge call, so edits never touch the permission
model.

## Trigger note

Schedule triggers are wired by the scheduler (deliverable D3.4, with
missed-run detection); the manifest declares the trigger now so the
pack needs no migration when it lands. Until then the automation runs
through the same paths as any manually-fired run.

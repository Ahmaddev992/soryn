# Usage Watch

The nightly look at how the machine was used, run on a schedule
(`0 22 * * *`, machine-local 22:00).

## What it does

1. Runs `lab.usage_analytics` over the day's events — a total,
   per-kind counts, and the time histogram — through the permission
   gate.
2. Runs `lab.detect_anomalies` over the hour-by-hour activity and
   flags any hour whose z-score stands out from the day's rhythm.
3. Returns the totals, the counts, and the flagged hours to the host,
   which renders the run on the plan strip.

Both calls are local lab sidecar capabilities; the events analyzed are
the app's own usage record, kept machine-local. Nothing here touches
the network.

## Tier behavior

The lab capabilities carry no tier gate, so the pack runs identically
on every tier. A missing lab sidecar fails the run typed and the audit
trail records it — a missing dependency is visible, never silent.

## Editing

`EVENTS` (the day's record), `SAMPLES` (the hour-by-hour activity),
`BUCKET_MS`, `NOW_MS`, and `MIN_Z` are the whole configuration. In the
app, the host hands the run the day's real events; the constants are
the shape of that hand-off. Every host call stays a bridge call, so
edits never touch the permission model.

## Trigger note

Schedule triggers are wired by the scheduler (deliverable D3.4, with
missed-run detection); the manifest declares the trigger now so the
pack needs no migration when it lands. Until then the automation runs
through the same paths as any manually-fired run.

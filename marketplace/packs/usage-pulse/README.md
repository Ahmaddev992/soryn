# Usage Pulse

Per-kind counts and a time histogram over an event log you keep, via
the local lab pipeline. The analysis pack in the first-party set: no
grants, no paths, no model — one local pipeline and your own numbers.

## What it does

1. Sends the event list at the top of the script (`EVENTS` — kind +
   timestamp pairs from any log you already keep) to
   `lab.usage_analytics`, the lab sidecar's local pipeline.
2. Gets back a total, per-kind counts, and (with `BUCKET_MS` set) a
   time histogram.
3. Returns all of it to the host that ran it — the plan strip renders
   the run.

## Capabilities it asks for

None. The pack holds no grants of its own: the automation grant that
lets it reach the registry is the host's (`ai` + `capability` through
`RegistryAutomationBridge`), and the lab scope is checked there, per
invocation. The pack reads no paths and subscribes to nothing.

## Why Lua, not Rhai

The automation bridge is the surface that can invoke a named registry
capability. A Rhai plugin's facade is `fs`/`events`/`timers` only — it
cannot reach a lab capability. Packs that analyze (rather than read
files or subscribe) are therefore automation packs, and this one is
the pattern.

## Editing

The two constants at the top — `EVENTS` and `BUCKET_MS` — are the
whole configuration. Point `EVENTS` at any log you keep; the shape is
the lab pipeline's input contract, not a new format.

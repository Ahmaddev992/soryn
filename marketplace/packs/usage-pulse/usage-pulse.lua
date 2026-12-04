-- Usage Pulse — first-party pack (soryn.plugins.usage-pulse).
--
-- Turns an event log you keep (opens, searches, anything with a kind
-- and a timestamp) into the numbers that answer "how do I use this
-- machine": a total, per-kind counts, and a time histogram. The lab
-- pipeline is a local sidecar capability over the same registry the
-- shell uses — nothing here touches the network.
--
-- This is an automation pack (the trusted LuaJIT host), because the
-- automation bridge is the surface that can invoke a named registry
-- capability: automation.call("ai", "capability", { capability = ...,
-- input = ... }). A Rhai plugin cannot — its facade is fs/events/timers
-- only — which is why this pack is Lua.

-- EDIT: your event log. One line per event, each with a kind and a
-- timestamp in milliseconds. Any log you already keep works; the shape
-- is the lab pipeline's input contract, not a new format.
local EVENTS = {
  { kind = "open",   timestamp_ms = 1000 },
  { kind = "open",   timestamp_ms = 2000 },
  { kind = "search", timestamp_ms = 3000 },
}

-- EDIT: histogram bucket width in milliseconds. 0 means no histogram.
local BUCKET_MS = 0

local analytics = automation.call("ai", "capability", {
  capability = "lab.usage_analytics",
  input = { events = EVENTS, bucket_ms = BUCKET_MS },
})

-- Everything the pipeline computed, straight back to the host: the
-- plan strip renders the run, counts and all.
return {
  total = analytics.total,
  counts = analytics.counts,
  buckets = analytics.buckets,
}

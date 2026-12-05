-- Usage Watch — first-party automation pack (soryn.plugins.usage-watch).
--
-- The nightly look at how the machine was used, run on a schedule:
-- the lab sidecar totals the day's events, then its rolling z-score
-- detector flags any hour that stood out. Both calls are local sidecar
-- capabilities over the same registry the shell uses — nothing here
-- touches the network, and the events analyzed are the app's own usage
-- record, kept machine-local.
--
-- Schedule note: the "0 22 * * *" expression is the machine-local
-- 22:00 run (deliverable D3.4 wires the scheduler and the
-- missed-run detection; the manifest declares the trigger now so the
-- pack needs no migration when it lands).

-- EDIT: the day's activity, as the analytics contract takes it: one
-- line per event, each with a kind and a timestamp in milliseconds.
local EVENTS = {
  { kind = "open",   timestamp_ms = 3600000 },
  { kind = "open",   timestamp_ms = 3900000 },
  { kind = "search", timestamp_ms = 4200000 },
  { kind = "open",   timestamp_ms = 7500000 },
}

-- EDIT: histogram bucket width in milliseconds. 0 means no histogram.
local BUCKET_MS = 3600000

-- EDIT: the hour-by-hour activity the z-score detector scans, as its
-- contract takes it: one sample per hour, each with a value (event
-- count) and its timestamp in milliseconds.
local SAMPLES = {
  { value = 2, timestamp_ms = 3600000 },
  { value = 1, timestamp_ms = 7200000 },
  { value = 9, timestamp_ms = 10800000 },
}

-- EDIT: the anomaly scan's clock and sensitivity. NOW_MS should sit at
-- or after the last sample's timestamp; MIN_Z is the z-score above
-- which an hour counts as standing out (2.5 is a calm default).
local NOW_MS = 10800000
local MIN_Z = 2.5

local analytics = automation.call("ai", "capability", {
  capability = "lab.usage_analytics",
  input = { events = EVENTS, bucket_ms = BUCKET_MS },
})

local watch = automation.call("ai", "capability", {
  capability = "lab.detect_anomalies",
  input = { samples = SAMPLES, now_ms = NOW_MS, min_z = MIN_Z },
})

return {
  total = analytics.total,
  counts = analytics.counts,
  buckets = analytics.buckets,
  mean = watch.mean,
  stddev = watch.stddev,
  anomalies = watch.anomalies,
}

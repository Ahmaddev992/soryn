-- Attention Rank — first-party automation pack
-- (soryn.plugins.attention-rank).
--
-- The early-evening question, answered on a schedule: which parts of
-- my work deserve attention tonight? The lab sidecar measures each
-- activity kind — how often, how recently — and its recency-weighted
-- ranker turns those measurements into an ordered list. Both calls are
-- local sidecar capabilities over the same registry the shell uses;
-- the events analyzed are the app's own usage record, kept
-- machine-local.
--
-- Schedule note: the "0 18 * * *" expression is the machine-local
-- 18:00 run (deliverable D3.4 wires the scheduler and the missed-run
-- detection; the manifest declares the trigger now so the pack needs
-- no migration when it lands).

-- EDIT: the activity record, as the timings contract takes it: one
-- line per event, each with a kind and a timestamp in milliseconds.
local EVENTS = {
  { kind = "open",   timestamp_ms = 1000 },
  { kind = "open",   timestamp_ms = 2000 },
  { kind = "search", timestamp_ms = 3000 },
  { kind = "chat",   timestamp_ms = 4000 },
  { kind = "chat",   timestamp_ms = 5000 },
  { kind = "chat",   timestamp_ms = 6000 },
}

-- EDIT: the rank's clock. NOW_MS should sit at or after the last
-- event's timestamp; HALF_LIFE_MS sets how fast a stale activity fades
-- (0 means recency never fades a kind out).
local NOW_MS = 6000
local HALF_LIFE_MS = 3600000

-- EDIT: how many kinds to keep in the ranked list. 0 means all.
local LIMIT = 3

local timings = automation.call("ai", "capability", {
  capability = "lab.usage_timings",
  input = { events = EVENTS, now_ms = NOW_MS },
})

-- The ranker takes a relevance per item; the pack feeds it each kind's
-- share of the day's activity. updated_ms is the kind's last-seen time,
-- so the recency weight is the real one, not a guess.
local total = 0
for _, kind in ipairs(timings.kinds) do
  total = total + kind.count
end

local items = {}
for _, kind in ipairs(timings.kinds) do
  items[#items + 1] = {
    id = kind.kind,
    relevance = total > 0 and kind.count / total or 0,
    updated_ms = kind.last_ms,
  }
end

local ranked = automation.call("ai", "capability", {
  capability = "lab.rank",
  input = {
    items = items,
    now_ms = NOW_MS,
    half_life_ms = HALF_LIFE_MS,
    limit = LIMIT,
  },
})

return {
  attention = ranked.hits,
  kinds = #timings.kinds,
  events = total,
}

-- Inbox Sift — first-party automation pack (soryn.plugins.inbox-sift).
--
-- Fires when a new file lands in your downloads folder. Instead of a
-- fixed taxonomy, the sift asks your own index where such a file
-- belongs: one search over the hybrid BM25 + vector index for the topic
-- you configure, then the parent folders of your matching documents,
-- best match first. The run only suggests — the automation bridge
-- exposes no file-move action on purpose, so nothing moves unless you
-- move it.
--
-- Everything runs on-device: the call goes through the automation
-- bridge into CapabilityRegistry::invoke, scope-checked exactly like a
-- shell intent. No byte leaves the machine.

-- EDIT: what your new arrivals are usually about — the sift matches
-- this against your index the way you would type it into search.
local TOPIC = "invoices"

-- EDIT: how many folders to suggest.
local SUGGESTIONS = 5

local res = automation.call("ai", "capability", {
  capability = "search.query",
  input = { query = TOPIC, limit = SUGGESTIONS },
})
local hits = res.hits or {}

-- The suggestion is the parent folder of an indexed document that
-- matches the topic — where you already keep such things. Duplicates
-- collapse; order follows the index's score.
local seen, suggestions = {}, {}
for _, hit in ipairs(hits) do
  local folder = (hit.path or ""):match("^(.*)/[^/]*$") or ""
  if folder ~= "" and not seen[folder] then
    seen[folder] = true
    suggestions[#suggestions + 1] = folder
  end
end

return {
  topic = TOPIC,
  suggestions = suggestions,
  matches = #hits,
}

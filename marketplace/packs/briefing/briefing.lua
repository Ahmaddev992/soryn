-- Briefing — first-party pack (soryn.plugins.briefing).
--
-- Searches the local index for your morning topic, then asks the local
-- model for a one-paragraph digest. Everything runs on-device: the call
-- goes through the automation bridge into CapabilityRegistry::invoke,
-- scope-checked exactly like a shell intent. No byte leaves the machine.
--
-- Tier note: chat.respond is a Pro capability. On free tier the pcall
-- below catches the typed denial (automation.denied: ai) and the card
-- degrades to the raw hit list — a tier limit is a degradation, never
-- an error dumped on the user.

-- EDIT: what your morning briefing covers. The search is hybrid BM25 +
-- vector over your own index, so name it like you would search it.
local QUERY = "meeting notes"
local HIT_LIMIT = 5

local res = automation.call("ai", "capability", {
  capability = "search.query",
  input = { query = QUERY, limit = HIT_LIMIT },
})
local hits = (res and res.hits) or {}

-- The digest prompt names the documents, not their contents: chat sees
-- only what this script hands it, and it hands it paths — the user can
-- read every byte the model was given.
local paths = {}
for _, hit in ipairs(hits) do
  paths[#paths + 1] = hit.path or ""
end

local ok, chat = pcall(automation.call, "ai", "capability", {
  capability = "chat.respond",
  input = {
    message = "Summarize in one paragraph what these documents have in common: "
      .. table.concat(paths, "; "),
  },
})

return {
  query = QUERY,
  hits = hits,
  digest = ok and chat.reply or nil,
  summarized = ok,
}

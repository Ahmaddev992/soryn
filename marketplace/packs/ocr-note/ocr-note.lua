-- OCR Note — first-party automation pack (soryn.plugins.ocr-note).
--
-- Reads the text out of an image you hand it — a screenshot, a photo
-- of a whiteboard — with the local PaddleOCR backend, and returns the
-- lines in reading order. The image bytes stay in-process: they go to
-- the vision backend through the automation bridge and to nowhere else.
--
-- Tier note: the vision backends are Pro capabilities. On free tier the
-- pcall below catches the typed denial (automation.denied: ai) and the
-- run degrades to a flag and an empty list — a tier limit is a
-- degradation, never an error dumped on the user.

-- EDIT: the image to read, as the vision capability's contract takes
-- it: a number array, one byte per entry, PNG or JPEG bytes as-is.
-- The app hands this automation whatever image you attach to the run.
local IMAGE = {
  0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
}

local ok, res = pcall(automation.call, "ai", "capability", {
  capability = "vision.extract_text",
  input = { image = IMAGE },
})

return {
  -- Absent on degradation (nil): the host renders the flag and the
  -- count, and an empty Lua table cannot masquerade as an empty list.
  lines = ok and res.lines or nil,
  count = ok and #res.lines or 0,
  extracted = ok,
}

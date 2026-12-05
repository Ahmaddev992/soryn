# OCR Note

Reads the text out of an image you attach to the run — a screenshot, a
photo of a whiteboard — with the local PaddleOCR backend.

## What it does

1. Hands the image bytes to `vision.extract_text` through the
   permission gate. The bytes go to the in-process vision backend and
   nowhere else — no egress, no persistence beyond the run.
2. Returns the extracted lines in reading order, plus a count and an
   `extracted` flag, to the host that ran it.

The app's OCR capture surface (deliverable D4.2) adds the
"index result" and "save as note" actions around this same capability;
this pack is the automation-shaped path to the text itself.

## Tier behavior

The vision backends are Pro capabilities. On free tier the `pcall`
catches the typed denial (`automation.denied: ai`) and the run returns
`extracted = false` with an empty list — the same
degradation-never-crash rule the app itself follows. A missing OCR
model fails typed the same way (`status: unavailable`).

## Editing

`IMAGE` is the only configuration, and in the app it is the attachment,
not an edit: the host hands the run whatever image you gave it. Every
host call stays a bridge call, so wiring edits never touch the
permission model.

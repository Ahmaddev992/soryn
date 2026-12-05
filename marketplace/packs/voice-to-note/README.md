# Voice to Note

Turns a voice memo into a note, fully on-device: local Whisper
transcribes the clip, then the local model tidies the transcript.

## What it does

1. Hands the audio samples to `transcribe.audio` through the permission
   gate. The samples go to the in-process transcription backend and
   nowhere else.
2. Asks the local model (`chat.respond`) to turn the raw transcript
   into a short, tidy note. The prompt carries the transcript only —
   the user can read every byte the model was given.
3. Returns the transcript plus the note (and a `noted` flag) to the
   host, which renders the run on the plan strip.

The app's transcribe surface (deliverable D4.3) adds timestamps and
save/index actions around the same capability; this pack is the
automation-shaped path from clip to note.

## Tier behavior

`chat.respond` is a Pro capability. On free tier the `pcall` catches
the typed denial (`automation.denied: ai`) and the run returns the raw
transcript with `noted = false` — the same degradation-never-crash rule
the app itself follows. A missing transcription model, by contrast,
fails the run typed and visibly: the transcript step is deliberately
not `pcall`'d, so a silent empty note can never hide it.

## Editing

`SAMPLES` and `SAMPLE_RATE` are the clip, and in the app they are the
attachment, not an edit. Every host call stays a bridge call, so wiring
edits never touch the permission model.

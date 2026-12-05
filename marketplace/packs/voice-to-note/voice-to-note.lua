-- Voice to Note — first-party automation pack (soryn.plugins.voice-to-note).
--
-- Turns a voice memo into a note, fully on-device: the local Whisper
-- backend transcribes the clip, then the local model tidies the raw
-- transcript into a short note. The audio samples go to the
-- transcription backend through the automation bridge and to nowhere
-- else; the digest prompt hands the model nothing but the transcript
-- the user already owns.
--
-- Tier note: chat.respond is a Pro capability. On free tier the pcall
-- below catches the typed denial (automation.denied: ai) and the run
-- still returns the raw transcript with noted = false — a tier limit
-- is a degradation, never an error dumped on the user.

-- EDIT: the clip to transcribe, as the transcription contract takes
-- it: mono PCM samples as floats, and their sample rate. The app hands
-- this automation whatever audio you attach to the run.
local SAMPLE_RATE = 16000
local SAMPLES = { 0.01, -0.02, 0.015, 0.0 }

-- Transcript first. This call is not pcall'd: a missing transcription
-- model fails the run typed and lands in the audit trail, visibly —
-- silently returning an empty note would hide the real cause.
local audio = automation.call("ai", "capability", {
  capability = "transcribe.audio",
  input = { samples = SAMPLES, sample_rate = SAMPLE_RATE },
})
local transcript = audio.text or ""

-- Then the tidy-up: the local model turns the raw transcript into a
-- short note. The prompt carries the transcript only.
local ok, chat = pcall(automation.call, "ai", "capability", {
  capability = "chat.respond",
  input = {
    message = "Turn this transcript into a short, tidy note: " .. transcript,
  },
})

return {
  transcript = transcript,
  note = ok and chat.reply or nil,
  noted = ok,
}

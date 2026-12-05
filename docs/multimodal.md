# Multimodal surfaces — vision, OCR, transcribe (0.4)

The local ONNX backends (vision, OCR, transcription) have driving
surfaces in the shell. Everything here runs on the device: the input
bytes never leave the process, and nothing is persisted unless you
save it. All three need user-supplied model files — see
[the models doc](models/models.md); without them the backends report
`Unavailable` and the rest of the shell keeps working.

## Vision — ask about an image

The vision surface (`soryn-ui/src/view/vision.rs`): drop or paste an
image, ask a question about it, get a grounded answer.

- The image is kept machine-local and is **never persisted** unless you
  save the exchange.
- A no-egress audit test covers the path: image bytes never leave the
  process.

## OCR — capture text from the screen

The OCR capture flow (`soryn-ui/src/view/ocr.rs`): region screenshot →
OCR → an editable text panel, with two actions wired to search:

- **Index result** — the extracted text becomes a searchable document,
  visible in search within the ingest debounce window.
- **Save as note** — the text becomes a
  [knowledge note](knowledge-notes.md).

Keyboard-only throughout.

## Transcribe — audio and video to text

The transcribe surface (`soryn-ui/src/view/transcribe.rs`): pick an
audio/video file, transcribe it machine-local (Whisper), get a
timestamped transcript with save/index actions.

- Long files report progress to the UI as events; cancelling leaves no
  partial artifacts.
- The transcript saves and indexes under the same contract as the OCR
  flow.

## In plans and automations

All three register typed parameter schemas in the capability catalog,
so the [planner](planner.md) can compose them into multi-step plans and
the palette prompts for their parameters. Automations can call them
too — `ocr-note` and `voice-to-note` in the first-party packs do
exactly that (see [the automation studio](automation.md)).

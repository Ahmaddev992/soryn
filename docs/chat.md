# Chat and streaming (0.4)

Chat in SORYN is local Candle generation over the capability registry,
rendered token by token as the model produces them. There is no cloud
and no telemetry: the model file is user-supplied and the bytes never
leave the process.

## The streaming transport

Capabilities can emit chunks — tokens, events, partials — while the
caller reads them, instead of returning one aggregated value
(`soryn-core/src/streaming.rs`, 0.4 D1.3):

- **Caller-driven** — `CapabilityRegistry::invoke_streaming` hands the
  bounded sender to the capability's stream handler and returns a
  `CapabilityStream` the consumer polls. The registry never spawns; the
  consumer's own polling drives the producer, so the transport works
  under tokio *and* under iced's non-tokio executor.
- **Backpressure** — the bounded channel means a slow consumer applies
  backpressure: chunks are never dropped or duplicated.
- **Cancellation is structural** — dropping the stream drops the
  producer future mid-await and frees its resources. Cancelling
  mid-stream stops generation and leaves the transcript consistent.
- **Compatibility** — a capability without stream support invoked
  through the streaming path produces one final chunk.

A capability declares stream support in its catalog entry (enforced at
compile time), so the planner and the UI know which capabilities stream.

## The chat surface

The chat view (`soryn-ui/src/view/chat.rs`) renders tokens as they
arrive. Cancelling stops generation mid-stream; the transcript keeps
exactly what was produced. Chat history stores the final composed
message identically to the pre-streaming path.

## Model supply

Chat needs a local GGUF model, which SORYN never downloads on its own —
see [the models doc](models/models.md) for the recommended model, the
SHA-256-verified download command, and the `soryn.toml` wiring. Without
a model the chat backend reports `Unavailable` and the rest of the shell
keeps working.

## Policy

`chat.respond` registers under its own scope (not the shell scope), so
a per-capability allow/deny/ask policy can deny chat specifically —
surfaced as a typed denial in the palette and in chat. Policies are
authored in the settings policy editor; see
[the privacy dashboard and policies](privacy-dashboard.md).

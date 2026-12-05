# The planner — multi-step plans with preview and approval (0.4)

SORYN's planner turns a plain-language intent into an ordered plan of
capability calls. It is fully local: the model-backed planner runs on the
same Candle stack as chat, and a deterministic fallback keeps the shell
working when no model is loadable.

## How a plan is made

1. **Intent** — the shell hands the planner an `Intent` (the user's text
   plus structured context such as paths or options)
   (`soryn-core/src/planner.rs`).
2. **Local-LLM planning** (`soryn-ai/src/planner.rs`, feature `planner`;
   the `chat` feature implies it) — the model sees the capability
   catalog as a numbered list and answers with a JSON plan against a
   small schema. Every step is validated against the catalog before it
   reaches the executor: a plan naming an unregistered capability is
   rejected, never executed.
3. **Fallback** — a missing model, a load failure, malformed model
   output, a generation panic, or a generation that overruns the
   wall-clock timeout all degrade to the deterministic `FallbackPlanner`
   with a logged reason. No panic, no hang, no network.

The planner contract, catalog validation, and the fallback live in
`soryn-core/src/planner.rs`; the model-backed planner lives in
`soryn-ai/src/planner.rs`. Multimodal capabilities (vision, OCR,
transcribe) expose typed parameter schemas, so the planner can compose
them into plans the same way as any built-in — see
[the multimodal surfaces](multimodal.md).

## Plan preview and stepwise approval

Before anything executes, the shell shows the plan
(`soryn-ui/src/view/plan_preview.rs`):

- **Steps, capabilities, permission requirements** — each step names the
  capability it will invoke and what it needs from the permission model.
- **Approve** runs the plan; **reject** disposes it cleanly.
- **Reorder** — the preview lets you reorder steps; the executor either
  honors the new order or validates and rejects it typed. A reordered
  plan is never silently mangled.
- **Keyboard-only** — palette → plan → approve is reachable without a
  mouse, like every SORYN surface.

An approval (or denial) of a planned step goes through the same
approval bridge and audit trail as any other permission decision.

## Where chat fits

Chat itself streams tokens over the same capability registry — see
[chat and streaming](chat.md).

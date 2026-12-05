# The privacy dashboard and policies (0.4)

One panel answers "what does SORYN know, and where" — and every row's
clear button actually works. Around it live the policy editor, the
permission grants, and the tier enforcement that make the privacy
promises enforceable rather than aspirational.

## The dashboard

The privacy dashboard (`soryn-ui/src/view/settings.rs`) shows one row
per persistence surface: what is stored, where, and a working clear for
each —

- indexed-folder scopes (distinct from the indexed documents: clearing
  the scope records does not itself clear the index — each surface's
  clear does exactly what it names);
- the search index;
- knowledge notes;
- search history;
- in-memory session analytics;
- the automation audit trail;
- model files on disk.

Every clear action verifiably deletes the underlying data — this is a
tested contract per row, not a checkbox.

## The policy editor

Policies author **per-capability allow / deny / ask** rules
(`soryn-core/src/capability_policy.rs`, editor in settings). Denial is
enforced consistently across every transport — palette, chat, and
automation paths alike — with the typed denial surfaced where you acted.
`ask` approvals can be session-scoped. Policies export and import
through the signed transfer path; a mutated file is rejected typed.

Capabilities match by exact name or trailing wildcard (e.g.
`lab.*`). `chat.respond` registers under its own scope, so chat can be
denied specifically without touching the rest of the shell.

## Permission grants

Automations and plugins that declare capabilities prompt on first run
or on a changed permission set, and the remembered grants are visible
and revocable here — see [the automation studio](automation.md).

## Tiers

The tier is resolved offline from the license: a license that validates
→ Pro; every other outcome → free, with the reason. Enforcement never
blocks access to your data — tier requirements attach to Pro-locked
capabilities only. The free tier's one-folder limit is enforced at the
folder-scope layer; see [search — folder scopes](search.md).

## The egress guarantee

The privacy invariant is structural before it is tested: the default
build links no general HTTP client, production network dials run
through guarded funnels behind a fail-closed egress guard
(`crates/soryn-egress`), and a CI-gated audit drives every registered
capability under the armed guard — chat, planner, search, vision, OCR,
transcribe, automation paths — asserting zero network egress. A
deliberate-violation fixture proves the audit can fail.

# Command palette

The command palette (Ctrl+K) is the keyboard-first way to reach every
capability the registry has registered. It reads the registry's own
permission state — it never decides permissions itself.

## Keys

| Key | Action |
|---|---|
| `Ctrl+K` | Open the palette (from anywhere in the shell) |
| type | Fuzzy-filter the capability list |
| `↑` / `↓` | Move the selection (wraps at the ends) |
| `Enter` | Execute the highlighted entry |
| `Esc` | Close the palette |

## Entries and permission states

Every registered capability appears with its typed permission state,
computed in the registry's gate order (admin policy, then scope, then
tier) — so the label predicts what an invocation will enforce:

- *(no label)* — allowed: the gate will let the call through.
- `needs approval · <scope>` — the principal lacks a scope the
  capability requires; invoking it is denied typed with the same scope.
- `tier-locked · requires <tier>` — the install's entitlement does not
  satisfy the capability's tier requirement; invoking it is denied
  typed with the same tier.
- `denied by policy · <policy id>` — the machine's admin-signed policy
  denies the capability; invoking it is denied typed with the policy id
  and rule quoted.

Executing an entry routes through the registry's permission bridge —
the same path the chat and search panes use. The outcome renders
inline: a one-line count summary on success, or the typed denial
verbatim on failure. A denial keeps the palette open; nothing fails
silently.

`search.*` and `chat.*` capabilities keep their pane flows: choosing
one fills the search box or the chat draft, and the pane's own submit
routes through the same permission bridge.

## Quick actions

The palette's two quick actions summarize this session's own capability
usage through the `lab.usage_timings` pipeline (fully local, stage-2
lab):

- **slowest capability** — the capability with the slowest median gap
  between invocations, from the pipeline's own first row.
- **top by recent use** — the most recently used capability kinds,
  re-ranked by last use.

Both are inert until the session has recorded usage events — the empty
state says so rather than showing fabricated data. The usage log is
session-local: nothing is persisted, nothing leaves the machine.

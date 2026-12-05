# First run — the welcome tour (0.4 D7.4)

The first time SORYN launches on a machine, a short welcome overlay
introduces the surfaces that matter most: what SORYN searches, how the
planner asks before it acts, where automations live, and where to see
exactly what SORYN knows. There is no cloud onboarding, no account, and
no network — the tour is a settings-store flag and four cards.

## The four steps

| # | Step | What it says | Where the CTA goes |
|---|---|---|---|
| 1 | Choose what SORYN searches | Folders you add are the only thing scanned; Free indexes one, Pro lifts the limit | Settings → **Indexed folders** |
| 2 | Ask, then approve the plan | Type an intent in the bar; SORYN proposes a validated plan; nothing runs until you approve, reorder, or reject it | — (the planner is the on-screen intent bar) |
| 3 | Automations you can trust | Capabilities on a trigger; each declares its permissions, asks once, every run lands in the audit log | The automation editor (Ctrl+Shift+A) |
| 4 | Everything stays on this machine | Settings → Privacy dashboard shows what SORYN knows and where, with a working clear for each | Settings → **Privacy dashboard** |

## Skippable, keyboard-first, no dark patterns

Every rule the tour follows is enforced in code:

- **Keyboard-first.** `Enter` advances (and finishes on the last step);
  `Esc` skips the whole tour from any step. The hint line on each card
  names exactly those two bindings — the same ones the shell honors.
- **Per-step skip.** "Skip this step" records the step and moves on;
  skipping the last step finishes the tour like any other exit.
- **A skip is a decision.** Every exit path — finishing, skipping the
  last step, skipping all, or following a CTA — persists the same
  completion flag. The tour never comes back to "finish later".
- **Re-run never forced.** The completion flag lives in the
  `[settings.preferences]` section of `soryn.toml`
  (`first_run_complete = true`). The boot read consults it once per
  session; a completed tour never opens again. A failed persist is the
  honest state — the flag stays unset and the tour may open next boot.
- **No traps.** While the tour is open it is the topmost overlay and
  `Ctrl+K` stays inert (one overlay at a time), but `Esc` always works —
  the tour is the shell's welcome, never its gate.

## Where it lives in the code

- `crates/soryn-ui/src/view/first_run.rs` — the pure state machine
  (steps, skip bookkeeping, CTA targets) and its unit tests.
- `crates/soryn-ui/src/shell.rs` — the overlay projection, the
  `FirstRun*` messages, and the boot gate in the settings-snapshot arm.
- `crates/soryn-ui/src/backend/core_bridge.rs` — the completion
  preference read/write (`complete_first_run`, the snapshot field).

## See also

- [`docs/settings.md`](settings.md) — the indexed settings view the
  tour's CTAs deep-link into.
- [`docs/planner.md`](planner.md) — plan preview and approval.
- [`docs/automation.md`](automation.md) — the automation studio.
- [`docs/privacy-dashboard.md`](privacy-dashboard.md) — the dashboard
  the last step points at.

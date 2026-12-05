# The automation studio (0.4)

Automations are small LuaJIT scripts that act on your machine through
the same capability registry, permission model, and audit trail as
everything else. They are stored on the machine, versioned, and
validated before anything runs.

## The model

An automation is a named script + trigger + scope/permission
declaration, stored as a versioned machine-local manifest
(`soryn-automation/src/model.rs`). Validation happens at load, before
anything executes: a bad manifest or an undeclared capability is
rejected with a typed error and never reaches the LuaJIT sandbox.

## Triggers

| Trigger      | What runs it |
| ------------ | ------------ |
| Manual       | You run it from the palette or the editor |
| Schedule     | A local, machine-time schedule; a schedule missed while the app was closed is detected and surfaced as a typed "missed" record — never silently run late |
| File event   | A create/modify/delete in a watched folder — only for folders the automation's scope declares |
| Capability event | An event emitted through the registry |

File-event triggers ride the stage's watch pipeline — the same one
that keeps the search index current (see [search](search.md)).

## The editor

The automation editor (`soryn-ui/src/view/automation_editor.rs`) is
where automations are authored:

- a script pane with syntax highlighting;
- a trigger picker;
- permission declarations as first-class checkboxes mapped to the real
  policy model — what you declare is what the runner checks;
- a **dry run** that executes against a stubbed capability environment
  and reports what *would* run, without touching real capabilities;
- typed refusal reasons when a save or dry run cannot proceed.

Authoring is keyboard-first.

## First-party packs

Five curated automations ship as signed first-party content through
the marketplace pack pipeline — see
[the packs README](../marketplace/README.md): `inbox-sift`,
`ocr-note`, `voice-to-note`, `usage-watch`, and `attention-rank` (plus
the earlier `briefing` and `usage-pulse`). Each installs as a
first-class automation from its manifest, and each passes the pack
signature pipeline and a dry-run acceptance test.

## Permission prompts

Automations and Rhai plugins declare the capabilities they need. The
declared set is compared against the grant record persisted in
`soryn.toml` (`soryn-core/src/permission_prompts.rs`):

- no record → the **first run prompts** through the approval bridge;
- a record whose scopes differ from the declared set → the run
  **re-prompts** — a permission change is a new permission, however it
  arrived;
- a matching record → the run proceeds.

Grants are remembered per automation/plugin, visible in settings, and
revocable — a revoked grant blocks at invocation with a typed denial.

## The audit trail

Every automation run — success, failure, or denial — records its
trigger, steps, capabilities invoked, duration, and outcome as a
machine-local JSONL record (`soryn-automation/src/audit.rs`). The log
survives restart, renders in settings, and exports with the signed
settings backup.

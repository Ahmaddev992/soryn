# Settings — the indexed view, env overrides, and signed backup (stage 9)

SORYN's configuration lives in one local file, `soryn.toml`, and one
local surface: the settings view inside the app (the status bar's
**Settings** button, or any of the deep links below). There is no cloud
and no management plane — every value here is read from this machine's
file (with the env overrides noted per section) and every save writes
this machine's file.

## The indexed view

The view's index runs down the left, one entry per section; the active
section renders on the right with its env override documented inline.
Every panel deep-links into it, so configuration is reachable from
wherever it is used:

| Section | What it shows | Deep link from | Env override |
|---|---|---|---|
| Tier & upgrade | The resolved tier (Free / Pro via a verified license), the checkout link state, license activate/paste | the tier panel's "Settings → tier & upgrade" footer | `SORYN_TIER` (CI: `pro`/`free` wins over the file) |
| Plugin catalog | The catalog URL the browse panel fetches; empty = the built-in draft | the catalog panel's "Settings → plugin catalog" footer | `SORYN_CATALOG_URL` (CI: wins over the file) |
| Presets (scene themes) | The active first-party theme; presses run through the same permission bridge as the palette's theme row | the command palette's theme row (Ctrl+K) | none — the theme is file-persisted only |
| Analytics privacy | The usage-recording stop. ON is the default (the palette's quick actions work zero-config); OFF stops session recording — the in-memory log empties and stays empty, nothing is deleted (it was never on disk) | the palette's empty-usage line ("Settings → analytics privacy") | `SORYN_USAGE_OFF=1` (CI: stops recording for the run, file or no file) |
| Lab endpoint | Whether a lab sidecar endpoint is configured for this run | the analytics-privacy section's notes | `SORYN_LAB_ENDPOINT` (`unix://`, `tcp://`, or a Windows named pipe; unset = the lab capabilities report unavailable honestly) |
| Backup & migrate | Export the signed settings file; import a previous one | — (this section is the transfer surface) | none — machine-local by design |

The **Paddle checkout URL** (`checkout_url`, wired in
[`paddle-setup.md`](paddle-setup.md) §2) is read from the same file;
`SORYN_CHECKOUT_URL` overrides it per run, same precedence rule as
`SORYN_TIER`. It renders as checkout state in the tier section and is
never written by the app.

## Where the file is

The settings are the `[settings]` section of the same `soryn.toml` the
model configuration uses (see [`models/models.md`](models/models.md)).
Path resolution: `SORYN_CONFIG` names the file explicitly (the settings
signing key below lands beside it); otherwise the exe-adjacent
`soryn.toml` if one exists; otherwise `./soryn.toml`. An absent file is
the typed zero-config default; a present-but-unparsable one is a typed
error naming the path, never a silent fallback.

## Signed backup & migration (export/import)

The backup section writes a machine-local settings file: the settings
payload serialized as canonical JSON, signed with **this machine's own
settings key** (a 32-byte Ed25519 seed created on first export and
stored as hex beside the config — `soryn-settings-key.hex`, moved by the
same `SORYN_CONFIG` override). The file carries the payload, the public
key, and the signature — nothing else leaves the machine, and nothing
is uploaded anywhere.

Import is **verify-before-apply**: the bytes are signature-verified
before a settings value even exists to apply, so a mutated or corrupted
file is a typed rejection with the destination store untouched. The
format embeds the exporting machine's public key, so verification is
self-contained — a fresh install imports an export from another machine
with no side channels, and the original key file is never needed at
import time. On success the summary names what moved (themes,
preferences, catalog and checkout URLs, saved searches).

Two properties are deliberate:

- **The tier never travels.** Export strips tier state at the type
  level; the importing machine keeps the tier its own license file
  grants. A backup cannot mint Pro.
- **The key is not a license key.** The settings key signs backups
  only — it is created locally and is unrelated to the Paddle/license
  Ed25519 keypair. Its loss does not strand earlier exports (they
  carry the key they were signed with); it only means the next export
  gets a fresh identity (regenerate by deleting the key file).

### Failure modes (all typed, none silent)

| Case | Result |
|---|---|
| Payload bytes edited after signing | `SignatureBad` rejection; nothing applied |
| Signature bytes edited | same rejection |
| Signature from another key pasted onto this payload (forged pairing) | strict-verify rejection; nothing applied |
| Truncated or non-JSON file | `Malformed` rejection |
| A future format version | `UnsupportedVersion` rejection — forward-safe |

## Testing

The behavior above is pinned by tests, all toolchain-free:

- core: `settings_transfer.rs` — round-trip, tier exclusion, mutated
  payload/signature, truncation, version, wrong-key, apply-preserves-tier.
- ui shell state dumps: every deep link resolves to its section
  (`every_deep_link_target_resolves`), the snapshot populates the view
  and syncs the recording gate, the privacy stop reverts on a failed
  save, recording-off records no usage events, and a rejected import
  renders typed with nothing applied.
- ui backend: snapshot reports the store, the stop persists, and the
  export → verify → apply round-trip and tamper rejection run against
  temp-dir stores (env-var-guarded, never the real config directory).

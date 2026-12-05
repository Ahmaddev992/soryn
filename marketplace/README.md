# First-party packs

The starter set the marketplace launches with (owner decision,
2026-12-04: seed before launch). Nine packs across the three surfaces,
each small enough to read in one sitting and honest about what it can
do on the capabilities that actually exist:

| Pack             | Host        | Script | What it demonstrates                    |
| ---------------- | ----------- | ------ | --------------------------------------- |
| `briefing`       | automation  | LuaJIT | Registry invocation through the automation bridge: `search.query` + `chat.respond` (Pro-gated, degrades on free tier) |
| `usage-pulse`    | automation  | LuaJIT | The lab pipeline (`lab.usage_analytics`) with no grants of its own |
| `inbox-sift`     | automation  | LuaJIT | The first file-event automation (D3.3): suggests where a new download belongs, from your own index — suggestions only, nothing moves |
| `ocr-note`       | automation  | LuaJIT | The vision OCR capability as an automation (D3.3): attached image → lines in reading order (Pro-gated, degrades typed) |
| `voice-to-note`  | automation  | LuaJIT | The transcript→note flow (D3.3): local Whisper transcription, then the local model tidies the transcript (Pro-gated digest) |
| `usage-watch`    | automation  | LuaJIT | A scheduled automation (D3.3): nightly totals plus rolling z-score anomaly scan over the day's activity |
| `attention-rank` | automation  | LuaJIT | A two-capability composition (D3.3): `lab.usage_timings` measurements feed the recency-weighted `lab.rank` |
| `invoice-tally`  | plugin host | Rhai   | The `app.v1.fs` facade read path under a manifest-declared grant |
| `scene-dusk`     | scene       | preset | Validated preset data through the shared preset loader |

The five D3.3 automation bundles each carry a versioned D3.1 manifest
(`<name>.json`) beside the script, so the pack installs into the
automation store as a first-class automation — the same manifest +
script pair a session saves, signed through the same pipeline.

The fourth pack from the seeding proposal — scene-style presets for
the wgpu renderer — shipped in 0.3 as `scene-dusk`, once the renderer
grew the preset surface to author against (`soryn-ui/src/scene/preset`,
backed by the shared `soryn-scene-preset` loader).

## Pipeline (how these reach the catalog)

The packs go through the same D7.3 review pipeline as any submission —
first-party is a publisher, not a bypass:

```sh
cargo run -p soryn-plugins --bin soryn-plugin-pack -- pack   marketplace/packs/briefing            pack.sorynplug
cargo run -p soryn-plugins --bin soryn-plugin-pack -- submit pack.sorynplug                     marketplace-review/
cargo run -p soryn-plugins --bin soryn-plugin-pack -- approve <submission-id> marketplace-review/ <signing-key.hex> soryn-first-party --first-party
```

`--first-party` is the D7.3 human gate: a person read the report and
confirmed this publisher. With the **dev keypair** (`crates/soryn-plugins/dev-keys/`)
this is the CI smoke; with **production keys** it is the owner's
signing act — same command, different key, per `dev-keys/README.md`
and `docs/marketplace-revenue.md`.

The approved package and its `.sig` land in
`marketplace-review/approved/<submission-id>/`, content-addressed.
`assemble-catalog.sh` copies them under their plugin names and emits
the signed catalog manifest draft.

## What ships vs. what is decided

The draft this tree assembles is everything the D7.4 install path
consumes: `catalog.json` (entries with digests and relative URLs),
`catalog.sig` (the listing's signature), and the package/sidecar pairs.
It verifies end-to-end with `fetch_verified_catalog` +
`install_from_catalog` — the integration test in
`crates/soryn-plugins/tests/first_party_catalog.rs` runs exactly that,
against the dev trust store, on every CI run.

What it does **not** decide: the production key (owner, hardware-
protected — the dev key must never sign a shipped listing), the
serving location for the artifacts (any static host works; the fetch
is HTTPS or `file://`), and marketplace launch timing (owner decision,
tracked in the 0.2 spec).

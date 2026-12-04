# First-party packs

The starter set the marketplace launches with (owner decision,
2026-12-04: seed before launch). Three packs, one per plugin surface,
each small enough to read in one sitting and honest about what it can
do on the capabilities that actually exist:

| Pack            | Host        | Script        | What it demonstrates                    |
| --------------- | ----------- | ------------- | --------------------------------------- |
| `briefing`      | automation  | LuaJIT        | Registry invocation through the automation bridge: `search.query` + `chat.respond` (Pro-gated, degrades on free tier) |
| `usage-pulse`   | automation  | LuaJIT        | The lab pipeline (`lab.usage_analytics`) with no grants of its own |
| `invoice-tally` | plugin host | Rhai          | The `app.v1.fs` facade read path under a manifest-declared grant |

A fourth pack from the seeding proposal — scene-style presets for the
wgpu renderer — is **deliberately absent**: the renderer has no preset
surface to extend (`soryn-ui/src/scene` carries the aurora field and
its motion policy; there is no preset loading anywhere). A pack
pretending otherwise would be stub filler. It belongs in a later stage,
after the renderer grows a preset surface to author against.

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

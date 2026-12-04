# CI smoke staging set — D8.4 provisioning fixtures

The inputs `provision-install.sh` consumes for the CI smoke run: a fresh
temp dir is provisioned and preflighted on every workflow run. Fixtures,
not production — the signing keys here are symlinks into
`crates/soryn-core/dev-keys/` (the CI dev keypair, see that directory's
README). An operator's real staging set has the same file names with
production keys and never lives in this repo.

| File | Role |
| --- | --- |
| `license-payload.json` | Business payload: 5 seats, non-expiring |
| `license-signing-key.hex` | symlink — dev license signing seed |
| `license-pubkey.hex` | symlink — matching public key |
| `policy-payload.json` | admin deny rule: `net.*` denied machine-wide |
| `policy-admin-key.hex` | symlink — dev key as the smoke admin key |
| `policy-pubkey.hex` | symlink — matching public key |
| `seat` | the machine claims seat 3 of 5 |
| `app-binary` | layout stub — preflight checks presence; CI's real binary comes via `SORYN_APP_BINARY`, a real Windows launch is the owner-gated VM run |

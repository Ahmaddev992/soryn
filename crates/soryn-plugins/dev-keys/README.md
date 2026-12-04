# SORYN dev plugin-signing keypair — CI ONLY, NOT PRODUCTION

This keypair exists so `soryn-plugins`' signature-verification tests and CI
can produce validly signed package fixtures. **Anyone with this seed can
sign plugin packages that any dev build trusting this key will accept.**

Rules (per the stage-7 spec, D7.2 — carried over verbatim from the D6.3
license-key rules in `crates/soryn-core/dev-keys/README.md`):

1. **Never use these keys to sign anything shipped to a user.** The
   production publisher keys are generated, stored, and used by the owner
   (EV-cert territory, hardware-protected); they never enter this repo.
2. **Never ship a binary that embeds or loads the dev seed.** The shipped
   app verifies against the production trust store, provided at deploy
   time — not against the dev key committed here.
3. These files are fixtures, not secrets. They are committed deliberately
   so CI can run the full sign/verify/tamper suite without external
   inputs.

| File                  | Contents                                   |
| --------------------- | ------------------------------------------ |
| `dev-signing-key.hex` | Ed25519 seed (32 bytes, hex) — CI fixtures |
| `dev-public-key.hex`  | Matching public key (32 bytes, hex)        |

Regenerating (e.g. after a suspected leak of a test fixture — harmless, but
keep the pair consistent):

```sh
openssl genpkey -algorithm ED25519 -out dev.pem
openssl pkey -in dev.pem -text -noout   # seed = `priv` bytes, pub = `pub` bytes
rm dev.pem
```

Write the seed as one lowercase hex line in `dev-signing-key.hex` and the
public key the same way in `dev-public-key.hex`. The
`dev_keys_ship_as_a_paired_set` test in `crates/soryn-plugins/src/signature.rs`
fails if the two files drift apart.

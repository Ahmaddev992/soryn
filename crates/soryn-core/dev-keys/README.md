# SORYN dev license-signing keypair — CI ONLY, NOT PRODUCTION

This keypair exists so `soryn-core`'s license-validation tests and CI can
produce validly signed license fixtures. **Anyone with this seed can mint a
Pro license for any dev build that trusts this key.**

Rules (per the stage-6 spec, D6.3):

1. **Never use these keys to sign anything shipped to a user.** The
   production signing key is generated, stored, and used by the owner
   (EV-cert territory, hardware-protected); it never enters this repo.
2. **Never ship a binary that embeds or loads the dev seed.** The shipped
   app verifies against the production public key, provided at deploy time
   — not against the dev key committed here.
3. These files are fixtures, not secrets. They are committed deliberately
   so CI can run the full validate/verify/expiry suite without external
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
openssl pkey -in dev.pem -pubout        # if a PEM public key is preferred
rm dev.pem
```

Write the seed as one lowercase hex line in `dev-signing-key.hex` and the
public key the same way in `dev-public-key.hex`. The
`dev_keys_ship_as_a_paired_set` test in `crates/soryn-core/src/license.rs`
fails if the two files drift apart.

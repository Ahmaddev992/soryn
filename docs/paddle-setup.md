# Paddle checkout — owner setup guide (D6.5)

The app-side purchase flow is complete and provider-agnostic in its
mechanics: the tier panel's **Upgrade to Pro** button opens a configured
URL in the user's default browser, and **Import license…** / the paste
field activate a signed license file through the offline Ed25519
validator (`crates/soryn-core/src/license.rs`). What this document
covers is everything that stays on your side of the line: the Paddle
account, the checkout URL configuration, and license fulfillment.

**The privacy invariant, restated:** the app never sees payment data.
There is no Paddle SDK, no API client, no webhook receiver, and no
telemetry in the codebase. The one network touch from the app is the OS
opening the checkout URL. Everything commercial — payment, tax, fraud,
receipts — happens on Paddle's hosted page, as merchant of record.

---

## 1. Sandbox account (start here)

1. Create a **Paddle Sandbox** account at <https://sandbox-vendors.paddle.com/>
   (sandbox is free and fully simulates checkout without moving money).
2. In Sandbox → **Checkout**, note your **default checkout domain**
   (`sandbox-buy.paddle.com` for sandbox; `buy.paddle.com` for
   production) and create a **product + price** for SORYN Pro.
3. Generate a **transaction-level checkout link** (Paddle → Checkout →
   Website tokens → checkout link), or use the hosted-checkout URL
   format Paddle's dashboard shows for the product.

## 2. Pricing — placeholder only

**No real price point is decided.** The architecture spec's open
question (recommended default carried in the 0.2 spec's decision table)
is not confirmed, and nothing in the app or docs may state a price.

> **PLACEHOLDER (stage-1 D1.3):** the final Pro price line lands here
> when the owner decision records it — no price is invented before
> then.

While testing, configure a **clearly-test placeholder price** in the
Paddle Sandbox dashboard — e.g. an amount you would never ship, so a
screenshot can't be mistaken for a price announcement. Suggested
placeholder: **$1.00 / month, named "SORYN Pro — TEST PLACEHOLDER"**.
Replace it with the real price only after the owner decision lands
(before stage-6 launch, per the 0.2 spec's decision table).

## 3. Pointing an install at checkout

The checkout URL is **configuration, not code** — sandbox and
production differ only by this value, no rebuild required.

In `soryn.toml` (exe-adjacent, or the working directory; `SORYN_CONFIG`
overrides the path):

```toml
[settings]
checkout_url = "https://sandbox-buy.paddle.com/checkout/..."   # sandbox
# checkout_url = "https://buy.paddle.com/checkout/..."         # production
```

`SORYN_CHECKOUT_URL` overrides the value per run (CI convenience, same
precedence rule as `SORYN_TIER`). An absent/blank value is the honest
zero-config state: the upgrade button reports "no checkout URL is
configured" instead of pretending. Only `http`/`https` URLs are
accepted — anything else is rejected before the browser launcher sees
it.

## 4. License fulfillment (owner-side)

When a Paddle checkout completes, you must issue the customer a signed
license file. **This step stays entirely on your side** — the app never
talks to Paddle and never receives anything but the license file you
send.

1. **Production keypair.** Generate an Ed25519 keypair and keep the
   private key offline/hardware-protected (EV-cert territory, same
   discipline as the driver signing key). It never enters this repo.
   The **public key** is deploy-time configuration: set
   `SORYN_LICENSE_PUBKEY` (hex-encoded) for installs that must verify
   licenses.
2. **The dev keypair is NOT production.** `crates/soryn-core/dev-keys/`
   exists only so CI can run the validation suite; anyone with that
   seed can mint a license any dev build trusts (see
   `dev-keys/README.md`). Never sign a customer license with it, and
   never ship a binary that trusts it.
3. **Issue the license.** The file is a JSON document: the payload
   (license id, tier `"pro"`, `issued_at`, optional `expires_at`) plus
   a hex Ed25519 signature over the payload's canonical serde JSON
   serialization. `soryn_core::license::sign_payload` is the exact
   signer; a small owner-side CLI or script around it is the intended
   fulfillment tool (not shipped in the app).
4. **Deliver it.** Paddle's fulfillment email (custom attachment or
   link from your own distribution bucket) hands the customer the
   `license.json`. The customer activates it in-app: tier panel →
   **Import license…** (file picker) or paste the file's contents →
   **Activate**. Validation is offline; success flips the install to
   Pro and persists the tier in `soryn.toml`.

## 5. What the app does and does not do

| | |
|---|---|
| Opens the configured checkout URL in the default browser | ✅ (the only network touch, performed by the OS) |
| Verifies a signed license file offline (Ed25519, expiry) | ✅ |
| Persists tier state locally (`soryn.toml`) | ✅ |
| Any Paddle API call, webhook, SDK, or JS from the client | ❌ never |
| Any telemetry, phone-home, or account system | ❌ never |
| Sees payment data of any kind | ❌ never |
| Locks user data out when a license fails | ❌ never — degrades to free, typed |

## 6. Go-live checklist

- [ ] Paddle production account approved (merchant of record)
- [ ] Real price point decided by the owner (decision table, 0.2 spec)
- [ ] Production Ed25519 keypair generated and stored offline
- [ ] `SORYN_LICENSE_PUBKEY` set on production installs
- [ ] Production checkout URL set in shipped `soryn.toml` (or left
      blank until launch — the button degrades honestly)
- [ ] Fulfillment flow tested end-to-end in sandbox: checkout → license
      issued → imported in-app → tier flips to Pro → restart keeps Pro

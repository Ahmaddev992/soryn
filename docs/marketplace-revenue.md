# Marketplace revenue — the 70/30 split (D7.5)

Stage-7 deliverable D7.5: how a marketplace purchase becomes money for a
creator and the platform, and how it becomes an entitlement the app
honors. Two rules shape everything below, and both are locked decisions
from the architecture spec and the stage-6 D6.5 work:

1. **The app never sees payment data.** Checkout happens on the
   payment processor's hosted page (Paddle, per `docs/paddle-setup.md`
   and `soryn-core::checkout`). The app's only involvement is opening
   the URL in the user's browser. There is no Paddle SDK, no API
   client, no webhook receiver, no telemetry in the codebase.
2. **No network touch in accounting.** Revenue accounting runs in the
   same owner-run local tooling as the D7.3 review pipeline — an
   append-only JSONL ledger over local files, no hosted service.

## What a purchase record is

After the external checkout confirms, the owner records the purchase:

```bash
soryn-plugin-pack purchase ./marketplace-review/ purchase.json
```

`purchase.json` is the minimum reconciliation needs and nothing that
belongs to a buyer (`crates/soryn-plugins/src/split.rs`):

| Field                | Meaning                                                          |
| -------------------- | ---------------------------------------------------------------- |
| `purchase_id`        | The checkout's order id — recorded exactly once, ever            |
| `plugin_name`        | The purchased plugin's manifest name                             |
| `package_sha256`     | The exact `.sorynplug` bytes the purchase fulfills               |
| `license_id`         | The D6.3 license id this purchase fulfills (the grant join key)  |
| `gross_minor`        | Gross amount in the currency's minor units (cents for USD)       |
| `currency`           | ISO 4217 code — totals are never mixed across currencies         |
| `checkout_reference` | The processor's transaction reference, kept opaque               |
| `recorded_at_unix`   | When the record was written                                      |

No card numbers, no buyer identity, no parsed payment payloads. The
moment code interprets payment references, it is a payment client —
which is exactly what the app must never become.

## The split

70/30 creator/platform, fixed by the architecture spec's monetization
model. Amounts are integers in minor units; the split is pure integer
math in `split::attribute_split`:

- **Creator share** = floor(gross × 70%). Rounding favors the platform
  by at most one minor unit — the operator runs the books, so a
  creator's entitlement is never overstated.
- **Platform share** = gross − creator share. The two shares always
  sum to the gross exactly: nothing is lost to rounding, and the
  attribution is reproducible from the gross alone.

The formula splits the amount into whole hundreds and a remainder
before scaling, so it cannot overflow for any `u64` gross.

A zero-amount purchase is a typed error (`revenue_split`), not a zero
attribution: free plugins carry no purchase record at all.

## The ledger

Purchases land on the review store's append-only ledger
(`marketplace-review/ledger.jsonl`), as a `Purchased` action carrying
the derived attribution itself. Approval and the revenue it earns are
auditable in one file. A duplicate `purchase_id` fails typed — the
double-approval rule applied to money.

Replay the ledger into totals:

```bash
soryn-plugin-pack split ./marketplace-review/
# USD: 3 purchases — gross 9398, creator 6598, platform 2800 (minor units)
```

Totals are grouped per currency; a mixed-currency total is a wrong
total, so the summary's shape refuses to produce one.

## The grant path: purchase → entitlement

A purchase's purpose is the entitlement it fulfills. The grant flows
through the stage-6 model — never a parallel mechanism:

```
purchase record (owner tooling, this ledger)
  └─ names license_id
       └─ owner issues the D6.3 signed license for that id
            (owner tooling signs; the shipped app never signs)
       └─ app validates the license offline (LicenseValidator)
            └─ Entitlements resolved (D6.2, entitlement.rs)
                 └─ installed on the registry at assembly
                      └─ CapabilityRegistry::invoke enforces the tier
                         beside the scope check — the one choke point
```

License failure degrades to free tier, typed — a lapsed marketplace
purchase never locks anyone out of data (the stage-6 rule, unchanged).

This chain is pinned end to end by
`split::tests::purchased_license_grants_pro_through_the_registry_check`:
a purchase record, an owner-issued license, offline validation, and a
Pro-locked capability that denies on free tier and runs once the grant
is installed.

## Marketplace launch timing

Owner decision (0.2 spec): launch after the catalog ships with a
seeded set of first-party packs. The accounting above is the
infrastructure that launch relies on; it makes no promise about when
prices go live.

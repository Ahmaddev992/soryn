#!/usr/bin/env bash
# Assemble the D7.4 signed-catalog manifest draft from the packs under
# marketplace/packs/ — the owner's tooling shape, runnable today with the
# CI dev keypair and unchanged when production keys arrive (the key file
# is an argument, never a constant in the tree).
#
#   assemble-catalog.sh <key.hex> <publisher-id> [out-dir]
#
# For each pack: pack → submit → report → approve (first-party gate).
# The approved package/sidecar pair is copied under the plugin's name,
# the catalog manifest lists it with its digest and relative URLs, and
# the listing itself is signed — the same two-signature shape D7.4's
# install path verifies.
#
# Output (under out-dir, default marketplace/catalog-draft/):
#   catalog.json      — the listing, canonical field order
#   catalog.sig       — the listing's Ed25519 signature sidecar
#   <name>.sorynplug  — each approved package, bytes untouched
#   <name>.sorynplug.sig — its publisher signature sidecar
set -euo pipefail

KEY_FILE=$1
PUBLISHER=$2
OUT=${3:-marketplace/catalog-draft}
PACKS=marketplace/packs
STORE=marketplace-review

BIN="cargo run -q -p soryn-plugins --bin soryn-plugin-pack --"

mkdir -p "$OUT"
for pack in "$PACKS"/*/; do
    name=$(basename "$pack")
    echo "== $name =="
    # Pack through pack_verified: a successful pack is one whose bytes
    # parse back and agree with their manifest.
    $BIN pack "$pack" "pack.sorynplug"
    # Submit: runs the automated checks; the id is the package digest.
    out=$($BIN submit pack.sorynplug "$STORE")
    id=$(printf '%s' "$out" | sed -n 's/^submission \([0-9a-f]*\)$/\1/p')
    test -n "$id" || { echo "could not parse submission id from: $out" >&2; exit 1; }
    $BIN report "$id" "$STORE"
    # Approve: the human gate for a first-time publisher, the D7.3 rule.
    $BIN approve "$id" "$STORE" "$KEY_FILE" "$PUBLISHER" --first-party
    # Ship the approved bytes under the plugin's name — content-identical
    # to what the pipeline signed (never modified post-signing).
    cp "$STORE/approved/$id/package.sorynplug" "$OUT/$name.sorynplug"
    cp "$STORE/approved/$id/package.sorynplug.sig" "$OUT/$name.sorynplug.sig"
    digest=$(sha256sum "$OUT/$name.sorynplug" | cut -d' ' -f1)
    version=$(grep -m1 '^version' "$pack/plugin.toml" | sed 's/.*= *"\(.*\)"/\1/')
    description=$(grep -m1 '^description' "$pack/plugin.toml" | sed 's/.*= *"\(.*\)"/\1/')
    # One JSON line per pack; the canonical manifest is rendered from
    # these by the step below (jq-free: printf the field order the
    # struct serializes in — name, display_name, description, version,
    # package_sha256, package_url, signature_url).
    printf '{"name":"%s","display_name":"%s","description":"%s","version":"%s","package_sha256":"%s","package_url":"./%s.sorynplug","signature_url":"./%s.sorynplug.sig"}\n' \
        "$name" "$name" "$description" "$version" "$digest" "$name" "$name" \
        >> "$OUT/entries.jsonl"
    rm -f pack.sorynplug
done

# The catalog manifest: format_version 1, entries in name order — the
# order CatalogManifest::validate enforces the reader expects, and the
# order the bytes are signed in.
printf '{"format_version":1,"plugins":[' > "$OUT/catalog.json"
first=true
sort "$OUT/entries.jsonl" | while IFS= read -r line; do
    if [ "$first" = true ]; then
        first=false
    else
        printf ',' >> "$OUT/catalog.json"
    fi
    printf '%s' "$line" >> "$OUT/catalog.json"
done
printf ']}' >> "$OUT/catalog.json"
rm -f "$OUT/entries.jsonl"

# Sign the listing's exact bytes — the second of the two signatures.
sigjson=$($BIN sign-catalog "$OUT/catalog.json" "$KEY_FILE")
printf '%s' "$sigjson" > "$OUT/catalog.sig"

echo "catalog draft:"
echo "  $OUT/catalog.json + $OUT/catalog.sig"
ls -1 "$OUT"

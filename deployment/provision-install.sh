#!/usr/bin/env bash
# D8.4 — unattended license/policy pre-provisioning for a SORYN install.
#
#   provision-install.sh <install-dir> <staging-dir>
#
# Stages the deployment artifacts an IT operator prepares (a share, a
# USB drive, a config-management checkout) into a fresh install dir, then
# runs `soryn-provision preflight` to prove the layout verifies before
# first boot. Every step is offline: file reads, signature checks, no
# network, no management plane — the privacy invariant in tooling form.
#
# Staging-dir contents:
#   license-payload.json      — required: the Business/Pro license payload
#   license-signing-key.hex   — required: Ed25519 seed (hex) for the license
#   license-pubkey.hex        — required: the public key installs verify against
#   seat                      — optional: 1-based seat activation (Business)
#   policy-payload.json       — optional trio: admin policy pre-configuration
#   policy-admin-key.hex      —   (all three present = policy provisioned;
#   policy-pubkey.hex         —    any one missing = provisioning error)
#   app-binary                — optional: the soryn-ui(.exe) file to install
#
# Keys are arguments/files, never constants in the tree (the
# `assemble-catalog.sh` rule). A wiped install dir is deliberate: this
# script provisions, it never merges into an existing install.
#
# The CI smoke run uses the committed fixtures under smoke-staging/ with
# the soryn-core dev keypair (dev-keys/README.md: fixtures, never
# production). The clean-Windows-machine run itself is owner-gated.
set -euo pipefail

INSTALL_DIR=${1:-}
STAGING_DIR=${2:-}
[ -n "$INSTALL_DIR" ] && [ -n "$STAGING_DIR" ] \
    || { echo "usage: provision-install.sh <install-dir> <staging-dir>" >&2; exit 1; }
case "$INSTALL_DIR" in /|/home|/usr*) echo "refusing to provision into '$INSTALL_DIR'" >&2; exit 1;; esac

require() {
    [ -f "$1" ] || { echo "provisioning error: staging dir must contain $1" >&2; exit 1; }
}

require "$STAGING_DIR/license-payload.json"
require "$STAGING_DIR/license-signing-key.hex"
require "$STAGING_DIR/license-pubkey.hex"

# soryn-provision is in-tree tooling; build if not already present.
BIN="target/debug/soryn-provision"
if [ ! -x "$BIN" ]; then
    cargo build -q -p soryn-core --bin soryn-provision
fi

# Clean layout: wipe and recreate, so a re-run is reproducible.
rm -rf "$INSTALL_DIR"
mkdir -p "$INSTALL_DIR"

if [ -n "${SORYN_APP_BINARY:-}" ] && [ -f "$SORYN_APP_BINARY" ]; then
    # CI (and any operator with a build tree) installs the real binary; it
    # wins over a staging stub so the smoke run boots the actual app shape.
    cp "$SORYN_APP_BINARY" "$INSTALL_DIR/soryn-ui"
    echo "installed app binary from SORYN_APP_BINARY ($SORYN_APP_BINARY)"
elif [ -f "$STAGING_DIR/app-binary" ]; then
    cp "$STAGING_DIR/app-binary" "$INSTALL_DIR/soryn-ui"
    echo "installed app binary"
fi

echo "== license pre-provisioning =="
"$BIN" sign-license \
    "$STAGING_DIR/license-payload.json" \
    "$STAGING_DIR/license-signing-key.hex" \
    "$INSTALL_DIR/license.json"

SEAT_ARGS=()
if [ -f "$STAGING_DIR/seat" ]; then
    SEAT=$(tr -d '[:space:]' < "$STAGING_DIR/seat")
    case "$SEAT" in ''|*[!0-9]*) echo "provisioning error: seat file must hold a 1-based integer" >&2; exit 1;; esac
    SEAT_ARGS=("$SEAT")
    echo "seat activation: $SEAT"
fi

POLICY_STAGED=0
for f in policy-payload.json policy-admin-key.hex policy-pubkey.hex; do
    [ -f "$STAGING_DIR/$f" ] && POLICY_STAGED=$((POLICY_STAGED + 1))
done
if [ "$POLICY_STAGED" -eq 3 ]; then
    echo "== policy pre-configuration =="
    "$BIN" sign-policy \
        "$STAGING_DIR/policy-payload.json" \
        "$STAGING_DIR/policy-admin-key.hex" \
        "$INSTALL_DIR/policy.json"
elif [ "$POLICY_STAGED" -ne 0 ]; then
    echo "provisioning error: policy pre-configuration needs all three of policy-payload.json, policy-admin-key.hex, policy-pubkey.hex" >&2
    exit 1
fi

echo "== preflight =="
"$BIN" preflight "$INSTALL_DIR" \
    "$STAGING_DIR/license-pubkey.hex" \
    "$STAGING_DIR/policy-pubkey.hex" \
    "${SEAT_ARGS[@]}"

echo "== deploy-time environment (record for the install runbook) =="
echo "SORYN_LICENSE_PUBKEY=$(cat "$STAGING_DIR/license-pubkey.hex")"
if [ "$POLICY_STAGED" -eq 3 ]; then
    echo "SORYN_POLICY_PUBKEY=$(cat "$STAGING_DIR/policy-pubkey.hex")"
fi
if [ -f "$STAGING_DIR/seat" ]; then
    echo "SORYN_LICENSE_SEAT=$SEAT"
fi

echo "provision-install: $INSTALL_DIR provisioned and verified"

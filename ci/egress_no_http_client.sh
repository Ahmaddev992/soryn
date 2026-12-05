#!/usr/bin/env bash
# D6.5 structural check: the default (non-download) build of soryn-ui
# must not carry a general HTTP client. The fully-local invariant is
# enforced at runtime by the armed egress guard (crates/soryn-egress)
# and by the CI audit suites; this check adds the static half — no
# HTTP client is even linked in the default tree, so a violation needs
# a deliberate new dependency, which fails here at review time.
#
# tonic/hyper stay allowed: the lab sidecar's gRPC transport is a
# local-only path whose dials run through the guarded funnel. The
# `download` feature's reqwest is non-default (the main job's
# feature-gated step covers it) and must not appear here.
set -euo pipefail
cd "$(dirname "$0")/.."

tree="$(cargo tree -p soryn-ui -e normal)"

# The known general HTTP clients; extend the list on sight. Unanchored:
# cargo-tree's `|-- ` connectors vary, and ` vX.Y.Z` is specific enough.
clients='reqwest|ureq|attohttpc|isahc|surf|curl-ez|http-req'

hits="$(echo "$tree" | grep -E "($clients) v[0-9]" || true)"
if [ -n "$hits" ]; then
  echo "FAIL: a general HTTP client is in the default soryn-ui dependency tree:" >&2
  echo "$hits" >&2
  exit 1
fi
echo "ok: no general HTTP client in the default soryn-ui tree"

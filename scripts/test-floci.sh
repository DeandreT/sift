#!/usr/bin/env bash
# Run with bash from a host with a local Linux Docker engine.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec bash scripts/with-floci.sh \
    cargo test --locked -p sift-backend --test live "$@" floci_messaging_round_trip -- --exact --ignored --nocapture

#!/usr/bin/env bash
# The two fixture engines give the same-named queues independent broker state.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
exec bash scripts/with-floci.sh bash -c '
    export SIFT_TEST_FLOCI_SECOND_CONNECTION_STRING=$SIFT_TEST_FLOCI_CONNECTION_STRING
    exec bash scripts/with-floci.sh cargo test --locked -p sift-backend --test live "$@" \
        floci_routed_replay_two_brokers -- --exact --ignored --nocapture
' _ "$@"

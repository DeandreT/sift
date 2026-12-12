#!/usr/bin/env bash
# Use the same private Secret Service setup documented for CLI loopback tests.
set -euo pipefail

vault_dir=$1
shift
mkdir -m 700 "$vault_dir"
mkdir -m 700 "$vault_dir"/{home,config,data,cache,runtime}

# Keep the installed Rust toolchain available under the isolated HOME.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$vault_dir/home" XDG_CONFIG_HOME="$vault_dir/config"
export XDG_DATA_HOME="$vault_dir/data" XDG_CACHE_HOME="$vault_dir/cache"
export XDG_RUNTIME_DIR="$vault_dir/runtime" SIFT_CLI_TEST_PRIVATE_VAULT=1
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET XAUTHORITY MIR_SOCKET XDG_SESSION_TYPE
unset DBUS_SESSION_BUS_ADDRESS GNOME_KEYRING_CONTROL
exec dbus-run-session -- bash -c '
    set -euo pipefail
    gnome-keyring-daemon --foreground --unlock --components=secrets \
        >/dev/null 2>&1 <<<fixture-password &
    daemon=$!
    cleanup() {
        kill "$daemon" 2>/dev/null || true
        wait "$daemon" 2>/dev/null || true
    }
    trap cleanup EXIT
    gdbus wait --session --timeout 15 org.freedesktop.secrets
    # Bind the final collection-lock test to this disposable bus.
    export SIFT_TEST_PRIVATE_BUS="$DBUS_SESSION_BUS_ADDRESS"
    "$@"
' bash "$@"

#!/usr/bin/env bash
# Run the Linux desktop workflow against a fresh Floci fixture.
set -euo pipefail

if (( $# != 1 )); then
    echo "Usage: bash scripts/test-packaged-desktop.sh path/to/sift-*.tar.gz" >&2
    exit 2
fi

archive=$(realpath -- "$1")
test -f "$archive"
test -f "$archive.sha256"
if [[ -n ${SIFT_DESKTOP_SCREENSHOT:-} ]]; then
    SIFT_DESKTOP_SCREENSHOT=$(realpath -m -- "$SIFT_DESKTOP_SCREENSHOT")
    test ! -e "$SIFT_DESKTOP_SCREENSHOT"
    command -v import >/dev/null || { echo "Screenshot mode requires ImageMagick import" >&2; exit 1; }
    export SIFT_DESKTOP_SCREENSHOT
fi
cd "$(dirname "${BASH_SOURCE[0]}")/.."

python=${PYTHON:-python3}
"$python" -c 'import gi; gi.require_version("Atspi", "2.0"); from gi.repository import Atspi'
for dependency in Xvfb xauth xvfb-run dbus-run-session gdbus gnome-keyring-daemon xdotool; do
    command -v "$dependency" >/dev/null || { echo "Missing $dependency" >&2; exit 1; }
done
registry_service=/usr/share/dbus-1/accessibility-services/org.a11y.atspi.Registry.service
# The binary is in /usr/lib or /usr/libexec depending on the distro.
registry=$(sed -n 's/^Exec=\([^ ]*\).*/\1/p' "$registry_service")
test -x "$registry" || { echo "Missing the AT-SPI registry executable" >&2; exit 1; }
launcher=${SIFT_ATSPI_LAUNCHER:-$(sed -n 's/^Exec=\([^ ]*\).*/\1/p' /usr/share/dbus-1/services/org.a11y.Bus.service)}
test -x "$launcher" || { echo "Missing the AT-SPI bus launcher" >&2; exit 1; }

sandbox=$(mktemp -d "${TMPDIR:-/tmp}/sift-desktop.XXXXXXXX")
trap 'rm -rf -- "$sandbox"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -m 700 "$sandbox"/{config,data,cache,state,runtime,tmp}

# Do not inherit the operator's display, accessibility bus, profile, GPU or
# credential session. The new D-Bus session belongs to the virtual display.
export SIFT_CONFIG_DIR="$sandbox/config"
export SIFT_DESKTOP_SANDBOX="$sandbox"
export SIFT_ATSPI_REGISTRY="$registry"
export SIFT_ATSPI_LAUNCHER="$launcher"
exec_env=(
    env -u DISPLAY -u XAUTHORITY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET
    -u XDG_SESSION_TYPE -u DBUS_SESSION_BUS_ADDRESS -u AT_SPI_BUS_ADDRESS
    -u GNOME_KEYRING_CONTROL -u NO_AT_BRIDGE -u RUST_LOG
    HOME="$sandbox" XDG_CONFIG_HOME="$sandbox/config" XDG_DATA_HOME="$sandbox/data"
    XDG_CACHE_HOME="$sandbox/cache" XDG_STATE_HOME="$sandbox/state"
    XDG_RUNTIME_DIR="$sandbox/runtime" TMPDIR="$sandbox/tmp"
    GSETTINGS_BACKEND=memory LIBGL_ALWAYS_SOFTWARE=1 RUST_LOG=warn,sift_ui=info,sift=info
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
)
bash scripts/with-floci.sh timeout --kill-after=10s 4m \
    "${exec_env[@]}" xvfb-run -a -s "-screen 0 1600x1000x24" \
    dbus-run-session -- "$python" -B scripts/test-packaged-desktop.py "$archive"

if [[ -n ${SIFT_DESKTOP_SCREENSHOT:-} ]]; then
    install -m 600 -- "$sandbox/screenshot.png" "$SIFT_DESKTOP_SCREENSHOT"
fi

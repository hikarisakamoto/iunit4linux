#!/usr/bin/env bash
# Install the Rust build of the Antec display service. Build first, as yourself
# (root may not have a Rust toolchain):
#
#     cargo build --release
#     sudo ./install.sh
#
# Uses the same udev rule and systemd unit as the Python daemon, so it replaces
# that service if it is installed; only the unit's ExecStart differs.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
shared="$here/../../.tutorial"
bin="$here/target/release/antec-display"

if [[ $EUID -ne 0 ]]; then
    echo "run with sudo" >&2
    exit 1
fi
if [[ ! -x $bin ]]; then
    echo "$bin not found: run 'cargo build --release' first, without sudo" >&2
    exit 1
fi

unit="$(mktemp)"
trap 'rm -f "$unit"' EXIT
sed 's|^ExecStart=.*|ExecStart=/usr/local/bin/antec-display|' \
    "$shared/antec-display.service" >"$unit"

install -m 0755 "$bin"                           /usr/local/bin/antec-display
install -m 0644 "$shared/70-antec-display.rules" /etc/udev/rules.d/70-antec-display.rules
install -m 0644 "$unit"                          /etc/systemd/system/antec-display.service

udevadm control --reload-rules
udevadm trigger --subsystem-match=hidraw

systemctl daemon-reload
systemctl enable antec-display.service
# restart, not start: a running service would otherwise keep the old binary.
systemctl restart antec-display.service

echo
systemctl --no-pager --full status antec-display.service || true

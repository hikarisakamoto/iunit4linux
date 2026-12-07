# antec-display (Rust)

A Rust port of [`antec-display.py`](../../.tutorial/antec-display.py): it reads
the CPU and GPU temperatures from `hwmon` and writes them to the Antec case
panel (USB HID `2022:0522`) once a second. The protocol, the sensor heuristics
and the udev/systemd setup are described in
[`.tutorial/README.md`](../../.tutorial/README.md) and `foundations.html`.

## Build and test

```sh
cargo build --release
cargo test                # fakes /sys and /dev in temp dirs; no hardware or root needed
cargo test --release
cargo clippy --all-targets
```

The binary depends on `signal-hook` (SIGINT/SIGTERM) and `libc` (errno values).

## Install

```sh
cargo build --release
sudo ./install.sh
journalctl -u antec-display -f
```

`install.sh` installs `target/release/antec-display` to `/usr/local/bin` and
reuses the repo's udev rule and systemd unit with `ExecStart` pointed at the
binary. If the Python service is installed, this replaces it under the same
unit name. You can delete the leftover `/usr/local/bin/antec-display.py`.

`install.sh` needs a terminal for sudo's password prompt. Run it in a terminal
window, or give sudo a graphical prompt with `SUDO_ASKPASS` and `sudo -A`.

Tested on the real panel under systemd: the temperatures update every second,
and `systemctl stop antec-display` blanks the panel. A blanked panel shows no
digits at all, so it looks switched off until the service starts again.

## Uninstall

```sh
sudo systemctl disable --now antec-display
sudo rm -f /usr/local/bin/antec-display /usr/local/bin/antec-display.py \
           /etc/systemd/system/antec-display.service \
           /etc/udev/rules.d/70-antec-display.rules
sudo systemctl daemon-reload && sudo udevadm control --reload-rules
```

## Configuration

These are the same environment variables as the Python daemon. Set them in a
systemd drop-in:

```ini
# /etc/systemd/system/antec-display.service.d/override.conf
[Service]
Environment=ANTEC_INTERVAL=2
```

`sudo systemctl edit antec-display` creates that file in an editor. Without a
terminal, write it with `sudo install -D -m 0644` and run
`sudo systemctl daemon-reload && sudo systemctl restart antec-display`. The
drop-in survives `install.sh`, which only replaces the unit file itself.

| Variable           | Default                           | Meaning                                  |
|--------------------|-----------------------------------|------------------------------------------|
| `ANTEC_CPU_SENSOR` | `k10temp` Tctl, else `coretemp` package | Path to a `temp*_input` file       |
| `ANTEC_GPU_SENSOR` | `amdgpu` edge, discrete card      | Path to a `temp*_input` file             |
| `ANTEC_INTERVAL`   | `1.0`                             | Seconds between updates, (0, 3600]       |

An empty variable is treated as unset. An invalid `ANTEC_INTERVAL` stops the
daemon at startup: the panel stays dark, systemd retries every 5 s, and
`journalctl -u antec-display` shows why. Very small intervals are accepted, but
below about 0.5 s they add USB writes with no visible benefit.

## Differences from the Python daemon

In the common case (one CPU sensor driver, one or two `amdgpu` devices, one
panel), both daemons pick the same sensors and device. They send the same bytes
except at exact half-tenths. These behaviours differ:

- Halves round away from zero, as in the Go port and the Rust tutorial: a
  k10temp reading of 44.250 °C shows 44.3. Python rounds halves to even and
  shows 44.2.
- If no input has the preferred label, the lowest-numbered input is used
  (`temp2` before `temp10`). Python takes the first in string order.
- Ties between `hwmon`/`hidraw` directories go to the lowest number (`hwmon2`
  before `hwmon10`), not the first in string order.
- The device must be on the USB bus (`HID_ID=0003:...`). Python matches the
  vendor and product IDs on any bus.
- A sensor that cannot be read or parsed blanks its half of the panel. Python
  treated this as a display error and reopened the device, or crashed on a
  parse error.
- If the device cannot be opened (for example, permission denied), the daemon
  retries every 2 s. Python exited and was restarted by systemd.
- Repeated errors are logged when they start, change or clear, not every second.
- SIGQUIT stops the daemon the same way as SIGINT and SIGTERM. A second signal
  exits immediately, without waiting to blank the panel.
- On shutdown the panel is blanked even if it had been closed after an error:
  the daemon runs discovery once more. Python skipped the blank in that case.
- Each report goes out in one `write()`, and a short write counts as an error,
  so the remainder is never sent as a second report.

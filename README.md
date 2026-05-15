# ios-notif-forward

Forward iPhone notifications to Linux desktops over Bluetooth using [ANCS](https://developer.apple.com/library/archive/documentation/CoreBluetooth/Reference/AppleNotificationCenterServiceSpecification/Introduction/Introduction.html).

Designed for a home server setup: a always-on machine in Bluetooth range of your phone runs the daemon, and any number of desktop machines on the LAN subscribe to it and display notifications locally via `notify-send`.

```
iPhone
  │ Bluetooth LE (ANCS)
  ▼
iosd (server)  ──── LAN (mDNS + TCP) ────▶  ios-client → notify-send
                                        ────▶  ios-client → notify-send
```

Forked from [impiaaa/ios-notif-forward](https://github.com/impiaaa/ios-notif-forward).

## How it works

- `iosd` connects to a paired iPhone via Bluetooth LE and subscribes to its Apple Notification Center Service (ANCS). It listens on a random TCP port and advertises that port via mDNS as `_ios-notif._tcp`.
- `ios-client` browses mDNS to find `iosd` automatically, connects, and calls `notify-send` for each incoming notification. It reconnects automatically if the connection drops.
- Notifications are pushed as newline-delimited JSON, e.g. `{"event":"added","uid":12345,"title":"Messages","body":"Hey"}`.

## Dependencies

### Arch Linux

```sh
sudo pacman -S rust dbus
```

### Debian/Ubuntu

```sh
sudo apt install cargo libdbus-1-dev pkg-config
```

`notify-send` is required on any machine running `ios-client` (`libnotify` on most distros).

## Pairing

Your server must be paired with the iPhone before running `iosd`. Initiate from the phone for best results:

```sh
bluetoothctl
power on
agent on
discoverable on
```

Then on the iPhone go to **Settings → Bluetooth** and tap your server in the list. Confirm the PIN on both sides, then in `bluetoothctl`:

```sh
trust AA:BB:CC:DD:EE:FF
```

Future connections happen automatically when the phone is in range.

The first time `iosd` connects, iOS will prompt you to allow the computer to receive notifications — tap **Allow**.

## Building

```sh
cargo build --release
```

## Installing

```sh
make install   # builds release binaries, installs iosd as a system service and ios-client as a user service
make enable    # starts and enables both services
```

`install-daemon` writes to `/etc/systemd/system/` and needs sudo (the Makefile handles this). `install-client` installs to `~/.config/systemd/user/` without sudo.

To install only one half:

```sh
make install-daemon   # server only
make install-client   # desktop only
```

To uninstall:

```sh
make uninstall
```

## Running manually

**Server:**
```sh
cargo run --bin iosd
# if you have multiple Bluetooth adapters:
cargo run --bin iosd -- --adapter hci0
```

**Client (any machine on the LAN):**
```sh
cargo run --bin ios-client
```

## Bluetooth adapter selection

If your server has multiple Bluetooth adapters, specify which one to use:

```sh
iosd --adapter hci0
```

The name is matched as a prefix against the adapter info string. With one adapter, the flag can be omitted.

To make this permanent, edit the `ExecStart` line in `/etc/systemd/system/iosd.service` after installing.

## Notes

- `iosd` runs as your user (set at `make install` time) so it inherits bluetooth group membership. If it fails to open the adapter, check that your user is in the `bluetooth` group: `sudo usermod -aG bluetooth $USER` then re-login.
- `ios-client` is a systemd user service tied to `graphical-session.target`, so it starts with your desktop session and stops when you log out.
- Notification dismissal (closing a desktop notification when you dismiss it on the phone) is not yet implemented.

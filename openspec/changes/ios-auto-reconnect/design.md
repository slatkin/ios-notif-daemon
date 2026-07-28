## Context

`iosd` is a Rust daemon that uses BlueZ (via the `bluer` crate over D-Bus) as a BLE central. It connects to a paired iPhone, discovers the ANCS service, and subscribes to notification events. Currently the daemon:

1. Enumerates known devices at startup and monitors adapter events.
2. Passively waits for `Connected(true)` events to begin ANCS subscription.
3. On `Connected(false)`, exits the watch loop for that device — but never reconnects.

The daemon runs on a wired Proxmox server (`pve`) that stays in Bluetooth range of the phone indefinitely. It is expected to maintain a persistent connection across reboots of both sides.

Investigation on the live system (BlueZ 5.82, kernel 7.0.14) confirmed the device is paired, bonded, and trusted, but after a disconnect `iosd` made zero reconnection attempts over 8 days of uptime.

## Goals / Non-Goals

**Goals:**
- After a disconnect, `iosd` automatically reconnects to the trusted iPhone without manual intervention.
- Reconnection uses the bonded LE key (no user interaction or pairing prompts).
- Retry logic handles transient failures (phone out of range, temporary BLE stack issues) with backoff.
- Minimal change to existing ANCS subscription logic — reuse `manage_device` / `watch_device` flow.
- Discovery is scoped: only the target iPhone's address triggers a connect attempt.

**Non-Goals:**
- Supporting multiple phones simultaneously.
- Automatic pairing of new phones (pairing remains manual, as documented in README).
- BLE advertisement filtering at the kernel/controller level (BlueZ discovery is sufficient for this use case).
- mDNS re-advertising on reconnect (already static per-process).
- iOS-side changes (none possible from a Linux central).

## Decisions

### D1: Active reconnection via `device.connect()` rather than relying on BlueZ `AutoConnect`

**Choice**: `iosd` calls `device.connect()` directly using `bluer`.

**Rationale**: `AutoConnect` is a BlueZ policy hint stored in the device's `info` file that may or may not trigger reliably depending on BlueZ version and adapter state. An explicit `connect()` call in the daemon is deterministic, observable in logs, and testable. It also gives the daemon control over retry timing and error handling.

**Alternative considered**: Editing `/var/lib/bluetooth/.../info` to set `AutoConnect=true`. Rejected because it's an undocumented internal file format, BlueZ may overwrite it, and it provides no feedback to the daemon.

### D2: Discovery-scoped connection — start discovery, filter by address, connect

**Choice**: When the phone is disconnected, start BLE discovery on the adapter. When a device with the iPhone's address appears in adapter events, call `device.connect()`. Stop discovery after connection succeeds or after a configurable timeout.

**Rationale**: BlueZ's `DeviceAdded` / `DeviceFound` events fire for discovered devices. By filtering on the known iPhone address, we avoid connecting to unrelated devices. Discovery is cheap on a wired server.

**Alternative considered**: Periodic polling (`device.is_connected()` + retry `connect()` without discovery). Rejected because without active scanning, the adapter may not see the phone's advertisements, and `connect()` would fail with "not found."

### D3: Exponential backoff with jitter, bounded retries

**Choice**: Backoff starts at 5 seconds, doubles each attempt, capped at 5 minutes. Jitter ±25% to avoid thundering-herd if multiple adapters were added later. No maximum retry count — reconnection is attempted indefinitely until the phone comes back or the daemon shuts down.

**Rationale**: The phone may be out of range for hours. Unbounded retries ensure eventual reconnection. Backoff prevents wasting cycles when the phone is far away. Jitter is defensive for future multi-adapter setups.

**Alternative considered**: Fixed interval (e.g., every 30s). Rejected because it's either too aggressive (wastes power/CPU when phone is away) or too slow (delays reconnection when phone is nearby).

### D4: Integrate into existing `manage_device` flow

**Choice**: Add reconnection logic inside `manage_device`. After `watch_device` returns (device disconnected), the same loop starts discovery, attempts connect, and re-enters `watch_device` on success. The outer loop continues to handle adapter-level device events.

**Rationale**: The existing code already has the right structure — `manage_device` owns the device handle and the ANCS subscription lifecycle. Adding reconnection here avoids duplicating device lookup and event handling.

**Alternative considered**: A separate reconnection supervisor task. Rejected because it would duplicate device event handling and complicate the `phone_connected` broadcast state.

### D5: Phone identification by address — single hardcoded target via CLI flag or env var

**Choice**: The iPhone's BLE address is provided via `--phone` flag or `IOS_PHONE_ADDR` environment variable. If not set, `iosd` attempts reconnection to all known paired LE-capable devices that expose the ANCS service UUID.

**Rationale**: Most deployments have one phone. A config option keeps it simple. Fallback to ANCS-capable paired devices preserves the current "monitor all known devices" behavior as a safety net.

## Risks / Trade-offs

- **[Discovery left running]** → If connection fails repeatedly and discovery is not stopped, the adapter stays in scan mode. Mitigation: stop discovery on every exit path (success, timeout, shutdown). Use RAII guard.
- **[Race between manual connect and auto-connect]** → User manually connects via `bluetoothctl` while daemon is trying. Mitigation: BlueZ serializes connect attempts; `connect()` on an already-connected device is idempotent.
- **[BlueZ agent prompts during reconnect]** → If keys expire or are mismatched, BlueZ may prompt for pairing. Mitigation: The daemon runs as root with no agent. BlueZ will reject with `org.bluez.Error.Rejected` (observed in live logs). The daemon treats this as a permanent failure and stops retrying with a clear log message, rather than looping forever.
- **[Battery drain on phone]** → Continuous scanning by the central may keep the iPhone's BLE radio active longer. Mitigation: Backoff means the adapter isn't scanning continuously. iPhone's ANCS advertising is already optimized for this pattern.
- **[Address change after iOS reset]** → iPhone RPA changes periodically, but the public address (seen in `bluetoothctl info`) remains stable for bonded devices. Mitigation: BlueZ resolves RPAs via the bonded IRK; `device.connect()` uses the stored public address.

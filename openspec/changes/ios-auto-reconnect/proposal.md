## Why

The `iosd` daemon only reacts to `Connected(true)` events from BlueZ but never initiates a BLE connection itself. Once the iPhone disconnects, no reconnection is ever attempted, making the daemon effectively single-use until a manual `bluetoothctl connect`.

## What Changes

- `iosd` starts BLE discovery on the adapter after detecting the paired iPhone is disconnected.
- `iosd` actively calls `device.connect()` when the iPhone's advertisement is seen.
- A reconnect loop retries with exponential backoff on failure, bounded to avoid flooding.
- After reconnection, the daemon re-subscribes to ANCS characteristics (existing logic already handles this path).
- Discovery is scoped to the trusted iPhone's address to avoid spurious connections to other devices.

## Capabilities

### New Capabilities
- `active-reconnect`: The daemon actively scans for and connects to a known paired iPhone after disconnection, with bounded retry/backoff logic.

### Modified Capabilities
<!-- none -->

## Impact
- **Code**: `src/main.rs` — `manage_device` / `inner_main` need discovery lifecycle and `device.connect()` calls.
- **Dependencies**: `bluer` already exposes `device.connect()`, `adapter.start_discovery()`, `adapter.stop_discovery()`. No new crates expected.
- **Behavior**: Adapter will be in discovery mode more often. Power draw negligible on a wired server.
- **Systems**: BlueZ must allow connections to the device without user interaction (no agent prompts) — should already work since the device is paired/bonded.

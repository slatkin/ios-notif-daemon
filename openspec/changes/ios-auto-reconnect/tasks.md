## 1. Configuration

- [x] 1.1 Add `--phone` CLI argument to `parse_args()` alongside existing `--adapter`
- [x] 1.2 Add `IOS_PHONE_ADDR` environment variable fallback (CLI flag takes precedence)
- [x] 1.3 Thread optional `BdAddr` through `inner_main` → `manage_device` so the target address is available at the reconnection layer

## 2. Discovery lifecycle

- [x] 2.1 Add a discovery guard (RAII-style drop guard or explicit wrapper) around `adapter.start_discovery()` / `adapter.stop_discovery()` to ensure discovery is always stopped on every exit path
- [x] 2.2 Add an `is_discovering` state check so concurrent calls do not start/stop discovery redundantly

## 3. Reconnection loop

- [x] 3.1 Extract exponential backoff utility: starts at 5s, doubles per failure, capped at 5min, with ±25% jitter, resets on success
- [x] 3.2 Inside `manage_device`, after `watch_device` returns (disconnect detected), enter a reconnect loop: start discovery → await device seen in adapter events → `device.connect()` → stop discovery → re-enter `watch_device`
- [x] 3.3 Filter reconnection attempts to the configured phone address (if `--phone` set) or to paired devices advertising the ANCS service UUID (fallback)
- [x] 3.4 Wrap `device.connect()` with a timeout (e.g., 15s) so stale connection attempts don't block the loop indefinitely
- [x] 3.5 On `connect()` success, reset backoff to initial value and proceed to ANCS subscription via existing `watch_device` flow
- [x] 3.6 On `connect()` failure with `org.bluez.Error.Rejected` or authentication error, log a clear "re-pair required" message and stop retrying for that device
- [x] 3.7 On other `connect()` failures, apply backoff and retry indefinitely

## 4. Shutdown and cleanup

- [x] 4.1 Ensure the reconnect loop exits cleanly on `quit_rx` cancellation (drop discovery, exit without hanging)
- [x] 4.2 Ensure discovery is stopped on Ctrl-C / SIGTERM even if mid-retry

## 5. Logging and observability

- [x] 5.1 Log each reconnect attempt with address, attempt count, and current backoff duration
- [x] 5.2 Log discovery start/stop events for diagnostics
- [x] 5.3 Broadcast `phone-disconnected` / `phone-connected` events to TCP clients around reconnect transitions (existing broadcast logic already handles this)

## 6. Verification

- [x] 6.1 Build (`cargo build --release`) and deploy to pve.local
- [ ] 6.2 Manually disconnect the iPhone via Bluetooth toggle and confirm the daemon logs reconnection attempts
- [ ] 6.3 Confirm ANCS subscription resumes after auto-reconnect and notifications are delivered to clients
- [ ] 6.4 Confirm clean shutdown: Ctrl-C while in reconnect loop stops discovery and exits without errors

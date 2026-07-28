## ADDED Requirements

### Requirement: Automatic reconnection after iPhone disconnect
The daemon SHALL automatically attempt to reconnect to the trusted iPhone after a BLE disconnection, without requiring manual `bluetoothctl connect` intervention.

#### Scenario: iPhone disconnects and comes back in range
- **WHEN** the iPhone disconnects while the daemon is running
- **THEN** the daemon SHALL start BLE discovery on the adapter
- **THEN** the daemon SHALL attempt to connect to the iPhone when it is discovered
- **THEN** the daemon SHALL re-subscribe to ANCS after successful reconnection

#### Scenario: iPhone is out of range for extended period
- **WHEN** the iPhone is not discovered within the initial backoff period
- **THEN** the daemon SHALL retry connection attempts with exponential backoff starting at 5 seconds and capped at 5 minutes
- **THEN** the daemon SHALL continue retrying indefinitely until the iPhone is discovered or the daemon shuts down

### Requirement: Discovery lifecycle management
The daemon SHALL start BLE discovery when the iPhone is disconnected and SHALL stop discovery when the connection is re-established or when a retry timeout elapses.

#### Scenario: Discovery started and stopped on connect
- **WHEN** the daemon begins a reconnection attempt
- **THEN** the daemon SHALL call `start_discovery()` on the adapter
- **WHEN** the connection succeeds
- **THEN** the daemon SHALL call `stop_discovery()` on the adapter before subscribing to ANCS

#### Scenario: Discovery stopped on shutdown
- **WHEN** the daemon receives a shutdown signal
- **THEN** the daemon SHALL stop any active discovery before exiting

### Requirement: Backoff with jitter
The daemon SHALL use exponential backoff with jitter between reconnection attempts to avoid resource waste and thundering-herd effects.

#### Scenario: Backoff increases on repeated failure
- **WHEN** a reconnection attempt fails
- **THEN** the daemon SHALL wait at least the current backoff duration before the next attempt
- **THEN** the backoff duration SHALL double after each consecutive failure, up to a maximum of 5 minutes

#### Scenario: Backoff resets on success
- **WHEN** a reconnection attempt succeeds
- **THEN** the backoff duration SHALL reset to the initial value (5 seconds) for the next disconnect cycle

### Requirement: Phone target identification
The daemon SHALL identify the iPhone to reconnect to by a configured BLE address, or fall back to all known paired ANCS-capable devices if no address is configured.

#### Scenario: Configured phone address
- **WHEN** the `--phone` flag or `IOS_PHONE_ADDR` environment variable is set
- **THEN** the daemon SHALL only attempt reconnection to that specific address

#### Scenario: No phone address configured
- **WHEN** no phone address is configured
- **THEN** the daemon SHALL attempt reconnection to all known paired devices that expose the ANCS service UUID

### Requirement: Graceful handling of authentication failures
The daemon SHALL detect permanent authentication failures (e.g., BlueZ `org.bluez.Error.Rejected`) and stop retrying, logging a clear error message.

#### Scenario: Keys expired or mismatched
- **WHEN** a connection attempt fails with an authentication or rejection error from BlueZ
- **THEN** the daemon SHALL stop reconnection attempts for that device
- **THEN** the daemon SHALL log an error indicating the device needs to be re-paired
- **THEN** the daemon SHALL NOT retry until the device is re-paired or the daemon is restarted

use ancs::attributes::category::CategoryID;
use ancs::attributes::app::AppAttributeID;
use ancs::attributes::command::CommandID;
use ancs::attributes::event::{EventFlag, EventID};
use ancs::attributes::notification::NotificationAttributeID;
use ancs::attributes::NotificationAttribute;
use ancs::characteristics::control_point::*;
use ancs::characteristics::data_source::*;
use ancs::characteristics::notification_source::Notification as GattNotification;
use bluer::{Adapter, AdapterEvent, Address, Device, DeviceEvent, DeviceProperty, Session};
use bluer::gatt::remote::Characteristic;
use bluer::gatt::{WriteOp, remote::CharacteristicWriteRequest};
use futures::{pin_mut, StreamExt};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::Serialize;
use std::collections::HashMap;
use std::error::Error;
use std::str::FromStr;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

// ── Reconnection backoff ──────────────────────────────────────────────

struct Backoff {
    current: Duration,
    initial: Duration,
    cap: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            current: Duration::from_secs(5),
            initial: Duration::from_secs(5),
            cap: Duration::from_secs(300), // 5 minutes
        }
    }

    /// Returns the current delay (with ±25% jitter) and advances to the next value.
    fn next_delay(&mut self) -> Duration {
        let base = self.current.as_secs_f64();
        let jitter_range = base * 0.25;
        let jitter = (rand_f64() - 0.5) * 2.0 * jitter_range; // ±25%
        let delay_secs = (base + jitter).max(1.0);
        let delay = Duration::from_secs_f64(delay_secs);
        // Advance for next call
        self.current = (self.current * 2).min(self.cap);
        delay
    }

    fn reset(&mut self) {
        self.current = self.initial;
    }
}

/// Simple deterministic-ish jitter source (no external crate needed).
fn rand_f64() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    // SplitMix64-style mixing for decent distribution
    let mut x = nanos as u64;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    (x as f64) / (u64::MAX as f64)
}

// ── Discovery lifecycle guard ─────────────────────────────────────────

/// RAII guard that ensures BLE discovery is stopped when dropped.
/// Wraps the stream returned by `adapter.discover_devices()`.
struct DiscoveryGuard {
    _stream: futures::stream::BoxStream<'static, AdapterEvent>,
}

impl DiscoveryGuard {
    /// Start discovery on the adapter. The returned guard stops discovery on drop.
    async fn start(adapter: &Adapter) -> Result<Self, bluer::Error> {
        println!("starting BLE discovery");
        let stream = adapter.discover_devices().await?;
        Ok(Self { _stream: Box::pin(stream) })
    }
}

impl Drop for DiscoveryGuard {
    fn drop(&mut self) {
        // Stream is dropped here, which signals BlueZ to stop discovery.
        println!("stopping BLE discovery");
    }
}

// ── Notif event types ────────────────────────────────────────────────

#[derive(Serialize)]
struct NotifEvent {
    event: &'static str,
    uid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    silent: bool,
    #[serde(skip_serializing_if = "is_false")]
    important: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn category_str(cat: CategoryID) -> Option<&'static str> {
    match cat {
        CategoryID::Other => None,
        CategoryID::IncomingCall => Some("incoming-call"),
        CategoryID::MissedCall => Some("missed-call"),
        CategoryID::Voicemail => Some("voicemail"),
        CategoryID::Social => Some("social"),
        CategoryID::Schedule => Some("schedule"),
        CategoryID::Email => Some("email"),
        CategoryID::News => Some("news"),
        CategoryID::HealthAndFitness => Some("health-and-fitness"),
        CategoryID::BusinessAndFinance => Some("business-and-finance"),
        CategoryID::Location => Some("location"),
        CategoryID::Entertainment => Some("entertainment"),
    }
}

#[derive(Default)]
struct PendingNotif {
    app_id: Option<String>,
    title: Option<String>,
    body: Option<String>,
}

struct AppGlobals {
    cp_char: Option<Characteristic>,
    received_notifs: HashMap<u32, GattNotification>,
    pending_notifs: HashMap<u32, PendingNotif>,
    waiting_for_app: HashMap<String, Vec<u32>>,
    app_names: HashMap<String, String>,
    sent_notifs: HashMap<u32, PendingNotif>,
    broadcast_tx: broadcast::Sender<String>,
}

impl AppGlobals {
    fn broadcast(&self, event: NotifEvent) {
        if let Ok(json) = serde_json::to_string(&event) {
            let _ = self.broadcast_tx.send(json);
        }
    }

    fn make_event(&self, kind: &'static str, uid: u32, notif: &PendingNotif) -> NotifEvent {
        let recv = self.received_notifs.get(&uid);
        let app = notif.app_id.as_deref()
            .and_then(|id| self.app_names.get(id))
            .cloned();
        NotifEvent {
            event: kind,
            uid,
            app,
            title: notif.title.clone(),
            body: notif.body.clone(),
            category: recv.and_then(|r| category_str(r.category_id)),
            silent: recv.map(|r| r.event_flags.contains(EventFlag::Silent)).unwrap_or(false),
            important: recv.map(|r| r.event_flags.contains(EventFlag::Important)).unwrap_or(false),
        }
    }
}

static WRITE_WITH_RESPONSE: CharacteristicWriteRequest = CharacteristicWriteRequest {
    offset: 0,
    op_type: WriteOp::Request,
    prepare_authorize: false,
    _non_exhaustive: (),
};

async fn request_attributes(app: &mut AppGlobals, uid: u32) -> Result<(), bluer::Error> {
    let req = GetNotificationAttributesRequest {
        command_id: CommandID::GetNotificationAttributes,
        notification_uid: uid,
        attribute_ids: vec![
            (NotificationAttributeID::AppIdentifier, None),
            (NotificationAttributeID::Title, Some(u16::MAX)),
            (NotificationAttributeID::Message, Some(u16::MAX)),
        ],
    };
    let out: Vec<u8> = req.into();
    app.cp_char.as_ref().unwrap().write_ext(&out, &WRITE_WITH_RESPONSE).await
}

async fn request_app_attributes(app: &mut AppGlobals, app_id: &str) -> Result<(), bluer::Error> {
    let req = GetAppAttributesRequest {
        command_id: CommandID::GetAppAttributes,
        app_identifier: app_id.to_string(),
        attribute_ids: vec![AppAttributeID::DisplayName],
    };
    let out: Vec<u8> = req.into();
    app.cp_char.as_ref().unwrap().write_ext(&out, &WRITE_WITH_RESPONSE).await
}

fn apply_attributes(notif: &mut PendingNotif, attrs: &[NotificationAttribute]) {
    for attr in attrs {
        match attr.id {
            NotificationAttributeID::AppIdentifier => notif.app_id = attr.value.clone(),
            NotificationAttributeID::Title => notif.title = attr.value.clone(),
            NotificationAttributeID::Message => notif.body = attr.value.clone(),
            _ => {}
        }
    }
}

async fn handle_ds(app: &mut AppGlobals, value: Vec<u8>) -> Result<(), bluer::Error> {
    let Some(&cmd_byte) = value.first() else {
        return Ok(());
    };
    match CommandID::try_from(cmd_byte) {
        Ok(CommandID::GetNotificationAttributes) => {
            if let Ok((_, resp)) = GetNotificationAttributesResponse::parse(&value) {
                let uid = resp.notification_uid;
                if let Some(pending) = app.pending_notifs.get_mut(&uid) {
                    apply_attributes(pending, &resp.attribute_list);
                    let app_id = pending.app_id.clone();
                    let name_known = app_id.as_deref()
                        .map(|id| app.app_names.contains_key(id))
                        .unwrap_or(true);
                    if name_known {
                        let event = app.make_event("added", uid, app.pending_notifs.get(&uid).unwrap());
                        app.broadcast(event);
                        let sent = app.pending_notifs.remove(&uid).unwrap();
                        app.sent_notifs.insert(uid, sent);
                    } else {
                        let app_id = app_id.unwrap();
                        let is_first = !app.waiting_for_app.contains_key(&app_id);
                        app.waiting_for_app.entry(app_id.clone()).or_default().push(uid);
                        if is_first {
                            request_app_attributes(app, &app_id).await?;
                        }
                    }
                } else if let Some(sent) = app.sent_notifs.get_mut(&uid) {
                    apply_attributes(sent, &resp.attribute_list);
                    let event = app.make_event("modified", uid, app.sent_notifs.get(&uid).unwrap());
                    app.broadcast(event);
                }
            }
        }
        Ok(CommandID::GetAppAttributes) => {
            if let Ok((_, resp)) = GetAppAttributesResponse::parse(&value) {
                let display_name = resp.attribute_list.iter()
                    .find(|a| a.id == AppAttributeID::DisplayName)
                    .and_then(|a| a.value.clone())
                    .unwrap_or_else(|| resp.app_identifier.clone());
                let app_id = resp.app_identifier;
                app.app_names.insert(app_id.clone(), display_name);
                if let Some(uids) = app.waiting_for_app.remove(&app_id) {
                    for uid in uids {
                        let event = app.make_event("added", uid, app.pending_notifs.get(&uid).unwrap());
                        app.broadcast(event);
                        let sent = app.pending_notifs.remove(&uid).unwrap();
                        app.sent_notifs.insert(uid, sent);
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

async fn handle_ns(app: &mut AppGlobals, value: Vec<u8>) -> Result<(), bluer::Error> {
    let Ok((_, recv)) = GattNotification::parse(&value) else {
        eprintln!("couldn't parse NS message");
        return Ok(());
    };
    match recv.event_id {
        EventID::NotificationAdded => {
            let uid = recv.notification_uid;
            app.received_notifs.insert(uid, recv);
            app.pending_notifs.insert(uid, PendingNotif::default());
            if app.cp_char.is_some() {
                request_attributes(app, uid).await?;
            }
        }
        EventID::NotificationModified => {
            let uid = recv.notification_uid;
            app.received_notifs.insert(uid, recv);
            if app.cp_char.is_some() {
                request_attributes(app, uid).await?;
            }
        }
        EventID::NotificationRemoved => {
            let uid = recv.notification_uid;
            app.broadcast(NotifEvent {
                event: "removed",
                uid,
                app: None,
                title: None,
                body: None,
                category: None,
                silent: false,
                important: false,
            });
            app.pending_notifs.remove(&uid);
            app.sent_notifs.remove(&uid);
            app.received_notifs.remove(&uid);
        }
    }
    Ok(())
}

async fn find_ancs_chars(device: &Device) -> Option<(Characteristic, Option<Characteristic>, Option<Characteristic>)> {
    let addr = device.address();
    let services = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        device.services(),
    ).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => { eprintln!("{addr}: services() error: {e}"); return None; }
        Err(_) => { eprintln!("{addr}: timed out waiting for service resolution"); return None; }
    };
    for service in &services {
        let Ok(uuid) = service.uuid().await else { continue };
        if uuid == ancs::APPLE_NOTIFICATION_CENTER_SERVICE_UUID {
            let chars = service.characteristics().await.ok()?;
            let mut ns = None;
            let mut cp = None;
            let mut ds = None;
            for c in chars {
                let Ok(uuid) = c.uuid().await else { continue };
                if uuid == ancs::characteristics::notification_source::NOTIFICATION_SOURCE_UUID {
                    ns = Some(c);
                } else if uuid == ancs::characteristics::control_point::CONTROL_POINT_UUID {
                    cp = Some(c);
                } else if uuid == ancs::characteristics::data_source::DATA_SOURCE_UUID {
                    ds = Some(c);
                }
            }
            if ns.is_some() {
                return Some((ns.unwrap(), cp, ds));
            }
        }
    }
    None
}

async fn watch_device(
    device: Device,
    mut quit_rx: watch::Receiver<()>,
    broadcast_tx: broadcast::Sender<String>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Some((ns_char, cp_char, ds_char)) = find_ancs_chars(&device).await else {
        return Ok(());
    };

    println!("subscribing to ANCS on {}", device.address());
    let ns_notify = ns_char.notify().await?;
    pin_mut!(ns_notify);

    let dev_events = device.events().await?;
    pin_mut!(dev_events);

    let mut app = AppGlobals {
        cp_char,
        received_notifs: HashMap::new(),
        pending_notifs: HashMap::new(),
        waiting_for_app: HashMap::new(),
        app_names: HashMap::new(),
        sent_notifs: HashMap::new(),
        broadcast_tx,
    };

    if let Some(ref ds) = ds_char {
        let ds_notify = ds.notify().await?;
        pin_mut!(ds_notify);
        loop {
            tokio::select! {
                _ = quit_rx.changed() => break,
                Some(DeviceEvent::PropertyChanged(DeviceProperty::Connected(false))) = dev_events.next() => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                    if !device.is_connected().await.unwrap_or(false) { break }
                }
                v = ns_notify.next() => {
                    let Some(v) = v else { break };
                    if let Err(e) = handle_ns(&mut app, v).await {
                        eprintln!("NS error: {e}");
                        break;
                    }
                }
                v = ds_notify.next() => {
                    let Some(v) = v else { break };
                    if let Err(e) = handle_ds(&mut app, v).await {
                        eprintln!("DS error: {e}");
                    }
                }
            }
        }
    } else {
        loop {
            tokio::select! {
                _ = quit_rx.changed() => break,
                Some(DeviceEvent::PropertyChanged(DeviceProperty::Connected(false))) = dev_events.next() => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                    if !device.is_connected().await.unwrap_or(false) { break }
                }
                v = ns_notify.next() => {
                    let Some(v) = v else { break };
                    if let Err(e) = handle_ns(&mut app, v).await {
                        eprintln!("NS error: {e}");
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn manage_device(
    device: Device,
    adapter: Adapter,
    mut quit_rx: watch::Receiver<()>,
    broadcast_tx: broadcast::Sender<String>,
    phone_connected: Arc<AtomicBool>,
    phone_addr: Option<Address>,
) {
    let addr = device.address();
    let mut backoff = Backoff::new();

    // Phase 1: If already connected, start ANCS subscription.
    // try_start_ancs blocks until the device disconnects.
    let raw_events = match device.events().await {
        Ok(e) => e,
        Err(e) => { eprintln!("{addr} events error: {e}"); return; }
    };
    let mut device_events = Box::pin(raw_events);

    try_start_ancs_if_connected(&device, &quit_rx, &broadcast_tx, &phone_connected).await;

    // Phase 2: Main loop — wait for Connected(true) events or reconnect.
    loop {
        // Check for shutdown
        if quit_rx.has_changed().unwrap_or(true) {
            return;
        }

        // Wait for either a device event or a timeout to trigger reconnection
        let event = tokio::time::timeout(Duration::from_secs(5), device_events.next()).await;

        match event {
            Ok(Some(DeviceEvent::PropertyChanged(DeviceProperty::Connected(true)))) => {
                // Device reconnected externally (e.g. user ran bluetoothctl connect)
                try_start_ancs_if_connected(&device, &quit_rx, &broadcast_tx, &phone_connected).await;
                backoff.reset();
            }
            Ok(Some(_)) => {} // Other device events, ignore
            Ok(None) => break, // Event stream ended
            Err(_timeout) => {
                // Timeout — check if device is actually connected
                if device.is_connected().await.unwrap_or(false) {
                    // Device is connected but we missed the event
                    try_start_ancs_if_connected(&device, &quit_rx, &broadcast_tx, &phone_connected).await;
                    backoff.reset();
                } else {
                    // Device is disconnected — enter reconnection loop
                    reconnect_loop(&device, &adapter, &mut quit_rx, &broadcast_tx, &phone_connected, &mut backoff, phone_addr).await;
                    // After reconnection, re-create device events stream for the new connection
                    if let Ok(new_events) = device.events().await {
                        device_events = Box::pin(new_events);
                    }
                }
            }
        }
    }
}

/// Start ANCS subscription if the device is currently connected.
/// Blocks until the device disconnects (watch_device returns).
async fn try_start_ancs_if_connected(
    device: &Device,
    quit_rx: &watch::Receiver<()>,
    broadcast_tx: &broadcast::Sender<String>,
    phone_connected: &Arc<AtomicBool>,
) {
    let addr = device.address();
    if !device.is_connected().await.unwrap_or(false) {
        return;
    }
    if find_ancs_chars(device).await.is_some() {
        println!("ANCS device connected: {addr}");
        phone_connected.store(true, Ordering::Relaxed);
        let _ = broadcast_tx.send(format!(r#"{{"event":"phone-connected","address":"{addr}"}}"#));
        watch_device(device.clone(), quit_rx.clone(), broadcast_tx.clone()).await.ok();
        phone_connected.store(false, Ordering::Relaxed);
        let _ = broadcast_tx.send(format!(r#"{{"event":"phone-disconnected","address":"{addr}"}}"#));
        println!("ANCS device disconnected: {addr}");
    }
}

/// Reconnection loop: discovery → filter → connect → watch_device → repeat.
/// Exits cleanly when `quit_rx` is cancelled or when an auth error stops retries.
async fn reconnect_loop(
    device: &Device,
    adapter: &Adapter,
    quit_rx: &mut watch::Receiver<()>,
    broadcast_tx: &broadcast::Sender<String>,
    phone_connected: &Arc<AtomicBool>,
    backoff: &mut Backoff,
    phone_addr: Option<Address>,
) {
    let addr = device.address();
    let mut attempt = 0u32;

    loop {
        // Check for shutdown before starting a new attempt
        if quit_rx.has_changed().unwrap_or(true) {
            return;
        }

        attempt += 1;
        let delay = backoff.next_delay();
        eprintln!("reconnect: attempt #{attempt} for {addr}, backoff {delay:?}");

        // Wait with shutdown check
        tokio::select! {
            _ = quit_rx.changed() => return,
            _ = tokio::time::sleep(delay) => {}
        }

        // Check shutdown again after sleep
        if quit_rx.has_changed().unwrap_or(true) {
            return;
        }

        // Start discovery (RAII guard ensures it stops on drop)
        let _guard = match DiscoveryGuard::start(adapter).await {
            Ok(g) => g,
            Err(e) => {
                eprintln!("reconnect: failed to start discovery: {e}");
                continue;
            }
        };

        // Wait for our target device to appear in discovery
        let discovered = wait_for_device(adapter, addr, phone_addr, quit_rx).await;
        let Some(target_device) = discovered else {
            // quit_rx fired or discovery timed out
            return;
        };

        // Attempt connection with timeout
        eprintln!("reconnect: attempting connect to {addr}");
        match tokio::time::timeout(Duration::from_secs(15), target_device.connect()).await {
            Ok(Ok(())) => {
                println!("reconnect: connected to {addr}");
                backoff.reset();
                // Start ANCS subscription (blocks until disconnect)
                try_start_ancs_if_connected(&target_device, quit_rx, broadcast_tx, phone_connected).await;
                return; // Successfully reconnected and disconnected, exit reconnect loop
            }
            Ok(Err(e)) => {
                let err_str = format!("{e}");
                if is_auth_error(&err_str) {
                    eprintln!("reconnect: authentication error for {addr}: {e}");
                    eprintln!("reconnect: re-pair required — stopping reconnection attempts for {addr}");
                    println!("reconnect: re-pair required for {addr}, giving up");
                    return;
                }
                eprintln!("reconnect: connect failed for {addr}: {e}");
                // Apply backoff and retry
            }
            Err(_timeout) => {
                eprintln!("reconnect: connect timed out for {addr}");
                // Apply backoff and retry
            }
        }
        // _guard is dropped here, stopping discovery before next attempt
    }
}

/// Wait for a specific device address to appear in adapter discovery events.
/// Returns the Device handle if found, or None if quit_rx fires.
async fn wait_for_device(
    adapter: &Adapter,
    target_addr: Address,
    phone_addr: Option<Address>,
    quit_rx: &mut watch::Receiver<()>,
) -> Option<Device> {
    // If a specific phone address is configured, only look for that address
    let filter_addr = phone_addr.or(Some(target_addr));

    let events = match adapter.events().await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("reconnect: failed to get adapter events: {e}");
            return None;
        }
    };
    pin_mut!(events);

    // Wait up to 30 seconds for the device to appear in discovery
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            eprintln!("reconnect: device {target_addr} not found in discovery within 30s");
            return None;
        }

        tokio::select! {
            _ = quit_rx.changed() => return None,
            event = tokio::time::timeout(remaining, events.next()) => {
                match event {
                    Ok(Some(AdapterEvent::DeviceAdded(dev_addr))) => {
                        if Some(dev_addr) == filter_addr {
                            println!("reconnect: device {dev_addr} found in discovery");
                            return adapter.device(dev_addr).ok();
                        }
                    }
                    Ok(Some(_)) => {} // Other adapter events, ignore
                    Ok(None) => return None, // Stream ended
                    Err(_) => {
                        eprintln!("reconnect: device {target_addr} not found in discovery within 30s");
                        return None;
                    }
                }
            }
        }
    }
}

/// Check if an error string indicates an authentication/rejection failure.
fn is_auth_error(err: &str) -> bool {
    err.contains("Rejected")
        || err.contains("Authentication")
        || err.contains("auth")
        || err.contains(" pairing")
}

async fn handle_client(stream: TcpStream, mut rx: broadcast::Receiver<String>, broadcast_tx: broadcast::Sender<String>, phone_connected: Arc<AtomicBool>) {
    let addr = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    println!("client connected: {addr}");
    let (mut read_half, mut write_half) = stream.into_split();
    // Send initial state directly to this client.
    let self_msg = format!("{}\n", format!(r#"{{"event":"client-connected","addr":"{addr}"}}"#));
    let _ = write_half.write_all(self_msg.as_bytes()).await;
    if phone_connected.load(Ordering::Relaxed) {
        let _ = write_half.write_all(b"{\"event\":\"phone-connected\"}\n").await;
    }
    // Broadcast so all other connected clients are notified too.
    let _ = broadcast_tx.send(format!(r#"{{"event":"client-connected","addr":"{addr}"}}"#));
    let mut eof_buf = [0u8; 1];
    loop {
        tokio::select! {
            // Detect client disconnect via EOF on the read side.
            result = read_half.peek(&mut eof_buf) => {
                match result {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {} // data from client (unexpected but harmless)
                }
            }
            event = rx.recv() => {
                match event {
                    Ok(msg) => {
                        let line = msg + "\n";
                        if write_half.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("client {addr} lagged {n} messages");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    let _ = broadcast_tx.send(format!(r#"{{"event":"client-disconnected","addr":"{addr}"}}"#));
    println!("client disconnected: {addr}");
}

async fn run_tcp_server(
    listener: TcpListener,
    broadcast_tx: broadcast::Sender<String>,
    mut quit_rx: watch::Receiver<()>,
    phone_connected: Arc<AtomicBool>,
) {
    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            Ok((stream, _)) = listener.accept() => {
                tokio::spawn(handle_client(stream, broadcast_tx.subscribe(), broadcast_tx.clone(), phone_connected.clone()));
            }
        }
    }
}

fn local_ipv4() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn advertise_mdns(port: u16) -> Result<ServiceDaemon, Box<dyn Error>> {
    let hostname = std::fs::read_to_string("/etc/hostname")
        .unwrap_or_else(|_| "localhost\n".to_string());
    let host_name = format!("{}.local.", hostname.trim());
    let ip = local_ipv4();

    let mdns = ServiceDaemon::new()?;
    let service_info = ServiceInfo::new(
        "_ios-notif._tcp.local.",
        "ios-notif-forward",
        &host_name,
        ip.as_str(),
        port,
        None,
    )?;
    mdns.register(service_info)?;
    println!("advertising _ios-notif._tcp on {ip}:{port}");
    Ok(mdns)
}

async fn inner_main(
    mut quit_rx: watch::Receiver<()>,
    broadcast_tx: broadcast::Sender<String>,
    adapter_name: Option<String>,
    phone_addr: Option<Address>,
    phone_connected: Arc<AtomicBool>,
) -> Result<(), Box<dyn Error>> {
    let session = Session::new().await?;

    let adapter = if let Some(ref name) = adapter_name {
        let names = session.adapter_names().await?;
        let found = names.into_iter().find(|n| n.starts_with(name.as_str()))
            .ok_or_else(|| format!("adapter '{name}' not found"))?;
        session.adapter(&found)?
    } else {
        session.default_adapter().await?
    };

    adapter.set_powered(true).await?;
    println!("using adapter {} ({})", adapter.name(), adapter.address().await?);

    let known = adapter.device_addresses().await?;
    println!("monitoring {} known device(s)", known.len());
    for addr in known {
        let device = adapter.device(addr)?;
        tokio::spawn(manage_device(device, adapter.clone(), quit_rx.clone(), broadcast_tx.clone(), phone_connected.clone(), phone_addr));
    }

    let events = adapter.events().await?;
    pin_mut!(events);
    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            Some(event) = events.next() => {
                if let AdapterEvent::DeviceAdded(addr) = event {
                    let device = adapter.device(addr)?;
                    tokio::spawn(manage_device(device, adapter.clone(), quit_rx.clone(), broadcast_tx.clone(), phone_connected.clone(), phone_addr));
                }
            }
        }
    }

    Ok(())
}

struct Args {
    adapter: Option<String>,
    phone: Option<Address>,
}

fn parse_args() -> Args {
    let mut adapter = None;
    let mut phone = None;

    // Environment variable fallbacks
    if let Ok(val) = std::env::var("IOS_PHONE_ADDR") {
        if let Ok(addr) = Address::from_str(&val) {
            phone = Some(addr);
        } else {
            eprintln!("warning: IOS_PHONE_ADDR '{val}' is not a valid BLE address, ignoring");
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--adapter" if i + 1 < args.len() => {
                adapter = Some(args[i + 1].clone());
                i += 2;
                continue;
            }
            arg if arg.starts_with("--adapter=") => {
                adapter = Some(arg["--adapter=".len()..].to_string());
            }
            "--phone" if i + 1 < args.len() => {
                match Address::from_str(&args[i + 1]) {
                    Ok(addr) => phone = Some(addr),
                    Err(e) => eprintln!("warning: --phone value '{}' is not a valid BLE address: {e}", args[i + 1]),
                }
                i += 2;
                continue;
            }
            arg if arg.starts_with("--phone=") => {
                let val = &arg["--phone=".len()..];
                match Address::from_str(val) {
                    Ok(addr) => phone = Some(addr),
                    Err(e) => eprintln!("warning: --phone value '{val}' is not a valid BLE address: {e}"),
                }
            }
            _ => {}
        }
        i += 1;
    }

    Args { adapter, phone }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args();

    let (quit_tx, quit_rx) = watch::channel(());

    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    println!("listening on 0.0.0.0:{port}");

    let _mdns = advertise_mdns(port)?;

    let (broadcast_tx, _) = broadcast::channel::<String>(64);
    let phone_connected = Arc::new(AtomicBool::new(false));

    tokio::spawn(run_tcp_server(listener, broadcast_tx.clone(), quit_rx.clone(), phone_connected.clone()));

    let quit_tx_ctrlc = quit_tx.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.unwrap();
        println!("shutting down");
        let _ = quit_tx_ctrlc.send(());
    });

    inner_main(quit_rx, broadcast_tx, args.adapter, args.phone, phone_connected).await
}

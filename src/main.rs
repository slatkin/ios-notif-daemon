use ancs::attributes::category::CategoryID;
use ancs::attributes::app::AppAttributeID;
use ancs::attributes::command::CommandID;
use ancs::attributes::event::{EventFlag, EventID};
use ancs::attributes::notification::NotificationAttributeID;
use ancs::attributes::NotificationAttribute;
use ancs::characteristics::control_point::*;
use ancs::characteristics::data_source::*;
use ancs::characteristics::notification_source::Notification as GattNotification;
use btleplug::api::{Central, CentralEvent, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Manager, Peripheral};
use futures::stream::StreamExt;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::Serialize;
use std::collections::HashMap;
use std::error::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot, watch};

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
    peripheral: Peripheral,
    received_notifs: HashMap<u32, GattNotification>,
    pending_notifs: HashMap<u32, PendingNotif>,
    waiting_for_app: HashMap<String, Vec<u32>>,
    app_names: HashMap<String, String>,
    sent_notifs: HashMap<u32, PendingNotif>,
    ns_char: Characteristic,
    cp_char: Option<Characteristic>,
    ds_char: Option<Characteristic>,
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

async fn request_attributes(app: &mut AppGlobals, uid: u32) -> Result<(), btleplug::Error> {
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
    app.peripheral
        .write(app.cp_char.as_ref().unwrap(), &out, WriteType::WithResponse)
        .await
}

async fn request_app_attributes(app: &mut AppGlobals, app_id: &str) -> Result<(), btleplug::Error> {
    let req = GetAppAttributesRequest {
        command_id: CommandID::GetAppAttributes,
        app_identifier: app_id.to_string(),
        attribute_ids: vec![AppAttributeID::DisplayName],
    };
    let out: Vec<u8> = req.into();
    app.peripheral
        .write(app.cp_char.as_ref().unwrap(), &out, WriteType::WithResponse)
        .await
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

async fn handle_ds(app: &mut AppGlobals, value: Vec<u8>) -> Result<(), btleplug::Error> {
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

async fn handle_ns(app: &mut AppGlobals, value: Vec<u8>) -> Result<(), btleplug::Error> {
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

async fn watch_device(
    peripheral: Peripheral,
    mut quit_rx: watch::Receiver<()>,
    mut disconnect_rx: oneshot::Receiver<()>,
    broadcast_tx: broadcast::Sender<String>,
) -> Result<(), btleplug::Error> {
    let chars = peripheral.characteristics();
    let ns_char = chars
        .iter()
        .find(|c| c.uuid == ancs::characteristics::notification_source::NOTIFICATION_SOURCE_UUID)
        .unwrap()
        .clone();
    let cp_char = chars
        .iter()
        .find(|c| c.uuid == ancs::characteristics::control_point::CONTROL_POINT_UUID)
        .cloned();
    let ds_char = chars
        .iter()
        .find(|c| c.uuid == ancs::characteristics::data_source::DATA_SOURCE_UUID)
        .cloned();

    println!("subscribing to ANCS on {}", peripheral.address());
    peripheral.subscribe(&ns_char).await?;
    if let Some(ref ds) = ds_char {
        peripheral.subscribe(ds).await?;
    }

    let mut stream = peripheral.notifications().await?;
    let mut app = AppGlobals {
        peripheral: peripheral.clone(),
        received_notifs: HashMap::new(),
        pending_notifs: HashMap::new(),
        waiting_for_app: HashMap::new(),
        app_names: HashMap::new(),
        sent_notifs: HashMap::new(),
        ns_char: ns_char.clone(),
        cp_char,
        ds_char: ds_char.clone(),
        broadcast_tx,
    };

    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            _ = &mut disconnect_rx => break,
            Some(data) = stream.next() => {
                let result = if data.uuid == ancs::characteristics::notification_source::NOTIFICATION_SOURCE_UUID {
                    handle_ns(&mut app, data.value).await
                } else if data.uuid == ancs::characteristics::data_source::DATA_SOURCE_UUID {
                    handle_ds(&mut app, data.value).await
                } else {
                    Ok(())
                };
                if let Err(e) = result {
                    eprintln!("ANCS error: {e}");
                }
            }
        }
    }

    if let Some(ref ds) = app.ds_char {
        let _ = app.peripheral.unsubscribe(ds).await;
    }
    let _ = app.peripheral.unsubscribe(&app.ns_char).await;
    Ok(())
}

async fn handle_client(mut stream: TcpStream, mut rx: broadcast::Receiver<String>) {
    let addr = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    println!("client connected: {addr}");
    loop {
        match rx.recv().await {
            Ok(msg) => {
                let line = msg + "\n";
                if stream.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                eprintln!("client {addr} lagged {n} messages");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    println!("client disconnected: {addr}");
}

async fn run_tcp_server(
    listener: TcpListener,
    broadcast_tx: broadcast::Sender<String>,
    mut quit_rx: watch::Receiver<()>,
) {
    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            Ok((stream, _)) = listener.accept() => {
                tokio::spawn(handle_client(stream, broadcast_tx.subscribe()));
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

async fn reconnect_loop(
    peripheral: Peripheral,
    mut quit_rx: watch::Receiver<()>,
    mut cancel_rx: oneshot::Receiver<()>,
) -> Result<(), btleplug::Error> {
    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            _ = &mut cancel_rx => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                println!("attempting reconnect to {}", peripheral.address());
                match peripheral.connect().await {
                    Ok(()) => break, // DeviceConnected event will fire and take over
                    Err(e) => eprintln!("reconnect failed: {e}"),
                }
            }
        }
    }
    Ok(())
}

async fn inner_main(
    mut quit_rx: watch::Receiver<()>,
    broadcast_tx: broadcast::Sender<String>,
    adapter_name: Option<String>,
) -> Result<(), Box<dyn Error>> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    if adapters.is_empty() {
        eprintln!("no Bluetooth adapters found");
        return Ok(());
    }

    let central = if let Some(ref name) = adapter_name {
        let mut found = None;
        for adapter in &adapters {
            if adapter.adapter_info().await?.starts_with(name.as_str()) {
                found = Some(adapter);
                break;
            }
        }
        found.ok_or_else(|| format!("adapter '{name}' not found"))?
    } else {
        &adapters[0]
    };
    println!("using adapter {}", central.adapter_info().await?);
    central.start_scan(ScanFilter::default()).await?;
    println!("scanning for devices...");

    let mut tasks = tokio::task::JoinSet::new();
    let mut disconnect_txs: HashMap<btleplug::platform::PeripheralId, oneshot::Sender<()>> =
        HashMap::new();
    let mut ancs_peripherals: HashMap<btleplug::platform::PeripheralId, Peripheral> =
        HashMap::new();
    let mut reconnect_cancel_txs: HashMap<btleplug::platform::PeripheralId, oneshot::Sender<()>> =
        HashMap::new();

    let mut events = central.events().await?;
    loop {
        tokio::select! {
            _ = quit_rx.changed() => break,
            Some(event) = events.next() => {
                match event {
                    CentralEvent::DeviceConnected(id) => {
                        if let Some(tx) = reconnect_cancel_txs.remove(&id) {
                            let _ = tx.send(());
                        }
                        let peripheral = central.peripheral(&id).await?;
                        // BlueZ fires DeviceConnected before GATT service resolution
                        // completes (ServicesResolved D-Bus property). Poll until
                        // services appear or we give up.
                        for _ in 0..20 {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            peripheral.discover_services().await?;
                            if !peripheral.services().is_empty() {
                                break;
                            }
                        }
                        if peripheral
                            .services()
                            .iter()
                            .any(|s| s.uuid == ancs::APPLE_NOTIFICATION_CENTER_SERVICE_UUID)
                        {
                            println!("ANCS device connected: {}", peripheral.address());
                            ancs_peripherals.insert(id.clone(), peripheral.clone());
                            let (disconnect_tx, disconnect_rx) = oneshot::channel();
                            disconnect_txs.insert(id, disconnect_tx);
                            tasks.spawn(watch_device(
                                peripheral,
                                quit_rx.clone(),
                                disconnect_rx,
                                broadcast_tx.clone(),
                            ));
                        }
                    }
                    CentralEvent::DeviceDisconnected(id) => {
                        if let Some(tx) = disconnect_txs.remove(&id) {
                            let _ = tx.send(());
                        }
                        if let Some(peripheral) = ancs_peripherals.get(&id).cloned() {
                            println!("ANCS device disconnected, will retry reconnect every 30s");
                            let (cancel_tx, cancel_rx) = oneshot::channel();
                            reconnect_cancel_txs.insert(id, cancel_tx);
                            tasks.spawn(reconnect_loop(peripheral, quit_rx.clone(), cancel_rx));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    while let Some(res) = tasks.join_next().await {
        if let Err(e) = res {
            eprintln!("device task error: {e}");
        }
    }
    Ok(())
}

fn parse_args() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--adapter" if i + 1 < args.len() => return Some(args[i + 1].clone()),
            arg if arg.starts_with("--adapter=") => return Some(arg["--adapter=".len()..].to_string()),
            _ => {}
        }
        i += 1;
    }
    None
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let adapter_name = parse_args();

    let (quit_tx, quit_rx) = watch::channel(());

    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    println!("listening on 0.0.0.0:{port}");

    let _mdns = advertise_mdns(port)?;

    let (broadcast_tx, _) = broadcast::channel::<String>(64);

    tokio::spawn(run_tcp_server(listener, broadcast_tx.clone(), quit_rx.clone()));

    let quit_tx_ctrlc = quit_tx.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.unwrap();
        println!("shutting down");
        let _ = quit_tx_ctrlc.send(());
    });

    inner_main(quit_rx, broadcast_tx, adapter_name).await
}

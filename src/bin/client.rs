use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::sleep;

const SERVICE_TYPE: &str = "_ios-notif._tcp.local.";

fn load_blacklist() -> HashSet<String> {
    let path = std::env::var("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            std::path::PathBuf::from(home).join(".config")
        })
        .join("iosc/blacklist");

    match std::fs::read_to_string(&path) {
        Ok(contents) => contents
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_lowercase())
            .collect(),
        Err(_) => HashSet::new(),
    }
}

#[derive(Deserialize)]
struct NotifEvent {
    event: String,
    #[allow(dead_code)]
    #[serde(default)]
    uid: u32,
    app: Option<String>,
    title: Option<String>,
    body: Option<String>,
    category: Option<String>,
    #[serde(default)]
    silent: bool,
    #[serde(default)]
    important: bool,
}

async fn find_daemon() -> (String, u16) {
    loop {
        println!("searching for {SERVICE_TYPE}...");
        match ServiceDaemon::new() {
            Err(e) => eprintln!("mDNS init error: {e}"),
            Ok(mdns) => match mdns.browse(SERVICE_TYPE) {
                Err(e) => eprintln!("mDNS browse error: {e}"),
                Ok(rx) => loop {
                    match rx.recv_async().await {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            if let Some(addr) = info.get_addresses().iter().next() {
                                let addr = addr.to_string();
                                let port = info.get_port();
                                println!("found daemon at {addr}:{port}");
                                let _ = mdns.stop_browse(SERVICE_TYPE);
                                return (addr, port);
                            }
                        }
                        Err(_) => break,
                        _ => {}
                    }
                },
            },
        }
        sleep(Duration::from_secs(5)).await;
    }
}

async fn run_connection(addr: &str, port: u16) -> Result<(), Box<dyn std::error::Error>> {
    let stream = TcpStream::connect(format!("{addr}:{port}")).await?;
    println!("connected to {addr}:{port}");
    let blacklist = load_blacklist();
    let mut lines = BufReader::new(stream).lines();
    while let Some(line) = lines.next_line().await? {
        match serde_json::from_str::<NotifEvent>(&line) {
            Ok(event) => handle_event(event, &blacklist).await,
            Err(e) => eprintln!("parse error: {e}"),
        }
    }
    Err("connection closed".into())
}

fn notify(app: &str, title: &str, body: &str) {
    let mut cmd = std::process::Command::new("notify-send");
    cmd.arg("--app-name").arg(app);
    cmd.arg("--").arg(title);
    if !body.is_empty() {
        cmd.arg(body);
    }
    if let Err(e) = cmd.spawn() {
        eprintln!("notify-send failed: {e}");
    }
}

async fn handle_event(event: NotifEvent, blacklist: &HashSet<String>) {
    match event.event.as_str() {
        "added" | "modified" => {
            if let Some(app) = &event.app {
                if blacklist.contains(&app.to_lowercase()) {
                    return;
                }
            }
            let title = event.title.as_deref().unwrap_or("Notification");
            let body = event.body.as_deref().unwrap_or("");

            let mut cmd = tokio::process::Command::new("notify-send");
            cmd.arg("--app-name").arg(event.app.as_deref().unwrap_or("iOS"));
            if event.important {
                cmd.arg("--urgency=critical");
            } else if event.silent {
                cmd.arg("--urgency=low");
            }
            if let Some(cat) = &event.category {
                cmd.arg(format!("--category={cat}"));
            }
            cmd.arg("--").arg(title);
            if !body.is_empty() {
                cmd.arg(body);
            }
            if let Err(e) = cmd.spawn() {
                eprintln!("notify-send failed: {e}");
            }
        }
        "removed" => {}
        "phone-connected" => notify("iOS", "Phone connected", ""),
        "phone-disconnected" => notify("iOS", "Phone disconnected", ""),
        "client-connected" => notify("iosd", "iPhone notifications linked", ""),
        "client-disconnected" => {}
        other => eprintln!("unknown event type: {other}"),
    }
}

#[tokio::main]
async fn main() {
    loop {
        let (addr, port) = find_daemon().await;
        if let Err(e) = run_connection(&addr, port).await {
            eprintln!("disconnected: {e}");
        }
        println!("reconnecting in 5s...");
        sleep(Duration::from_secs(5)).await;
    }
}

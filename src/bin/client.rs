use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::Deserialize;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::sleep;

const SERVICE_TYPE: &str = "_ios-notif._tcp.local.";

#[derive(Deserialize)]
struct NotifEvent {
    event: String,
    #[allow(dead_code)]
    uid: u32,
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
    let mut lines = BufReader::new(stream).lines();
    while let Some(line) = lines.next_line().await? {
        match serde_json::from_str::<NotifEvent>(&line) {
            Ok(event) => handle_event(event).await,
            Err(e) => eprintln!("parse error: {e}"),
        }
    }
    Err("connection closed".into())
}

async fn handle_event(event: NotifEvent) {
    match event.event.as_str() {
        "added" | "modified" => {
            let title = event.title.as_deref().unwrap_or("Notification");
            let body = event.body.as_deref().unwrap_or("");

            let mut cmd = tokio::process::Command::new("notify-send");
            cmd.arg("--app-name=iOS");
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

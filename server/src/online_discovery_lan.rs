//! LAN provider discovery is independent of the central directory.

use std::collections::HashMap;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const DISCOVERY_PORT: u16 = 39794;
const DISCOVERY_REQUEST: &[u8] = b"ASTRACRAFT_ONLINE_DISCOVER_1";
const DISCOVERY_PROTOCOL: &str = "astracraft-online-1";

struct Service {
    running: Arc<AtomicBool>,
    port: u16,
    thread: std::thread::JoinHandle<()>,
}

static SERVICES: OnceLock<Mutex<HashMap<PathBuf, Service>>> = OnceLock::new();

pub(super) fn start(path: &Path) -> Result<u16, String> {
    let mut services = SERVICES.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "局域网服务状态不可用".to_owned())?;
    if let Some(service) = services.get(path) {
        if service.running.load(Ordering::Acquire) { return Ok(service.port); }
    }
    if let Some(service) = services.remove(path) {
        service.thread.join().map_err(|_| "局域网发现线程异常退出".to_owned())?;
    }
    let discovery = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT))
        .map_err(|error| format!("无法启动局域网发现: {error}"))?;
    discovery.set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|error| error.to_string())?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|error| format!("无法启动局域网房间服务: {error}"))?;
    let port = listener.local_addr().map_err(|error| error.to_string())?.port();
    let running = Arc::new(AtomicBool::new(true));
    crate::lobby_http::serve_provider(listener, path.to_path_buf(), running.clone())
        .map_err(|error| format!("无法启动局域网房间服务: {error}"))?;
    let responder_running = running.clone();
    let tls_port = super::bridge::provider_info(path).map(|info| info.port);
    let thread = match std::thread::Builder::new().name("online-lan-discovery".into()).spawn(move || {
        let mut buffer = [0u8; 256];
        let answer = json!({"protocol": DISCOVERY_PROTOCOL, "port": port, "tls_port": tls_port}).to_string();
        while responder_running.load(Ordering::Acquire) {
            match discovery.recv_from(&mut buffer) {
                Ok((count, peer)) if &buffer[..count] == DISCOVERY_REQUEST => {
                    if let Err(error) = discovery.send_to(answer.as_bytes(), peer) {
                        eprintln!("LAN discovery reply failed: {error}");
                    }
                }
                Ok(_) => {}
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(error) => {
                    eprintln!("LAN discovery receive failed: {error}");
                    break;
                }
            }
        }
        responder_running.store(false, Ordering::Release);
    }) {
        Ok(thread) => thread,
        Err(error) => {
            running.store(false, Ordering::Release);
            return Err(format!("无法启动局域网发现线程: {error}"));
        }
    };
    services.insert(path.to_path_buf(), Service { running, port, thread });
    Ok(port)
}

pub(super) fn active_port(path: &Path) -> Option<u16> {
    let services = SERVICES.get()?.lock().ok()?;
    let service = services.get(path)?;
    service.running.load(Ordering::Acquire).then_some(service.port)
}

pub(super) fn stop(path: &Path) -> Result<(), String> {
    let Some(services) = SERVICES.get() else { return Ok(()); };
    let mut services = services.lock().map_err(|_| "局域网服务状态不可用".to_owned())?;
    if let Some(service) = services.remove(path) {
        service.running.store(false, Ordering::Release);
        service.thread.join().map_err(|_| "局域网发现线程异常退出".to_owned())?;
    }
    Ok(())
}

pub(super) fn discover() -> Result<Value, String> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|error| error.to_string())?;
    socket.set_broadcast(true).map_err(|error| error.to_string())?;
    let broadcast = socket.send_to(DISCOVERY_REQUEST, (Ipv4Addr::BROADCAST, DISCOVERY_PORT));
    let local = socket.send_to(DISCOVERY_REQUEST, (Ipv4Addr::LOCALHOST, DISCOVERY_PORT));
    if let (Err(error), Err(_)) = (broadcast, local) {
        return Err(format!("局域网发现请求发送失败: {error}"));
    }
    let deadline = Instant::now() + Duration::from_millis(700);
    let mut providers = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { break; }
        socket.set_read_timeout(Some(remaining)).map_err(|error| error.to_string())?;
        match socket.recv_from(&mut buffer) {
            Ok((count, sender)) => {
                let Ok(answer) = serde_json::from_slice::<Value>(&buffer[..count]) else { continue; };
                if answer.get("protocol").and_then(Value::as_str) != Some(DISCOVERY_PROTOCOL) { continue; }
                let Some(port) = answer.get("port").and_then(Value::as_u64)
                    .and_then(|value| u16::try_from(value).ok()).filter(|port| *port != 0) else { continue; };
                let provider = json!({"host": sender.ip().to_string(), "port": port,
                    "tls_port": answer.get("tls_port").and_then(Value::as_u64)});
                if !providers.contains(&provider) { providers.push(provider); }
            }
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
            Err(error) => return Err(format!("局域网发现接收失败: {error}")),
        }
    }
    Ok(json!({"ok": true, "providers": providers}))
}

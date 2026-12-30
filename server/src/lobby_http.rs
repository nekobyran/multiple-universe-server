//! HTTP endpoint for lobby room lists and the online-room API.
//!
//! The admin API is bound to loopback, so other devices cannot reach its
//! `/api/lobby/rooms`. This listener binds `config.bind_ip` and serves room data
//! and `/online` with a hand-rolled HTTP/1.0-1.1 implementation: plain
//! `TcpListener`, one thread per connection, no extra dependencies.

use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

use crate::lobby_rooms::LobbyStore;

const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Caps a single request head so an idle or abusive client cannot grow memory.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Binds `bind_ip:port` and serves requests on a background thread.
///
/// The listener is bound synchronously so a port conflict surfaces at startup.
pub fn spawn(bind_ip: IpAddr, port: u16, db_path: &Path) -> std::io::Result<()> {
    let listener = TcpListener::bind((bind_ip, port))?;
    serve_in_background(listener, db_path.to_path_buf());
    Ok(())
}

/// Serves an already-bound listener on a background thread. Tests use this to
/// bind `127.0.0.1:0` and learn the port before serving.
pub(crate) fn serve_in_background(listener: TcpListener, db_path: PathBuf) {
    std::thread::spawn(move || serve_listener(listener, db_path, None));
}

/// The app-private provider exposes only this separate listener to the LAN.
pub(crate) fn serve_provider(
    listener: TcpListener,
    db_path: PathBuf,
    running: Arc<AtomicBool>,
) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    std::thread::Builder::new().name("online-provider-http".into()).spawn(move || {
        serve_listener(listener, db_path, Some(running));
    })?;
    Ok(())
}

fn serve_listener(listener: TcpListener, db_path: PathBuf, running: Option<Arc<AtomicBool>>) {
    let limits = crate::connection_budget::ListenerBudget::default();
    loop {
        if running.as_ref().is_some_and(|flag| !flag.load(Ordering::Acquire)) {
            break;
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                let Some(lease) = limits.acquire(peer.ip()) else { continue };
                let db_path = db_path.clone();
                if let Err(error) = std::thread::Builder::new().spawn(move || {
                    let _lease = lease;
                    if handle_connection(stream, &db_path).is_err() {
                        // Fixed text only; request contents never reach the log.
                        eprintln!("lobby http connection closed");
                    }
                }) {
                    eprintln!("lobby worker unavailable: {error}");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => eprintln!("lobby http accept failed"),
        }
    }
}

fn handle_connection(mut stream: TcpStream, db_path: &Path) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let is_loopback = stream.peer_addr()?.ip().is_loopback();
    let (head, body) = match read_request(&mut stream) {
        Ok(request) => request,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            stream.write_all(&response(400, "text/plain", b"bad request"))?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let response = route(&head, &body, db_path, is_loopback);
    stream.write_all(&response)?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Both);
    Ok(())
}

/// Reads one bounded request, including a potentially split JSON body.
fn read_request(stream: &mut TcpStream) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let deadline = std::time::Instant::now() + READ_TIMEOUT;
    let head_end = loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(remaining))?;
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let overlap = buffer.len().saturating_sub(3);
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer[overlap..].windows(4).position(|window| window == b"\r\n\r\n") {
            let end = overlap + position + 4;
            if end > MAX_REQUEST_BYTES {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            break end;
        }
        if buffer.len() > MAX_REQUEST_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    };
    let head = buffer[..head_end].to_vec();
    let head_text = std::str::from_utf8(&head).map_err(|_| std::io::ErrorKind::InvalidData)?;
    let mut length = None;
    for line in head_text.split("\r\n").skip(1).filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(std::io::ErrorKind::InvalidData)?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            length = Some(value.trim().parse::<usize>().map_err(|_| std::io::ErrorKind::InvalidData)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY_BYTES {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut body = buffer[head_end..].to_vec();
    if body.len() > length {
        body.truncate(length);
    }
    while body.len() < length {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(remaining))?;
        let wanted = (length - body.len()).min(chunk.len());
        let count = stream.read(&mut chunk[..wanted])?;
        if count == 0 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        body.extend_from_slice(&chunk[..count]);
    }
    Ok((head, body))
}

fn route(head: &[u8], body: &[u8], db_path: &Path, is_loopback: bool) -> Vec<u8> {
    let Some(request_line) = head.split(|byte| *byte == b'\n').next().map(|line| {
        String::from_utf8_lossy(line)
            .trim_end_matches('\r')
            .to_owned()
    }) else {
        return response(400, "text/plain", b"bad request");
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method.is_empty() || target.is_empty() {
        return response(400, "text/plain", b"bad request");
    }
    let path = target.split('?').next().unwrap_or(target);
    if method == "POST" && path == "/online" {
        let Ok(request) = serde_json::from_slice(body) else {
            return response(400, "application/json", br#"{"ok":false,"error":"invalid JSON"}"#);
        };
        let result = crate::online_discovery::dispatch(request, db_path, is_loopback);
        return match serde_json::to_vec(&result) {
            Ok(body) => response(200, "application/json", &body),
            Err(_) => response(500, "text/plain", b"internal error"),
        };
    }
    if method != "GET" {
        return response(405, "text/plain", b"method not allowed");
    }
    match path {
        "/api/lobby/rooms" => match LobbyStore::open(db_path).and_then(|store| store.rooms()) {
            Ok(rooms) => match serde_json::to_vec(&rooms) {
                Ok(body) => response(200, "application/json", &body),
                Err(_) => response(500, "text/plain", b"internal error"),
            },
            Err(_) => response(500, "text/plain", b"internal error"),
        },
        "/health" => response(200, "application/json", br#"{"status":"ready"}"#),
        _ => response(404, "text/plain", b"not found"),
    }
}

fn response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut encoded = head.into_bytes();
    encoded.extend_from_slice(body);
    encoded
}



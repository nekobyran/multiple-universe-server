//! Authenticated TLS room requests and fixed-target guest game channels.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{Value, json};

use super::{pipe, tls};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct GamePorts { auth: u16, login: u16, game: u16 }
static GAME_PORTS: OnceLock<Mutex<HashMap<PathBuf, GamePorts>>> = OnceLock::new();

#[derive(Clone)]
pub(super) struct ProviderInfo { pub port: u16, pub fingerprint: String }
struct Provider {
    info: ProviderInfo,
    running: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}
static PROVIDERS: OnceLock<Mutex<HashMap<PathBuf, Provider>>> = OnceLock::new();

struct ClientBridge {
    running: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}
static CLIENTS: OnceLock<Mutex<HashMap<(PathBuf, String), ClientBridge>>> = OnceLock::new();

fn database_key(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|error| format!("无法定位游戏数据库: {error}"))
}

pub(super) fn register_game(path: &Path, auth: u16, login: u16, game: u16) -> Result<(), String> {
    if auth == 0 || login == 0 || game == 0 || auth == login || auth == game || login == game {
        return Err("游戏三通道端口必须非零且互不相同".to_owned());
    }
    let path = database_key(path)?;
    GAME_PORTS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "游戏通道登记不可用")?.insert(path, GamePorts { auth, login, game });
    Ok(())
}

fn ports(path: &Path) -> Result<GamePorts, String> {
    let key = database_key(path)?;
    GAME_PORTS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "游戏通道登记不可用")?.get(&key).copied()
        .ok_or_else(|| "游戏运行时尚未登记三通道".to_owned())
}

fn server_config() -> Result<(Arc<ServerConfig>, String), String> {
    let generated = rcgen::generate_simple_self_signed(vec!["astracraft-provider".to_owned()])
        .map_err(|error| format!("无法创建提供方证书: {error}"))?;
    let cert = generated.cert.der().clone();
    let fingerprint = tls::fingerprint(cert.as_ref());
    let key = PrivateKeyDer::Pkcs8(generated.key_pair.serialize_der().into());
    let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(|error| error.to_string())?
        .with_no_client_auth().with_single_cert(vec![cert], key).map_err(|error| error.to_string())?;
    Ok((Arc::new(config), fingerprint))
}

pub(super) fn start_provider(path: &Path) -> Result<ProviderInfo, String> {
    let path = database_key(path)?;
    ports(&path)?;
    let mut providers = PROVIDERS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "加密提供方状态不可用")?;
    if let Some(provider) = providers.get(&path) {
        if provider.running.load(Ordering::Acquire) { return Ok(provider.info.clone()); }
    }
    if let Some(old) = providers.remove(&path) {
        old.thread.join().map_err(|_| "加密提供方线程异常退出")?;
    }
    let (config, fingerprint) = server_config()?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|error| format!("无法启动加密提供方: {error}"))?;
    listener.set_nonblocking(true).map_err(|error| error.to_string())?;
    let info = ProviderInfo { port: listener.local_addr().map_err(|error| error.to_string())?.port(), fingerprint };
    let running = Arc::new(AtomicBool::new(true));
    let thread_running = running.clone();
    let thread_path = path.clone();
    let thread = std::thread::Builder::new().name("online-provider-tls".into()).spawn(move || {
        let limits = crate::connection_budget::ListenerBudget::default();
        while thread_running.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((socket, peer)) => {
                    let Some(lease) = limits.acquire(peer.ip()) else { continue };
                    let path = thread_path.clone();
                    let config = config.clone();
                    let running = thread_running.clone();
                    if let Err(error) = std::thread::Builder::new().name("online-tls-peer".into()).spawn(move || {
                        let _lease = lease;
                        if let Err(error) = serve_peer(socket, config, &path, running) {
                            if !matches!(error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe) {
                                eprintln!("encrypted room connection closed: {}", error.kind());
                            }
                        }
                    }) { eprintln!("encrypted room worker unavailable: {error}"); }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(30)),
                Err(error) => { eprintln!("encrypted room accept failed: {}", error.kind()); break; }
            }
        }
        thread_running.store(false, Ordering::Release);
    }).map_err(|error| format!("无法启动加密提供方线程: {error}"))?;
    providers.insert(path, Provider { info: info.clone(), running, thread });
    Ok(info)
}

pub(super) fn provider_info(path: &Path) -> Option<ProviderInfo> {
    let key = database_key(path).ok()?;
    let providers = PROVIDERS.get()?.lock().ok()?;
    providers.get(&key).filter(|provider| provider.running.load(Ordering::Acquire)).map(|provider| provider.info.clone())
}

pub(super) fn stop_provider(path: &Path) -> Result<(), String> {
    let key = database_key(path)?;
    let Some(providers) = PROVIDERS.get() else { return Ok(()); };
    let provider = providers.lock().map_err(|_| "加密提供方状态不可用")?.remove(&key);
    if let Some(provider) = provider {
        provider.running.store(false, Ordering::Release);
        provider.thread.join().map_err(|_| "加密提供方线程异常退出")?;
    }
    Ok(())
}

fn room_request(request: &Value, path: &Path) -> Value {
    let Some(mut room) = request.get("request").cloned() else { return json!({"ok":false,"error":"缺少房间请求"}); };
    let op = room.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
    if !matches!(op.as_str(), "status" | "list" | "create" | "join" | "reconnect" | "leave" | "publish") {
        return json!({"ok":false,"error":"不支持的访客房间操作"});
    }
    if matches!(op.as_str(), "create" | "join") {
        let Some(object) = room.as_object_mut() else { return json!({"ok":false,"error":"无效的房间请求"}); };
        object.insert("source".into(), json!("local"));
        object.insert("guest".into(), json!(true));
        object.remove("grant");
    } else if matches!(op.as_str(), "reconnect" | "leave" | "publish") {
        if let Err(error) = crate::online_rooms::guest::validate_session(&room, path) {
            return json!({"ok":false,"error":error});
        }
    }
    super::dispatch_secure(room, path)
}

fn serve_peer(socket: TcpStream, config: Arc<ServerConfig>, path: &Path, running: Arc<AtomicBool>) -> io::Result<()> {
    // Windows inherits the accept loop's nonblocking mode on the new socket.
    // The framed handshake is synchronous. Only the game pump polls for I/O.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let connection = ServerConnection::new(config).map_err(io::Error::other)?;
    let mut stream = StreamOwned::new(connection, socket);
    let request = pipe::read_frame(&mut stream)?;
    match request.get("kind").and_then(Value::as_str) {
        Some("room") => pipe::write_frame(&mut stream, &room_request(&request, path)),
        Some("registered-profile") => {
            let result = match crate::online_rooms::guest::profile::export_registered(&request, path) {
                Ok(profile) => json!({"ok":true, "profile":profile}),
                Err(error) => super::failure(error),
            };
            pipe::write_frame(&mut stream, &result)
        }
        Some("ticket") => {
            let result = crate::online_rooms::guest::issue(&request, path);
            pipe::write_frame(&mut stream, &result)
        }
        Some("stream") => {
            if let Err(error) = crate::online_rooms::guest::validate_session(&request, path) {
                return pipe::write_frame(&mut stream, &json!({"ok":false,"error":error}));
            }
            let game = match ports(path) {
                Ok(ports) => ports,
                Err(error) => return pipe::write_frame(&mut stream, &json!({"ok":false,"error":error})),
            };
            let target = match request.get("channel").and_then(Value::as_str) {
                Some("auth") => game.auth,
                Some("login") => game.login,
                Some("game") => game.game,
                _ => return pipe::write_frame(&mut stream, &json!({"ok":false,"error":"未知游戏通道"})),
            };
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, target));
            let game = match TcpStream::connect_timeout(&address, TIMEOUT) {
                Ok(game) => game,
                Err(_) => return pipe::write_frame(&mut stream, &json!({"ok":false,"error":"本机游戏通道不可用"})),
            };
            pipe::write_frame(&mut stream, &json!({"ok":true}))?;
            let path = path.to_path_buf();
            let connection = rustls::Connection::Server(stream.conn);
            pipe::pump(connection, stream.sock, game, running, || {
                crate::online_rooms::guest::validate_session(&request, &path)
            })
        }
        _ => pipe::write_frame(&mut stream, &json!({"ok":false,"error":"无效的加密请求"})),
    }
}

fn exchange(request: &Value, path: &Path, message: Value) -> Result<Value, String> {
    let mut stream = tls::connect_confirmed(request, path)?;
    pipe::write_frame(&mut stream, &message).map_err(tls::socket_error)?;
    pipe::read_frame(&mut stream).map_err(tls::socket_error)
}

pub(super) fn guest_request(request: &Value, path: &Path) -> Result<Value, String> {
    let room = request.get("request").ok_or("缺少房间请求")?;
    let result = exchange(request, path, json!({"kind":"room","request":room}))?;
    if room.get("op").and_then(Value::as_str) == Some("leave")
        && result.get("ok").and_then(Value::as_bool) == Some(true) {
        if let Some(session) = room.get("session").and_then(Value::as_str) { stop_client(path, session)?; }
    }
    Ok(result)
}

fn identity(request: &Value) -> Result<(&str, u64, u64), String> {
    let session = request.get("session").and_then(Value::as_str).filter(|value| !value.is_empty())
        .ok_or("缺少访客房间 session")?;
    let room_id = request.get("room_id").and_then(Value::as_u64).filter(|value| *value != 0)
        .ok_or("缺少访客 room_id")?;
    let player_id = request.get("player_id").and_then(Value::as_u64).filter(|value| *value != 0)
        .ok_or("缺少访客 player_id")?;
    Ok((session, room_id, player_id))
}

fn run_client_listener(
    listener: TcpListener, channel: &'static str, request: Value, path: PathBuf, running: Arc<AtomicBool>,
) {
    let limits = crate::connection_budget::ListenerBudget::default();
    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((game, peer)) => {
                let Some(lease) = limits.acquire(peer.ip()) else { continue };
                let path = path.clone();
                let request = request.clone();
                let running = running.clone();
                if let Err(error) = std::thread::Builder::new().name("online-guest-stream".into()).spawn(move || {
                    let _lease = lease;
                    if let Err(error) = connect_game(game, channel, &request, &path, running) {
                        eprintln!("guest game channel closed: {}", error.kind());
                    }
                }) { eprintln!("guest game worker unavailable: {error}"); }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(30)),
            Err(error) => { eprintln!("guest game listener failed: {}", error.kind()); break; }
        }
    }
    running.store(false, Ordering::Release);
}

fn connect_game(game: TcpStream, channel: &str, request: &Value, path: &Path, running: Arc<AtomicBool>) -> io::Result<()> {
    let (session, room_id, player_id) = identity(request).map_err(io::Error::other)?;
    let mut stream = tls::connect_confirmed(request, path).map_err(io::Error::other)?;
    pipe::write_frame(&mut stream, &json!({"kind":"stream","channel":channel,
        "session":session,"room_id":room_id,"player_id":player_id}))?;
    let response = pipe::read_frame(&mut stream)?;
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(io::Error::other(response.get("error").and_then(Value::as_str).unwrap_or("访客游戏通道被拒绝")));
    }
    let connection = rustls::Connection::Client(stream.conn);
    pipe::pump(connection, stream.sock, game, running, || Ok(()))
}

pub(super) fn guest_bridge(request: &Value, path: &Path) -> Result<Value, String> {
    let (session, room_id, player_id) = identity(request)?;
    let listeners = [
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)),
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)),
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)),
    ].into_iter().collect::<Result<Vec<_>, _>>().map_err(|error| format!("无法创建本机游戏代理: {error}"))?;
    let mut assigned = Vec::with_capacity(3);
    for listener in &listeners {
        listener.set_nonblocking(true).map_err(|error| error.to_string())?;
        assigned.push(listener.local_addr().map_err(|error| error.to_string())?.port());
    }
    let mut admission = json!({"kind":"ticket","room_id":room_id,
        "player_id":player_id,"session":session});
    if let Some(origin) = request.get("origin") {
        let grant = request.get("profile_grant").and_then(Value::as_str).ok_or("请先取得原服授权")?;
        let exported = exchange(origin, path, json!({
            "kind":"registered-profile", "player_id":player_id, "grant":grant,
        }))?;
        if exported["ok"] != true {
            return Err(exported["error"].as_str().unwrap_or("原服未提供角色蓝图").to_owned());
        }
        let snapshot = crate::online_rooms::guest::profile::decode(exported["profile"].clone())?;
        admission["profile"] = serde_json::to_value(snapshot).map_err(|error| error.to_string())?;
    } else if let Some(grant) = request.get("local_grant") {
        admission["profile"] = crate::online_rooms::guest::profile::export_local(
            &json!({"player_id":player_id,"grant":grant}), path,
        )?;
    }
    let ticket = exchange(request, path, admission)?;
    if ticket.get("ok").and_then(Value::as_bool) != Some(true)
        || ticket.get("game_join_ready").and_then(Value::as_bool) != Some(true) {
        return Err(ticket.get("error").and_then(Value::as_str).unwrap_or("无法创建访客游戏身份").to_owned());
    }
    let pairing = ticket.get("pairing").filter(|value| value.is_object()).cloned().ok_or("访客配对资料缺失")?;
    let native = ticket.get("native_player_id").and_then(Value::as_u64).ok_or("访客游戏身份缺失")?;
    if pairing.get("local_player_id").and_then(Value::as_u64) != Some(native)
        || pairing.get("local_credential").and_then(Value::as_str).is_none() {
        return Err("访客配对资料不一致".to_owned());
    }
    let running = Arc::new(AtomicBool::new(true));
    let mut threads = Vec::new();
    for (listener, channel) in listeners.into_iter().zip(["auth", "login", "game"]) {
        let path = path.to_path_buf();
        let request = request.clone();
        let thread_running = running.clone();
        match std::thread::Builder::new().name(format!("online-guest-{channel}")).spawn(move || {
            run_client_listener(listener, channel, request, path, thread_running);
        }) {
            Ok(thread) => threads.push(thread),
            Err(error) => {
                running.store(false, Ordering::Release);
                for thread in threads { let _ = thread.join(); }
                return Err(format!("无法启动本机游戏代理: {error}"));
            }
        }
    }
    let key = (path.to_path_buf(), session.to_owned());
    let old = CLIENTS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "访客代理状态不可用")?.insert(key, ClientBridge { running, threads });
    if let Some(old) = old { stop_bridge(old)?; }
    Ok(json!({"ok":true,"auth_port":assigned[0],"login_port":assigned[1],"game_port":assigned[2],
        "room_id":room_id,"native_player_id":native,"pairing":pairing,"game_join_ready":true}))
}

fn stop_bridge(bridge: ClientBridge) -> Result<(), String> {
    bridge.running.store(false, Ordering::Release);
    for thread in bridge.threads {
        thread.join().map_err(|_| "本机游戏代理线程异常退出")?;
    }
    Ok(())
}

pub(super) fn stop_client(path: &Path, session: &str) -> Result<(), String> {
    let Some(clients) = CLIENTS.get() else { return Ok(()); };
    let bridge = clients.lock().map_err(|_| "访客代理状态不可用")?
        .remove(&(path.to_path_buf(), session.to_owned()));
    if let Some(bridge) = bridge { stop_bridge(bridge)?; }
    Ok(())
}

//! TLS certificate pinning for explicitly confirmed room providers.

use std::collections::HashMap;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ring::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, Error, SignatureScheme, StreamOwned};
use serde_json::{Value, json};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
type Endpoint = (PathBuf, String, u16);
type Pins = HashMap<Endpoint, [u8; 32]>;
static PENDING: OnceLock<Mutex<Pins>> = OnceLock::new();
static CONFIRMED: OnceLock<Mutex<Pins>> = OnceLock::new();

fn fingerprint_bytes(cert: &[u8]) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(digest(&SHA256, cert).as_ref());
    bytes
}

pub(super) fn fingerprint(cert: &[u8]) -> String {
    format_fingerprint(&fingerprint_bytes(cert))
}

fn format_fingerprint(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":")
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32], String> {
    let hex: String = value.chars().filter(|ch| *ch != ':' && !ch.is_ascii_whitespace()).collect();
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("证书指纹应为 32 字节 SHA-256".to_owned());
    }
    let mut result = [0u8; 32];
    for (index, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .map_err(|_| "证书指纹格式无效")?;
    }
    Ok(result)
}

fn endpoint(request: &Value, path: &Path) -> Result<Endpoint, String> {
    let host = request.get("host").and_then(Value::as_str).filter(|host| {
        !host.is_empty() && host.len() <= 255
            && !host.chars().any(|ch| matches!(ch, '\r' | '\n' | '/' | '@'))
    }).ok_or("缺少或无效的提供方 host")?;
    let port = request.get("port").and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok()).filter(|port| *port != 0)
        .ok_or("缺少或无效的提供方 TLS port")?;
    Ok((path.to_path_buf(), host.to_ascii_lowercase(), port))
}

#[derive(Debug)]
struct PinVerifier {
    expected: Option<[u8; 32]>,
    observed: Arc<Mutex<Option<[u8; 32]>>>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self, cert: &CertificateDer<'_>, _chain: &[CertificateDer<'_>],
        _name: &ServerName<'_>, _ocsp: &[u8], _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let observed = fingerprint_bytes(cert.as_ref());
        if let Some(expected) = &self.expected {
            #[allow(deprecated)]
            ring::constant_time::verify_slices_are_equal(expected, &observed)
                .map_err(|_| Error::General("房间提供方证书指纹不匹配".to_owned()))?;
        }
        *self.observed.lock().map_err(|_| Error::General("证书指纹状态不可用".to_owned()))? = Some(observed);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self, message: &[u8], cert: &CertificateDer<'_>, signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signed,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self, message: &[u8], cert: &CertificateDer<'_>, signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signed,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

pub(super) type ClientStream = StreamOwned<ClientConnection, TcpStream>;

fn connect(endpoint: &Endpoint, pin: Option<[u8; 32]>) -> Result<(ClientStream, [u8; 32]), String> {
    let (_, host, port) = endpoint;
    let addresses = (host.as_str(), *port).to_socket_addrs().map_err(|error| error.to_string())?;
    let mut socket = None;
    for address in addresses {
        if let Ok(stream) = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            socket = Some(stream);
            break;
        }
    }
    let socket = socket.ok_or("无法连接提供方 TLS 端口")?;
    socket.set_read_timeout(Some(CONNECT_TIMEOUT)).map_err(|error| error.to_string())?;
    socket.set_write_timeout(Some(CONNECT_TIMEOUT)).map_err(|error| error.to_string())?;
    let observed = Arc::new(Mutex::new(None));
    let verifier = PinVerifier { expected: pin, observed: observed.clone() };
    let provider = rustls::crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions().map_err(|error| error.to_string())?
        .dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth();
    let name = ServerName::try_from(host.clone()).map_err(|_| "提供方地址无效")?;
    let connection = ClientConnection::new(Arc::new(config), name).map_err(|error| error.to_string())?;
    let mut stream = StreamOwned::new(connection, socket);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).map_err(|error| format!("TLS 握手失败: {error}"))?;
    }
    let pin = observed.lock().map_err(|_| "证书指纹状态不可用")?
        .ok_or("提供方没有返回证书")?;
    Ok((stream, pin))
}

pub(super) fn probe(request: &Value, path: &Path) -> Result<Value, String> {
    let endpoint = endpoint(request, path)?;
    let (_stream, pin) = connect(&endpoint, None)?;
    PENDING.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "证书指纹状态不可用")?.insert(endpoint, pin);
    Ok(json!({"ok":true,"fingerprint":format_fingerprint(&pin)}))
}

pub(super) fn confirm(request: &Value, path: &Path) -> Result<Value, String> {
    if request.get("confirmed").and_then(Value::as_bool) != Some(true) {
        return Err("请先核对并确认双方指纹一致".to_owned());
    }
    let endpoint = endpoint(request, path)?;
    let supplied = parse_fingerprint(request.get("fingerprint").and_then(Value::as_str)
        .ok_or("缺少证书指纹")?)?;
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "证书指纹状态不可用")?;
    if pending.get(&endpoint) != Some(&supplied) { return Err("指纹与最近一次查看的证书不一致".to_owned()); }
    drop(pending);
    CONFIRMED.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "证书指纹状态不可用")?.insert(endpoint, supplied);
    Ok(json!({"ok":true,"fingerprint":format_fingerprint(&supplied)}))
}

pub(super) fn connect_confirmed(request: &Value, path: &Path) -> Result<ClientStream, String> {
    let endpoint = endpoint(request, path)?;
    let confirmed = CONFIRMED.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "证书指纹状态不可用")?;
    let supplied = confirmed.get(&endpoint).copied().ok_or("请先在本机确认提供方证书指纹")?;
    drop(confirmed);
    connect(&endpoint, Some(supplied)).map(|(stream, _)| stream)
}

pub(super) fn socket_error(error: io::Error) -> String {
    format!("安全连接失败: {error}")
}

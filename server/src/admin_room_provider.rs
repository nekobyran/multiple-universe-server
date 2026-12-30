//! Admin bridge for the game process's online discovery and provider operations.

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::admin::{AdminState, error, json_rejection, now_seconds};
use crate::admin_api::{blocking, forbidden, store_error};
use crate::admin_auth::Actor;
use crate::admin_store::{self as store, StoreError};

const ROOM_PROVIDER_TARGET: &str = "room_provider";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Operation {
    ProviderOverview,
    Provider,
    DiscoveryConfig,
    DiscoverySettings,
    DirectoryStatus,
    DirectorySync,
    HostCreate,
    HostPublic,
    HostCancel,
}

impl Operation {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "provider_overview" => Some(Self::ProviderOverview),
            "provider" => Some(Self::Provider),
            "discovery_config" => Some(Self::DiscoveryConfig),
            "discovery_settings" => Some(Self::DiscoverySettings),
            "directory_status" => Some(Self::DirectoryStatus),
            "directory_sync" => Some(Self::DirectorySync),
            "host_create" => Some(Self::HostCreate),
            "host_public" => Some(Self::HostPublic),
            "host_cancel" => Some(Self::HostCancel),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ProviderOverview => "provider_overview",
            Self::Provider => "provider",
            Self::DiscoveryConfig => "discovery_config",
            Self::DiscoverySettings => "discovery_settings",
            Self::DirectoryStatus => "directory_status",
            Self::DirectorySync => "directory_sync",
            Self::HostCreate => "host_create",
            Self::HostPublic => "host_public",
            Self::HostCancel => "host_cancel",
        }
    }

    fn is_write(self) -> bool {
        matches!(
            self,
            Self::Provider
                | Self::DiscoveryConfig
                | Self::DirectorySync
                | Self::HostCreate
                | Self::HostPublic
                | Self::HostCancel
        )
    }
}

pub(super) fn router() -> Router<Arc<AdminState>> {
    Router::new().route("/admin/room-provider", post(room_provider_request))
}

fn parse_request(request: &Value) -> Result<Operation, Response> {
    if !request.is_object() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "room provider request must be a JSON object",
        ));
    }
    let Some(op) = request.get("op").and_then(Value::as_str) else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "room provider request requires op",
        ));
    };
    Operation::parse(op).ok_or_else(|| {
        error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unsupported room provider operation",
        )
    })
}

fn unavailable(reason: String) -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "room_provider_unavailable",
        &reason,
    )
}

async fn room_provider_request(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("room provider"));
    }
    let Json(request) = body.map_err(json_rejection)?;
    let operation = parse_request(&request)?;

    let result = if state.embedded_storage.is_some() {
        let database = Arc::clone(&state);
        blocking(move || -> Result<Value, String> {
            Ok(crate::online_discovery::dispatch(
                request,
                &database.db_path,
                true,
            ))
        })
        .await?
    } else {
        let config_path = state.config_path.clone();
        blocking(move || request_loopback(&config_path, &request)).await?
    };
    let result = result.map_err(unavailable)?;

    if operation.is_write() {
        audit_write(&state, &actor, operation).await?;
    }
    Ok(Json(result).into_response())
}

async fn audit_write(
    state: &Arc<AdminState>,
    actor: &Actor,
    operation: Operation,
) -> Result<(), Response> {
    let database = Arc::clone(state);
    let actor_name = actor.name.clone();
    let role = actor.role.as_str();
    let action = format!("room_provider.{}", operation.as_str());
    blocking(move || -> Result<(), StoreError> {
        database.with_admin(|connection| {
            store::audit(
                connection,
                &actor_name,
                role,
                &action,
                ROOM_PROVIDER_TARGET,
                &json!({}),
                now_seconds(),
            )
        })
    })
    .await?
    .map_err(store_error)
}

fn lobby_addr(config_path: &Path) -> Result<SocketAddr, String> {
    let text = fs::read_to_string(config_path)
        .map_err(|_| "room provider unavailable: server config could not be read".to_owned())?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| "room provider unavailable: server config is not valid JSON".to_owned())?;
    let config_dir = config_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let config = crate::runtime::ServerConfig::from_json(&value, config_dir)
        .map_err(|failure| format!("room provider unavailable: {failure}"))?;
    if config.lobby_port == 0 {
        return Err(
            "room provider unavailable: lobby_port is disabled in server config".to_owned(),
        );
    }
    match config.bind_ip {
        IpAddr::V4(ip) if ip.is_loopback() => {
            Ok(SocketAddr::V4(SocketAddrV4::new(ip, config.lobby_port)))
        }
        IpAddr::V4(ip) if ip.is_unspecified() => Ok(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            config.lobby_port,
        ))),
        IpAddr::V6(ip) if ip.is_loopback() => Ok(SocketAddr::V6(SocketAddrV6::new(
            ip,
            config.lobby_port,
            0,
            0,
        ))),
        IpAddr::V6(ip) if ip.is_unspecified() => Ok(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            config.lobby_port,
            0,
            0,
        ))),
        _ => Err(
            "room provider unavailable: lobby listener is not bound to a loopback address"
                .to_owned(),
        ),
    }
}

fn request_loopback(config_path: &Path, request: &Value) -> Result<Value, String> {
    let addr = lobby_addr(config_path)?;
    let body = serde_json::to_vec(request)
        .map_err(|_| "room provider unavailable: request could not be encoded".to_owned())?;
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|failure| {
        match failure.kind() {
            std::io::ErrorKind::TimedOut => {
                "room provider unavailable: local lobby service connection timed out".to_owned()
            }
            std::io::ErrorKind::ConnectionRefused => {
                format!("room provider unavailable: local lobby service is not listening at {addr}")
            }
            _ => {
                format!("room provider unavailable: local lobby service is unreachable at {addr}")
            }
        }
    })?;
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        return Err(
            "room provider unavailable: local lobby service timeout setup failed".to_owned(),
        );
    }
    let head = format!(
        "POST /online HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(&body))
        .and_then(|()| stream.flush())
        .map_err(|_| {
            "room provider unavailable: local lobby service did not accept the request".to_owned()
        })?;
    let (status, response_body) = read_response(&mut stream)?;
    if status != 200 {
        return Err(format!(
            "room provider unavailable: local lobby service returned HTTP {status}"
        ));
    }
    serde_json::from_slice(&response_body).map_err(|_| {
        "room provider unavailable: local lobby service returned invalid JSON".to_owned()
    })
}

fn read_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), String> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut parsed: Option<(u16, usize, Option<usize>)> = None;
    loop {
        if let Some((status, header_end, Some(length))) = parsed
            && raw.len() >= header_end.saturating_add(length)
        {
            return Ok((status, raw[header_end..header_end + length].to_vec()));
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|failure| match failure.kind() {
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    "room provider unavailable: local lobby service timed out".to_owned()
                }
                _ => "room provider unavailable: local lobby service did not return a response"
                    .to_owned(),
            })?;
        if read == 0 {
            let Some((status, header_end, length)) = parsed else {
                return Err(
                    "room provider unavailable: local lobby service closed without a response"
                        .to_owned(),
                );
            };
            let body_end = match length {
                Some(length) => {
                    let end = header_end.saturating_add(length);
                    if raw.len() < end {
                        return Err(
                            "room provider unavailable: local lobby service returned a truncated response"
                                .to_owned(),
                        );
                    }
                    end
                }
                None => raw.len(),
            };
            return Ok((status, raw[header_end..body_end].to_vec()));
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(
                "room provider unavailable: local lobby service response is too large".to_owned(),
            );
        }
        if parsed.is_none() {
            if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                parsed = Some(parse_http_head(&raw[..position + 4])?);
            } else if raw.len() > MAX_HEADER_BYTES {
                return Err(
                    "room provider unavailable: local lobby service returned oversized HTTP headers"
                        .to_owned(),
                );
            }
        }
    }
}

fn parse_http_head(head: &[u8]) -> Result<(u16, usize, Option<usize>), String> {
    let text = std::str::from_utf8(head).map_err(|_| {
        "room provider unavailable: local lobby service returned invalid HTTP headers".to_owned()
    })?;
    let mut lines = text.split("\r\n");
    let mut status_parts = lines.next().unwrap_or_default().split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(
            "room provider unavailable: local lobby service returned an invalid HTTP status line"
                .to_owned(),
        );
    }
    let status = status_parts
        .next()
        .and_then(|raw| raw.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status))
        .ok_or_else(|| {
            "room provider unavailable: local lobby service returned an invalid HTTP status"
                .to_owned()
        })?;
    let mut content_length = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Err(
                "room provider unavailable: local lobby service returned invalid HTTP headers"
                    .to_owned(),
            );
        };
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(
                    "room provider unavailable: local lobby service returned duplicate content length"
                        .to_owned(),
                );
            }
            let length = value.trim().parse::<usize>().map_err(|_| {
                "room provider unavailable: local lobby service returned an invalid content length"
                    .to_owned()
            })?;
            if length > MAX_RESPONSE_BYTES {
                return Err(
                    "room provider unavailable: local lobby service response is too large"
                        .to_owned(),
                );
            }
            content_length = Some(length);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(
                "room provider unavailable: local lobby service returned unsupported transfer encoding"
                    .to_owned(),
            );
        }
    }
    Ok((status, head.len(), content_length))
}



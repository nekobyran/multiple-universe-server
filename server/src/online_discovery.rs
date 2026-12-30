//! Shared `/online` dispatcher for the embedded and standalone HTTP servers.

use std::path::Path;

use serde_json::{Value, json};

#[path = "entry_notices.rs"]
mod entry_notices;

#[path = "online_discovery_bridge.rs"]
mod bridge;
#[path = "online_discovery_pipe.rs"]
mod pipe;
#[path = "online_discovery_directory.rs"]
mod directory;
#[path = "online_discovery_lan.rs"]
mod lan;
#[path = "online_discovery_publish.rs"]
mod publish;
#[path = "online_discovery_transport.rs"]
mod transport;
#[path = "online_discovery_routes.rs"]
mod routes;
#[path = "online_discovery_tls.rs"]
mod tls;


fn failure(error: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": error.to_string()})
}

fn local_only(is_loopback: bool) -> Result<(), &'static str> {
    if is_loopback { Ok(()) } else { Err("此操作仅允许本机调用") }
}

/// Registers the three game listeners after they have successfully bound.
pub fn register_game(path: &Path, auth: u16, login: u16, game: u16) -> Result<(), String> {
    bridge::register_game(path, auth, login, game)
}

fn room_key(request: &Value) -> Option<String> {
    match request.get("room_id")? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn provider(request: Value, path: &Path, is_loopback: bool) -> Value {
    if let Err(error) = local_only(is_loopback) { return failure(error); }
    let enabled = request.get("enabled").and_then(Value::as_bool);
    let mut result = match publish::handle_room(request, path) {
        Ok(result) => result,
        Err(error) => return failure(error),
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) { return result; }
    match enabled {
        Some(true) => match bridge::start_provider(path)
            .and_then(|info| lan::start(path).map(|port| (info, port))) {
            Ok((info, port)) => {
                result["lan_port"] = json!(port);
                result["tls_port"] = json!(info.port);
                result["fingerprint"] = json!(info.fingerprint);
                if let Err(error) = publish::schedule(path) {
                    result["directory_error"] = json!(error);
                }
            }
            Err(error) => {
                if let Err(stop_error) = bridge::stop_provider(path) {
                    eprintln!("could not close guest provider after startup failure: {stop_error}");
                }
                let rollback = publish::handle_room(json!({"op":"provider", "enabled":false}), path)
                    .unwrap_or_else(failure);
                if rollback.get("ok").and_then(Value::as_bool) != Some(true) {
                    return failure(format!("{error}；无法撤回提供方开关"));
                }
                return failure(error);
            }
        },
        Some(false) => {
            let stopped = bridge::stop_provider(path);
            if let Err(error) = lan::stop(path).and(stopped) { return failure(error); }
            if let Err(error) = publish::schedule(path) {
                result["directory_error"] = json!(error);
            }
        }
        None => {}
    }
    result
}

fn publish_status(result: &mut Value, request: &Value, path: &Path) {
    let key = room_key(request).or_else(|| room_key(result));
    let result_object = match result.as_object_mut() { Some(object) => object, None => return };
    match publish::sync_now(path) {
        Ok(status) => {
            let configured = status.get("configured").and_then(Value::as_bool).unwrap_or(false);
            result_object.insert("directory_configured".into(), json!(configured));
            if request.get("public").and_then(Value::as_bool) == Some(true) {
                let room = key.and_then(|key| status.get("rooms")?.get(&key).cloned());
                let published = room.as_ref().and_then(|room| room.get("published"))
                    .and_then(Value::as_bool).unwrap_or(false);
                result_object.insert("directory_published".into(), json!(published));
                if !published {
                    let error = room.as_ref().and_then(|room| room.get("error"))
                        .and_then(Value::as_str)
                        .unwrap_or(if configured { "目录未收到该房间摘要" } else { "未配置中央目录" });
                    result_object.insert("directory_error".into(), json!(error));
                }
            } else if status.get("ok").and_then(Value::as_bool) == Some(false) {
                result_object.insert("directory_error".into(), json!("目录撤回失败，原登记将在到期后下架"));
            }
        }
        Err(error) => {
            result_object.insert("directory_published".into(), json!(false));
            result_object.insert("directory_error".into(), json!(error));
        }
    }
}

/// Directory operations are handled here. All other room operations are passed
/// to `online_rooms` unchanged. `is_loopback` must come from the actual peer.
pub fn dispatch(request: Value, db_path: &Path, is_loopback: bool) -> Value {
    let op = request.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
    if matches!(op.as_str(), "provider_overview" | "host_create" | "host_public" | "host_cancel") && !is_loopback {
        return failure("仅提供方本机可管理托管房间");
    }
    if let Some(result) = directory::handle(&request, db_path) { return result; }
    let handled = match op.as_str() {
        "entry_notices" => return entry_notices::read(db_path)
            .unwrap_or_else(|_| failure("公告暂时不可用")),
        "discover" => Some(lan::discover()),
        "guest_probe" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| tls::probe(&request, db_path))),
        "guest_confirm" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| tls::confirm(&request, db_path))),
        "guest_request" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| bridge::guest_request(&request, db_path))),
        "guest_bridge" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| bridge::guest_bridge(&request, db_path))),
        "connect" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| transport::select_with_path(&request, db_path))),
        "discovery_config" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| publish::configure(&request, db_path))),
        "discovery_settings" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| publish::settings(db_path))),
        "directory_sync" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| publish::sync_now(db_path))),
        "directory_status" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| publish::status(db_path))),
        "directory_remote_list" => Some(local_only(is_loopback).map_err(str::to_owned)
            .and_then(|()| publish::remote_list(db_path))),
        "provider" => return provider(request, db_path, is_loopback),
        _ => None,
    };
    if let Some(result) = handled { return result.unwrap_or_else(failure); }

    if !is_loopback && request.get("source").and_then(Value::as_str) == Some("local") {
        return failure("访客请通过已配对的加密连接入房");
    }
    let mut response = dispatch_secure(request, db_path);
    if matches!(op.as_str(), "status" | "provider_overview") && response["ok"] == true {
        if is_loopback {
            let port = lan::active_port(db_path);
            response["lan_port"] = json!(port);
            response["listening"] = json!(port.is_some() && bridge::provider_info(db_path).is_some());
        }
        if let Some(info) = bridge::provider_info(db_path) {
            response["tls_port"] = json!(info.port);
            if is_loopback {
                response["fingerprint"] = json!(info.fingerprint);
            }
        }
    }
    response
}

fn dispatch_secure(request: Value, db_path: &Path) -> Value {
    let op = request.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
    let mut result = match publish::handle_room(request.clone(), db_path) {
        Ok(result) => result,
        Err(error) => return failure(error),
    };
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        if matches!(op.as_str(), "publish" | "host_public" | "host_cancel")
            || (matches!(op.as_str(),"create" | "host_create") && request["public"] == true) {
            publish_status(&mut result, &request, db_path);
        } else if matches!(op.as_str(), "create" | "join" | "leave" | "reconnect") {
            if let Err(error) = publish::schedule(db_path) {
                eprintln!("directory update unavailable: {error}");
            }
        }
    }
    result
}

//! Route selection for direct, tunnel and relay room endpoints.

use std::path::Path;

use serde_json::{Value, json};

fn pair<'a>(
    request: &'a Value,
    host_key: &str,
    port_key: &str,
) -> Result<Option<(&'a str, u16)>, String> {
    let host = request.get(host_key).and_then(Value::as_str);
    let port = request
        .get(port_key)
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| *value != 0);
    match (host, port) {
        (None, None) => Ok(None),
        (Some(host), Some(port))
            if !host.is_empty()
                && host.len() <= 255
                && !host.chars().any(|ch| matches!(ch, '\r' | '\n' | '/' | '@')) =>
        {
            Ok(Some((host, port)))
        }
        _ => Err(format!("{host_key} 和 {port_key} 必须同时提供")),
    }
}

fn optional_port(request: &Value, key: &str) -> Result<Option<u16>, String> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .map(Some)
            .ok_or_else(|| format!("{key} 无效")),
    }
}

fn require_tls(request: &Value) -> Result<bool, String> {
    match request.get("require_tls") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err("require_tls 必须是布尔值".to_owned()),
    }
}

fn probe_tls(host: &str, port: u16, path: &Path) -> Result<String, String> {
    let result = super::tls::probe(&json!({"host": host, "port": port}), path)?;
    result
        .get("fingerprint")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "TLS 探测未返回证书指纹".to_owned())
}

/// Selects the first reachable route. With `require_tls`, probes the route's
/// guest TLS endpoint and returns its fingerprint without confirming it.
pub(super) fn select(request: &Value, path: &Path) -> Result<Value, String> {
    let direct = pair(request, "host", "port")?.ok_or("缺少直连地址")?;
    let tunnel = pair(request, "tunnel_host", "tunnel_port")?;
    let relay = pair(request, "relay_host", "relay_port")?;
    let direct_tls = optional_port(request, "tls_port")?;
    let tunnel_tls = optional_port(request, "tunnel_tls_port")?;
    let relay_tls = optional_port(request, "relay_tls_port")?;
    if tunnel.is_none() && tunnel_tls.is_some() {
        return Err("tunnel_tls_port 需要 tunnel_host 和 tunnel_port".to_owned());
    }
    if relay.is_none() && relay_tls.is_some() {
        return Err("relay_tls_port 需要 relay_host 和 relay_port".to_owned());
    }
    let require_tls = require_tls(request)?;
    let mut errors = Vec::new();
    for (route, address, tls_port) in [
        ("direct", Some(direct), direct_tls),
        ("tunnel", tunnel, tunnel_tls),
        ("relay", relay, relay_tls),
    ] {
        let Some((host, port)) = address else {
            continue;
        };
        if let Err(error) = super::transport::health(host, port) {
            errors.push(format!("{route}: {error}"));
            continue;
        }
        let mut selected = json!({"ok": true, "route": route, "host": host, "port": port});
        if let Some(tls_port) = tls_port {
            selected["tls_port"] = json!(tls_port);
        }
        if require_tls {
            let Some(tls_port) = tls_port else {
                errors.push(format!("{route}: 缺少 TLS 端口"));
                continue;
            };
            match probe_tls(host, tls_port, path) {
                Ok(fingerprint) => {
                    selected["tls_port"] = json!(tls_port);
                    selected["fingerprint"] = json!(fingerprint);
                    return Ok(selected);
                }
                Err(error) => {
                    errors.push(format!("{route}: {error}"));
                    continue;
                }
            }
        }
        return Ok(selected);
    }
    Err(format!("无法连接提供方（{}）", errors.join("，")))
}

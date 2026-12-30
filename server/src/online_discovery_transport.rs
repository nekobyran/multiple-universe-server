//! Select an actually reachable HTTP endpoint and talk to the directory.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(3);

fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let addresses = (host, port).to_socket_addrs().map_err(|error| error.to_string())?;
    let mut last_error = "没有可用地址".to_owned();
    for address in addresses {
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error.to_string(),
        }
    }
    Err(last_error)
}

pub(super) fn health(host: &str, port: u16) -> Result<(), String> {
    let mut stream = connect(host, port)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(|error| error.to_string())?;
    stream.set_write_timeout(Some(TIMEOUT)).map_err(|error| error.to_string())?;
    let request = format!("GET /health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(|error| error.to_string())?;
    let mut response = Vec::new();
    stream.take(4096).read_to_end(&mut response).map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&response).map_err(|error| error.to_string())?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or("无效的健康检查响应")?;
    let status = head.lines().next().unwrap_or_default();
    if !(status.starts_with("HTTP/1.1 200 ") || status.starts_with("HTTP/1.0 200 ")) {
        return Err("房间服务健康检查失败".to_owned());
    }
    let value: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    if value.get("status").and_then(Value::as_str) != Some("ready") {
        return Err("房间服务尚未就绪".to_owned());
    }
    Ok(())
}

pub(super) fn select_with_path(request: &Value, path: &Path) -> Result<Value, String> {
    super::routes::select(request, path)
}

pub(super) fn valid_url(url: &str) -> bool {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"));
    rest.is_some_and(|rest| {
        let authority = rest.split('/').next().unwrap_or_default();
        !authority.is_empty() && !authority.contains('@')
            && !url.chars().any(|ch| matches!(ch, '\r' | '\n' | '#'))
    })
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) fn post_json(url: &str, body: &Value) -> Result<Value, String> {
    if !valid_url(url) { return Err("目录地址必须是 HTTP 或 HTTPS 地址".to_owned()); }
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).redirects(0).build();
    let response = agent.post(url).set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(|error| match error {
            ureq::Error::Status(status, _) => format!("目录返回 HTTP {status}"),
            ureq::Error::Transport(_) => "无法连接中央目录".to_owned(),
        })?;
    serde_json::from_reader(response.into_reader().take(1024 * 1024))
        .map_err(|error| format!("目录返回无效 JSON: {error}"))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn post_json(url: &str, body: &Value) -> Result<Value, String> {
    if !valid_url(url) { return Err("目录地址必须是 HTTP 或 HTTPS 地址".to_owned()); }
    let rest = url.strip_prefix("http://")
        .ok_or("此平台需要通过本机 HTTPS 转发器访问 HTTPS 目录")?;
    let (authority, path) = rest.split_once('/').map_or((rest, "/".to_owned()), |(host, path)| {
        (host, format!("/{path}"))
    });
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, port.parse::<u16>().map_err(|_| "目录端口无效")?),
        _ => (authority, 80),
    };
    let mut stream = connect(host, port)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(|error| error.to_string())?;
    stream.set_write_timeout(Some(TIMEOUT)).map_err(|error| error.to_string())?;
    let encoded = body.to_string();
    let header = format!("POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", encoded.len());
    stream.write_all(header.as_bytes()).and_then(|_| stream.write_all(encoded.as_bytes()))
        .map_err(|error| error.to_string())?;
    let mut response = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut response).map_err(|error| error.to_string())?;
    let split = response.windows(4).position(|bytes| bytes == b"\r\n\r\n")
        .ok_or("目录返回无效 HTTP 响应")?;
    let head = std::str::from_utf8(&response[..split]).map_err(|error| error.to_string())?;
    if !head.lines().next().unwrap_or_default().contains(" 200 ") {
        return Err("目录返回 HTTP 错误".to_owned());
    }
    serde_json::from_slice(&response[split + 4..]).map_err(|error| format!("目录返回无效 JSON: {error}"))
}

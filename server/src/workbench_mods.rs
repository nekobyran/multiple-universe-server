//! Declarative workbench mod hosting for the admin control plane.
//!
//! Uploaded packages are JSON declarations compatible with
//! `project/workbench/src/mods`. The server validates dependencies and paired
//! capabilities, persists a server-only selection, and publishes the workbench
//! deployment artifacts (`join-dependencies.json`, `server-config.json` and
//! `client-content/res/astracraft/lobby.json`). Uploaded code is never run.

mod deploy;
mod manifest;
mod resolve;
mod store;
mod version;

use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Extension, Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::admin::AdminState;
use crate::admin_api::{blocking, forbidden};
use crate::admin_auth::Actor;

const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct ModError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl ModError {
    pub fn bad(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.to_owned(),
            details: Value::Null,
        }
    }

    pub fn not_found(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.to_owned(),
            details: Value::Null,
        }
    }

    pub fn conflict(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.to_owned(),
            details: Value::Null,
        }
    }

    pub fn conflict_with_details(
        code: &'static str,
        message: String,
        details: Value,
    ) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message,
            details,
        }
    }

    pub fn internal(message: &str) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "mod_storage_error",
            message: message.to_owned(),
            details: Value::Null,
        }
    }
}

fn error_response(failure: ModError) -> Response {
    let mut body = match failure.details {
        Value::Object(map) => Value::Object(map),
        _ => json!({}),
    };
    if let Some(object) = body.as_object_mut() {
        object.insert("code".into(), Value::String(failure.code.to_owned()));
        object.insert("message".into(), Value::String(failure.message));
    }
    (failure.status, Json(body)).into_response()
}

pub(crate) fn router() -> Router<Arc<AdminState>> {
    Router::new()
        .route("/workbench-mods", get(overview))
        .route(
            "/workbench-mods/install",
            post(install_package).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/workbench-mods/install-deployment",
            post(install_deployment).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/workbench-mods/server-config",
            get(authorized_server_config),
        )
        .route("/workbench-mods/selection", put(put_selection))
        .route(
            "/workbench-mods/{mod_id}/{version}/enable",
            post(enable_package),
        )
        .route(
            "/workbench-mods/{mod_id}/{version}/disable",
            post(disable_package),
        )
        .route(
            "/workbench-mods/{mod_id}/{version}",
            axum::routing::delete(delete_package),
        )
}

pub(crate) fn public_router() -> Router<Arc<AdminState>> {
    Router::new()
        .route("/mods/join-dependencies", get(public_join_dependencies))
        .route("/mods/join-dependencies.json", get(public_join_dependencies))
        .route("/lobby/join-dependencies", get(public_join_dependencies))
        .route("/mods/server-runtime", get(public_server_runtime))
        .route("/mods/server-runtime.json", get(public_server_runtime))
        .route("/mods/client-lobby", get(public_client_lobby))
        .route(
            "/mods/client-content/res/astracraft/lobby.json",
            get(public_client_lobby),
        )
}

pub(crate) async fn page() -> Response {
    static_asset(
        "text/html; charset=utf-8",
        include_str!("../../admin/mods.html"),
    )
}

pub(crate) async fn script() -> Response {
    static_asset(
        "text/javascript; charset=utf-8",
        include_str!("../../admin/mods.js"),
    )
}

pub(crate) async fn style() -> Response {
    static_asset(
        "text/css; charset=utf-8",
        include_str!("../../admin/mods.css"),
    )
}

fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body.as_bytes().to_vec()));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn store_for(state: &AdminState) -> store::Store {
    store::Store::for_config(&state.config_path)
}

/// Live view of the workbench-managed server capabilities for the game process.
pub(crate) use store::RotarySwitch;

async fn overview(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
) -> Result<Json<Value>, Response> {
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let result = blocking(move || store::overview(&store, can_manage)).await?;
    result.map(Json).map_err(error_response)
}

async fn install_package(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let uploaded = uploaded_json(&headers, &body)?;
    let package_value = extract_package_value(uploaded).map_err(error_response)?;
    let package = manifest::parse_uploaded_package(&package_value).map_err(error_response)?;
    let label = package.label();
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let result = blocking(move || {
        store::install_packages(&store, vec![package], can_manage)
    })
    .await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.install",
        label.clone(),
        json!({"package": label}),
    )
    .await;
    Ok(Json(overview))
}

async fn install_deployment(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let uploaded = uploaded_json(&headers, &body)?;
    let config_path = state.config_path.clone();
    let deployment_config = extract_deployment_config(uploaded, &config_path)?;
    let (server, packages) =
        deploy::extract_deployment(&deployment_config).map_err(error_response)?;
    let labels: Vec<String> = packages.iter().map(|package| package.label()).collect();
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let server_for_store = server.clone();
    let result = blocking(move || {
        store::import_deployment(
            &store,
            &server_for_store,
            packages,
            can_manage,
        )
    })
    .await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.deployment_install",
        format!("server:{server}"),
        json!({"server": server, "packages": labels}),
    )
    .await;
    Ok(Json(overview))
}

async fn put_selection(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let Json(value) = payload.map_err(crate::admin::json_rejection)?;
    let enabled = parse_selection_value(&value).map_err(error_response)?;
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let labels: Vec<String> = enabled
        .iter()
        .map(|item| format!("{}@{}", item.mod_id, item.version))
        .collect();
    let result = blocking(move || store::put_selection(&store, enabled, can_manage)).await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.selection",
        "selection".to_owned(),
        json!({"enabled": labels}),
    )
    .await;
    Ok(Json(overview))
}

async fn enable_package(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath((mod_id, version)): UrlPath<(String, String)>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let label = format!("{mod_id}@{version}");
    let mod_for_store = mod_id.clone();
    let version_for_store = version.clone();
    let result = blocking(move || {
        store::enable_package(
            &store,
            mod_for_store,
            version_for_store,
            can_manage,
        )
    })
    .await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.enable",
        label,
        json!({"mod_id": mod_id, "version": version}),
    )
    .await;
    Ok(Json(overview))
}

async fn disable_package(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath((mod_id, version)): UrlPath<(String, String)>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let label = format!("{mod_id}@{version}");
    let mod_for_store = mod_id.clone();
    let version_for_store = version.clone();
    let result = blocking(move || {
        store::disable_package(
            &store,
            mod_for_store,
            version_for_store,
            can_manage,
        )
    })
    .await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.disable",
        label,
        json!({"mod_id": mod_id, "version": version}),
    )
    .await;
    Ok(Json(overview))
}

async fn delete_package(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath((mod_id, version)): UrlPath<(String, String)>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("workbench mods"));
    }
    let can_manage = actor.role.can_manage_content();
    let store = store_for(&state);
    let label = format!("{mod_id}@{version}");
    let mod_for_store = mod_id.clone();
    let version_for_store = version.clone();
    let result = blocking(move || {
        store::delete_package(
            &store,
            mod_for_store,
            version_for_store,
            can_manage,
        )
    })
    .await?;
    let overview = result.map_err(error_response)?;
    record_audit(
        &state,
        &actor,
        "workbench_mod.delete",
        label,
        json!({"mod_id": mod_id, "version": version}),
    )
    .await;
    Ok(Json(overview))
}

async fn public_join_dependencies(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Value>, Response> {
    let store = store_for(&state);
    let snapshot = blocking(move || store::public_snapshot(&store))
        .await?
        .map_err(error_response)?;
    Ok(Json(snapshot.join_dependencies))
}

async fn authorized_server_config(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Value>, Response> {
    let store = store_for(&state);
    let snapshot = blocking(move || store::public_snapshot(&store))
        .await?
        .map_err(error_response)?;
    Ok(Json(snapshot.server_config))
}

async fn public_client_lobby(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Value>, Response> {
    let store = store_for(&state);
    let snapshot = blocking(move || store::public_snapshot(&store))
        .await?
        .map_err(error_response)?;
    Ok(Json(snapshot.client_lobby))
}

async fn public_server_runtime(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Value>, Response> {
    let store = store_for(&state);
    let snapshot = blocking(move || store::public_snapshot(&store))
        .await?
        .map_err(error_response)?;
    Ok(Json(snapshot.server_runtime))
}

async fn record_audit(
    state: &Arc<AdminState>,
    actor: &Actor,
    action: &'static str,
    target: String,
    detail: Value,
) {
    let state = Arc::clone(state);
    let actor_name = actor.name.clone();
    let role = actor.role.as_str();
    let outcome = tokio::task::spawn_blocking(move || {
        state.with_admin(|connection| -> Result<(), crate::admin_store::StoreError> {
            crate::admin_store::audit(
                connection,
                &actor_name,
                role,
                action,
                &target,
                &detail,
                crate::admin::now_seconds(),
            )
        })
    })
    .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("workbench mods audit failed: {error:?}"),
        Err(error) => eprintln!("workbench mods audit task failed: {error}"),
    }
}

fn uploaded_json(headers: &HeaderMap, body: &Bytes) -> Result<Value, Response> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        multipart_file(body.as_ref(), &content_type).ok_or_else(|| {
            error_response(ModError::bad(
                "mod_package_invalid",
                "multipart 上传必须包含一个模组 JSON 文件",
            ))
        })?
    } else {
        body.to_vec()
    };
    if bytes.is_empty() {
        return Err(error_response(ModError::bad(
            "mod_package_invalid",
            "上传内容为空",
        )));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        error_response(ModError::bad(
            "mod_package_invalid",
            &format!("上传内容不是有效 JSON：{error}"),
        ))
    })
}

fn multipart_file(body: &[u8], content_type: &str) -> Option<Vec<u8>> {
    let boundary = content_type.split(';').skip(1).find_map(|part| {
        let part = part.trim();
        part.strip_prefix("boundary=")
            .map(|value| value.trim_matches('"').to_owned())
    })?;
    if boundary.is_empty() {
        return None;
    }
    let delimiter = format!("--{boundary}");
    let start = find_subslice(body, delimiter.as_bytes())? + delimiter.len();
    let header_start = if body.get(start..start + 2) == Some(&b"\r\n"[..]) {
        start + 2
    } else {
        start
    };
    let header_end =
        header_start + find_subslice(&body[header_start..], b"\r\n\r\n")? + 4;
    let close = format!("\r\n--{boundary}");
    let end = header_end + find_subslice(&body[header_end..], close.as_bytes())?;
    Some(body[header_end..end].to_vec())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn extract_package_value(value: Value) -> Result<Value, ModError> {
    let Some(object) = value.as_object() else {
        return Ok(value);
    };
    if let Some(package) = object.get("package") {
        return match package {
            Value::String(text) => serde_json::from_str::<Value>(text).map_err(|error| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("package 字符串不是有效 JSON：{error}"),
                )
            }),
            other => Ok(other.clone()),
        };
    }
    if let Some(package_json) = object.get("package_json") {
        let text = package_json.as_str().ok_or_else(|| {
            ModError::bad("mod_package_invalid", "package_json 必须是字符串")
        })?;
        return serde_json::from_str::<Value>(text).map_err(|error| {
            ModError::bad(
                "mod_package_invalid",
                &format!("package_json 不是有效 JSON：{error}"),
            )
        });
    }
    Ok(value)
}

fn extract_deployment_config(
    value: Value,
    config_path: &Path,
) -> Result<Value, Response> {
    let object = value.as_object().ok_or_else(|| {
        error_response(ModError::bad(
            "mod_deployment_invalid",
            "交付上传必须是 server-config.json 或包含 directory / server_config 的对象",
        ))
    })?;
    if let Some(server_config) = object.get("server_config") {
        return match server_config {
            Value::String(text) => serde_json::from_str::<Value>(text).map_err(|error| {
                error_response(ModError::bad(
                    "mod_deployment_invalid",
                    &format!("server_config 字符串不是有效 JSON：{error}"),
                ))
            }),
            Value::Object(_) => Ok(server_config.clone()),
            _ => Err(error_response(ModError::bad(
                "mod_deployment_invalid",
                "server_config 必须是对象或 JSON 字符串",
            ))),
        };
    }
    if let Some(directory) = object.get("directory") {
        let directory = directory.as_str().ok_or_else(|| {
            error_response(ModError::bad(
                "mod_deployment_invalid",
                "directory 必须是字符串",
            ))
        })?;
        let resolved = store::resolve_deployment_directory(config_path, directory)
            .map_err(error_response)?;
        let config_file = resolved.join("server-config.json");
        let bytes = std::fs::read(&config_file).map_err(|error| {
            error_response(ModError::not_found(
                "mod_deployment_not_found",
                &format!("找不到交付配置 server-config.json：{error}"),
            ))
        })?;
        return serde_json::from_slice(&bytes).map_err(|error| {
            error_response(ModError::bad(
                "mod_deployment_invalid",
                &format!("交付 server-config.json 不是有效 JSON：{error}"),
            ))
        });
    }
    if object.contains_key("workbench_mods") {
        return Ok(value);
    }
    Err(error_response(ModError::bad(
        "mod_deployment_invalid",
        "上传对象需要 server_config、directory，或直接使用 server-config.json 内容",
    )))
}

fn parse_selection_value(value: &Value) -> Result<Vec<store::ModRef>, ModError> {
    let items = if let Some(array) = value.as_array() {
        array
    } else if let Some(object) = value.as_object() {
        object
            .get("enabled")
            .or_else(|| object.get("packages"))
            .or_else(|| object.get("selected"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ModError::bad(
                    "mod_selection_invalid",
                    "请求需要 enabled 数组（或 packages / selected 数组）",
                )
            })?
    } else {
        return Err(ModError::bad(
            "mod_selection_invalid",
            "选择请求必须是数组或对象",
        ));
    };
    let mut refs = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let (mod_id, version) = match item {
            Value::String(text) => {
                let (mod_id, version) = text.rsplit_once('@').ok_or_else(|| {
                    ModError::bad(
                        "mod_selection_invalid",
                        &format!("enabled[{index}] 需要使用 mod_id@version"),
                    )
                })?;
                (mod_id.trim().to_owned(), version.trim().to_owned())
            }
            Value::Object(map) => {
                let mod_id = map
                    .get("mod_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ModError::bad(
                            "mod_selection_invalid",
                            &format!("enabled[{index}] 缺少 mod_id"),
                        )
                    })?
                    .to_owned();
                let version = map
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ModError::bad(
                            "mod_selection_invalid",
                            &format!("enabled[{index}] 缺少 version"),
                        )
                    })?
                    .to_owned();
                (mod_id, version)
            }
            _ => {
                return Err(ModError::bad(
                    "mod_selection_invalid",
                    &format!("enabled[{index}] 必须是对象或 mod_id@version"),
                ));
            }
        };
        manifest::validate_mod_id(&mod_id, "mod_id")?;
        let version = version::Version::parse(&version).map_err(|error| {
            ModError::bad(
                "mod_selection_invalid",
                &format!("enabled[{index}].version 无效：{error}"),
            )
        })?;
        refs.push(store::ModRef {
            mod_id,
            version: version.to_string(),
        });
    }
    Ok(refs)
}
